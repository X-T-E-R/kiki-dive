//! Hardened argv-only SSH/SFTP command builders, runner abstraction, SFTP
//! directory/file reader, and persistent [`RemoteSessionPort`] manager.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use thiserror::Error;

use crate::security::{child_environment, redact_text};
use crate::synergy::{
    ConnectionPhase, HostKeyChallenge, HostKeyDecision, RemoteHostSummary, RemoteSessionError,
    RemoteSessionPort, SessionRecoverySnapshot,
};

use super::known_hosts::{
    HostKeyVerification, MAX_KNOWN_HOSTS_BYTES, record_tofu_entry, verify_host_key,
};
use super::{
    DEFAULT_SSH_PORT, MAX_PATH_BYTES, MAX_SFTP_ENTRIES, MAX_SFTP_READ_BYTES, ResolvedHost,
    SshConfig, parse_proxy_jump_hops, ssh_word_safe, validate_host, validate_local_path,
    validate_proxy_jump, validate_user,
};

static EPHEMERAL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Hardened OpenSSH invocation flags applied uniformly to `ssh` and `sftp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshInvocationOptions {
    /// Enforces `-o BatchMode=yes` unless interactive askpass is explicitly requested.
    pub batch_mode: bool,
    pub known_hosts_path: Option<PathBuf>,
    pub control_path: Option<PathBuf>,
    pub allocate_pty: bool,
}

impl Default for SshInvocationOptions {
    fn default() -> Self {
        Self {
            batch_mode: true,
            known_hosts_path: None,
            control_path: None,
            allocate_pty: false,
        }
    }
}

/// Host key material returned by `ssh-keyscan` or a mock transport runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentedHostKey {
    pub key_type: String,
    pub key_blob: Vec<u8>,
}

/// Structured argv-only command request passed to [`SshRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Vec<u8>,
}

/// Bounded command response returned from [`SshRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResponse {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Parsed entry returned by [`SshTransport::list_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
}

