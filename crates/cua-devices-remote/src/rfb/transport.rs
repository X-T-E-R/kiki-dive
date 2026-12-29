//! RFB transport helpers: target-ID validators, zero-race PVE `qm vncproxy`
//! SSH wrapper, OpenSSH `-W` tunnel args, direct TCP connect, and child-process
//! stdio streams with kill-on-drop process-tree cleanup.

use std::io;
use std::net::Ipv6Addr;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::RemoteDriverError;
use crate::types::{CanonicalRouteIdentity, SecretString};

/// Parsed canonical `pve:<ssh_host>:<vmid>` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPveTarget {
    pub id: String,
    pub ssh_host: String,
    pub vmid: u64,
}

/// Parsed canonical `vnc:<host>:<port>` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedVncTarget {
    pub id: String,
    pub host: String,
    pub port: u16,
    /// SSH bastion alias when parsed from `vnc:<host>:<port>@ssh:<alias>`.
    pub ssh_host: Option<String>,
}

#[must_use]
pub fn is_pve_target_id(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed
        .split_once(':')
        .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case("pve"))
}

#[must_use]
pub fn is_vnc_target_id(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed
        .split_once(':')
        .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case("vnc"))
}

/// Validates a PVE SSH host (`^[A-Za-z0-9._-]+$`, 1..=128 chars, no leading `-`).
pub fn assert_valid_ssh_host(host: &str) -> Result<String, RemoteDriverError> {
    let clean = host.trim();
    if clean.is_empty()
        || clean.len() > 128
        || clean.starts_with('-')
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE SSH host {host:?}: must match ^[A-Za-z0-9._-]+$ and not start with \"-\"."
        )));
    }
    Ok(clean.to_owned())
}

/// Validates a PVE VMID (`1..=999_999_999`, matching `^[1-9]\d{0,8}$`).
pub fn assert_valid_pve_vmid(vmid: u64) -> Result<u64, RemoteDriverError> {
    if !(1..=999_999_999).contains(&vmid) {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE VMID {vmid:?}: must be a positive integer (1..=999999999)."
        )));
    }
    Ok(vmid)
}

/// Validates a VNC hostname / IPv4 / bracketed or bare IPv6 address.
pub fn assert_valid_vnc_host(host: &str) -> Result<String, RemoteDriverError> {
    let raw = host.trim();
    if raw.is_empty() || raw.len() > 253 {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC host {raw:?}: must be a non-empty hostname or IP address."
        )));
    }
    if raw.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(
                c,
                ';' | '|' | '&' | '`' | '$' | '<' | '>' | '\'' | '"' | '\\' | '/' | '@'
            )
    }) {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC host {raw:?}: contains prohibited whitespace, control, or shell characters."
        )));
    }
    let unbracketed = if raw.starts_with('[') && raw.ends_with(']') && raw.len() > 2 {
        &raw[1..raw.len() - 1]
    } else {
        raw
    };
    if unbracketed.is_empty() || unbracketed.starts_with('-') {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC host {raw:?}: must not start with \"-\"."
        )));
    }
    if unbracketed.parse::<Ipv6Addr>().is_ok() {
        return Ok(unbracketed.to_owned());
    }
    if !unbracketed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC host {raw:?}: must match hostname/IPv4/IPv6 syntax."
        )));
    }
    Ok(unbracketed.to_owned())
}

/// Validates a VNC TCP port (`1..=65535`).
pub fn assert_valid_vnc_port(port: u16) -> Result<u16, RemoteDriverError> {
    if port == 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "Invalid VNC port \"0\": must be an integer in 1..65535.".to_owned(),
        ));
    }
    Ok(port)
}

