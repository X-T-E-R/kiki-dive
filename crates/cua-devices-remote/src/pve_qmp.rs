//! Proxmox VE QMP / QGA thin SSH bridge.
//!
//! Embeds an inline Python 3 bridge derived from the legacy
//! `pve-qmp-driver.mjs` (`REMOTE_PYTHON_BRIDGE`), hardened so guest writes are
//! only reported successful after explicit guest-side confirmation markers and
//! failures are never blindly retried. One JSON request runs per SSH
//! invocation: line 1 is the base64-encoded Python bridge, line 2 is the JSON
//! request, and stdout yields a JSON envelope `{id, ok, result|error}`.

use std::io;
use std::io::Read as _;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::error::{RemoteDriverError, UnicodeCapabilityDetail};
use crate::rfb::transport::{
    assert_valid_pve_vmid, assert_valid_ssh_host, build_ssh_bridge_args, redact_bridge_diagnostic,
};

/// Resolved Python 3 bridge script sent on line 1 of the SSH stdin stream.
///
/// Derived from the legacy `pve-qmp-driver.mjs` with the same QMP/QGA protocol
/// handling (status, screendump, qmp_batch, qga_probe, qga_clipboard_set,
/// qga_clipboard_get, ping) plus guest-side confirmation markers
/// (`KIKI_CLIP_OK`, `KIKI_GET:`, mshta ack files) so empty stdout, guest
/// exit codes, and swallowed mshta errors can never be reported as success.
pub const REMOTE_PYTHON_BRIDGE: &str = r#"import base64, gzip, hashlib, json, os, re, socket, subprocess, sys, time

B64_RE = re.compile(r"^[A-Za-z0-9+/=]*$")

def choose_tmp_dir():
    if os.path.isdir("/dev/shm") and os.access("/dev/shm", os.W_OK):
        return "/dev/shm"
    return "/tmp"

def parse_ppm_dims(head):
    tokens = []
    i = 0
    n = len(head)
    while i < n and len(tokens) < 4:
        b = head[i]
        if b in (9, 10, 13, 32):
            i += 1
        elif b == 35:
            while i < n and head[i] != 10:
                i += 1
        else:
            j = i
            while j < n and head[j] not in (9, 10, 13, 32, 35):
                j += 1
            tokens.append(head[i:j].decode("ascii", "replace"))
            i = j
    if len(tokens) >= 3 and tokens[0] == "P6":
        return int(tokens[1]), int(tokens[2])
    return None

def qmp_read_reply(f):
    while True:
        line = f.readline()
        if not line:
            raise RuntimeError("QMP socket closed unexpectedly")
        msg = json.loads(line.decode("utf-8", "replace"))
        if "event" in msg and "return" not in msg and "error" not in msg:
            continue
        if "error" in msg:
            err = msg["error"]
            raise RuntimeError(f"QMP error ({err.get('class', 'GenericError')}): {err.get('desc', '')}")
        return msg.get("return")

def qmp_open(vmid, timeout=6.0):
    sock_path = f"/var/run/qemu-server/{int(vmid)}.qmp"
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(sock_path)
    f = s.makefile("rwb", buffering=0)
    greeting = f.readline()
    if not greeting:
        s.close()
        raise RuntimeError(f"Empty QMP greeting from {sock_path}")
    f.write(b'{"execute":"qmp_capabilities"}\n')
    qmp_read_reply(f)
    return s, f