/// Pluggable execution hook enabling deterministic loopback/mock unit tests.
pub trait SshRunner: Send {
    fn run(&mut self, request: &CommandRequest) -> Result<CommandResponse, RemoteSessionError>;
    fn fetch_host_key(
        &mut self,
        host: &ResolvedHost,
    ) -> Result<PresentedHostKey, RemoteSessionError>;
    fn fetch_host_key_with_known_hosts(
        &mut self,
        host: &ResolvedHost,
        known_hosts_path: Option<&Path>,
    ) -> Result<PresentedHostKey, RemoteSessionError> {
        let _ = known_hosts_path;
        self.fetch_host_key(host)
    }
    fn read_sftp_file(
        &mut self,
        sftp_argv: &[String],
        remote_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RemoteSessionError>;
}

/// Real system OpenSSH runner using `env_clear()` + `child_environment()`.
#[derive(Debug, Clone)]
pub struct SystemSshRunner {
    pub ssh_bin: PathBuf,
    pub sftp_bin: PathBuf,
    pub keyscan_bin: PathBuf,
}

impl Default for SystemSshRunner {
    fn default() -> Self {
        Self {
            ssh_bin: PathBuf::from("ssh"),
            sftp_bin: PathBuf::from("sftp"),
            keyscan_bin: PathBuf::from("ssh-keyscan"),
        }
    }
}

impl SystemSshRunner {
    fn resolve_bin(&self, program: &str) -> &Path {
        match program {
            "sftp" => &self.sftp_bin,
            "ssh-keyscan" => &self.keyscan_bin,
            _ => &self.ssh_bin,
        }
    }
}

impl SshRunner for SystemSshRunner {
    fn run(&mut self, request: &CommandRequest) -> Result<CommandResponse, RemoteSessionError> {
        let bin = self.resolve_bin(&request.program);
        let mut child = Command::new(bin)
            .args(&request.args)
            .env_clear()
            .envs(child_environment())
            .stdin(if request.stdin.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| RemoteSessionError::Transport(format!("spawn failed: {err}")))?;

        let stdout_limit = (MAX_SFTP_READ_BYTES as u64).saturating_add(64 * 1024);
        let stderr_limit = 64 * 1024u64;
        let stdin_pipe = if request.stdin.is_empty() {
            None
        } else {
            child.stdin.take()
        };
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let (stdin_res, stdout_res, stderr_res) = std::thread::scope(|scope| {
            let stdin_handle = stdin_pipe.map(|mut stdin| {
                let data = &request.stdin;
                scope.spawn(move || -> Result<(), RemoteSessionError> {
                    match stdin.write_all(data) {
                        Ok(()) => Ok(()),
                        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                        Err(err) => {
                            Err(RemoteSessionError::Transport(format!("stdin write: {err}")))
                        }
                    }
                })
            });
            let stdout_handle =
                stdout_pipe.map(|reader| scope.spawn(move || read_bounded(reader, stdout_limit)));
            let stderr_handle =
                stderr_pipe.map(|reader| scope.spawn(move || read_bounded(reader, stderr_limit)));

            let stdin_res = match stdin_handle {
                Some(h) => h.join().unwrap_or_else(|_| {
                    Err(RemoteSessionError::Transport(
                        "stdin thread panicked".to_owned(),
                    ))
                }),
                None => Ok(()),
            };
            let stdout_res = match stdout_handle {
                Some(h) => h.join().unwrap_or_else(|_| {
                    Err(RemoteSessionError::Transport(
                        "stdout thread panicked".to_owned(),
                    ))
                }),
                None => Ok(Vec::new()),
            };
            let stderr_res = match stderr_handle {
                Some(h) => h.join().unwrap_or_else(|_| {
                    Err(RemoteSessionError::Transport(
                        "stderr thread panicked".to_owned(),
                    ))
                }),
                None => Ok(Vec::new()),
            };
            (stdin_res, stdout_res, stderr_res)
        });

        let status = child
            .wait()
            .map_err(|err| RemoteSessionError::Transport(format!("wait failed: {err}")))?;
        let stdout = stdout_res?;
        let stderr = stderr_res?;
        stdin_res?;
        Ok(CommandResponse {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }

    fn fetch_host_key(
        &mut self,
        host: &ResolvedHost,
    ) -> Result<PresentedHostKey, RemoteSessionError> {
        self.fetch_host_key_with_known_hosts(host, host.user_known_hosts_file.as_deref())
    }

    fn fetch_host_key_with_known_hosts(
        &mut self,
        host: &ResolvedHost,
        known_hosts_path: Option<&Path>,
    ) -> Result<PresentedHostKey, RemoteSessionError> {
        let req = build_host_key_fetch_request(host, known_hosts_path)?;
        let resp = self.run(&req)?;
        if resp.exit_code != 0 && resp.stdout.is_empty() {
            let err = redact_text(&String::from_utf8_lossy(&resp.stderr), &[]);
            return Err(RemoteSessionError::Transport(format!(
                "ssh-keyscan failed: {}",
                err.trim()
            )));
        }
        parse_keyscan_output(&resp.stdout)
    }

    fn read_sftp_file(
        &mut self,
        sftp_argv: &[String],
        remote_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RemoteSessionError> {
        let cap = max_bytes.min(MAX_SFTP_READ_BYTES);
        let mut temp_guard = EphemeralFile::create("zenpi-sftp-read")?;
        temp_guard.file.take();
        let batch = format!(
            "get {} {}\n",
            sftp_quote(remote_path)?,
            sftp_quote(&temp_guard.path.to_string_lossy())?
        );
        let mut args = sftp_argv.iter().skip(1).cloned().collect::<Vec<_>>();
        if !args.iter().any(|a| a == "-b") {
            let insert_at = args.iter().position(|a| a == "--").unwrap_or(args.len());
            args.insert(insert_at, "-".to_owned());
            args.insert(insert_at, "-b".to_owned());
        }
        let resp = self.run(&CommandRequest {
            program: "sftp".to_owned(),
            args,
            stdin: batch.into_bytes(),
        })?;
        if resp.exit_code != 0 {
            let msg = redact_text(&String::from_utf8_lossy(&resp.stderr), &[]);
            return Err(classify_ssh_error(msg.trim()));
        }
        let meta = fs::symlink_metadata(&temp_guard.path)
            .map_err(|err| RemoteSessionError::Transport(format!("stat sftp temp: {err}")))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(RemoteSessionError::Transport(
                "sftp temp path is not a regular file".to_owned(),
            ));
        }
        let file = File::open(&temp_guard.path)
            .map_err(|err| RemoteSessionError::Transport(format!("open sftp temp: {err}")))?;
        let bytes = read_bounded(file, (cap as u64).saturating_add(1))?;
        if bytes.len() > cap {
            return Err(RemoteSessionError::Transport(format!(
                "sftp file `{remote_path}` exceeds {cap} byte limit"
            )));
        }
        Ok(bytes)
    }
}

/// Build strict argv-only `ssh` invocation with hardened OpenSSH options.
pub fn build_ssh_argv(
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
    remote_command: Option<&[String]>,
) -> Result<Vec<String>, RemoteSessionError> {
    let mut argv = vec!["ssh".to_owned()];
    append_common_options(&mut argv, host, opts)?;
    if host.port != DEFAULT_SSH_PORT {
        argv.push("-p".to_owned());
        argv.push(host.port.to_string());
    }
    if let Some(jump) = &host.proxy_jump {
        validate_proxy_jump(jump).map_err(RemoteSessionError::InvalidRequest)?;
        if !jump.eq_ignore_ascii_case("none") {
            argv.push("-J".to_owned());
            argv.push(jump.clone());
        }
    }
    if opts.allocate_pty {
        argv.push("-tt".to_owned());
    }
    argv.push("--".to_owned());
    argv.push(format_target(host)?);

    if let Some(cmd) = remote_command
        && !cmd.is_empty()
    {
        let mut quoted = Vec::with_capacity(cmd.len());
        for part in cmd {
            if part.chars().any(char::is_control) {
                return Err(RemoteSessionError::InvalidRequest(
                    "remote command contains control character".to_owned(),
                ));
            }
            quoted.push(posix_single_quote(part));
        }
        argv.push(quoted.join(" "));
    }
    Ok(argv)
}

/// Build strict argv-only `sftp` invocation sharing the same hardened options.
pub fn build_sftp_argv(
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
    batch_file: Option<&Path>,
) -> Result<Vec<String>, RemoteSessionError> {
    let mut argv = vec!["sftp".to_owned()];
    append_common_options(&mut argv, host, opts)?;
    if host.port != DEFAULT_SSH_PORT {
        argv.push("-P".to_owned());
        argv.push(host.port.to_string());
    }
    if let Some(jump) = &host.proxy_jump {
        validate_proxy_jump(jump).map_err(RemoteSessionError::InvalidRequest)?;
        if !jump.eq_ignore_ascii_case("none") {
            argv.push("-J".to_owned());
            argv.push(jump.clone());
        }
    }
    if let Some(batch) = batch_file {
        let raw = batch.to_string_lossy();
        if raw != "-" {
            validate_local_path(batch).map_err(RemoteSessionError::InvalidRequest)?;
        }
        argv.push("-b".to_owned());
        argv.push(raw.into_owned());
    }
    argv.push("--".to_owned());
    argv.push(format_target(host)?);
    Ok(argv)
}

/// Build the argv-only command used to fetch `host`'s presented SSH host key.
///
/// - Direct targets (`proxy_jump` absent or `"none"`) invoke local `ssh-keyscan`.
/// - Jump-only targets (`proxy_jump` present) NEVER assume direct TCP access to
///   private hostnames; instead they execute `ssh-keyscan` through the verified
///   `ProxyJump` chain using hardened [`build_ssh_argv`] (`StrictHostKeyChecking=yes`).
pub fn build_host_key_fetch_request(
    host: &ResolvedHost,
    known_hosts_path: Option<&Path>,
) -> Result<CommandRequest, RemoteSessionError> {
    validate_host(&host.hostname).map_err(RemoteSessionError::InvalidRequest)?;
    let timeout = host.connect_timeout.max(1).to_string();
    let port = host.port.to_string();
    let keyscan_args = vec![
        "-T".to_owned(),
        timeout,
        "-p".to_owned(),
        port,
        "--".to_owned(),
        host.hostname.clone(),
    ];

    let jump_hops = match host.proxy_jump.as_deref() {
        Some(spec) => parse_proxy_jump_hops(spec).map_err(RemoteSessionError::InvalidRequest)?,
        None => Vec::new(),
    };
    if jump_hops.is_empty() {
        return Ok(CommandRequest {
            program: "ssh-keyscan".to_owned(),
            args: keyscan_args,
            stdin: Vec::new(),
        });
    }

    let (last_hop, prior_hops) = jump_hops
        .split_last()
        .ok_or_else(|| RemoteSessionError::InvalidRequest("empty ProxyJump chain".to_owned()))?;
    let prior_jump = if prior_hops.is_empty() {
        None
    } else {
        Some(
            prior_hops
                .iter()
                .map(super::ProxyJumpHop::format_canonical)
                .collect::<Vec<_>>()
                .join(","),
        )
    };
    let jump_host = ResolvedHost {
        alias: last_hop.host.clone(),
        hostname: last_hop.host.clone(),
        user: last_hop.user.clone(),
        port: last_hop.port.unwrap_or(DEFAULT_SSH_PORT),
        identity_files: Vec::new(),
        proxy_jump: prior_jump,
        forward_agent: false,
        server_alive_interval: host.server_alive_interval,
        server_alive_count_max: host.server_alive_count_max,
        connect_timeout: host.connect_timeout,
        user_known_hosts_file: None,
    };
    let fetch_opts = SshInvocationOptions {
        batch_mode: true,
        known_hosts_path: known_hosts_path
            .map(Path::to_path_buf)
            .or_else(|| host.user_known_hosts_file.clone()),
        control_path: None,
        allocate_pty: false,
    };
    let mut remote_cmd = Vec::with_capacity(keyscan_args.len() + 1);
    remote_cmd.push("ssh-keyscan".to_owned());
    remote_cmd.extend(keyscan_args);
    let argv = build_ssh_argv(&jump_host, &fetch_opts, Some(&remote_cmd))?;
    Ok(CommandRequest {
        program: argv[0].clone(),
        args: argv[1..].to_vec(),
        stdin: Vec::new(),
    })
}

/// Explicit remote headless session selector matching `zenpi --mode headless` CLI:
/// - `Path` emits `--session <path>` (explicit session journal file path).
/// - `NameOrId` emits `-s <name_or_id>` (cached session name or identifier).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSessionTarget {
    Path(String),
    NameOrId(String),
}

impl RemoteSessionTarget {
    /// Classify a raw session reference into an explicit file path (`--session`)
    /// or a cached session name/ID (`-s`).
    pub fn parse(raw: &str) -> Self {
        if raw.contains('/')
            || raw.contains('\\')
            || raw.starts_with('.')
            || raw.starts_with('~')
            || raw.ends_with(".jsonl")
        {
            Self::Path(raw.to_owned())
        } else {
            Self::NameOrId(raw.to_owned())
        }
    }
}

/// Paired remote headless launch command and optional stdin LF-JSONL `resume`
/// frame emitted after the SSH stream is established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHeadlessLaunch {
    pub argv: Vec<String>,
    pub resume_jsonl: Option<String>,
}

/// Build the canonical LF-JSONL `resume` frame to write over stdin AFTER the
/// remote `zenpi --mode headless` transport is established:
/// `{"type":"resume","from_sequence":N}\n`.
pub fn build_remote_resume_request(from_sequence: u64) -> Result<String, RemoteSessionError> {
    crate::synergy::bridge::build_resume_jsonl(from_sequence, None)
        .map_err(|err| RemoteSessionError::InvalidRequest(err.to_string()))
}

/// Build argv-only command launching a remote headless `zenpi` worker bridge.
///
/// Emits only valid `zenpi --mode headless` flags (`--session <path>` or
/// `-s <name_or_id>`). Stream cursor resumption is sent over stdin via
/// [`build_remote_resume_request`] rather than an unsupported CLI flag.
pub fn build_remote_headless_argv(
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
    session: &RemoteSessionTarget,
    remote_binary: &str,
) -> Result<Vec<String>, RemoteSessionError> {
    let (flag, operand) = match session {
        RemoteSessionTarget::Path(path) => {
            validate_remote_path(path)?;
            ("--session", path.as_str())
        }
        RemoteSessionTarget::NameOrId(session_id) => {
            if !ssh_word_safe(session_id)
                || session_id.len() > 128
                || !session_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err(RemoteSessionError::InvalidRequest(format!(
                    "unsafe session id `{session_id}`"
                )));
            }
            ("-s", session_id.as_str())
        }
    };
    if !ssh_word_safe(remote_binary) {
        return Err(RemoteSessionError::InvalidRequest(format!(
            "unsafe remote binary `{remote_binary}`"
        )));
    }
    let cmd = vec![
        remote_binary.to_owned(),
        "--mode".to_owned(),
        "headless".to_owned(),
        flag.to_owned(),
        operand.to_owned(),
    ];
    let mut ssh_opts = opts.clone();
    ssh_opts.allocate_pty = false;
    build_ssh_argv(host, &ssh_opts, Some(&cmd))
}

/// Build a remote headless launch argv paired with the optional LF-JSONL
/// `{"type":"resume","from_sequence":N}\n` stdin frame.
pub fn build_remote_headless_launch(
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
    session: &RemoteSessionTarget,
    from_sequence: Option<u64>,
    remote_binary: &str,
) -> Result<RemoteHeadlessLaunch, RemoteSessionError> {
    let argv = build_remote_headless_argv(host, opts, session, remote_binary)?;
    let resume_jsonl = from_sequence.map(build_remote_resume_request).transpose()?;
    Ok(RemoteHeadlessLaunch { argv, resume_jsonl })
}