/// Strictly parses a canonical `pve:<ssh_host>:<vmid>` target ID.
pub fn parse_pve_target_id(value: &str) -> Result<ParsedPveTarget, RemoteDriverError> {
    let raw = value.trim();
    let Some((prefix, rest)) = raw.split_once(':') else {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE target ID {raw:?}: expected format pve:<ssh_host>:<vmid>."
        )));
    };
    if !prefix.eq_ignore_ascii_case("pve") {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE target ID {raw:?}: expected format pve:<ssh_host>:<vmid>."
        )));
    }
    let Some((host_part, vmid_part)) = rest.split_once(':') else {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE target ID {raw:?}: expected format pve:<ssh_host>:<vmid>."
        )));
    };
    if vmid_part.contains(':') {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE target ID {raw:?}: expected format pve:<ssh_host>:<vmid>."
        )));
    }
    let ssh_host = assert_valid_ssh_host(host_part)?;
    if vmid_part.is_empty()
        || vmid_part.len() > 9
        || vmid_part.starts_with('0')
        || !vmid_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE VMID {vmid_part:?}: must be a positive integer."
        )));
    }
    let parsed_vmid = vmid_part.parse::<u64>().map_err(|_| {
        RemoteDriverError::InvalidArguments(format!(
            "Invalid PVE VMID {vmid_part:?}: must be a positive integer."
        ))
    })?;
    let vmid = assert_valid_pve_vmid(parsed_vmid)?;
    Ok(ParsedPveTarget {
        id: format!("pve:{ssh_host}:{vmid}"),
        ssh_host,
        vmid,
    })
}

/// Strictly parses a `vnc:<host>:<port>[@ssh:<alias>]` target ID via the
/// shared `CanonicalRouteIdentity::parse_target_id` (unbracketed IPv6 with a
/// port is rejected).
pub fn parse_vnc_target_id(value: &str) -> Result<ParsedVncTarget, RemoteDriverError> {
    let raw = value.trim();
    let Some(rest) = raw.strip_prefix("vnc:") else {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC target ID {raw:?}: expected format vnc:<host>:<port>."
        )));
    };
    let endpoint = rest.split_once("@ssh:").map(|(ep, _)| ep).unwrap_or(rest);
    if !endpoint.starts_with('[') && endpoint.matches(':').count() > 1 {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid VNC target ID {raw:?}: wrap IPv6 addresses in brackets, e.g. vnc:[::1]:5900."
        )));
    }
    let route = CanonicalRouteIdentity::parse_target_id(raw)?;
    let id = route.target_id();
    match route {
        CanonicalRouteIdentity::DirectVnc { host, port } => Ok(ParsedVncTarget {
            id,
            host,
            port,
            ssh_host: None,
        }),
        CanonicalRouteIdentity::SshTunnelVnc {
            ssh_host,
            vnc_host,
            vnc_port,
        } => Ok(ParsedVncTarget {
            id,
            host: vnc_host,
            port: vnc_port,
            ssh_host: Some(ssh_host),
        }),
        CanonicalRouteIdentity::PveVncProxy { .. } => Err(RemoteDriverError::InvalidArguments(
            format!("Invalid VNC target ID {raw:?}: expected format vnc:<host>:<port>."),
        )),
    }
}

/// Appends `-o ConnectTimeout=<sec>` only when a non-zero timeout is set;
/// `0` omits the option so OpenSSH uses its own default.
fn push_connect_timeout(args: &mut Vec<String>, connect_timeout_sec: u64) {
    if connect_timeout_sec > 0 {
        args.push("-o".to_owned());
        args.push(format!("ConnectTimeout={connect_timeout_sec}"));
    }
}