def qmp_exec(f, cmd, args=None):
    payload = {"execute": cmd}
    if args is not None:
        payload["arguments"] = args
    f.write((json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8"))
    return qmp_read_reply(f)

def handle_status(req):
    vmid = int(req["vmid"])
    vm_status = "unknown"
    qm_error = None
    try:
        proc = subprocess.run(["qm", "status", str(vmid)], capture_output=True, text=True, timeout=5)
        out = (proc.stdout or "").strip()
        if proc.returncode == 0 and out:
            for line in out.splitlines():
                if line.lower().startswith("status:"):
                    vm_status = line.split(":", 1)[1].strip().lower()
                    break
        else:
            qm_error = (proc.stderr or out or f"qm status exited {proc.returncode}").strip()
    except Exception as exc:
        qm_error = str(exc)

    vm_name = None
    running = vm_status == "running"
    width = None
    height = None
    vdagent_configured = False
    vdagent_connected = False

    if running or os.path.exists(f"/var/run/qemu-server/{vmid}.qmp"):
        s = None
        tmp_path = None
        try:
            s, f = qmp_open(vmid, timeout=5.0)
            st = qmp_exec(f, "query-status") or {}
            if isinstance(st, dict):
                if "status" in st:
                    vm_status = str(st["status"]).lower()
                if "running" in st:
                    running = bool(st["running"])
            nm = qmp_exec(f, "query-name") or {}
            if isinstance(nm, dict) and nm.get("name"):
                vm_name = str(nm["name"])
            try:
                chardevs = qmp_exec(f, "query-chardev") or []
                if isinstance(chardevs, list):
                    for dev in chardevs:
                        if not isinstance(dev, dict):
                            continue
                        fname = str(dev.get("filename") or "").lower()
                        lbl = str(dev.get("label") or "").lower()
                        if "vdagent" in fname or "vdagent" in lbl or "spicevmc" in fname or "spicevmc" in lbl:
                            vdagent_configured = True
                            if bool(dev.get("frontend-open")):
                                vdagent_connected = True
            except Exception:
                pass
            if running and req.get("probeResolution"):
                tmp_path = f"{choose_tmp_dir()}/kiki_pve_{vmid}_{os.getpid()}_dim.ppm"
                qmp_exec(f, "screendump", {"filename": tmp_path})
                with open(tmp_path, "rb") as pf:
                    dims = parse_ppm_dims(pf.read(160))
                if dims:
                    width, height = dims
        except Exception:
            pass
        finally:
            if tmp_path:
                try:
                    os.unlink(tmp_path)
                except OSError:
                    pass
            if s:
                try:
                    s.close()
                except OSError:
                    pass

    if vm_status == "unknown" and qm_error:
        raise RuntimeError(qm_error)

    return {
        "vmid": vmid,
        "vmStatus": vm_status,
        "running": running,
        "vmName": vm_name,
        "width": width,
        "height": height,
        "vdagentConfigured": vdagent_configured,
        "vdagentConnected": vdagent_connected,
    }

def handle_screendump(req):
    vmid = int(req["vmid"])
    last_hash = req.get("lastHash")
    tmp_path = f"{choose_tmp_dir()}/kiki_pve_{vmid}_{os.getpid()}.ppm"
    s = None
    try:
        s, f = qmp_open(vmid, timeout=6.0)
        qmp_exec(f, "screendump", {"filename": tmp_path})
        s.close()
        s = None
        with open(tmp_path, "rb") as pf:
            raw = pf.read()
        ppm_hash = hashlib.sha256(raw).hexdigest()
        if isinstance(last_hash, str) and last_hash and last_hash == ppm_hash:
            return {
                "unchanged": True,
                "hash": ppm_hash,
                "rawBytes": len(raw),
                "compressedBytes": 0,
            }
        gz = gzip.compress(raw, compresslevel=1)
        return {
            "unchanged": False,
            "hash": ppm_hash,
            "encoding": "ppm-gzip-base64",
            "data": base64.b64encode(gz).decode("ascii"),
            "rawBytes": len(raw),
            "compressedBytes": len(gz),
        }
    finally:
        if s:
            try:
                s.close()
            except OSError:
                pass
        try:
            os.unlink(tmp_path)
        except OSError:
            pass

def handle_qmp_batch(req):
    vmid = int(req["vmid"])
    steps = req.get("steps") or []
    s = None
    executed = 0
    try:
        s, f = qmp_open(vmid, timeout=10.0)
        for step in steps:
            op = step.get("op")
            if op == "sleep":
                ms = max(0, min(10000, int(step.get("ms") or 0)))
                if ms > 0:
                    time.sleep(ms / 1000.0)
            elif op == "qmp":
                qmp_exec(f, step["execute"], step.get("arguments"))
                executed += 1
        return {"executed": executed}
    finally:
        if s:
            try:
                s.close()
            except OSError:
                pass

def handle_qga_probe(req):
    vmid = int(req["vmid"])
    sock_exists = os.path.exists(f"/var/run/qemu-server/{vmid}.qga")
    available = False
    os_type = "unknown"
    os_version = ""
    is_legacy_nt5 = False
    ping_ok = False
    try:
        proc = subprocess.run(["qm", "agent", str(vmid), "ping"], capture_output=True, text=True, timeout=3)
        combined = ((proc.stdout or "") + " " + (proc.stderr or "")).lower()
        ping_ok = proc.returncode == 0 and "error" not in combined and "failed" not in combined
    except Exception:
        ping_ok = False
    if ping_ok:
        try:
            info = subprocess.run(["qm", "agent", str(vmid), "get-osinfo"], capture_output=True, text=True, timeout=3)
            raw_info = (info.stdout or "").strip()
            if info.returncode == 0 and raw_info:
                parsed_info = json.loads(raw_info)
                if isinstance(parsed_info, dict) and parsed_info:
                    available = True
                    low = raw_info.lower()
                    if "windows" in low or "mswindows" in low:
                        os_type = "windows"
                        os_version = str(parsed_info.get("version-id") or parsed_info.get("kernel-release") or "")
                        if os_version.startswith("5.") or "xp" in low or "2003" in low:
                            is_legacy_nt5 = True
                    elif "linux" in low or "ubuntu" in low or "debian" in low or "fedora" in low or "arch" in low or "kernel-release" in parsed_info:
                        os_type = "linux"
        except Exception:
            available = False
    return {
        "available": available,
        "socketExists": sock_exists,
        "osType": os_type,
        "osVersion": os_version,
        "isLegacyNt5": is_legacy_nt5,
    }

def parse_guest_exec_output(proc):
    if proc.returncode != 0:
        raise RuntimeError((proc.stderr or proc.stdout or f"qm guest exec exited {proc.returncode}").strip())
    raw = (proc.stdout or "").strip()
    if not raw:
        raise RuntimeError((proc.stderr or "qm guest exec returned empty output (guest execution not confirmed)").strip())
    try:
        data = json.loads(raw)
    except Exception:
        raise RuntimeError("qm guest exec returned non-JSON output: " + raw[:300])
    if not isinstance(data, dict):
        raise RuntimeError("qm guest exec returned unexpected JSON payload")
    if "exited" in data and not data["exited"]:
        raise RuntimeError("guest exec did not finish: " + json.dumps(data)[:400])
    if "exitcode" not in data:
        raise RuntimeError("guest exec output missing exitcode (guest execution not confirmed): " + raw[:300])
    exitcode = data.get("exitcode")
    if not isinstance(exitcode, int) or exitcode != 0:
        err_msg = data.get("err-data") or data.get("out-data") or f"guest exec exitcode={exitcode}"
        raise RuntimeError(str(err_msg).strip())
    return data

def require_guest_marker(data, marker):
    out = str(data.get("out-data") or "")
    if marker not in out:
        shown = out[:200].replace("\n", " ").replace("\r", " ")
        raise RuntimeError(f"guest confirmation marker {marker} missing from guest output: {shown}")
    return out

def decode_qga_get_output(data):
    out = str(data.get("out-data") or "")
    marker = "KIKI_GET:"
    idx = out.find(marker)
    if idx < 0:
        shown = out[:200].replace("\n", " ").replace("\r", " ")
        raise RuntimeError(f"guest clipboard read was not confirmed (missing {marker}): {shown}")
    b64 = out[idx + len(marker):].strip().replace("\n", "").replace("\r", "")
    if not B64_RE.match(b64):
        raise RuntimeError("guest clipboard read returned invalid base64 payload")
    return b64

def windows_mshta_clipboard_set(vmid, text_b64):
    raw_utf8 = base64.b64decode(text_b64, validate=True).decode("utf-8", errors="replace")
    hex_u16 = raw_utf8.encode("utf-16le").hex()
    hta_expr = (
        "javascript:var h='" + hex_u16 + "',s='';"
        "for(var i=0;i<h.length;i+=4){"
        "s+=String.fromCharCode(parseInt(h.substr(i+2,2)+h.substr(i,2),16));"
        "}"
        "if(!window.clipboardData.setData('Text',s)){"
        "throw new Error('clipboardData.setData returned false');"
        "}"
        "var fso=new ActiveXObject('Scripting.FileSystemObject');"
        "var sh=new ActiveXObject('WScript.Shell');"
        "var ack=sh.ExpandEnvironmentStrings('%TEMP%')+'\\\\kiki_clip_ack.txt';"
        "var f=fso.CreateTextFile(ack,true,true);f.Write('KIKI_CLIP_OK');f.Close();"
        "close();"
    )
    cmd = ["qm", "guest", "exec", str(vmid), "--", "mshta.exe", hta_expr]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=8)
    parse_guest_exec_output(proc)
    ack_proc = subprocess.run(
        ["qm", "guest", "exec", str(vmid), "--", "cmd.exe", "/d", "/c", "type %TEMP%\\kiki_clip_ack.txt & del /f /q %TEMP%\\kiki_clip_ack.txt >nul 2>&1"],
        capture_output=True, text=True, timeout=6,
    )
    ack = parse_guest_exec_output(ack_proc)
    require_guest_marker(ack, "KIKI_CLIP_OK")
    return {"ok": True, "mode": "qga_mshta", "confirmed": True}

def windows_mshta_clipboard_get(vmid):
    js = (
        "javascript:var fso=new ActiveXObject('Scripting.FileSystemObject');"
        "var sh=new ActiveXObject('WScript.Shell');"
        "var p=sh.ExpandEnvironmentStrings('%TEMP%')+'\\\\kiki_qga_clip.txt';"
        "var t=window.clipboardData.getData('Text');"
        "if(t===null||t===undefined){t='';}"
        "var s=fso.CreateTextFile(p,true,true);s.Write(t);s.Close();"
        "var ack=sh.ExpandEnvironmentStrings('%TEMP%')+'\\\\kiki_clip_ack.txt';"
        "var a=fso.CreateTextFile(ack,true,true);a.Write('KIKI_GET_OK');a.Close();"
        "close();"
    )
    proc_hta = subprocess.run(["qm", "guest", "exec", str(vmid), "--", "mshta.exe", js], capture_output=True, text=True, timeout=8)
    parse_guest_exec_output(proc_hta)
    ack_proc = subprocess.run(
        ["qm", "guest", "exec", str(vmid), "--", "cmd.exe", "/d", "/c", "type %TEMP%\\kiki_clip_ack.txt & del /f /q %TEMP%\\kiki_clip_ack.txt >nul 2>&1"],
        capture_output=True, text=True, timeout=6,
    )
    ack = parse_guest_exec_output(ack_proc)
    require_guest_marker(ack, "KIKI_GET_OK")
    proc_read = subprocess.run(
        ["qm", "guest", "exec", str(vmid), "--", "cmd.exe", "/d", "/c", "type %TEMP%\\kiki_qga_clip.txt & del /f /q %TEMP%\\kiki_qga_clip.txt >nul 2>&1"],
        capture_output=True, text=True, timeout=6,
    )
    data = parse_guest_exec_output(proc_read)
    out_raw = str(data.get("out-data") or "")
    return {"textB64": base64.b64encode(out_raw.encode("utf-8")).decode("ascii"), "mode": "qga_mshta"}

def handle_qga_clipboard_set(req):
    vmid = int(req["vmid"])
    text_b64 = str(req.get("textB64") or "")
    if not B64_RE.match(text_b64):
        raise RuntimeError("Invalid base64 clipboard payload")
    try:
        base64.b64decode(text_b64, validate=True)
    except Exception:
        raise RuntimeError("Invalid base64 clipboard payload")
    os_type = str(req.get("osType") or "linux").lower()
    if os_type == "windows":
        if bool(req.get("isLegacyNt5")):
            return windows_mshta_clipboard_set(vmid, text_b64)
        ps = (
            "Add-Type -AssemblyName System.Windows.Forms;"
            f"$t=[System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{text_b64}'));"
            "if([string]::IsNullOrEmpty($t)){[System.Windows.Forms.Clipboard]::Clear()}"
            "else{[System.Windows.Forms.Clipboard]::SetText($t)};"
            "[Console]::Out.Write('KIKI_CLIP_OK')"
        )
        ps_b64 = base64.b64encode(ps.encode("utf-16le")).decode("ascii")
        cmd = ["qm", "guest", "exec", str(vmid), "--", "powershell.exe", "-NoProfile", "-NonInteractive", "-STA", "-EncodedCommand", ps_b64]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=8)
        data = parse_guest_exec_output(proc)
        require_guest_marker(data, "KIKI_CLIP_OK")
        return {"ok": True, "mode": "qga_powershell", "confirmed": True}
    cmd = [
        "qm", "guest", "exec", str(vmid), "--", "sh", "-c",
        'printf %s "$1" | base64 -d | (wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null || xsel --clipboard --input) || exit 1; printf KIKI_CLIP_OK',
        "--", text_b64,
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=8)
    data = parse_guest_exec_output(proc)
    require_guest_marker(data, "KIKI_CLIP_OK")
    return {"ok": True, "mode": "qga_posix", "confirmed": True}