/// Build argv-only command opening an interactive remote PTY shell session.
pub fn build_remote_pty_argv(
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
    remote_cwd: Option<&str>,
) -> Result<Vec<String>, RemoteSessionError> {
    let mut pty_opts = opts.clone();
    pty_opts.allocate_pty = true;
    let mut argv = build_ssh_argv(host, &pty_opts, None)?;
    if let Some(cwd) = remote_cwd {
        validate_remote_path(cwd)?;
        argv.push(format!(
            "cd -- {} && exec \"${{SHELL:-/bin/sh}}\" -l",
            posix_single_quote(cwd)
        ));
    }
    Ok(argv)
}

#[derive(Debug, Clone)]
struct HostState {
    id: String,
    alias: String,
    resolved: ResolvedHost,
    phase: ConnectionPhase,
    latency_ms: Option<u64>,
    active_sessions: u32,
    last_error: Option<String>,
    reconnect_attempt: u32,
}

#[derive(Debug, Clone)]
struct PendingChallenge {
    host_id: String,
    challenge: HostKeyChallenge,
    presented: PresentedHostKey,
    hop_index: usize,
    chain: Vec<ResolvedHost>,
}

/// Persistent keepalive/ControlMaster-aware SSH session manager fulfilling
/// [`RemoteSessionPort`] without ever importing TUI modules.
pub struct SshTransport {
    config: SshConfig,
    hosts: BTreeMap<String, HostState>,
    active_host_id: Option<String>,
    pending_challenge: Option<PendingChallenge>,
    session_accepted_once: BTreeMap<(String, u16, String, String), Vec<u8>>,
    known_hosts_path: PathBuf,
    control_dir: Option<PathBuf>,
    interactive_askpass: bool,
    runner: Box<dyn SshRunner>,
    recovery_snapshot: Option<SessionRecoverySnapshot>,
}

impl SshTransport {
    pub fn new(config: SshConfig, known_hosts_path: PathBuf, runner: Box<dyn SshRunner>) -> Self {
        let mut hosts = BTreeMap::new();
        for alias in config.aliases() {
            let resolved = config.resolve(&alias);
            hosts.insert(
                alias.clone(),
                HostState {
                    id: alias.clone(),
                    alias,
                    resolved,
                    phase: ConnectionPhase::Disconnected,
                    latency_ms: None,
                    active_sessions: 0,
                    last_error: None,
                    reconnect_attempt: 0,
                },
            );
        }
        Self {
            config,
            hosts,
            active_host_id: None,
            pending_challenge: None,
            session_accepted_once: BTreeMap::new(),
            known_hosts_path,
            control_dir: None,
            interactive_askpass: false,
            runner,
            recovery_snapshot: None,
        }
    }

    pub fn with_control_dir(mut self, dir: PathBuf) -> Self {
        self.control_dir = Some(dir);
        self
    }

    pub fn with_interactive_askpass(mut self, enabled: bool) -> Self {
        self.interactive_askpass = enabled;
        self
    }

