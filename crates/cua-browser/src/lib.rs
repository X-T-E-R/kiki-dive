//! Thin Ego Lite CLI launcher (`ego.v1`) for RustCUA.
//!
//! All TaskSpace, Page, snapshot, handoff, and finish lifecycle is delegated to
//! the official `ego-browser nodejs` runtime. Windows-safe execution writes
//! each round to a UTF-8 `.mjs` file and launches
//! `ego-browser nodejs -e 'await import("file:///...")'`, so multiline and
//! non-ASCII scripts never cross `-e` shell quoting.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use divekit_contract::{
    BROWSER_DEFAULT_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS, BROWSER_MIN_TIMEOUT_MS, BrowserCall, BrowserReceipt,
    BrowserRequest, ExecutionEpoch,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Maximum bytes retained from each child output stream.
const STDIO_CAPTURE_LIMIT: usize = 256 * 1024;
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_DRAIN_WAIT: Duration = Duration::from_secs(2);
const PIPE_KILL_DRAIN_WAIT: Duration = Duration::from_millis(500);
const IMAGE_EXTENSIONS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Result of probing `<cli> --version`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgoStatus {
    pub cli_path: String,
    pub available: bool,
    pub cli_version: Option<String>,
    pub error: Option<String>,
}

/// Locates and launches an installed `ego-browser` CLI.
#[derive(Clone, Debug)]
pub struct EgoRunner {
    cli_path: PathBuf,
    version: Arc<OnceLock<String>>,
}

impl EgoRunner {
    pub fn new(cli_path: PathBuf) -> Self {
        Self {
            cli_path,
            version: Arc::new(OnceLock::new()),
        }
    }