def handle_qga_clipboard_get(req):
    vmid = int(req["vmid"])
    os_type = str(req.get("osType") or "linux").lower()
    if os_type == "windows":
        if bool(req.get("isLegacyNt5")):
            return windows_mshta_clipboard_get(vmid)
        ps = (
            "Add-Type -AssemblyName System.Windows.Forms;"
            "$t='';if([System.Windows.Forms.Clipboard]::ContainsText()){$t=[System.Windows.Forms.Clipboard]::GetText()};"
            "[Console]::Out.Write('KIKI_GET:'+[Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($t)))"
        )
        ps_b64 = base64.b64encode(ps.encode("utf-16le")).decode("ascii")
        cmd = ["qm", "guest", "exec", str(vmid), "--", "powershell.exe", "-NoProfile", "-NonInteractive", "-STA", "-EncodedCommand", ps_b64]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=8)
        data = parse_guest_exec_output(proc)
        return {"textB64": decode_qga_get_output(data), "mode": "qga_powershell"}
    cmd = [
        "qm", "guest", "exec", str(vmid), "--", "sh", "-c",
        'tmp=$(mktemp) || exit 1; trap \'rm -f "$tmp"\' EXIT; '
        'if wl-paste -n >"$tmp" 2>/dev/null || xclip -o -selection clipboard >"$tmp" 2>/dev/null || xsel --clipboard --output >"$tmp" 2>/dev/null; then '
        'b=$(base64 -w0 <"$tmp" 2>/dev/null || base64 <"$tmp" | tr -d "\\r\\n"); printf "KIKI_GET:%s" "$b"; '
        'else echo "No Linux clipboard tool succeeded (wl-paste/xclip/xsel failed)" >&2; exit 1; fi',
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=8)
    data = parse_guest_exec_output(proc)
    return {"textB64": decode_qga_get_output(data), "mode": "qga_posix"}