/// Builds SSH arguments for the zero-race PVE `qm vncproxy` bridge.
///
/// The remote Python wrapper generates an exact 8-char ASCII hex ticket via
/// `secrets.token_hex(4)`, prints `KIKI_PVE_TICKET:<8hex>\n` to stderr and
/// flushes, sets `LC_PVE_TICKET`, and `os.execvp("qm", ["qm", "vncproxy", "<vmid>"])`
/// without reading a single byte from stdin.
pub fn build_pve_vncproxy_ssh_args(
    ssh_host: &str,
    vmid: u64,
    connect_timeout_sec: u64,
) -> Result<Vec<String>, RemoteDriverError> {
    let valid_host = assert_valid_ssh_host(ssh_host)?;
    let valid_vmid = assert_valid_pve_vmid(vmid)?;
    let exec_line = format!("os.execvp(\"qm\",[\"qm\",\"vncproxy\",\"{valid_vmid}\"])");
    let py_code = [
        "import os,secrets,sys",
        "t=secrets.token_hex(4)",
        "sys.stderr.write(\"KIKI_PVE_TICKET:\"+t+\"\\n\")",
        "sys.stderr.flush()",
        "os.environ[\"LC_PVE_TICKET\"]=t",
        exec_line.as_str(),
    ]
    .join("\n");
    let py_b64 = base64::engine::general_purpose::STANDARD.encode(py_code.as_bytes());
    // Zero double quotes in remote_cmd for Windows OpenSSH / POSIX sh parity.
    let remote_cmd = format!(
        "python3 -u -c 'import base64,sys;exec(base64.b64decode(sys.argv[1]))' {py_b64}"
    );
    let mut args = vec![
        "-T".to_owned(),
        "-e".to_owned(),
        "none".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
    ];
    push_connect_timeout(&mut args, connect_timeout_sec);
    args.extend([
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=2".to_owned(),
        "--".to_owned(),
        valid_host,
        remote_cmd,
    ]);
    Ok(args)
}

/// Builds OpenSSH `-W` tunnel arguments for a direct/SSH-tunneled VNC endpoint.
pub fn build_vnc_ssh_tunnel_args(
    ssh_host: &str,
    vnc_host: &str,
    vnc_port: u16,
    connect_timeout_sec: u64,
) -> Result<Vec<String>, RemoteDriverError> {
    let valid_ssh_host = assert_valid_ssh_host(ssh_host)?;
    let valid_vnc_host = assert_valid_vnc_host(vnc_host)?;
    let valid_port = assert_valid_vnc_port(vnc_port)?;
    let forward_spec = if valid_vnc_host.parse::<Ipv6Addr>().is_ok() {
        format!("[{valid_vnc_host}]:{valid_port}")
    } else {
        format!("{valid_vnc_host}:{valid_port}")
    };
    let mut args = vec![
        "-T".to_owned(),
        "-e".to_owned(),
        "none".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
    ];
    push_connect_timeout(&mut args, connect_timeout_sec);
    args.extend([
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=2".to_owned(),
        "-W".to_owned(),
        forward_spec,
        "--".to_owned(),
        valid_ssh_host,
    ]);
    Ok(args)
}

/// Builds SSH arguments for the thin PVE QMP/QGA JSON bridge (`pve_qmp`).
pub fn build_ssh_bridge_args(
    ssh_host: &str,
    connect_timeout_sec: u64,
) -> Result<Vec<String>, RemoteDriverError> {
    let valid_host = assert_valid_ssh_host(ssh_host)?;
    let mut args = vec![
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
    ];
    push_connect_timeout(&mut args, connect_timeout_sec);
    args.extend([
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=2".to_owned(),
        "--".to_owned(),
        valid_host,
        "python3 -u -c 'import sys,base64;exec(base64.b64decode(sys.stdin.readline()))'".to_owned(),
    ]);
    Ok(args)
}

/// Extracts a `KIKI_PVE_TICKET:<8hex>` ticket line from a stderr buffer.
#[must_use]
pub fn extract_pve_ticket(stderr: &str) -> Option<String> {
    const PREFIX: &str = "KIKI_PVE_TICKET:";
    let mut rest = stderr;
    while let Some(idx) = rest.find(PREFIX) {
        let after = &rest[idx + PREFIX.len()..];
        let bytes = after.as_bytes();
        if bytes.len() >= 8 && bytes[..8].iter().all(u8::is_ascii_hexdigit) {
            let mut tail = &bytes[8..];
            if tail.first() == Some(&b'\r') {
                tail = &tail[1..];
            }
            if tail.first() == Some(&b'\n') {
                return Some(after[..8].to_owned());
            }
        }
        rest = &after[1.min(after.len())..];
    }
    None
}