    /// Register or refresh a host alias from the loaded `~/.ssh/config`.
    pub fn register_host(&mut self, id: impl Into<String>, alias: impl Into<String>) {
        let id = id.into();
        let alias = alias.into();
        let resolved = self.config.resolve(&alias);
        self.hosts.insert(
            id.clone(),
            HostState {
                id,
                alias,
                resolved,
                phase: ConnectionPhase::Disconnected,
                latency_ms: None,
                active_sessions: 0,
                last_error: None,
                reconnect_attempt: 0,
            },
        );
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    pub fn known_hosts_path(&self) -> &Path {
        &self.known_hosts_path
    }

    /// Build hardened [`SshInvocationOptions`] for a specific host.
    pub fn invocation_options(
        &self,
        host_id: &str,
    ) -> Result<SshInvocationOptions, RemoteSessionError> {
        let state = self.host_state(host_id)?;
        let control_path = self
            .control_dir
            .as_ref()
            .map(|dir| dir.join(format!("zenpi-{}.sock", sanitize_socket_name(&state.id))));
        Ok(SshInvocationOptions {
            batch_mode: !self.interactive_askpass,
            known_hosts_path: Some(
                state
                    .resolved
                    .user_known_hosts_file
                    .clone()
                    .unwrap_or_else(|| self.known_hosts_path.clone()),
            ),
            control_path,
            allocate_pty: false,
        })
    }

    /// Build a hardened remote PTY shell command for a connected host.
    pub fn pty_command(
        &self,
        host_id: &str,
        remote_cwd: Option<&str>,
    ) -> Result<Vec<String>, RemoteSessionError> {
        let state = self.connected_host(host_id)?;
        let resolved = self.canonical_resolved(&state.resolved)?;
        let opts = self.invocation_options(host_id)?;
        build_remote_pty_argv(&resolved, &opts, remote_cwd)
    }

    /// Build a hardened remote headless `zenpi` launch command paired with its
    /// optional LF-JSONL `resume` stdin frame for a connected host.
    pub fn headless_command(
        &self,
        host_id: &str,
        session: &RemoteSessionTarget,
        from_sequence: Option<u64>,
        remote_binary: &str,
    ) -> Result<RemoteHeadlessLaunch, RemoteSessionError> {
        let state = self.connected_host(host_id)?;
        let resolved = self.canonical_resolved(&state.resolved)?;
        let opts = self.invocation_options(host_id)?;
        build_remote_headless_launch(&resolved, &opts, session, from_sequence, remote_binary)
    }

    /// List entries of a remote directory over SFTP (`batchMode`, `StrictHostKeyChecking=yes`).
    pub fn list_dir(
        &mut self,
        host_id: &str,
        remote_path: &str,
    ) -> Result<Vec<SftpEntry>, RemoteSessionError> {
        validate_remote_path(remote_path)?;
        let base_resolved = self.connected_host(host_id)?.resolved.clone();
        let chain = self.resolve_chain(&base_resolved)?;
        let resolved = chain
            .last()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))?;
        let mut opts = self.invocation_options(host_id)?;
        let _ephemeral =
            self.materialize_ephemeral_known_hosts(&self.effective_known_hosts(resolved), &chain)?;
        if let Some(guard) = &_ephemeral {
            opts.known_hosts_path = Some(guard.path.clone());
        }
        let argv = build_sftp_argv(resolved, &opts, Some(Path::new("-")))?;
        let batch = format!("ls -la {}\n", sftp_quote(remote_path)?);
        let resp = self.runner.run(&CommandRequest {
            program: argv[0].clone(),
            args: argv[1..].to_vec(),
            stdin: batch.into_bytes(),
        })?;
        if resp.exit_code != 0 {
            let err = redact_text(&String::from_utf8_lossy(&resp.stderr), &[]);
            return Err(classify_ssh_error(err.trim()));
        }
        Ok(parse_sftp_listing(&resp.stdout))
    }

    /// Read a bounded file (capped at [`MAX_SFTP_READ_BYTES`]) over SFTP.
    pub fn read_file(
        &mut self,
        host_id: &str,
        remote_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RemoteSessionError> {
        validate_remote_path(remote_path)?;
        if remote_path.ends_with('/') {
            return Err(RemoteSessionError::InvalidRequest(
                "remote file path must not end with `/`".to_owned(),
            ));
        }
        let cap = max_bytes.min(MAX_SFTP_READ_BYTES);
        let base_resolved = self.connected_host(host_id)?.resolved.clone();
        let chain = self.resolve_chain(&base_resolved)?;
        let resolved = chain
            .last()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))?;
        let mut opts = self.invocation_options(host_id)?;
        let _ephemeral =
            self.materialize_ephemeral_known_hosts(&self.effective_known_hosts(resolved), &chain)?;
        if let Some(guard) = &_ephemeral {
            opts.known_hosts_path = Some(guard.path.clone());
        }
        let argv = build_sftp_argv(resolved, &opts, Some(Path::new("-")))?;
        self.runner.read_sftp_file(&argv, remote_path, cap)
    }

    fn host_state(&self, host_id: &str) -> Result<&HostState, RemoteSessionError> {
        self.hosts
            .get(host_id)
            .ok_or_else(|| RemoteSessionError::InvalidRequest(format!("unknown host `{host_id}`")))
    }

    fn connected_host(&self, host_id: &str) -> Result<&HostState, RemoteSessionError> {
        let state = self.host_state(host_id)?;
        if state.phase != ConnectionPhase::Connected {
            return Err(RemoteSessionError::NotConnected(host_id.to_owned()));
        }
        Ok(state)
    }

    fn effective_known_hosts(&self, resolved: &ResolvedHost) -> PathBuf {
        resolved
            .user_known_hosts_file
            .clone()
            .unwrap_or_else(|| self.known_hosts_path.clone())
    }

    fn resolve_chain(
        &self,
        resolved: &ResolvedHost,
    ) -> Result<Vec<ResolvedHost>, RemoteSessionError> {
        self.config
            .resolve_jump_chain(resolved)
            .map_err(RemoteSessionError::InvalidRequest)
    }

    fn canonical_resolved(
        &self,
        resolved: &ResolvedHost,
    ) -> Result<ResolvedHost, RemoteSessionError> {
        self.resolve_chain(resolved)?
            .pop()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))
    }

    fn materialize_ephemeral_known_hosts(
        &self,
        base_known_hosts: &Path,
        chain: &[ResolvedHost],
    ) -> Result<Option<EphemeralFile>, RemoteSessionError> {
        let mut extra_lines = Vec::new();
        for hop in chain {
            let lower = hop.hostname.to_ascii_lowercase();
            for ((host, port, key_type, _fp), blob) in &self.session_accepted_once {
                if host == &lower && *port == hop.port {
                    extra_lines.push(format!(
                        "{} {} {}\n",
                        super::known_hosts::format_host_token(host, *port),
                        key_type,
                        STANDARD.encode(blob)
                    ));
                }
            }
        }
        if extra_lines.is_empty() {
            return Ok(None);
        }

        let mut content = read_optional_known_hosts_bytes(base_known_hosts)?;
        if !content.is_empty() && !content.ends_with(b"\n") {
            content.push(b'\n');
        }
        for line in extra_lines {
            content.extend_from_slice(line.as_bytes());
        }
        let mut guard = EphemeralFile::create("zenpi-accept-once")?;
        guard.write_all_and_flush(&content)?;
        Ok(Some(guard))
    }

    fn verify_chain_from(
        &mut self,
        host_id: &str,
        chain: Vec<ResolvedHost>,
        start_index: usize,
    ) -> Result<ConnectionPhase, RemoteSessionError> {
        for idx in start_index..chain.len() {
            let hop = &chain[idx];
            let kh_path = self.effective_known_hosts(hop);
            let jump_base_kh = if idx > 0 {
                self.effective_known_hosts(&chain[idx - 1])
            } else {
                kh_path.clone()
            };
            let _ephemeral =
                self.materialize_ephemeral_known_hosts(&jump_base_kh, &chain[..idx])?;
            let fetch_kh = _ephemeral
                .as_ref()
                .map_or(jump_base_kh.as_path(), |guard| guard.path.as_path());

            let presented = match self
                .runner
                .fetch_host_key_with_known_hosts(hop, Some(fetch_kh))
            {
                Ok(key) => key,
                Err(err) => {
                    if let Some(state) = self.hosts.get_mut(host_id) {
                        state.phase = ConnectionPhase::Failed;
                        state.last_error = Some(err.to_string());
                    }
                    return Err(err);
                }
            };

            let verification = verify_host_key(
                &kh_path,
                &hop.hostname,
                hop.port,
                &presented.key_type,
                &presented.key_blob,
            )
            .map_err(|err| {
                let remote_err = RemoteSessionError::HostKeyRejected(err.to_string());
                if let Some(state) = self.hosts.get_mut(host_id) {
                    state.phase = ConnectionPhase::Failed;
                    state.last_error = Some(remote_err.to_string());
                }
                remote_err
            })?;

            match verification {
                HostKeyVerification::Verified { .. } => {}
                HostKeyVerification::Unknown(challenge) => {
                    let once_key = (
                        challenge.host.to_ascii_lowercase(),
                        challenge.port,
                        challenge.key_type.clone(),
                        challenge.fingerprint_sha256.clone(),
                    );
                    if !self.session_accepted_once.contains_key(&once_key) {
                        if let Some(state) = self.hosts.get_mut(host_id) {
                            state.phase = ConnectionPhase::HostKeyPrompt;
                        }
                        self.pending_challenge = Some(PendingChallenge {
                            host_id: host_id.to_owned(),
                            challenge,
                            presented,
                            hop_index: idx,
                            chain,
                        });
                        return Ok(ConnectionPhase::HostKeyPrompt);
                    }
                }
                HostKeyVerification::Mismatch(challenge)
                | HostKeyVerification::Revoked(challenge) => {
                    let host_label = challenge.host.clone();
                    if let Some(state) = self.hosts.get_mut(host_id) {
                        state.phase = ConnectionPhase::HostKeyPrompt;
                        state.last_error = Some(format!(
                            "MITM alert: host key mismatch or revocation for `{host_label}`"
                        ));
                    }
                    self.pending_challenge = Some(PendingChallenge {
                        host_id: host_id.to_owned(),
                        challenge,
                        presented,
                        hop_index: idx,
                        chain,
                    });
                    return Err(RemoteSessionError::HostKeyRejected(format!(
                        "MITM alert: host key mismatch or revocation for `{host_label}`"
                    )));
                }
            }
        }

        self.pending_challenge = None;
        self.complete_handshake(host_id, &chain)
    }

    fn complete_handshake(
        &mut self,
        host_id: &str,
        chain: &[ResolvedHost],
    ) -> Result<ConnectionPhase, RemoteSessionError> {
        let resolved = chain
            .last()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))?;
        let mut opts = self.invocation_options(host_id)?;
        let base_kh = self.effective_known_hosts(resolved);
        let _ephemeral_guard = self.materialize_ephemeral_known_hosts(&base_kh, chain)?;
        if let Some(guard) = &_ephemeral_guard {
            opts.known_hosts_path = Some(guard.path.clone());
        }

        let argv = build_ssh_argv(resolved, &opts, Some(&["true".to_owned()]))?;
        let started = Instant::now();
        let resp = match self.runner.run(&CommandRequest {
            program: argv[0].clone(),
            args: argv[1..].to_vec(),
            stdin: Vec::new(),
        }) {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(state) = self.hosts.get_mut(host_id) {
                    state.phase = ConnectionPhase::Failed;
                    state.last_error = Some(err.to_string());
                }
                return Err(err);
            }
        };

        if resp.exit_code == 0 {
            let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            if let Some(state) = self.hosts.get_mut(host_id) {
                state.phase = ConnectionPhase::Connected;
                state.latency_ms = Some(latency_ms);
                state.active_sessions = state.active_sessions.max(1);
                state.last_error = None;
                state.reconnect_attempt = 0;
            }
            Ok(ConnectionPhase::Connected)
        } else {
            let clean_err = redact_text(&String::from_utf8_lossy(&resp.stderr), &[]);
            let err = classify_ssh_error(clean_err.trim());
            if let Some(state) = self.hosts.get_mut(host_id) {
                state.phase = ConnectionPhase::Failed;
                state.last_error = Some(err.to_string());
            }
            Err(err)
        }
    }
}

impl RemoteSessionPort for SshTransport {
    fn phase(&self) -> ConnectionPhase {
        self.active_host_id
            .as_ref()
            .and_then(|id| self.hosts.get(id))
            .map_or(ConnectionPhase::Disconnected, |h| h.phase)
    }

    fn hosts(&self) -> Vec<RemoteHostSummary> {
        self.hosts
            .values()
            .map(|h| RemoteHostSummary {
                id: h.id.clone(),
                alias: h.alias.clone(),
                host: h.resolved.hostname.clone(),
                port: h.resolved.port,
                user: h.resolved.user.clone().unwrap_or_default(),
                phase: h.phase,
                latency_ms: h.latency_ms,
                active_sessions: h.active_sessions,
                last_error: h.last_error.clone(),
            })
            .collect()
    }

    fn pending_host_key(&self) -> Option<HostKeyChallenge> {
        self.pending_challenge
            .as_ref()
            .map(|pending| pending.challenge.clone())
    }

    fn resolve_host_key(
        &mut self,
        challenge: &HostKeyChallenge,
        decision: HostKeyDecision,
    ) -> Result<(), RemoteSessionError> {
        let Some(pending) = self.pending_challenge.take() else {
            return Err(RemoteSessionError::InvalidRequest(
                "no pending host key challenge".to_owned(),
            ));
        };
        if &pending.challenge != challenge {
            self.pending_challenge = Some(pending);
            return Err(RemoteSessionError::InvalidRequest(
                "host key challenge does not match pending prompt".to_owned(),
            ));
        }

        let PendingChallenge {
            host_id,
            presented,
            hop_index,
            chain,
            ..
        } = pending;

        match decision {
            HostKeyDecision::Reject => {
                if let Some(state) = self.hosts.get_mut(&host_id) {
                    state.phase = ConnectionPhase::Failed;
                    state.last_error = Some(format!("host key rejected for `{}`", challenge.host));
                }
                Err(RemoteSessionError::HostKeyRejected(challenge.host.clone()))
            }
            HostKeyDecision::AcceptOnce | HostKeyDecision::TrustAndSave
                if challenge.is_mismatch =>
            {
                if let Some(state) = self.hosts.get_mut(&host_id) {
                    state.phase = ConnectionPhase::Failed;
                    state.last_error = Some(format!(
                        "MITM alert: refused to accept mismatched or revoked key for `{}`",
                        challenge.host
                    ));
                }
                Err(RemoteSessionError::HostKeyRejected(format!(
                    "mismatched or revoked host key for `{}`",
                    challenge.host
                )))
            }
            HostKeyDecision::AcceptOnce => {
                let key = (
                    challenge.host.to_ascii_lowercase(),
                    challenge.port,
                    challenge.key_type.clone(),
                    challenge.fingerprint_sha256.clone(),
                );
                self.session_accepted_once.insert(key, presented.key_blob);
                if let Some(state) = self.hosts.get_mut(&host_id) {
                    state.phase = ConnectionPhase::Handshaking;
                    state.last_error = None;
                }
                self.verify_chain_from(&host_id, chain, hop_index + 1)
                    .map(|_| ())
            }
            HostKeyDecision::TrustAndSave => {
                let hop_resolved = chain.get(hop_index).cloned().ok_or_else(|| {
                    RemoteSessionError::InvalidRequest("invalid hop index".to_owned())
                })?;
                let kh_path = self.effective_known_hosts(&hop_resolved);
                record_tofu_entry(
                    &kh_path,
                    &challenge.host,
                    challenge.port,
                    &presented.key_type,
                    &presented.key_blob,
                )
                .map_err(|err| RemoteSessionError::HostKeyRejected(err.to_string()))?;
                if let Some(state) = self.hosts.get_mut(&host_id) {
                    state.phase = ConnectionPhase::Handshaking;
                    state.last_error = None;
                }
                self.verify_chain_from(&host_id, chain, hop_index + 1)
                    .map(|_| ())
            }
        }
    }