for raw_line in sys.stdin:
    line = raw_line.strip()
    if not line:
        continue
    req_id = None
    try:
        req = json.loads(line)
        req_id = req.get("id")
        op = req.get("op")
        if op == "status":
            res = handle_status(req)
        elif op == "screendump":
            res = handle_screendump(req)
        elif op == "qmp_batch":
            res = handle_qmp_batch(req)
        elif op == "qga_probe":
            res = handle_qga_probe(req)
        elif op == "qga_clipboard_set":
            res = handle_qga_clipboard_set(req)
        elif op == "qga_clipboard_get":
            res = handle_qga_clipboard_get(req)
        elif op == "ping":
            res = {"pong": True}
        else:
            raise RuntimeError(f"Unsupported PVE bridge op: {op}")
        out = {"id": req_id, "ok": True, "result": res}
    except Exception as exc:
        out = {"id": req_id, "ok": False, "error": str(exc)}
    sys.stdout.write(json.dumps(out, separators=(",", ":")) + "\n")
    sys.stdout.flush()"#;

/// Maximum UTF-8 byte length accepted for a QGA clipboard payload.
pub const MAX_QGA_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;

/// Maximum decompressed screendump size accepted before parsing.
pub const MAX_SCREENDUMP_BYTES: usize = 256 * 1024 * 1024;

/// Maximum pixel count accepted by [`parse_ppm_p6`].
pub const MAX_PPM_PIXELS: usize = 64 * 1024 * 1024;

const MAX_BRIDGE_LINE_BYTES: usize = 64 * 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 4000;

/// Returns the base64-encoded [`REMOTE_PYTHON_BRIDGE`] payload sent as the
/// first stdin line to `ssh <host> python3 -u -c '...'`.
#[must_use]
pub fn remote_bridge_b64() -> &'static str {
    static BRIDGE_B64: OnceLock<String> = OnceLock::new();
    BRIDGE_B64
        .get_or_init(|| STANDARD.encode(REMOTE_PYTHON_BRIDGE.as_bytes()))
        .as_str()
}

/// Decoded PPM P6 image as tightly packed RGBA bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PpmImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn is_ppm_ws(b: u8) -> bool {
    matches!(b, 0x20 | 0x09 | 0x0a | 0x0d)
}

fn scale_sample(value: u16, scale: f64) -> u8 {
    let scaled = (f64::from(value) * scale + 0.5).floor();
    if scaled <= 0.0 {
        0
    } else if scaled >= 255.0 {
        255
    } else {
        scaled as u8
    }
}

/// Parses a Netpbm P6 (binary RGB) image into RGBA, mirroring the legacy
/// `parsePpmP6` contract: comments/whitespace before each of the 4 header
/// tokens, a single whitespace byte after `maxval`, 8-bit or 16-bit big-endian
/// samples scaled with `Math.round(v * 255 / maxval)`, and alpha 255.
pub fn parse_ppm_p6(input: &[u8]) -> Result<PpmImage, RemoteDriverError> {
    if input.len() < 11 {
        return Err(RemoteDriverError::Protocol(
            "Invalid PPM buffer: too short.".to_owned(),
        ));
    }
    let mut pos = 0usize;
    let mut tokens: Vec<String> = Vec::with_capacity(4);
    while tokens.len() < 4 && pos < input.len() {
        while pos < input.len() {
            if is_ppm_ws(input[pos]) {
                pos += 1;
            } else if input[pos] == b'#' {
                while pos < input.len() && input[pos] != b'\n' {
                    pos += 1;
                }
            } else {
                break;
            }
        }
        if pos >= input.len() {
            break;
        }
        let start = pos;
        while pos < input.len() && !is_ppm_ws(input[pos]) && input[pos] != b'#' {
            pos += 1;
        }
        tokens.push(String::from_utf8_lossy(&input[start..pos]).into_owned());
    }
    if tokens.len() < 4 || tokens[0] != "P6" {
        let got = tokens.first().map(String::as_str).unwrap_or("");
        return Err(RemoteDriverError::Protocol(format!(
            "Unsupported PPM header: expected P6, got \"{got}\"."
        )));
    }
    let w_tok = &tokens[1];
    let h_tok = &tokens[2];
    let m_tok = &tokens[3];
    let width_u = w_tok.parse::<u64>().ok();
    let height_u = h_tok.parse::<u64>().ok();
    let (Some(width_u), Some(height_u)) = (width_u, height_u) else {
        return Err(RemoteDriverError::Protocol(format!(
            "Invalid PPM dimensions: {w_tok}x{h_tok}."
        )));
    };
    if width_u == 0
        || height_u == 0
        || width_u > u64::from(u32::MAX)
        || height_u > u64::from(u32::MAX)
    {
        return Err(RemoteDriverError::Protocol(format!(
            "Invalid PPM dimensions: {w_tok}x{h_tok}."
        )));
    }
    let maxval_u = match m_tok.parse::<u64>() {
        Ok(v) if (1..=65535).contains(&v) => v,
        _ => {
            return Err(RemoteDriverError::Protocol(format!(
                "Invalid PPM maxval: {m_tok}."
            )));
        }
    };
    if pos >= input.len() || !is_ppm_ws(input[pos]) {
        return Err(RemoteDriverError::Protocol(
            "Malformed PPM P6 header: missing whitespace delimiter after maxval.".to_owned(),
        ));
    }
    pos += 1;

    let Some(pixel_count_64) = width_u.checked_mul(height_u) else {
        return Err(RemoteDriverError::Protocol(format!(
            "Invalid PPM dimensions: {w_tok}x{h_tok}."
        )));
    };
    if pixel_count_64 > MAX_PPM_PIXELS as u64 {
        return Err(RemoteDriverError::Protocol(format!(
            "PPM image too large: {width_u}x{height_u} exceeds {MAX_PPM_PIXELS} pixels."
        )));
    }
    let pixel_count = pixel_count_64 as usize;
    let bytes_per_sample: usize = if maxval_u > 255 { 2 } else { 1 };
    let Some(expected_bytes) = pixel_count
        .checked_mul(3)
        .and_then(|n| n.checked_mul(bytes_per_sample))
    else {
        return Err(RemoteDriverError::Protocol(format!(
            "Invalid PPM dimensions: {w_tok}x{h_tok}."
        )));
    };
    let available = input.len() - pos;
    if available < expected_bytes {
        return Err(RemoteDriverError::Protocol(format!(
            "Truncated PPM P6 pixel payload: got {available}, expected {expected_bytes}."
        )));
    }
    let Some(rgba_len) = pixel_count.checked_mul(4) else {
        return Err(RemoteDriverError::Protocol(format!(
            "Invalid PPM dimensions: {w_tok}x{h_tok}."
        )));
    };
    let mut rgba = vec![0u8; rgba_len];
    let maxval = maxval_u as f64;
    if bytes_per_sample == 1 {
        let mut s = pos;
        let mut d = 0usize;
        if maxval_u == 255 {
            for _ in 0..pixel_count {
                rgba[d] = input[s];
                rgba[d + 1] = input[s + 1];
                rgba[d + 2] = input[s + 2];
                rgba[d + 3] = 255;
                s += 3;
                d += 4;
            }
        } else {
            let scale = 255.0 / maxval;
            for _ in 0..pixel_count {
                rgba[d] = scale_sample(u16::from(input[s]), scale);
                rgba[d + 1] = scale_sample(u16::from(input[s + 1]), scale);
                rgba[d + 2] = scale_sample(u16::from(input[s + 2]), scale);
                rgba[d + 3] = 255;
                s += 3;
                d += 4;
            }
        }
    } else {
        let scale = 255.0 / maxval;
        let mut s = pos;
        let mut d = 0usize;
        for _ in 0..pixel_count {
            let r = u16::from_be_bytes([input[s], input[s + 1]]);
            let g = u16::from_be_bytes([input[s + 2], input[s + 3]]);
            let b = u16::from_be_bytes([input[s + 4], input[s + 5]]);
            rgba[d] = scale_sample(r, scale);
            rgba[d + 1] = scale_sample(g, scale);
            rgba[d + 2] = scale_sample(b, scale);
            rgba[d + 3] = 255;
            s += 6;
            d += 4;
        }
    }
    Ok(PpmImage {
        width: width_u as u32,
        height: height_u as u32,
        rgba,
    })
}