    /// Resolves the CLI from `EGO_BROWSER_BIN`, standard Ego install locations,
    /// then `PATH` (`ego-browser.exe`, `ego-browser.cmd`, `ego-browser`).
    pub fn discover() -> Option<Self> {
        if let Some(raw) = std::env::var_os("EGO_BROWSER_BIN") {
            let raw = raw.to_string_lossy();
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(Self::new(PathBuf::from(trimmed)));
            }
        }
        for candidate in candidate_paths() {
            if candidate.is_file() {
                return Some(Self::new(candidate));
            }
        }
        None
    }

    pub fn cli_path(&self) -> &Path {
        &self.cli_path
    }

    /// Checks the CLI path and runs `<cli> --version` with a 5 s timeout.
    pub async fn status(&self, cancel: CancellationToken) -> EgoStatus {
        if !self.cli_path.is_file() {
            return EgoStatus {
                cli_path: self.cli_path.display().to_string(),
                available: false,
                cli_version: None,
                error: Some(format!("ego-browser CLI not found at {}", self.cli_path.display())),
            };
        }
        let mut cmd = Command::new(&self.cli_path);
        cmd.arg("--version");
        let captured = run_child(cmd, VERSION_TIMEOUT.as_millis() as u64, cancel).await;
        // The official CLI prints its version banner on stderr; accept stdout too.
        let version = first_non_empty_line(&captured.stdout).or_else(|| first_non_empty_line(&captured.stderr));
        let available = captured.succeeded && version.is_some();
        if available && let Some(version) = &version {
            let _ = self.version.set(version.clone());
        }
        let error = if available {
            None
        } else if captured.cancelled {
            Some("ego-browser --version cancelled".to_owned())
        } else if captured.timed_out {
            Some(format!(
                "ego-browser --version timed out after {} ms",
                VERSION_TIMEOUT.as_millis()
            ))
        } else {
            captured
                .error
                .or_else(|| non_empty_last_line(&captured.stderr))
                .or_else(|| {
                    Some(format!(
                        "ego-browser --version exited with code {}",
                        captured.exit_code.unwrap_or(-1)
                    ))
                })
        };
        EgoStatus {
            cli_path: self.cli_path.display().to_string(),
            available,
            cli_version: version,
            error,
        }
    }

    /// Writes `script` to a UTF-8 `.mjs` file in a temporary directory and runs
    /// it through `ego-browser nodejs -e 'await import("file:///...")'`.
    ///
    /// Note: the official `ego-browser nodejs` runtime forwards script
    /// `console.log`/`process.stdout.write` output to its stderr stream and
    /// leaves stdout empty; both streams are captured verbatim.
    pub async fn run(
        &self,
        command_id: Uuid,
        epoch: ExecutionEpoch,
        script: &str,
        timeout_ms: Option<u64>,
        cancel: CancellationToken,
    ) -> BrowserReceipt {
        let unlimited = timeout_ms == Some(0);
        let effective_timeout_ms = if unlimited {
            0
        } else {
            clamp_timeout_ms(timeout_ms)
        };
        let cli_path = self.cli_path.display().to_string();
        let cli_version = self.version.get().cloned();
        if cancel.is_cancelled() {
            let mut receipt = run_failure(
                command_id,
                epoch,
                cli_path,
                cli_version,
                "ego-browser script cancelled before spawn".to_owned(),
            );
            receipt.cancelled = true;
            return receipt;
        }
        if !self.cli_path.is_file() {
            return run_failure(
                command_id,
                epoch,
                cli_path,
                cli_version,
                format!("ego-browser CLI not found at {}", self.cli_path.display()),
            );
        }
        let tempdir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                return run_failure(
                    command_id,
                    epoch,
                    cli_path,
                    cli_version,
                    format!("failed to create Ego script temp dir: {err}"),
                );
            }
        };
        let script_path = tempdir.path().join(format!("round-{}.mjs", Uuid::new_v4()));
        if let Err(err) = tokio::fs::write(&script_path, script.as_bytes()).await {
            return run_failure(
                command_id,
                epoch,
                cli_path,
                cli_version,
                format!("failed to write Ego script: {err}"),
            );
        }
        let entry = match script_import_entry(&script_path) {
            Ok(entry) => entry,
            Err(()) => {
                return run_failure(
                    command_id,
                    epoch,
                    cli_path,
                    cli_version,
                    format!("failed to build file URL for Ego script {}", script_path.display()),
                );
            }
        };
        // Use the official `ego-browser nodejs` runtime contract:
        // - With a positive timeout, pass `--session <id> --timeout-ms <ms>` so
        //   Ego itself enforces the isolated session deadline (`EGO_DEADLINE`).
        // - With `timeout_ms == Some(0)` (unlimited), omit `--session` and
        //   `--timeout-ms` because Ego's `--session` mode defaults to a 60_000 ms
        //   cutoff; stopping is then governed solely by completion or user cancel.
        let session_id = format!("rc-{}", command_id.simple());
        let eval_expr = build_eval_expr(&entry);
        let mut cmd = Command::new(&self.cli_path);
        cmd.args(build_ego_nodejs_args(&session_id, &eval_expr, timeout_ms));
        // Give the official `--timeout-ms` runtime deadline 3 s of headroom so
        // `EGO_DEADLINE` can unwind cleanly before the fallback CLI kill fires.
        // When `timeout_ms == 0`, skip the wall-clock deadline and stop only on
        // natural completion or explicit cancellation.
        let child_timeout_ms = if unlimited {
            0
        } else {
            effective_timeout_ms.saturating_add(3_000)
        };
        let captured = run_child(cmd, child_timeout_ms, cancel).await;
        drop(tempdir);

        let deadline_exceeded = !captured.cancelled
            && (captured.timed_out
                || captured.stdout.contains("EGO_DEADLINE")
                || captured.stderr.contains("EGO_DEADLINE"));
        let succeeded = captured.succeeded && !deadline_exceeded;
        let screenshots = extract_screenshot_paths(&captured.stdout, &captured.stderr);
        let error = if captured.cancelled {
            Some("ego-browser script cancelled".to_owned())
        } else if deadline_exceeded {
            Some(format!(
                "ego-browser script timed out after {effective_timeout_ms} ms"
            ))
        } else if !succeeded {
            captured
                .error
                .or_else(|| non_empty_last_line(&captured.stderr))
                .or_else(|| {
                    Some(format!(
                        "ego-browser exited with code {}",
                        captured.exit_code.unwrap_or(-1)
                    ))
                })
        } else {
            None
        };
        BrowserReceipt {
            command_id,
            epoch,
            ok: succeeded,
            cancelled: captured.cancelled,
            timed_out: deadline_exceeded,
            exit_code: captured.exit_code,
            stdout: captured.stdout,
            stderr: captured.stderr,
            screenshots,
            error,
            cli_path: Some(cli_path),
            cli_version,
        }
    }

    /// Executes a `BrowserRequest` and returns a wire-ready receipt.
    pub async fn execute(&self, call: BrowserCall, cancel: CancellationToken) -> BrowserReceipt {
        let BrowserCall {
            command_id,
            epoch,
            request,
            ..
        } = call;
        match request {
            BrowserRequest::Status => {
                let status = self.status(cancel).await;
                BrowserReceipt {
                    command_id,
                    epoch,
                    ok: status.available,
                    cli_path: Some(status.cli_path),
                    cli_version: status.cli_version,
                    error: status.error,
                    ..Default::default()
                }
            }
            BrowserRequest::Run { script, timeout_ms } => {
                self.run(command_id, epoch, &script, timeout_ms, cancel).await
            }
        }
    }
}