    fn connect(&mut self, host_id: &str) -> Result<ConnectionPhase, RemoteSessionError> {
        let resolved = self.host_state(host_id)?.resolved.clone();
        self.active_host_id = Some(host_id.to_owned());
        if let Some(state) = self.hosts.get_mut(host_id) {
            state.phase = ConnectionPhase::Connecting;
            state.last_error = None;
        }
        let chain = match self.resolve_chain(&resolved) {
            Ok(chain) => chain,
            Err(err) => {
                if let Some(state) = self.hosts.get_mut(host_id) {
                    state.phase = ConnectionPhase::Failed;
                    state.last_error = Some(err.to_string());
                }
                return Err(err);
            }
        };
        if let Some(state) = self.hosts.get_mut(host_id) {
            state.phase = ConnectionPhase::Handshaking;
        }
        self.verify_chain_from(host_id, chain, 0)
    }

    fn disconnect(&mut self, host_id: &str) -> Result<(), RemoteSessionError> {
        let resolved = self.host_state(host_id)?.resolved.clone();
        let was_connected = self.host_state(host_id)?.phase == ConnectionPhase::Connected;
        let opts = self.invocation_options(host_id)?;

        if was_connected && let Some(ctrl) = &opts.control_path {
            let target = format_target(&resolved)?;
            let _ = self.runner.run(&CommandRequest {
                program: "ssh".to_owned(),
                args: vec![
                    "-O".to_owned(),
                    "exit".to_owned(),
                    "-o".to_owned(),
                    format!("ControlPath={}", ctrl.display()),
                    "--".to_owned(),
                    target,
                ],
                stdin: Vec::new(),
            });
        }

        if self
            .pending_challenge
            .as_ref()
            .is_some_and(|pending| pending.host_id == host_id)
        {
            self.pending_challenge = None;
        }
        let chain = self
            .resolve_chain(&resolved)
            .unwrap_or_else(|_| vec![resolved.clone()]);
        self.session_accepted_once.retain(|(h, p, _, _), _| {
            !chain
                .iter()
                .any(|hop| hop.hostname.eq_ignore_ascii_case(h) && hop.port == *p)
        });

        if let Some(state) = self.hosts.get_mut(host_id) {
            state.phase = ConnectionPhase::Disconnected;
            state.active_sessions = 0;
            state.latency_ms = None;
        }
        Ok(())
    }

    fn retry_now(&mut self, host_id: &str) -> Result<ConnectionPhase, RemoteSessionError> {
        let (host_label, phase, has_mitm_error) = {
            let state = self.hosts.get(host_id).ok_or_else(|| {
                RemoteSessionError::InvalidRequest(format!("unknown host `{host_id}`"))
            })?;
            (
                state.resolved.hostname.clone(),
                state.phase,
                state
                    .last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("MITM alert")),
            )
        };
        let pending_mismatch = self
            .pending_challenge
            .as_ref()
            .is_some_and(|pending| pending.host_id == host_id && pending.challenge.is_mismatch);
        if pending_mismatch || (phase == ConnectionPhase::HostKeyPrompt && has_mitm_error) {
            return Err(RemoteSessionError::HostKeyRejected(format!(
                "MITM alert: refusing retry while host key mismatch is pending for `{host_label}`"
            )));
        }
        let attempt = {
            let state = self.hosts.get_mut(host_id).ok_or_else(|| {
                RemoteSessionError::InvalidRequest(format!("unknown host `{host_id}`"))
            })?;
            state.reconnect_attempt = state.reconnect_attempt.saturating_add(1);
            state.phase = ConnectionPhase::Reconnecting {
                attempt: state.reconnect_attempt,
                next_retry_ms: 0,
            };
            state.reconnect_attempt
        };
        let _ = attempt;
        self.connect(host_id)
    }

    fn capture_recovery(&self) -> Option<SessionRecoverySnapshot> {
        self.recovery_snapshot.clone()
    }

    fn resume_from_snapshot(
        &mut self,
        snapshot: &SessionRecoverySnapshot,
    ) -> Result<(), RemoteSessionError> {
        snapshot
            .validate()
            .map_err(|err| RemoteSessionError::InvalidRequest(err.to_string()))?;
        if let Some(host_id) = &snapshot.host_id
            && self.hosts.contains_key(host_id)
        {
            self.active_host_id = Some(host_id.clone());
        }
        self.recovery_snapshot = Some(snapshot.clone());
        Ok(())
    }
}

fn append_common_options(
    argv: &mut Vec<String>,
    host: &ResolvedHost,
    opts: &SshInvocationOptions,
) -> Result<(), RemoteSessionError> {
    let strict_opt = format!("StrictHostKeyChecking={}", "yes");
    let batch_opt = if opts.batch_mode {
        "BatchMode=yes"
    } else {
        "BatchMode=no"
    };
    argv.extend([
        "-o".to_owned(),
        strict_opt,
        "-o".to_owned(),
        batch_opt.to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        format!("ServerAliveInterval={}", host.server_alive_interval),
        "-o".to_owned(),
        format!("ServerAliveCountMax={}", host.server_alive_count_max),
        "-o".to_owned(),
        format!("ConnectTimeout={}", host.connect_timeout),
        "-o".to_owned(),
        "ControlMaster=auto".to_owned(),
        "-o".to_owned(),
        "ControlPersist=60".to_owned(),
    ]);

    if let Some(ctrl) = &opts.control_path {
        validate_local_path(ctrl).map_err(RemoteSessionError::InvalidRequest)?;
        argv.push("-o".to_owned());
        argv.push(format!("ControlPath={}", ctrl.display()));
    }
    if let Some(kh) = opts
        .known_hosts_path
        .as_ref()
        .or(host.user_known_hosts_file.as_ref())
    {
        validate_local_path(kh).map_err(RemoteSessionError::InvalidRequest)?;
        argv.push("-o".to_owned());
        argv.push(format!("UserKnownHostsFile={}", kh.display()));
    }
    for identity in &host.identity_files {
        validate_local_path(identity).map_err(RemoteSessionError::InvalidRequest)?;
        argv.push("-i".to_owned());
        argv.push(identity.display().to_string());
    }
    Ok(())
}

fn format_target(host: &ResolvedHost) -> Result<String, RemoteSessionError> {
    validate_host(&host.hostname).map_err(RemoteSessionError::InvalidRequest)?;
    match &host.user {
        Some(user) => {
            validate_user(user).map_err(RemoteSessionError::InvalidRequest)?;
            Ok(format!("{user}@{}", host.hostname))
        }
        None => Ok(host.hostname.clone()),
    }
}

fn validate_remote_path(path: &str) -> Result<(), RemoteSessionError> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.starts_with('-')
        || path.chars().any(char::is_control)
    {
        return Err(RemoteSessionError::InvalidRequest(
            "unsafe remote path".to_owned(),
        ));
    }
    Ok(())
}