/// Raw status payload returned by the PVE bridge `status` op.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PveStatus {
    #[serde(default)]
    pub vmid: u64,
    #[serde(default)]
    pub vm_status: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub vm_name: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub vdagent_configured: bool,
    #[serde(default)]
    pub vdagent_connected: bool,
}

/// High-level VM readiness state derived from [`PveStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PveVmState {
    Registered,
    Stopped,
    Unreachable { reason: String },
    RunningNoFrame,
    Ready {
        width: u32,
        height: u32,
        vm_name: Option<String>,
        vdagent_configured: bool,
        vdagent_connected: bool,
    },
}

impl PveStatus {
    #[must_use]
    pub fn into_state(self) -> PveVmState {
        let width = self.width.unwrap_or(0);
        let height = self.height.unwrap_or(0);
        if self.running && width > 0 && height > 0 {
            PveVmState::Ready {
                width,
                height,
                vm_name: self.vm_name,
                vdagent_configured: self.vdagent_configured,
                vdagent_connected: self.vdagent_connected,
            }
        } else if self.running {
            PveVmState::RunningNoFrame
        } else if self.vm_status.eq_ignore_ascii_case("stopped") {
            PveVmState::Stopped
        } else {
            PveVmState::Registered
        }
    }
}

/// Effective Unicode clipboard delivery route for a PVE VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnicodeRoute {
    RfbExtendedClipboard,
    QgaGuestAgent,
}

/// Fail-closed PVE Unicode support gate.
///
/// RFB ExtendedClipboard negotiation alone is insufficient: QEMU VNC
/// advertises the pseudo-encoding even when no vdagent chardev exists or the
/// guest spice-vdagent is disconnected. Only a negotiated ExtendedClipboard
/// with a connected vdagent, or an available QEMU Guest Agent, can carry
/// Unicode clipboard text.
pub fn check_pve_unicode_support(
    target_id: &str,
    rfb_extended_clipboard_negotiated: bool,
    vdagent_configured: bool,
    vdagent_connected: bool,
    qga_available: bool,
) -> Result<UnicodeRoute, RemoteDriverError> {
    let effective_rfb = rfb_extended_clipboard_negotiated && vdagent_connected;
    if effective_rfb {
        return Ok(UnicodeRoute::RfbExtendedClipboard);
    }
    if qga_available {
        return Ok(UnicodeRoute::QgaGuestAgent);
    }
    let reason = if !rfb_extended_clipboard_negotiated {
        "RFB ExtendedClipboard was not negotiated and QEMU Guest Agent is unavailable"
    } else if !vdagent_configured {
        "RFB ExtendedClipboard was negotiated but no vdagent/spicevmc chardev is configured and QEMU Guest Agent is unavailable"
    } else if !vdagent_connected {
        "RFB ExtendedClipboard was negotiated and vdagent is configured, but the guest agent is not connected and QEMU Guest Agent is unavailable"
    } else {
        "guest has neither a usable RFB ExtendedClipboard nor QEMU Guest Agent"
    };
    Err(RemoteDriverError::UnicodeInputUnsupported {
        target_id: target_id.to_owned(),
        reason: reason.to_owned(),
        capabilities: UnicodeCapabilityDetail {
            rfb_extended_clipboard_negotiated,
            vdagent_configured,
            vdagent_connected,
            unicode_clipboard: effective_rfb,
            guest_agent: qga_available,
            clipboard: effective_rfb || qga_available,
        },
    })
}

/// One QMP batch step sent to the bridge's `qmp_batch` op.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QmpStep {
    Sleep {
        ms: u64,
    },
    Qmp {
        execute: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<Value>,
    },
}

/// Response payload of the bridge `qmp_batch` op.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmpBatchResponse {
    #[serde(default)]
    pub executed: u64,
}

/// Result of a `screendump` op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PveScreendump {
    pub unchanged: bool,
    pub hash: String,
    pub image: Option<PpmImage>,
    pub raw_bytes: usize,
    pub compressed_bytes: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScreendumpResponse {
    #[serde(default)]
    unchanged: bool,
    #[serde(default)]
    hash: String,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    raw_bytes: Option<u64>,
    #[serde(default)]
    compressed_bytes: Option<u64>,
}

/// Result of a `qga_probe` op.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QgaProbeResult {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub socket_exists: bool,
    #[serde(default)]
    pub os_type: String,
    #[serde(default)]
    pub os_version: String,
    #[serde(default)]
    pub is_legacy_nt5: bool,
}