fn run_failure(
    command_id: Uuid,
    epoch: ExecutionEpoch,
    cli_path: String,
    cli_version: Option<String>,
    error: String,
) -> BrowserReceipt {
    BrowserReceipt {
        command_id,
        epoch,
        ok: false,
        error: Some(error),
        cli_path: Some(cli_path),
        cli_version,
        ..Default::default()
    }
}

/// Builds the `ego-browser nodejs` argv for a bounded or unlimited (`Some(0)`)
/// script run.
///
/// Ego's `--session` mode applies a default 60_000 ms script timeout whenever
/// `--timeout-ms` is omitted, so unlimited runs (`timeout_ms == Some(0)`) omit
/// both `--session` and `--timeout-ms` and rely on direct child cancellation.
pub fn build_ego_nodejs_args(
    session_id: &str,
    eval_expr: &str,
    timeout_ms: Option<u64>,
) -> Vec<String> {
    if timeout_ms == Some(0) {
        return vec![
            "nodejs".to_owned(),
            "-e".to_owned(),
            eval_expr.to_owned(),
        ];
    }
    let effective_timeout_ms = clamp_timeout_ms(timeout_ms);
    vec![
        "nodejs".to_owned(),
        "--session".to_owned(),
        session_id.to_owned(),
        "--timeout-ms".to_owned(),
        effective_timeout_ms.to_string(),
        "-e".to_owned(),
        eval_expr.to_owned(),
    ]
}

/// Clamps an optional timeout to `[BROWSER_MIN_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS]`.
pub fn clamp_timeout_ms(timeout_ms: Option<u64>) -> u64 {
    timeout_ms
        .unwrap_or(BROWSER_DEFAULT_TIMEOUT_MS)
        .clamp(BROWSER_MIN_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS)
}

/// Wraps a module import entry expression in a block-scoped lead-in for
/// `ego-browser nodejs -e`.
///
/// The `--session` runtime is a persistent Node context, so a bare top-level
/// `const { Console }` fails with `SyntaxError: Identifier 'Console' has
/// already been declared` on the second and every later run of the same
/// session. Scoping the console bootstrap (and the dynamic module import) to a
/// lexical block keeps each run's bindings disposable while preserving
/// top-level `await` and the temporary `.mjs` module semantics.
pub fn build_eval_expr(entry: &str) -> String {
    format!(
        r#"{{ const {{ Console }} = await import("node:console"); globalThis.console = new Console(process.stdout, process.stderr); {entry}; }} void 0;"#
    )
}

/// Builds the ESM entry expression `await import("file:///...")` using
/// `url::Url::from_file_path` for Windows/UNC/verbatim/percent encoding and
/// `serde_json` string quoting so the URL is safe inside `-e`.
fn script_import_entry(script_path: &Path) -> Result<String, ()> {
    let file_url = url::Url::from_file_path(script_path)?;
    let quoted_url = serde_json::to_string(file_url.as_str()).map_err(|_| ())?;
    Ok(format!("await import({quoted_url})"))
}

fn candidate_paths() -> Vec<PathBuf> {
    let exe = if cfg!(windows) { "ego-browser.exe" } else { "ego-browser" };
    let mut out = Vec::new();
    for home_var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(home_var) {
            let candidate = PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("ego")
                .join("active_version_dir")
                .join(exe);
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    if cfg!(windows)
        && let Some(local) = std::env::var_os("LOCALAPPDATA")
    {
        out.push(
            PathBuf::from(local)
                .join("ego")
                .join("active_version_dir")
                .join("ego-browser.exe"),
        );
    }
    let names: &[&str] = if cfg!(windows) {
        &["ego-browser.exe", "ego-browser.cmd", "ego-browser"]
    } else {
        &["ego-browser"]
    };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in names {
                out.push(dir.join(name));
            }
        }
    }
    out
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn non_empty_last_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
        .map(str::to_owned)
}

#[derive(Debug, Default)]
struct CapturedChild {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    cancelled: bool,
    timed_out: bool,
    error: Option<String>,
    succeeded: bool,
}