fn posix_single_quote(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '@'))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn sftp_quote(value: &str) -> Result<String, RemoteSessionError> {
    if value.chars().any(char::is_control) {
        return Err(RemoteSessionError::InvalidRequest(
            "sftp path contains control character".to_owned(),
        ));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

fn sanitize_socket_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn parse_keyscan_output(bytes: &[u8]) -> Result<PresentedHostKey, RemoteSessionError> {
    let text = String::from_utf8_lossy(bytes);
    let mut fallback: Option<PresentedHostKey> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let _host = fields.next();
        let (Some(key_type), Some(key_b64)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(key_blob) = STANDARD.decode(key_b64) else {
            continue;
        };
        if key_blob.is_empty() {
            continue;
        }
        let candidate = PresentedHostKey {
            key_type: key_type.to_owned(),
            key_blob,
        };
        if candidate.key_type == "ssh-ed25519" {
            return Ok(candidate);
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    fallback.ok_or_else(|| {
        RemoteSessionError::Transport("no usable host key returned by ssh-keyscan".to_owned())
    })
}

fn parse_sftp_listing(bytes: &[u8]) -> Vec<SftpEntry> {
    let mut entries = Vec::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        if entries.len() >= MAX_SFTP_ENTRIES {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("sftp>")
            || trimmed.starts_with("total ")
            || trimmed.starts_with("Connected to ")
        {
            continue;
        }
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() >= 9 {
            let mode = fields[0];
            let is_dir = mode.starts_with('d');
            let size = fields[4].parse::<u64>().ok();
            let name = fields[8..].join(" ");
            if name == "." || name == ".." {
                continue;
            }
            entries.push(SftpEntry { name, is_dir, size });
        } else if trimmed != "." && trimmed != ".." {
            let is_dir = trimmed.ends_with('/');
            entries.push(SftpEntry {
                name: trimmed.trim_end_matches('/').to_owned(),
                is_dir,
                size: None,
            });
        }
    }
    entries
}

fn classify_ssh_error(stderr: &str) -> RemoteSessionError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("permission denied") || lower.contains("authentication failed") {
        RemoteSessionError::AuthFailed(stderr.to_owned())
    } else if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
    {
        RemoteSessionError::HostKeyRejected(stderr.to_owned())
    } else if lower.contains("timed out") || lower.contains("operation timed out") {
        RemoteSessionError::Timeout(stderr.to_owned())
    } else {
        RemoteSessionError::Transport(stderr.to_owned())
    }
}

fn read_optional_known_hosts_bytes(path: &Path) -> Result<Vec<u8>, RemoteSessionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(RemoteSessionError::HostKeyRejected(format!(
                "refusing symlink known_hosts `{}`",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(RemoteSessionError::Transport(format!(
                "stat known_hosts failed: {err}"
            )));
        }
    }
    let file = File::open(path)
        .map_err(|err| RemoteSessionError::Transport(format!("open known_hosts failed: {err}")))?;
    let bytes = read_bounded(file, (MAX_KNOWN_HOSTS_BYTES as u64).saturating_add(1))?;
    if bytes.len() > MAX_KNOWN_HOSTS_BYTES {
        return Err(RemoteSessionError::HostKeyRejected(format!(
            "known_hosts `{}` exceeds {MAX_KNOWN_HOSTS_BYTES} byte limit",
            path.display()
        )));
    }
    Ok(bytes)
}

fn read_bounded(mut reader: impl Read, limit: u64) -> Result<Vec<u8>, RemoteSessionError> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| RemoteSessionError::Transport(format!("read failed: {err}")))?;
    Ok(buf)
}

#[derive(Debug, Error)]
#[error("ephemeral file creation failed: {0}")]
struct EphemeralError(#[from] io::Error);

struct EphemeralFile {
    dir: PathBuf,
    path: PathBuf,
    file: Option<File>,
}

impl EphemeralFile {
    fn create(prefix: &str) -> Result<Self, RemoteSessionError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for _ in 0..32 {
            let seq = EPHEMERAL_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("zenpi-ssh-{pid}-{nanos}-{seq}"));
            let mut builder = fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(RemoteSessionError::Transport(
                        EphemeralError(err).to_string(),
                    ));
                }
            }
            if let Err(err) = crate::synergy::durable::ensure_private_dir(&dir) {
                let _ = fs::remove_dir(&dir);
                return Err(RemoteSessionError::Transport(format!(
                    "private ephemeral dir failed: {err}"
                )));
            }
            let path = dir.join(prefix);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        dir,
                        path,
                        file: Some(file),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let _ = fs::remove_dir(&dir);
                    continue;
                }
                Err(err) => {
                    let _ = fs::remove_dir(&dir);
                    return Err(RemoteSessionError::Transport(
                        EphemeralError(err).to_string(),
                    ));
                }
            }
        }
        Err(RemoteSessionError::Transport(
            "failed to allocate ephemeral file".to_owned(),
        ))
    }

    fn write_all_and_flush(&mut self, bytes: &[u8]) -> Result<(), RemoteSessionError> {
        let mut file = self.file.take().ok_or_else(|| {
            RemoteSessionError::Transport("ephemeral file handle already closed".to_owned())
        })?;
        file.write_all(bytes)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                RemoteSessionError::Transport(format!("write ephemeral known_hosts: {err}"))
            })?;
        drop(file);
        Ok(())
    }
}

impl Drop for EphemeralFile {
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::known_hosts::{KnownHostMarker, parse_known_hosts, sha256_fingerprint};
    use crate::ssh::{
        SshConfigError, load_ssh_config, parse_ssh_config, resolve_host, ssh_word_safe,
    };
    use crate::synergy::bento::BentoLayoutSpec;
    use ring::hmac;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    #[derive(Clone, Default)]
    struct MockState {
        calls: Vec<CommandRequest>,
        sftp_reads: Vec<(Vec<String>, String, usize)>,
        presented_key: Option<PresentedHostKey>,
        run_response: Option<CommandResponse>,
        file_bytes: Vec<u8>,
        fail_run: Option<RemoteSessionError>,
    }

    struct MockRunner {
        state: Arc<Mutex<MockState>>,
    }

    impl SshRunner for MockRunner {
        fn run(&mut self, request: &CommandRequest) -> Result<CommandResponse, RemoteSessionError> {
            let mut st = self.state.lock().unwrap();
            st.calls.push(request.clone());
            if let Some(err) = st.fail_run.clone() {
                return Err(err);
            }
            Ok(st.run_response.clone().unwrap_or(CommandResponse {
                exit_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }))
        }

        fn fetch_host_key(
            &mut self,
            _host: &ResolvedHost,
        ) -> Result<PresentedHostKey, RemoteSessionError> {
            let st = self.state.lock().unwrap();
            st.presented_key
                .clone()
                .ok_or_else(|| RemoteSessionError::Transport("missing mock key".to_owned()))
        }

        fn read_sftp_file(
            &mut self,
            sftp_argv: &[String],
            remote_path: &str,
            max_bytes: usize,
        ) -> Result<Vec<u8>, RemoteSessionError> {
            let mut st = self.state.lock().unwrap();
            st.sftp_reads
                .push((sftp_argv.to_vec(), remote_path.to_owned(), max_bytes));
            if st.file_bytes.len() > max_bytes {
                return Err(RemoteSessionError::Transport("exceeds limit".to_owned()));
            }
            Ok(st.file_bytes.clone())
        }
    }

    fn sample_key(seed: u8) -> PresentedHostKey {
        PresentedHostKey {
            key_type: "ssh-ed25519".to_owned(),
            key_blob: vec![seed; 32],
        }
    }