/// Returns true for a strict 12-byte `RFB ddd.ddd\n` banner.
#[must_use]
pub fn is_valid_rfb_banner(bytes: &[u8]) -> bool {
    bytes.len() == 12
        && &bytes[0..4] == b"RFB "
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7] == b'.'
        && bytes[8].is_ascii_digit()
        && bytes[9].is_ascii_digit()
        && bytes[10].is_ascii_digit()
        && bytes[11] == b'\n'
}

/// Redacts authentication secrets from a PVE SSH bridge stderr diagnostic string.
///
/// Dedicated to the PVE auth bridge channel: scrubs both the supplied ticket
/// (if already parsed) and any inline `KIKI_PVE_TICKET:<hex>` emitted by the
/// bridge's own ticket-generation helper on stderr.
#[must_use]
pub fn redact_bridge_diagnostic(
    message: &str,
    stderr_tail: &str,
    ticket: Option<&str>,
) -> String {
    let trimmed = stderr_tail.trim();
    let combined = if trimmed.is_empty() {
        message.to_owned()
    } else {
        format!("{message}: {trimmed}")
    };
    let after_explicit = crate::redact_diagnostic_text(&combined, ticket);
    scrub_pve_bridge_ticket_line(&after_explicit)
}

fn scrub_pve_bridge_ticket_line(input: &str) -> String {
    const PREFIX: &str = "KIKI_PVE_TICKET:";
    if !input.contains(PREFIX) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(PREFIX) {
        out.push_str(&rest[..idx]);
        out.push_str(PREFIX);
        out.push_str("[REDACTED]");
        let after = &rest[idx + PREFIX.len()..];
        let hex_len = after
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        rest = &after[hex_len..];
    }
    out.push_str(rest);
    out
}

fn snapshot_stderr(shared: &Mutex<String>) -> String {
    match shared.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

struct ProcessSlot {
    child: Mutex<Option<Child>>,
}

impl Drop for ProcessSlot {
    fn drop(&mut self) {
        match self.child.get_mut() {
            Ok(guard) => {
                if let Some(mut child) = guard.take() {
                    kill_child_process_tree(&mut child);
                }
            }
            Err(poisoned) => {
                if let Some(mut child) = poisoned.into_inner().take() {
                    kill_child_process_tree(&mut child);
                }
            }
        }
    }
}

/// Cloneable kill handle for a spawned SSH child process tree.
#[derive(Clone)]
pub struct ChildKillHandle {
    slot: Arc<ProcessSlot>,
}

impl ChildKillHandle {
    /// Kills the child process tree immediately and idempotently.
    pub fn terminate(&self) {
        let mut guard = match self.slot.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(mut child) = guard.take() {
            kill_child_process_tree(&mut child);
        }
    }
}

fn kill_pid_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

pub(crate) fn kill_child_process_tree(child: &mut Child) {
    if let Some(pid) = child.id() {
        kill_pid_tree(pid);
    }
    let _ = child.start_kill();
}

struct ChildKillGuard(Option<Child>);

impl ChildKillGuard {
    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }

    fn kill_now(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_child_process_tree(&mut child);
        }
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Combined async stdio stream over a spawned SSH child process, with a
/// prefetched RFB banner buffer and kill-on-drop process tree cleanup.
pub struct ChildStdioStream {
    stdin: ChildStdin,
    stdout: ChildStdout,
    prefetched: Vec<u8>,
    prefetched_pos: usize,
    kill_handle: ChildKillHandle,
    stderr_task: Option<JoinHandle<()>>,
}

impl ChildStdioStream {
    fn new(
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
        prefetched: Vec<u8>,
        stderr_task: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            stdin,
            stdout,
            prefetched,
            prefetched_pos: 0,
            kill_handle: ChildKillHandle {
                slot: Arc::new(ProcessSlot {
                    child: Mutex::new(Some(child)),
                }),
            },
            stderr_task,
        }
    }

    /// Returns a cloneable handle to terminate the underlying SSH process tree.
    #[must_use]
    pub fn kill_handle(&self) -> ChildKillHandle {
        self.kill_handle.clone()
    }

    /// Immediately terminates the child process tree and stops stderr draining.
    pub fn terminate(&self) {
        self.kill_handle.terminate();
        if let Some(task) = &self.stderr_task {
            task.abort();
        }
    }
}