async fn run_child(mut cmd: Command, timeout_ms: u64, cancel: CancellationToken) -> CapturedChild {
    if cancel.is_cancelled() {
        return CapturedChild {
            cancelled: true,
            error: Some("cancelled before spawn".to_owned()),
            ..Default::default()
        };
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return CapturedChild {
                error: Some(format!("failed to spawn ego-browser: {err}")),
                ..Default::default()
            };
        }
    };
    let stdout_task = child.stdout.take().map(|pipe| tokio::spawn(read_bounded(pipe)));
    let stderr_task = child.stderr.take().map(|pipe| tokio::spawn(read_bounded(pipe)));

    let mut cancelled = false;
    let mut timed_out = false;
    let mut wait_error = None;
    let status = if timeout_ms == 0 {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                terminate_child(&mut child).await
            }
            result = child.wait() => match result {
                Ok(status) => Some(status),
                Err(err) => {
                    wait_error = Some(format!("failed waiting for ego-browser: {err}"));
                    None
                }
            },
        }
    } else {
        let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                terminate_child(&mut child).await
            }
            _ = &mut deadline => {
                timed_out = true;
                terminate_child(&mut child).await
            }
            result = child.wait() => match result {
                Ok(status) => Some(status),
                Err(err) => {
                    wait_error = Some(format!("failed waiting for ego-browser: {err}"));
                    None
                }
            },
        }
    };
    let pipe_wait = if cancelled || timed_out {
        PIPE_KILL_DRAIN_WAIT
    } else {
        PIPE_DRAIN_WAIT
    };
    let stdout = collect_pipe(stdout_task, pipe_wait).await;
    let stderr = collect_pipe(stderr_task, pipe_wait).await;
    let exit_code = status.and_then(|status| status.code());
    let succeeded =
        !cancelled && !timed_out && wait_error.is_none() && status.is_some_and(|status| status.success());
    CapturedChild {
        exit_code,
        stdout,
        stderr,
        cancelled,
        timed_out,
        error: wait_error,
        succeeded,
    }
}

async fn read_bounded(mut pipe: impl AsyncReadExt + Unpin) -> String {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if collected.len() < STDIO_CAPTURE_LIMIT {
                    let remaining = STDIO_CAPTURE_LIMIT - collected.len();
                    collected.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&collected).into_owned()
}

async fn collect_pipe(task: Option<tokio::task::JoinHandle<String>>, wait: Duration) -> String {
    let Some(mut task) = task else {
        return String::new();
    };
    match tokio::time::timeout(wait, &mut task).await {
        Ok(Ok(output)) => output,
        _ => {
            task.abort();
            String::new()
        }
    }
}

async fn terminate_child(child: &mut Child) -> Option<std::process::ExitStatus> {
    let _ = child.start_kill();
    match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        _ => None,
    }
}

/// Extracts existing local screenshot file paths (`.png`, `.jpg`, `.jpeg`,
/// `.webp`) printed in stdout JSON values or plain lines.
pub fn extract_screenshot_paths(stdout: &str, stderr: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for text in [stdout, stderr] {
        collect_from_json(text, &mut found, &mut seen);
        collect_from_tokens(text, &mut found, &mut seen);
    }
    found
}

fn collect_from_json(text: &str, found: &mut Vec<String>, seen: &mut HashSet<String>) {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        collect_json_value(&value, found, seen);
        return;
    }
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') && !line.starts_with('[') && !line.starts_with('"') {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            collect_json_value(&value, found, seen);
        }
    }
}

fn collect_json_value(value: &serde_json::Value, found: &mut Vec<String>, seen: &mut HashSet<String>) {
    match value {
        serde_json::Value::String(text) => {
            push_if_existing(text, found, seen);
            collect_from_tokens(text, found, seen);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_value(item, found, seen);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_json_value(item, found, seen);
            }
        }
        _ => {}
    }
}

fn collect_from_tokens(text: &str, found: &mut Vec<String>, seen: &mut HashSet<String>) {
    let mut token = String::new();
    for ch in text.chars() {
        if ch.is_whitespace()
            || matches!(ch, '"' | '\'' | ',' | '{' | '}' | '[' | ']' | '(' | ')' | '=' | ';')
        {
            if !token.is_empty() {
                push_if_existing(&token, found, seen);
                token.clear();
            }
        } else {
            token.push(ch);
        }
    }
    if !token.is_empty() {
        push_if_existing(&token, found, seen);
    }
}