    fn assert_hardened_argv(argv: &[String]) {
        assert!(
            argv.windows(2)
                .any(|w| w == ["-o", "StrictHostKeyChecking=yes"])
        );
        assert!(argv.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "ForwardAgent=no"]));
        assert!(
            argv.windows(2)
                .any(|w| w == ["-o", "ServerAliveInterval=10"])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["-o", "ServerAliveCountMax=3"])
        );
        assert!(argv.windows(2).any(|w| w == ["-o", "ConnectTimeout=10"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "ControlMaster=auto"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "ControlPersist=60"]));
        assert!(argv.iter().any(|a| a == "--"));
        assert!(!argv.iter().any(|a| {
            let lower = a.to_ascii_lowercase();
            lower.starts_with("stricthostkeychecking=") && !lower.ends_with("=yes")
        }));
    }

    #[test]
    fn ssh_word_safe_rejects_option_injection_and_control_chars() {
        assert!(ssh_word_safe("prod.example.com"));
        assert!(ssh_word_safe("user_1"));
        assert!(!ssh_word_safe(""));
        assert!(!ssh_word_safe("-oProxyCommand=id"));
        assert!(!ssh_word_safe("host name"));
        assert!(!ssh_word_safe("host\nname"));
        assert!(!ssh_word_safe("host\0name"));
    }

    #[test]
    fn ssh_config_parses_wildcards_negation_match_boundary_and_include() {
        let dir = TempDir::new().unwrap();
        let conf_d = dir.path().join("conf.d");
        fs::create_dir_all(&conf_d).unwrap();
        fs::write(
            conf_d.join("10-prod.conf"),
            r#"
            Host prod-* !prod-canary
              HostName 10.0.1.10
              User deploy
              Port 2222
              IdentityFile ~/.ssh/prod_key
              ProxyJump bastion.example.com:2200
              ForwardAgent yes
            "#,
        )
        .unwrap();
        let main = dir.path().join("config");
        fs::write(
            &main,
            r#"
            Include conf.d/*.conf
            Host *
              User fallback
              IdentityFile ~/.ssh/default_key
            Match host *.internal
              User should_not_leak
            "#,
        )
        .unwrap();

        let cfg = load_ssh_config(&main).unwrap();
        let prod = resolve_host(&cfg, "prod-api");
        assert_eq!(prod.hostname, "10.0.1.10");
        assert_eq!(prod.user.as_deref(), Some("deploy"));
        assert_eq!(prod.port, 2222);
        assert_eq!(prod.proxy_jump.as_deref(), Some("bastion.example.com:2200"));
        assert!(!prod.forward_agent, "ForwardAgent must default to false");
        assert_eq!(prod.identity_files.len(), 2);

        let canary = resolve_host(&cfg, "prod-canary");
        assert_eq!(canary.hostname, "prod-canary");
        assert_eq!(canary.user.as_deref(), Some("fallback"));
    }

    #[test]
    fn ssh_config_enforces_include_depth_and_cycle_detection() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a.conf");
        let b = dir.path().join("b.conf");
        fs::write(&a, format!("Include {}\n", b.display())).unwrap();
        fs::write(&b, format!("Include {}\n", a.display())).unwrap();
        assert!(matches!(
            load_ssh_config(&a),
            Err(SshConfigError::IncludeCycle(_))
        ));

        let mut prev = dir.path().join("d0.conf");
        fs::write(&prev, "Host leaf\n  HostName leaf.local\n").unwrap();
        for i in 1..=10 {
            let next = dir.path().join(format!("d{i}.conf"));
            fs::write(&next, format!("Include {}\n", prev.display())).unwrap();
            prev = next;
        }
        assert!(matches!(
            load_ssh_config(&prev),
            Err(SshConfigError::IncludeDepthExceeded)
        ));
    }

    #[test]
    fn known_hosts_verifies_plain_port_comma_revoked_and_hashed_entries() {
        let dir = TempDir::new().unwrap();
        let kh = dir.path().join("known_hosts");
        let key_ok = sample_key(7);
        let key_bad = sample_key(9);
        let key_revoked = sample_key(11);
        let salt = b"01234567890123456789";
        let hashed_host = "[hashed.example]:2222";
        let tag = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, salt),
            hashed_host.as_bytes(),
        );
        let hashed_entry = format!(
            "|1|{}|{}",
            STANDARD.encode(salt),
            STANDARD.encode(tag.as_ref())
        );

        let content = format!(
            "web.example,10.0.0.5 ssh-ed25519 {}\n\
             @revoked rev.example ssh-ed25519 {}\n\
             {} ssh-ed25519 {}\n",
            STANDARD.encode(&key_ok.key_blob),
            STANDARD.encode(&key_revoked.key_blob),
            hashed_entry,
            STANDARD.encode(&key_ok.key_blob),
        );
        fs::write(&kh, &content).unwrap();
        let parsed = parse_known_hosts(&content).unwrap();
        assert!(parsed.has_hashed_entries);
        assert_eq!(parsed.entries[1].marker, KnownHostMarker::Revoked);
        assert!(parsed.entries[2].is_hashed());

        assert!(matches!(
            verify_host_key(&kh, "web.example", 22, "ssh-ed25519", &key_ok.key_blob).unwrap(),
            HostKeyVerification::Verified { .. }
        ));
        assert!(matches!(
            verify_host_key(&kh, "10.0.0.5", 22, "ssh-ed25519", &key_ok.key_blob).unwrap(),
            HostKeyVerification::Verified { .. }
        ));
        let unknown =
            verify_host_key(&kh, "web.example", 2222, "ssh-ed25519", &key_ok.key_blob).unwrap();
        assert!(matches!(unknown, HostKeyVerification::Unknown(c) if !c.is_mismatch));

        let mismatch =
            verify_host_key(&kh, "web.example", 22, "ssh-ed25519", &key_bad.key_blob).unwrap();
        assert!(matches!(
            mismatch,
            HostKeyVerification::Mismatch(c)
                if c.is_mismatch && c.previous_fingerprint == Some(sha256_fingerprint(&key_ok.key_blob))
        ));

        let revoked =
            verify_host_key(&kh, "rev.example", 22, "ssh-ed25519", &key_revoked.key_blob).unwrap();
        assert!(matches!(revoked, HostKeyVerification::Revoked(c) if c.is_mismatch));

        assert!(matches!(
            verify_host_key(&kh, "hashed.example", 2222, "ssh-ed25519", &key_ok.key_blob).unwrap(),
            HostKeyVerification::Verified { .. }
        ));
        assert!(matches!(
            verify_host_key(&kh, "hashed.example", 2222, "ssh-ed25519", &key_bad.key_blob).unwrap(),
            HostKeyVerification::Mismatch(c) if c.is_mismatch
        ));
    }

    #[test]
    fn known_hosts_rejects_unsupported_hash_marker_and_writes_0600_atomically() {
        assert!(parse_known_hosts("|2|abc|def ssh-ed25519 AAAA\n").is_err());

        let dir = TempDir::new().unwrap();
        let kh = dir.path().join(".ssh/known_hosts");
        let key = sample_key(3);
        let fp = record_tofu_entry(&kh, "alpha.example", 22, "ssh-ed25519", &key.key_blob).unwrap();
        assert_eq!(fp, sha256_fingerprint(&key.key_blob));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&kh).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Refuses to overwrite with a conflicting key.
        assert!(
            record_tofu_entry(
                &kh,
                "alpha.example",
                22,
                "ssh-ed25519",
                &sample_key(4).key_blob
            )
            .is_err()
        );

        // Refuses symlink targets fail-closed.
        #[cfg(unix)]
        {
            let link = dir.path().join("known_hosts_link");
            std::os::unix::fs::symlink(&kh, &link).unwrap();
            assert!(
                verify_host_key(&link, "alpha.example", 22, "ssh-ed25519", &key.key_blob).is_err()
            );
            assert!(
                record_tofu_entry(&link, "beta.example", 22, "ssh-ed25519", &key.key_blob).is_err()
            );
        }

        // @cert-authority is parsed honestly and never auto-trusted as a raw host key.
        let ca_kh = dir.path().join("ca_known_hosts");
        fs::write(
            &ca_kh,
            format!(
                "@cert-authority *.example ssh-ed25519 {}\n",
                STANDARD.encode(&key.key_blob)
            ),
        )
        .unwrap();
        assert!(matches!(
            verify_host_key(&ca_kh, "alpha.example", 22, "ssh-ed25519", &key.key_blob).unwrap(),
            HostKeyVerification::Unknown(c) if !c.is_mismatch
        ));
    }

    #[test]
    fn builders_emit_hardened_argv_and_block_injection() {
        let cfg = parse_ssh_config(
            "Host box\n  HostName box.example\n  User alice\n  Port 2202\n  ProxyJump jump.example\n",
        )
        .unwrap();
        let host = resolve_host(&cfg, "box");
        let opts = SshInvocationOptions {
            control_path: Some(PathBuf::from("/tmp/zenpi-ctrl.sock")),
            known_hosts_path: Some(PathBuf::from("/tmp/known_hosts")),
            ..Default::default()
        };

        let ssh =
            build_ssh_argv(&host, &opts, Some(&["echo".into(), "a;rm -rf /".into()])).unwrap();
        assert_hardened_argv(&ssh);
        assert!(ssh.windows(2).any(|w| w == ["-p", "2202"]));
        assert!(ssh.windows(2).any(|w| w == ["-J", "jump.example"]));
        assert!(ssh.last().unwrap().contains("'a;rm -rf /'"));

        let sftp = build_sftp_argv(&host, &opts, Some(Path::new("-"))).unwrap();
        assert_hardened_argv(&sftp);
        assert!(sftp.windows(2).any(|w| w == ["-P", "2202"]));

        let headless_id = build_remote_headless_launch(
            &host,
            &opts,
            &RemoteSessionTarget::NameOrId("sess-1".to_owned()),
            Some(42),
            "zenpi",
        )
        .unwrap();
        assert_hardened_argv(&headless_id.argv);
        let remote_cmd = headless_id.argv.last().unwrap();
        assert!(!remote_cmd.contains("--from-sequence"));
        assert!(remote_cmd.contains("zenpi --mode headless -s sess-1"));
        assert_eq!(
            headless_id.resume_jsonl.as_deref(),
            Some("{\"type\":\"resume\",\"from_sequence\":42}\n")
        );

        let headless_path = build_remote_headless_argv(
            &host,
            &opts,
            &RemoteSessionTarget::Path("/srv/sessions/run.jsonl".to_owned()),
            "zenpi",
        )
        .unwrap();
        assert_hardened_argv(&headless_path);
        assert!(
            headless_path
                .last()
                .unwrap()
                .contains("zenpi --mode headless --session /srv/sessions/run.jsonl")
        );
        assert!(!headless_path.last().unwrap().contains("--from-sequence"));

        let pty = build_remote_pty_argv(&host, &opts, Some("/srv/app's dir")).unwrap();
        assert_hardened_argv(&pty);
        assert!(pty.contains(&"-tt".to_owned()));
        assert!(pty.last().unwrap().contains("'/srv/app'\\''s dir'"));

        assert!(
            build_remote_headless_argv(
                &host,
                &opts,
                &RemoteSessionTarget::NameOrId("-bad".to_owned()),
                "zenpi"
            )
            .is_err()
        );
        assert!(
            build_remote_headless_argv(
                &host,
                &opts,
                &RemoteSessionTarget::Path("-bad.jsonl".to_owned()),
                "zenpi"
            )
            .is_err()
        );
        let mut evil = host;
        evil.hostname = "-oProxyCommand=id".to_owned();
        assert!(build_ssh_argv(&evil, &opts, None).is_err());
    }

    #[test]
    fn transport_tofu_accept_once_trust_save_mitm_and_sftp_flow() {
        let dir = TempDir::new().unwrap();
        let kh = dir.path().join("known_hosts");
        let cfg = parse_ssh_config("Host srv\n  HostName srv.example\n  User ops\n").unwrap();
        let mock_state = Arc::new(Mutex::new(MockState {
            presented_key: Some(sample_key(21)),
            file_bytes: b"hello sftp".to_vec(),
            ..Default::default()
        }));
        let mut transport = SshTransport::new(
            cfg,
            kh.clone(),
            Box::new(MockRunner {
                state: Arc::clone(&mock_state),
            }),
        );

        // Missing entry -> TOFU prompt, never auto-trust, known_hosts untouched.
        assert_eq!(
            transport.connect("srv").unwrap(),
            ConnectionPhase::HostKeyPrompt
        );
        let challenge = transport.pending_host_key().unwrap();
        assert!(!challenge.is_mismatch);
        assert!(!kh.exists());

        // AcceptOnce allows session without persisting to known_hosts.
        transport
            .resolve_host_key(&challenge, HostKeyDecision::AcceptOnce)
            .unwrap();
        assert_eq!(transport.phase(), ConnectionPhase::Connected);
        assert!(!kh.exists());

        // SFTP read works while connected and enforces 1 MiB cap.
        let data = transport
            .read_file("srv", "/etc/hostname", MAX_SFTP_READ_BYTES * 2)
            .unwrap();
        assert_eq!(data, b"hello sftp");
        assert_eq!(
            mock_state.lock().unwrap().sftp_reads[0].2,
            MAX_SFTP_READ_BYTES
        );
        assert_hardened_argv(&mock_state.lock().unwrap().sftp_reads[0].0);

        // SFTP list_dir parses ls -la output.
        mock_state.lock().unwrap().run_response = Some(CommandResponse {
            exit_code: 0,
            stdout: b"drwxr-xr-x 2 ops ops 4096 Dec 18 12:00 src\n-rw-r--r-- 1 ops ops 128 Dec 18 12:00 Cargo.toml\n".to_vec(),
            stderr: Vec::new(),
        });
        let entries = transport.list_dir("srv", "/srv/repo").unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir && entries[0].name == "src");
        assert!(
            !entries[1].is_dir && entries[1].name == "Cargo.toml" && entries[1].size == Some(128)
        );

        // Disconnect clears in-memory AcceptOnce, so next connect prompts again.
        transport.disconnect("srv").unwrap();
        assert_eq!(transport.phase(), ConnectionPhase::Disconnected);
        assert!(matches!(
            transport.read_file("srv", "/etc/hostname", 64),
            Err(RemoteSessionError::NotConnected(_))
        ));
        assert_eq!(
            transport.connect("srv").unwrap(),
            ConnectionPhase::HostKeyPrompt
        );
        let challenge2 = transport.pending_host_key().unwrap();
        mock_state.lock().unwrap().run_response = None;
        transport
            .resolve_host_key(&challenge2, HostKeyDecision::TrustAndSave)
            .unwrap();
        assert_eq!(transport.phase(), ConnectionPhase::Connected);
        assert!(kh.exists());

        // MITM key swap on retry fails closed and rejects TrustAndSave/AcceptOnce.
        mock_state.lock().unwrap().presented_key = Some(sample_key(99));
        assert!(matches!(
            transport.retry_now("srv"),
            Err(RemoteSessionError::HostKeyRejected(_))
        ));
        let mitm = transport.pending_host_key().unwrap();
        assert!(mitm.is_mismatch);
        assert!(matches!(
            transport.resolve_host_key(&mitm, HostKeyDecision::TrustAndSave),
            Err(RemoteSessionError::HostKeyRejected(_))
        ));
        assert_eq!(transport.phase(), ConnectionPhase::Failed);

        // Recovery snapshot validation roundtrip.
        let snapshot = SessionRecoverySnapshot {
            schema_version: crate::synergy::SYNERGY_SCHEMA_VERSION,
            workspace_id: "ws-1".to_owned(),
            page_id: "pg-1".to_owned(),
            host_id: Some("srv".to_owned()),
            cwd: "/srv/repo".to_owned(),
            layout: BentoLayoutSpec::dashboard_default(),
            pty_ids: vec!["pty-1".to_owned()],
            headless_sequences: BTreeMap::new(),
            scrollback_tail: BTreeMap::new(),
            updated_ms: 1,
        };
        transport.resume_from_snapshot(&snapshot).unwrap();
        assert_eq!(transport.capture_recovery(), Some(snapshot));
    }

    #[test]
    fn retry_now_fails_closed_on_pending_mitm_prompt() {
        let dir = TempDir::new().unwrap();
        let kh = dir.path().join("known_hosts");
        let cfg = parse_ssh_config("Host srv\n  HostName srv.example\n  User ops\n").unwrap();
        let orig = sample_key(1);
        record_tofu_entry(&kh, "srv.example", 22, &orig.key_type, &orig.key_blob).unwrap();
        let mock_state = Arc::new(Mutex::new(MockState {
            presented_key: Some(sample_key(2)),
            ..Default::default()
        }));
        let mut transport = SshTransport::new(
            cfg,
            kh,
            Box::new(MockRunner {
                state: Arc::clone(&mock_state),
            }),
        );
        assert!(matches!(
            transport.connect("srv"),
            Err(RemoteSessionError::HostKeyRejected(_))
        ));
        assert_eq!(transport.phase(), ConnectionPhase::HostKeyPrompt);
        let calls_before = mock_state.lock().unwrap().calls.len();
        assert!(matches!(
            transport.retry_now("srv"),
            Err(RemoteSessionError::HostKeyRejected(_))
        ));
        // Must remain in HostKeyPrompt (never Reconnecting) and skip fetch/connect.
        assert_eq!(transport.phase(), ConnectionPhase::HostKeyPrompt);
        assert_eq!(mock_state.lock().unwrap().calls.len(), calls_before);
        assert_eq!(transport.hosts["srv"].reconnect_attempt, 0);
    }

    #[test]
    fn ephemeral_file_uses_private_dir_and_validate_local_path_rejects_whitespace() {
        assert!(validate_local_path(Path::new("/tmp/has space")).is_err());
        assert!(validate_local_path(Path::new("/tmp/has\ttab")).is_err());
        assert!(validate_local_path(Path::new("/tmp/has\u{00a0}nbsp")).is_err());
        assert!(validate_local_path(Path::new("/tmp/safe_path")).is_ok());

        let (dir, path) = {
            let mut guard = EphemeralFile::create("zenpi-test").unwrap();
            guard.write_all_and_flush(b"secret").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = fs::symlink_metadata(&guard.dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                let file_mode = fs::symlink_metadata(&guard.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(dir_mode, 0o700);
                assert_eq!(file_mode, 0o600);
            }
            assert_eq!(fs::read(&guard.path).unwrap(), b"secret");
            (guard.dir.clone(), guard.path.clone())
        };
        assert!(!path.exists());
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn system_ssh_runner_drains_large_stdin_stdout_stderr_concurrently() {
        let mut runner = SystemSshRunner {
            ssh_bin: PathBuf::from("/bin/sh"),
            ..SystemSshRunner::default()
        };
        // Emit >64 KiB on both stderr and stdout while consuming >64 KiB stdin.
        let req = CommandRequest {
            program: "ssh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "head -c 98304 /dev/zero >&2; head -c 98304 /dev/zero; cat >/dev/null".to_owned(),
            ],
            stdin: vec![b'x'; 96 * 1024],
        };
        let resp = runner.run(&req).unwrap();
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.stdout.len(), 96 * 1024);
        assert_eq!(resp.stderr.len(), 64 * 1024);
    }

    #[cfg(unix)]
    #[test]
    fn known_hosts_rejects_writable_existing_dir_and_oversize_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let loose = dir.path().join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o775)).unwrap();
        let kh = loose.join("known_hosts");
        let key = sample_key(5);
        assert!(record_tofu_entry(&kh, "host.example", 22, &key.key_type, &key.key_blob).is_err());

        let big_kh = dir.path().join("big_known_hosts");
        let big = vec![b'#'; crate::ssh::known_hosts::MAX_KNOWN_HOSTS_BYTES + 16];
        fs::write(&big_kh, big).unwrap();
        assert!(
            verify_host_key(&big_kh, "host.example", 22, &key.key_type, &key.key_blob).is_err()
        );
    }
}