impl Drop for ChildStdioStream {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl AsyncRead for ChildStdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.prefetched_pos < self.prefetched.len() {
            let available = self.prefetched.len() - self.prefetched_pos;
            let to_copy = available.min(buf.remaining());
            let start = self.prefetched_pos;
            let end = start + to_copy;
            buf.put_slice(&self.prefetched[start..end]);
            self.prefetched_pos = end;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildStdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

fn spawn_ssh_process(ssh_binary: &str, args: &[String]) -> Result<Child, RemoteDriverError> {
    let mut cmd = tokio::process::Command::new(ssh_binary);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    cmd.spawn().map_err(|err| {
        RemoteDriverError::NotFound(format!(
            "RFB SSH spawn failed for {ssh_binary}: {err}"
        ))
    })
}

struct BridgeGateOutput {
    banner_bytes: [u8; 12],
    ticket: Option<String>,
}

async fn run_bridge_gate(
    stdout: &mut ChildStdout,
    ticket_rx: Option<oneshot::Receiver<String>>,
) -> io::Result<BridgeGateOutput> {
    let banner_fut = async {
        let mut buf = [0u8; 12];
        stdout.read_exact(&mut buf).await?;
        Ok::<[u8; 12], io::Error>(buf)
    };
    let ticket_fut = async {
        match ticket_rx {
            Some(rx) => rx.await.map(Some).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stderr closed before KIKI_PVE_TICKET was printed",
                )
            }),
            None => Ok(None),
        }
    };
    let (banner_bytes, ticket) = tokio::try_join!(banner_fut, ticket_fut)?;
    Ok(BridgeGateOutput {
        banner_bytes,
        ticket,
    })
}

fn spawn_stderr_drain(
    mut stderr: ChildStderr,
    shared_tail: Arc<Mutex<String>>,
    ticket_tx: Option<oneshot::Sender<String>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut need_ticket = ticket_tx.is_some();
        let mut ticket_sender = ticket_tx;
        let mut buf = [0u8; 1024];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    let mut guard = match shared_tail.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard.push_str(&chunk);
                    let max_tail = 4000usize;
                    if guard.len() > max_tail {
                        let mut cut = guard.len() - max_tail;
                        while cut < guard.len() && !guard.is_char_boundary(cut) {
                            cut += 1;
                        }
                        guard.drain(..cut);
                    }
                    if need_ticket {
                        if let Some(ticket) = extract_pve_ticket(&guard) {
                            need_ticket = false;
                            if let Some(tx) = ticket_sender.take() {
                                let _ = tx.send(ticket);
                            }
                        }
                    }
                }
            }
        }
    })
}

async fn drain_stderr_task(stderr_task: &mut Option<JoinHandle<()>>) {
    if let Some(mut task) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(100), &mut task).await;
        if !task.is_finished() {
            task.abort();
        }
    }
}

/// Opens a PVE VNC-over-SSH bridge using the default `ssh` binary.
pub async fn open_pve_vncproxy_bridge(
    ssh_host: &str,
    vmid: u64,
    connect_timeout_sec: u64,
    banner_timeout: Duration,
) -> Result<(ChildStdioStream, SecretString, String), RemoteDriverError> {
    open_pve_vncproxy_bridge_with_bin(
        "ssh",
        ssh_host,
        vmid,
        connect_timeout_sec,
        banner_timeout,
    )
    .await
}