impl Default for QgaProbeResult {
    fn default() -> Self {
        Self {
            available: false,
            socket_exists: false,
            os_type: "unknown".to_owned(),
            os_version: String::new(),
            is_legacy_nt5: false,
        }
    }
}

/// Result of a `qga_clipboard_set` op.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QgaClipboardResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QgaClipboardGetResponse {
    #[serde(default)]
    text_b64: Option<String>,
}

/// Abstraction over the SSH QMP/QGA JSON line transport.
///
/// Implementations send `request` and resolve with the bridge envelope's
/// `result` value, or an error when `ok` is false / the transport fails.
pub trait SshBridgeTransport: Send + Sync {
    fn call(
        &self,
        ssh_host: &str,
        request: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RemoteDriverError>> + Send>>;
}

/// Real `ssh` process transport: one short-lived SSH invocation per RPC.
#[derive(Clone, Debug)]
pub struct RealSshBridgeTransport {
    ssh_binary: String,
    connect_timeout_sec: u64,
}

impl RealSshBridgeTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ssh_binary: "ssh".to_owned(),
            connect_timeout_sec: 8,
        }
    }

    #[must_use]
    pub fn with_binary(ssh_binary: impl Into<String>, connect_timeout_sec: u64) -> Self {
        Self {
            ssh_binary: ssh_binary.into(),
            connect_timeout_sec,
        }
    }

    #[must_use]
    pub fn ssh_binary(&self) -> &str {
        &self.ssh_binary
    }

    #[must_use]
    pub fn connect_timeout_sec(&self) -> u64 {
        self.connect_timeout_sec
    }
}

impl Default for RealSshBridgeTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl SshBridgeTransport for RealSshBridgeTransport {
    fn call(
        &self,
        ssh_host: &str,
        request: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RemoteDriverError>> + Send>> {
        let ssh_binary = self.ssh_binary.clone();
        let connect_timeout_sec = self.connect_timeout_sec;
        let host = ssh_host.to_owned();
        Box::pin(async move {
            run_ssh_bridge_call(&ssh_binary, connect_timeout_sec, &host, request, timeout).await
        })
    }
}

async fn run_ssh_bridge_call(
    ssh_binary: &str,
    connect_timeout_sec: u64,
    ssh_host: &str,
    request: Value,
    timeout: Duration,
) -> Result<Value, RemoteDriverError> {
    let valid_host = assert_valid_ssh_host(ssh_host)?;
    let args = build_ssh_bridge_args(&valid_host, connect_timeout_sec)?;
    let op_label = request
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let expected_id = request.get("id").and_then(Value::as_u64);
    let request_line = serde_json::to_string(&request).map_err(|err| {
        RemoteDriverError::InvalidArguments(format!("failed to encode PVE bridge request: {err}"))
    })?;
    let bridge_b64 = remote_bridge_b64();
    let mut payload = String::with_capacity(bridge_b64.len() + request_line.len() + 2);
    payload.push_str(bridge_b64);
    payload.push('\n');
    payload.push_str(&request_line);
    payload.push('\n');
    let timeout_operation = format!("PVE bridge op '{op_label}' on {valid_host}");

    let mut cmd = Command::new(ssh_binary);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(RemoteDriverError::NotFound(format!(
                "SSH binary '{ssh_binary}' was not found while opening PVE bridge to {valid_host}"
            )));
        }
        Err(err) => {
            return Err(RemoteDriverError::Transport(format!(
                "failed to spawn SSH '{ssh_binary}' for PVE bridge to {valid_host}: {err}"
            )));
        }
    };
    let Some(stdin) = child.stdin.take() else {
        crate::rfb::transport::kill_child_process_tree(&mut child);
        return Err(RemoteDriverError::Transport(format!(
            "PVE SSH bridge missing stdin pipe for {valid_host}"
        )));
    };
    let Some(stdout) = child.stdout.take() else {
        crate::rfb::transport::kill_child_process_tree(&mut child);
        return Err(RemoteDriverError::Transport(format!(
            "PVE SSH bridge missing stdout pipe for {valid_host}"
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        crate::rfb::transport::kill_child_process_tree(&mut child);
        return Err(RemoteDriverError::Transport(format!(
            "PVE SSH bridge missing stderr pipe for {valid_host}"
        )));
    };

    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > STDERR_TAIL_BYTES {
                        let remove = tail.len() - STDERR_TAIL_BYTES;
                        tail.drain(..remove);
                    }
                }
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });

    let host_for_task = valid_host.clone();
    let inner = async move {
        let mut stdin = stdin;
        if let Err(err) = stdin.write_all(payload.as_bytes()).await {
            return Err(RemoteDriverError::Transport(format!(
                "failed to write PVE bridge request to {host_for_task}: {err}"
            )));
        }
        if let Err(err) = stdin.flush().await {
            return Err(RemoteDriverError::Transport(format!(
                "failed to flush PVE bridge request to {host_for_task}: {err}"
            )));
        }
        // Close stdin after the single request so the remote Python bridge
        // exits cleanly after emitting its reply.
        drop(stdin);

        let mut reader = BufReader::new(stdout);
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            let read = match reader.read_until(b'\n', &mut line).await {
                Ok(n) => n,
                Err(err) => {
                    return Err(RemoteDriverError::Transport(format!(
                        "failed reading PVE bridge response from {host_for_task}: {err}"
                    )));
                }
            };
            if read == 0 {
                return Err(RemoteDriverError::Transport(format!(
                    "PVE SSH bridge to {host_for_task} closed before replying to op '{op_label}'"
                )));
            }
            if line.len() > MAX_BRIDGE_LINE_BYTES {
                return Err(RemoteDriverError::Transport(format!(
                    "PVE bridge response line from {host_for_task} exceeds {MAX_BRIDGE_LINE_BYTES} bytes"
                )));
            }
            let text = String::from_utf8_lossy(&line);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(expected) = expected_id
                && msg.get("id").and_then(Value::as_u64) != Some(expected)
            {
                continue;
            }
            let Some(ok) = msg.get("ok").and_then(Value::as_bool) else {
                continue;
            };
            if ok {
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            let raw_error = msg
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("PVE bridge RPC failed");
            let clipped: String = raw_error.chars().take(2000).collect();
            let redacted = crate::redact_diagnostic_text(&clipped, std::iter::empty::<&str>());
            return Err(RemoteDriverError::ExecutionFailed(format!(
                "PVE bridge op '{op_label}' on {host_for_task} failed: {redacted}"
            )));
        }
    };

    let outcome = match tokio::time::timeout(timeout, inner).await {
        Ok(res) => res,
        Err(_) => Err(RemoteDriverError::Timeout {
            operation: timeout_operation,
            timeout_ms: timeout.as_millis() as u64,
        }),
    };

    // Reap or kill the SSH child so no process lingers after the call.
    let exited = tokio::time::timeout(Duration::from_millis(250), child.wait())
        .await
        .is_ok();
    if !exited {
        crate::rfb::transport::kill_child_process_tree(&mut child);
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await;
    }
    let stderr_tail = match tokio::time::timeout(Duration::from_millis(500), stderr_task).await {
        Ok(Ok(tail)) => tail,
        _ => String::new(),
    };

    match outcome {
        Ok(value) => Ok(value),
        Err(RemoteDriverError::Transport(msg)) => Err(RemoteDriverError::Transport(
            redact_bridge_diagnostic(&msg, &stderr_tail, None),
        )),
        Err(other) => Err(other),
    }
}