fn push_if_existing(raw: &str, found: &mut Vec<String>, seen: &mut HashSet<String>) {
    let candidate = raw
        .trim()
        .trim_start_matches(|c: char| matches!(c, '"' | '\'' | '(' | '[' | '{'))
        .trim_end_matches(|c: char| matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';' | '.'));
    if candidate.is_empty() || !looks_like_image_path(candidate) {
        return;
    }
    if Path::new(candidate).is_file() && seen.insert(candidate.to_owned()) {
        found.push(candidate.to_owned());
        return;
    }
    if candidate.contains("\\\\") {
        let unescaped = candidate.replace("\\\\", "\\");
        if Path::new(&unescaped).is_file() && seen.insert(unescaped.clone()) {
            found.push(unescaped);
        }
    }
}

fn looks_like_image_path(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn script_import_entry_builds_file_urls() {
        #[cfg(windows)]
        {
            assert_eq!(
                script_import_entry(Path::new(r"C:\Users\me\ego\task.mjs")).expect("drive path"),
                r#"await import("file:///C:/Users/me/ego/task.mjs")"#
            );
            assert_eq!(
                script_import_entry(Path::new(r"\\?\C:\Users\me\ego\round 1.mjs")).expect("verbatim drive path"),
                r#"await import("file:///C:/Users/me/ego/round%201.mjs")"#
            );
            assert_eq!(
                script_import_entry(Path::new(r"\\server\share\轮.mjs")).expect("unc path"),
                r#"await import("file://server/share/%E8%BD%AE.mjs")"#
            );
        }
        #[cfg(unix)]
        {
            assert_eq!(
                script_import_entry(Path::new("/tmp/ego/round-1.mjs")).expect("unix path"),
                r#"await import("file:///tmp/ego/round-1.mjs")"#
            );
        }
    }

    #[test]
    fn timeout_is_clamped_to_contract_bounds() {
        assert_eq!(clamp_timeout_ms(None), BROWSER_DEFAULT_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(0)), BROWSER_MIN_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(1)), BROWSER_MIN_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(30_000)), 30_000);
        assert_eq!(clamp_timeout_ms(Some(u64::MAX)), BROWSER_MAX_TIMEOUT_MS);
    }

    #[test]
    fn r2_zero_timeout_omits_session_and_timeout_ms_to_avoid_ego_60s_cutoff() {
        let unlimited = build_ego_nodejs_args("rc-unlimited", "await import('x')", Some(0));
        assert_eq!(
            unlimited,
            vec!["nodejs", "-e", "await import('x')"],
            "timeout_ms == Some(0) must omit --session and --timeout-ms so Ego does not apply 60s default cutoff"
        );
        let bounded = build_ego_nodejs_args("rc-bounded", "await import('x')", Some(5_000));
        assert_eq!(
            bounded,
            vec![
                "nodejs",
                "--session",
                "rc-bounded",
                "--timeout-ms",
                "5000",
                "-e",
                "await import('x')"
            ]
        );
    }

    #[test]
    fn screenshots_are_extracted_only_when_they_exist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png = dir.path().join("shot one.png");
        let webp = dir.path().join("shot2.webp");
        std::fs::write(&png, b"png").expect("write png");
        std::fs::write(&webp, b"webp").expect("write webp");
        let missing = dir.path().join("missing.png");
        let png_str = png.to_string_lossy().replace('\\', "/");
        let webp_str = webp.to_string_lossy().replace('\\', "/");
        let missing_str = missing.to_string_lossy().replace('\\', "/");
        let json_line = serde_json::json!({ "screenshot": png_str, "missing": missing_str }).to_string();
        let raw_line = format!("saved screenshot to {webp_str}");
        let found = extract_screenshot_paths(&format!("{json_line}\n{raw_line}\n"), "");
        assert_eq!(found.len(), 2, "found: {found:?}");
        assert!(found.contains(&png_str), "found: {found:?}");
        assert!(found.contains(&webp_str), "found: {found:?}");
        assert!(!found.contains(&missing_str), "found: {found:?}");
    }

    #[tokio::test]
    async fn cancellation_and_missing_cli_short_circuit_without_spawning() {
        let runner = EgoRunner::new(PathBuf::from("definitely-missing-ego-browser-binary"));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let started = Instant::now();
        let output = runner
            .run(
                Uuid::new_v4(),
                ExecutionEpoch(1),
                "console.log('never');",
                Some(60_000),
                cancel,
            )
            .await;
        assert!(output.cancelled);
        assert!(!output.ok);
        assert!(started.elapsed() < Duration::from_secs(2));

        let status = runner.status(CancellationToken::new()).await;
        assert!(!status.available);
        assert!(status.error.as_deref().is_some_and(|error| error.contains("not found")));
    }
}