/// Opens a PVE VNC-over-SSH bridge using an explicit SSH binary path.
pub async fn open_pve_vncproxy_bridge_with_bin(
    ssh_binary: &str,
    ssh_host: &str,
    vmid: u64,
    connect_timeout_sec: u64,
    banner_timeout: Duration,
) -> Result<(ChildStdioStream, SecretString, String), RemoteDriverError> {
    let valid_host = assert_valid_ssh_host(ssh_host)?;
    let valid_vmid = assert_valid_pve_vmid(vmid)?;
    let target_id = format!("pve:{valid_host}:{valid_vmid}");
    let args = build_pve_vncproxy_ssh_args(&valid_host, valid_vmid, connect_timeout_sec)?;

    let mut child = spawn_ssh_process(ssh_binary, &args)?;
    let Some(stdin) = child.stdin.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH bridge missing stdin handle for {target_id}"
        )));
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH bridge missing stdout handle for {target_id}"
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH bridge missing stderr handle for {target_id}"
        )));
    };

    let mut guard = ChildKillGuard(Some(child));
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let (ticket_tx, ticket_rx) = oneshot::channel::<String>();
    let mut stderr_task = Some(spawn_stderr_drain(
        stderr,
        Arc::clone(&stderr_tail),
        Some(ticket_tx),
    ));

    let gate_result = tokio::time::timeout(
        banner_timeout,
        run_bridge_gate(&mut stdout, Some(ticket_rx)),
    )
    .await;

    match gate_result {
        Ok(Ok(BridgeGateOutput {
            banner_bytes,
            ticket,
        })) => {
            if !is_valid_rfb_banner(&banner_bytes) {
                guard.kill_now();
                drain_stderr_task(&mut stderr_task).await;
                let tail = snapshot_stderr(&stderr_tail);
                let extracted = extract_pve_ticket(&tail);
                let ticket_ref = ticket.as_deref().or(extracted.as_deref());
                let banner_display =
                    format!("{:?}", String::from_utf8_lossy(&banner_bytes));
                let msg = format!(
                    "RFB handshake gate failed for {target_id}: expected 12-byte \"RFB 003.008\\n\" banner, got {banner_display}"
                );
                return Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                    &msg,
                    &tail,
                    ticket_ref,
                )));
            }
            let Some(child) = guard.take() else {
                return Err(RemoteDriverError::Transport(format!(
                    "RFB SSH bridge lost child handle for {target_id}"
                )));
            };
            let banner = String::from_utf8_lossy(&banner_bytes).into_owned();
            let ticket_str = ticket.unwrap_or_default();
            let stream = ChildStdioStream::new(
                child,
                stdin,
                stdout,
                banner_bytes.to_vec(),
                stderr_task,
            );
            let secret = SecretString::new(ticket_str);
            Ok((stream, secret, banner))
        }
        Ok(Err(io_err)) => {
            guard.kill_now();
            drain_stderr_task(&mut stderr_task).await;
            let tail = snapshot_stderr(&stderr_tail);
            let ticket_ref = extract_pve_ticket(&tail);
            let msg = format!(
                "RFB SSH bridge exited before handshake for {target_id}: {io_err}"
            );
            Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                &msg,
                &tail,
                ticket_ref.as_deref(),
            )))
        }
        Err(_) => {
            guard.kill_now();
            drain_stderr_task(&mut stderr_task).await;
            let tail = snapshot_stderr(&stderr_tail);
            let ticket_ref = extract_pve_ticket(&tail);
            let msg = format!(
                "RFB SSH bridge timed out after {}ms waiting for KIKI_PVE_TICKET and 12-byte RFB banner on {target_id}",
                banner_timeout.as_millis()
            );
            Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                &msg,
                &tail,
                ticket_ref.as_deref(),
            )))
        }
    }
}

/// Opens an OpenSSH `-W` VNC tunnel using the default `ssh` binary.
pub async fn open_ssh_vnc_tunnel(
    ssh_host: &str,
    vnc_host: &str,
    vnc_port: u16,
    connect_timeout_sec: u64,
    banner_timeout: Duration,
) -> Result<(ChildStdioStream, String), RemoteDriverError> {
    open_ssh_vnc_tunnel_with_bin(
        "ssh",
        ssh_host,
        vnc_host,
        vnc_port,
        connect_timeout_sec,
        banner_timeout,
    )
    .await
}