fn gunzip_bounded(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>, RemoteDriverError> {
    let decoder = GzDecoder::new(compressed);
    let mut limited = decoder.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    limited.read_to_end(&mut out).map_err(|err| {
        RemoteDriverError::Protocol(format!("corrupt gzip screendump payload: {err}"))
    })?;
    if out.len() > max_bytes {
        return Err(RemoteDriverError::Protocol(format!(
            "screendump payload exceeds {max_bytes} bytes after decompression"
        )));
    }
    Ok(out)
}

fn usize_from_u64(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn scrub_clipboard_error(err: RemoteDriverError, text_b64: &str) -> RemoteDriverError {
    if text_b64.is_empty() {
        return err;
    }
    match err {
        RemoteDriverError::ExecutionFailed(msg) => {
            let scrubbed = crate::redact_diagnostic_text(&msg, [text_b64]);
            RemoteDriverError::ExecutionFailed(scrubbed)
        }
        RemoteDriverError::Transport(msg) => {
            let scrubbed = crate::redact_diagnostic_text(&msg, [text_b64]);
            RemoteDriverError::Transport(scrubbed)
        }
        other => other,
    }
}

/// Thin PVE QMP/QGA client over a pluggable [`SshBridgeTransport`].
pub struct PveQmpBridge {
    transport: Arc<dyn SshBridgeTransport>,
    rpc_timeout: Duration,
    status_timeout: Duration,
    req_seq: AtomicU64,
}

impl PveQmpBridge {
    #[must_use]
    pub fn new(transport: Arc<dyn SshBridgeTransport>) -> Self {
        Self::with_timeouts(
            transport,
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
    }

    #[must_use]
    pub fn with_timeouts(
        transport: Arc<dyn SshBridgeTransport>,
        rpc_timeout: Duration,
        status_timeout: Duration,
    ) -> Self {
        Self {
            transport,
            rpc_timeout,
            status_timeout,
            req_seq: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn with_real_transport() -> Self {
        Self::new(Arc::new(RealSshBridgeTransport::new()))
    }

    #[must_use]
    pub fn with_real_transport_binary(
        ssh_binary: impl Into<String>,
        connect_timeout_sec: u64,
    ) -> Self {
        Self::new(Arc::new(RealSshBridgeTransport::with_binary(
            ssh_binary,
            connect_timeout_sec,
        )))
    }

    #[must_use]
    pub fn transport(&self) -> &Arc<dyn SshBridgeTransport> {
        &self.transport
    }

    async fn call_op(
        &self,
        valid_host: &str,
        op: &str,
        mut payload: serde_json::Map<String, Value>,
        timeout: Duration,
    ) -> Result<Value, RemoteDriverError> {
        let next = self
            .req_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        payload.insert("id".to_owned(), Value::from(next));
        payload.insert("op".to_owned(), Value::from(op));
        self.transport
            .call(valid_host, Value::Object(payload), timeout)
            .await
    }

    pub async fn probe_status(
        &self,
        ssh_host: &str,
        vmid: u64,
        probe_resolution: bool,
    ) -> Result<PveStatus, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        payload.insert(
            "probeResolution".to_owned(),
            Value::Bool(probe_resolution),
        );
        let value = self
            .call_op(&valid_host, "status", payload, self.status_timeout)
            .await?;
        let mut status: PveStatus = serde_json::from_value(value).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid PVE status response: {err}"))
        })?;
        if status.vmid == 0 {
            status.vmid = valid_vmid;
        }
        status.vm_status = status.vm_status.trim().to_ascii_lowercase();
        Ok(status)
    }

    pub async fn vm_state(&self, ssh_host: &str, vmid: u64, probe_resolution: bool) -> PveVmState {
        match self.probe_status(ssh_host, vmid, probe_resolution).await {
            Ok(status) => status.into_state(),
            Err(err) => PveVmState::Unreachable {
                reason: crate::redact_diagnostic_text(&err.to_string(), std::iter::empty::<&str>()),
            },
        }
    }

    pub async fn screendump(
        &self,
        ssh_host: &str,
        vmid: u64,
        last_hash: Option<&str>,
    ) -> Result<PveScreendump, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        if let Some(hash) = last_hash.filter(|h| !h.is_empty()) {
            payload.insert("lastHash".to_owned(), Value::from(hash));
        }
        let value = self
            .call_op(&valid_host, "screendump", payload, self.rpc_timeout)
            .await?;
        let resp: ScreendumpResponse = serde_json::from_value(value).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid PVE screendump response: {err}"))
        })?;
        if resp.unchanged {
            return Ok(PveScreendump {
                unchanged: true,
                hash: resp.hash,
                image: None,
                raw_bytes: resp.raw_bytes.map(usize_from_u64).unwrap_or(0),
                compressed_bytes: 0,
            });
        }
        let Some(data) = resp.data.filter(|d| !d.is_empty()) else {
            return Err(RemoteDriverError::Protocol(format!(
                "empty screendump payload from PVE bridge for {valid_host}:{valid_vmid}"
            )));
        };
        let compressed = STANDARD.decode(data.as_bytes()).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid base64 screendump payload: {err}"))
        })?;
        let compressed_len = compressed.len();
        let raw = match resp.encoding.as_deref() {
            Some("ppm-gzip-base64") => gunzip_bounded(&compressed, MAX_SCREENDUMP_BYTES)?,
            _ => compressed,
        };
        let raw_len = raw.len();
        let image = parse_ppm_p6(&raw)?;
        Ok(PveScreendump {
            unchanged: false,
            hash: resp.hash,
            image: Some(image),
            raw_bytes: resp.raw_bytes.map(usize_from_u64).unwrap_or(raw_len),
            compressed_bytes: resp
                .compressed_bytes
                .map(usize_from_u64)
                .unwrap_or(compressed_len),
        })
    }

    pub async fn qmp_batch(
        &self,
        ssh_host: &str,
        vmid: u64,
        steps: &[QmpStep],
    ) -> Result<QmpBatchResponse, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        if steps.is_empty() {
            return Ok(QmpBatchResponse { executed: 0 });
        }
        let steps_value = serde_json::to_value(steps).map_err(|err| {
            RemoteDriverError::InvalidArguments(format!("invalid QMP batch steps: {err}"))
        })?;
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        payload.insert("steps".to_owned(), steps_value);
        let value = self
            .call_op(&valid_host, "qmp_batch", payload, self.rpc_timeout)
            .await?;
        // Strict confirmation: a non-empty batch (including a sleep-only batch,
        // whose expected QMP count is 0) must carry an integer `executed`
        // confirmation that matches the number of QMP instructions sent. An
        // empty `{}` or a mismatched count is a protocol failure, never Ok(0).
        let expected_qmp = steps
            .iter()
            .filter(|step| matches!(step, QmpStep::Qmp { .. }))
            .count() as u64;
        let Some(object) = value.as_object() else {
            return Err(RemoteDriverError::Protocol(format!(
                "invalid QMP batch response from {valid_host}:{valid_vmid}: expected a JSON object, got {value}"
            )));
        };
        let executed = match object.get("executed") {
            Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
                RemoteDriverError::Protocol(format!(
                    "invalid QMP batch response from {valid_host}:{valid_vmid}: 'executed' is not an unsigned integer"
                ))
            })?,
            Some(other) => {
                return Err(RemoteDriverError::Protocol(format!(
                    "invalid QMP batch response from {valid_host}:{valid_vmid}: 'executed' is not an unsigned integer (got {other})"
                )));
            }
            None => {
                return Err(RemoteDriverError::Protocol(format!(
                    "invalid QMP batch response from {valid_host}:{valid_vmid}: missing integer 'executed' confirmation (got {value})"
                )));
            }
        };
        if executed != expected_qmp {
            return Err(RemoteDriverError::Protocol(format!(
                "QMP batch confirmation mismatch from {valid_host}:{valid_vmid}: bridge confirmed {executed} executed QMP instructions, expected {expected_qmp}"
            )));
        }
        Ok(QmpBatchResponse { executed })
    }

    pub async fn qga_probe(
        &self,
        ssh_host: &str,
        vmid: u64,
    ) -> Result<QgaProbeResult, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        let value = self
            .call_op(&valid_host, "qga_probe", payload, self.rpc_timeout)
            .await?;
        let mut result: QgaProbeResult = serde_json::from_value(value).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid QGA probe response: {err}"))
        })?;
        if result.os_type.trim().is_empty() {
            result.os_type = "unknown".to_owned();
        }
        Ok(result)
    }

    pub async fn qga_clipboard_set(
        &self,
        ssh_host: &str,
        vmid: u64,
        text: &str,
        os_type: Option<&str>,
        is_legacy_nt5: Option<bool>,
    ) -> Result<QgaClipboardResult, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        if text.len() > MAX_QGA_CLIPBOARD_BYTES {
            return Err(RemoteDriverError::InvalidArguments(format!(
                "Clipboard payload ({} bytes) exceeds 2 MiB limit.",
                text.len()
            )));
        }
        let text_b64 = STANDARD.encode(text.as_bytes());
        let os_type_norm = os_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("linux")
            .to_ascii_lowercase();
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        payload.insert("textB64".to_owned(), Value::from(text_b64.clone()));
        payload.insert("osType".to_owned(), Value::from(os_type_norm));
        payload.insert(
            "isLegacyNt5".to_owned(),
            Value::Bool(is_legacy_nt5.unwrap_or(false)),
        );
        let value = self
            .call_op(&valid_host, "qga_clipboard_set", payload, self.rpc_timeout)
            .await
            .map_err(|err| scrub_clipboard_error(err, &text_b64))?;
        let mut result: QgaClipboardResult = serde_json::from_value(value).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid QGA clipboard_set response: {err}"))
        })?;
        if !result.ok {
            return Err(RemoteDriverError::ExecutionFailed(format!(
                "PVE QGA clipboard_set was not confirmed by the guest on {valid_host}:{valid_vmid} (ok=false)"
            )));
        }
        if result.mode.trim().is_empty() {
            result.mode = "qga_guest_exec".to_owned();
        }
        Ok(result)
    }

    pub async fn qga_clipboard_get(
        &self,
        ssh_host: &str,
        vmid: u64,
        os_type: Option<&str>,
        is_legacy_nt5: Option<bool>,
    ) -> Result<String, RemoteDriverError> {
        let valid_host = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        let os_type_norm = os_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("linux")
            .to_ascii_lowercase();
        let mut payload = serde_json::Map::new();
        payload.insert("vmid".to_owned(), Value::from(valid_vmid));
        payload.insert("osType".to_owned(), Value::from(os_type_norm));
        payload.insert(
            "isLegacyNt5".to_owned(),
            Value::Bool(is_legacy_nt5.unwrap_or(false)),
        );
        let value = self
            .call_op(&valid_host, "qga_clipboard_get", payload, self.rpc_timeout)
            .await?;
        let resp: QgaClipboardGetResponse = serde_json::from_value(value).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid QGA clipboard_get response: {err}"))
        })?;
        let Some(text_b64) = resp.text_b64 else {
            return Err(RemoteDriverError::Protocol(format!(
                "QGA clipboard_get response from {valid_host}:{valid_vmid} is missing confirmed textB64"
            )));
        };
        let compact: String = text_b64
            .chars()
            .filter(|c| !matches!(c, '\n' | '\r'))
            .collect();
        let bytes = STANDARD.decode(compact.as_bytes()).map_err(|err| {
            RemoteDriverError::Protocol(format!("invalid base64 QGA clipboard_get payload: {err}"))
        })?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}