/// Opens an OpenSSH `-W` VNC tunnel using an explicit SSH binary path.
pub async fn open_ssh_vnc_tunnel_with_bin(
    ssh_binary: &str,
    ssh_host: &str,
    vnc_host: &str,
    vnc_port: u16,
    connect_timeout_sec: u64,
    banner_timeout: Duration,
) -> Result<(ChildStdioStream, String), RemoteDriverError> {
    let valid_ssh = assert_valid_ssh_host(ssh_host)?;
    let valid_vnc = assert_valid_vnc_host(vnc_host)?;
    let valid_port = assert_valid_vnc_port(vnc_port)?;
    let target_id = format!("vnc:{valid_vnc}:{valid_port}@ssh:{valid_ssh}");
    let args = build_vnc_ssh_tunnel_args(&valid_ssh, &valid_vnc, valid_port, connect_timeout_sec)?;

    let mut child = spawn_ssh_process(ssh_binary, &args)?;
    let Some(stdin) = child.stdin.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH tunnel missing stdin handle for {target_id}"
        )));
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH tunnel missing stdout handle for {target_id}"
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(RemoteDriverError::Transport(format!(
            "RFB SSH tunnel missing stderr handle for {target_id}"
        )));
    };

    let mut guard = ChildKillGuard(Some(child));
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let mut stderr_task = Some(spawn_stderr_drain(
        stderr,
        Arc::clone(&stderr_tail),
        None,
    ));

    let gate_result = tokio::time::timeout(
        banner_timeout,
        run_bridge_gate(&mut stdout, None),
    )
    .await;

    match gate_result {
        Ok(Ok(BridgeGateOutput { banner_bytes, .. })) => {
            if !is_valid_rfb_banner(&banner_bytes) {
                guard.kill_now();
                drain_stderr_task(&mut stderr_task).await;
                let tail = snapshot_stderr(&stderr_tail);
                let banner_display =
                    format!("{:?}", String::from_utf8_lossy(&banner_bytes));
                let msg = format!(
                    "RFB handshake gate failed for {target_id}: expected 12-byte \"RFB 003.008\\n\" banner, got {banner_display}"
                );
                return Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                    &msg, &tail, None,
                )));
            }
            let Some(child) = guard.take() else {
                return Err(RemoteDriverError::Transport(format!(
                    "RFB SSH tunnel lost child handle for {target_id}"
                )));
            };
            let banner = String::from_utf8_lossy(&banner_bytes).into_owned();
            let stream = ChildStdioStream::new(
                child,
                stdin,
                stdout,
                banner_bytes.to_vec(),
                stderr_task,
            );
            Ok((stream, banner))
        }
        Ok(Err(io_err)) => {
            guard.kill_now();
            drain_stderr_task(&mut stderr_task).await;
            let tail = snapshot_stderr(&stderr_tail);
            let msg = format!(
                "RFB SSH bridge exited before handshake for {target_id}: {io_err}"
            );
            Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                &msg, &tail, None,
            )))
        }
        Err(_) => {
            guard.kill_now();
            drain_stderr_task(&mut stderr_task).await;
            let tail = snapshot_stderr(&stderr_tail);
            let msg = format!(
                "RFB SSH bridge timed out after {}ms waiting for 12-byte RFB banner on {target_id}",
                banner_timeout.as_millis()
            );
            Err(RemoteDriverError::Transport(redact_bridge_diagnostic(
                &msg, &tail, None,
            )))
        }
    }
}

/// Opens a direct TCP connection with `TCP_NODELAY` and a bounded timeout.
pub async fn open_direct_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, RemoteDriverError> {
    let valid_host = assert_valid_vnc_host(host)?;
    let valid_port = assert_valid_vnc_port(port)?;
    let stream = match tokio::time::timeout(
        timeout,
        TcpStream::connect((valid_host.as_str(), valid_port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            return Err(RemoteDriverError::Transport(format!(
                "TCP connect to {valid_host}:{valid_port} failed: {err}"
            )));
        }
        Err(_) => {
            return Err(RemoteDriverError::Timeout {
                operation: format!("tcp_connect:{valid_host}:{valid_port}"),
                timeout_ms: timeout.as_millis() as u64,
            });
        }
    };
    stream.set_nodelay(true).map_err(|err| {
        RemoteDriverError::Transport(format!(
            "failed to set TCP_NODELAY for {valid_host}:{valid_port}: {err}"
        ))
    })?;
    Ok(stream)
}
