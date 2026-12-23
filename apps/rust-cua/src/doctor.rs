//! Public checks send no credentials. Only --auth opens authenticated realtime sessions.
//!
//! Ported from upstream DeskDive `src/doctor.rs` for the single-binary crate.
//! Linux probing uses the shared session decision and does not scan X11
//! extensions from a second dependency.

use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "linux")]
use deskdive::desktop::DesktopBackend;
use deskdive::{
    config::{AppConfig, CredentialsStore, EnvFileStore, KeyRef, ProviderConfigExt},
    desktop::CaptureRequest,
    i18n::{I18nCatalog, Locale, MsgKey, MsgKey::*},
    models::ModelError,
    overlay::{self, PillState, Scene},
    recording::{self, RecordingErrorCode},
};
use futures::{FutureExt, StreamExt};
use serde::Serialize;
use tokio::{process::Command, time::timeout};
use url::Url;

use super::Error;

/// Only the original English text is part of the diagnostics wire format.
#[derive(Serialize)]
#[serde(transparent)]
struct CheckText {
    english: String,
    #[serde(skip)]
    key: Option<MsgKey>,
    #[serde(skip)]
    arg: Option<CheckArg>,
}

enum CheckArg {
    Slot(&'static str, String),
    Context(String),
}

impl CheckText {
    fn translated(english: impl Into<String>, key: MsgKey) -> Self {
        Self {
            english: english.into(),
            key: Some(key),
            arg: None,
        }
    }

    fn with_arg(mut self, slot: &'static str, value: impl ToString) -> Self {
        self.arg = Some(CheckArg::Slot(slot, value.to_string()));
        self
    }

    fn with_context(mut self, value: impl Into<String>) -> Self {
        self.arg = Some(CheckArg::Context(value.into()));
        self
    }

    fn render(&self, catalog: I18nCatalog) -> String {
        let Some(key) = self.key else {
            return self.english.clone();
        };
        let text = catalog.text(key);
        match &self.arg {
            Some(CheckArg::Slot(slot, value)) => text.replace(slot, value),
            Some(CheckArg::Context(value)) => format!("{text} ({value})"),
            None if catalog.locale == Locale::En && key != DoctorCheckRealtimeAuth => {
                self.english.clone()
            }
            None => text.to_owned(),
        }
    }
}

impl From<MsgKey> for CheckText {
    fn from(key: MsgKey) -> Self {
        Self::translated(I18nCatalog::new(Locale::En).text(key), key)
    }
}

impl From<String> for CheckText {
    fn from(english: String) -> Self {
        Self {
            english,
            key: None,
            arg: None,
        }
    }
}

impl From<&str> for CheckText {
    fn from(english: &str) -> Self {
        Self::from(english.to_owned())
    }
}

#[derive(Serialize)]
struct Check {
    name: CheckText,
    ok: bool,
    detail: CheckText,
    fix: Option<String>,
}

#[derive(Default)]
pub(crate) struct Report(Vec<Check>);

impl Report {
    fn check(
        &mut self,
        name: impl Into<CheckText>,
        ok: bool,
        detail: impl Into<CheckText>,
        fix: impl Into<String>,
    ) {
        self.0.push(Check {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: (!ok).then(|| fix.into()),
        });
    }

    fn print(&self, json: bool, locale: Locale) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            let mut next = Vec::new();
            for fix in self.0.iter().filter_map(|c| c.fix.as_deref()) {
                if !next.contains(&fix) {
                    next.push(fix);
                }
            }
            let status = if next.is_empty() { "ok" } else { "issues" };
            if next.is_empty() {
                next.push("rust-cua run");
            }
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "status":status, "checks":self.0, "next_steps":next
                }),
            )?;
            return writeln!(out);
        }
        let catalog = I18nCatalog::new(locale);
        writeln!(out, "{}", catalog.text(DoctorTitle))?;
        for check in &self.0 {
            let status = catalog.text(if check.ok {
                DoctorStatusOk
            } else {
                DoctorStatusMissing
            });
            writeln!(
                out,
                "[{status}] {} {}",
                check.name.render(catalog),
                check.detail.render(catalog)
            )?;
            if let Some(fix) = &check.fix {
                writeln!(
                    out,
                    "  {}",
                    catalog.text(DoctorFixPrefix).replace("{fix}", fix)
                )?;
            }
        }
        Ok(())
    }
}

async fn executable(command: &mut Command) -> bool {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let probe = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(timeout(Duration::from_secs(3), probe).await, Ok(Ok(status)) if status.success())
}

async fn worker(report: &mut Report, name: &str, minor: u8, modules: &str) {
    let directory = format!("engine/{name}/.venv");
    // Installed binaries must never probe paths on the build machine.
    let python = Path::new(&directory).join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    });
    // Do not import CUDA or load weights in the diagnostic process.
    let check = format!(
        "import sys, importlib.util as u; sys.exit(0 if sys.version_info[:2] == (3,{minor}) and all(u.find_spec(m) for m in '{modules}'.split()) else 1)"
    );
    let ok = executable(Command::new(&python).args(["-I", "-c", &check])).await;
    let setup = if python.exists() {
        String::new()
    } else if cfg!(windows) {
        format!("py -3.{minor} -m venv {directory} && ")
    } else {
        format!("python3.{minor} -m venv {directory} && ")
    };
    let fix = format!(
        "{setup}{} -m pip install -r engine/{name}/requirements.txt",
        python.display()
    );
    report.check(
        directory,
        ok,
        format!("(optional Python 3.{minor} worker)"),
        fix,
    );
}

#[cfg(target_os = "linux")]
const DISPLAY_FIX: &str = "xvfb-run -a rust-cua doctor";
#[cfg(not(target_os = "linux"))]
const DISPLAY_FIX: &str = "Start a graphical session and rerun `rust-cua doctor`";

/// Probe the display, HUD capture cycle and input capabilities.
async fn display(
    report: &mut Report,
    hud: overlay::HudOptions,
    request: CaptureRequest,
) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    let (desktop, xwayland) = {
        use deskdive::session::{self, Outcome, Session};
        let xwayland = match session::resolve() {
            Outcome::Headless => {
                report.check(
                    CheckText::translated("DISPLAY", DoctorCheckDisplay).with_context("DISPLAY"),
                    false,
                    CheckText::translated(
                        "unset. Use a graphical session for desktop control.",
                        DoctorDetailMissing,
                    ),
                    DISPLAY_FIX,
                );
                return Ok(());
            }
            Outcome::Unreachable { reason } => {
                report.check(DoctorCheckDisplay, false, reason, DISPLAY_FIX);
                return Ok(());
            }
            Outcome::NeedsChoice { reason, .. } => {
                report.check(DoctorCheckDisplay, false, reason, DISPLAY_FIX);
                return Ok(());
            }
            Outcome::Unsupported {
                session,
                how,
                reason,
            } => {
                report.check(DoctorCheckDisplay, true, format!("{session}, {how}"), "");
                report.check(
                    format!("{session} support"),
                    false,
                    reason,
                    "Use a build that includes the display backend for this session",
                );
                return Ok(());
            }
            Outcome::Ready {
                session,
                how,
                control,
            } => {
                report.check(DoctorCheckDisplay, true, format!("{session}, {how}"), "");
                if let Some(note) = control.note {
                    report.check(DoctorCheckDisplayControl, true, note, "");
                }
                if control.backend == Session::Wayland {
                    match deskdive::desktop::desktop_for(Session::Wayland) {
                        Ok(desktop) => {
                            let obs = match desktop.observe(request).await {
                                Ok(obs) => obs,
                                Err(e) => {
                                    report.check(
                                        "Wayland capture",
                                        false,
                                        e.to_string(),
                                        "Enable desktop portal capture or use an X11 session",
                                    );
                                    return Ok(());
                                }
                            };
                            let via = desktop.capture_backend().unwrap_or("Wayland capture");
                            report.check("Wayland capture", true, format!("via {via}"), "");
                            for monitor in &obs.monitors {
                                let bounds = monitor.bounds;
                                report.check(
                                    CheckText::translated(
                                        format!("Monitor {}", monitor.id),
                                        DoctorCheckMonitor,
                                    )
                                    .with_arg("{id}", &monitor.id),
                                    true,
                                    format!(
                                        "{}x{} at ({}, {}) · {:.2}x{}",
                                        bounds.width,
                                        bounds.height,
                                        bounds.x,
                                        bounds.y,
                                        monitor.scale_factor,
                                        if monitor.primary { " primary" } else { "" }
                                    ),
                                    "",
                                );
                            }
                        }
                        Err(e) => {
                            report.check(
                                "Wayland capture",
                                false,
                                e.to_string(),
                                "Use a build that includes the Wayland backend",
                            );
                        }
                    }
                    report.check(
                        DoctorCheckInputInjection,
                        false,
                        "native Wayland is capture-only. Guide cannot click or type",
                        "use an X11 session to drive XWayland windows only",
                    );
                    return Ok(());
                }
                session == Session::Wayland && control.backend == Session::X11
            }
        };
        let display = std::env::var("DISPLAY").unwrap_or_default();
        if display.is_empty() {
            report.check(
                "DISPLAY",
                false,
                CheckText::translated(
                    "unset. Use an X11 session for desktop control.",
                    DoctorDetailMissing,
                ),
                DISPLAY_FIX,
            );
            return Ok(());
        }
        let desktop = deskdive::desktop::X11Desktop::new()?;
        report.check("DISPLAY", true, display, "");
        (desktop, xwayland)
    };
    #[cfg(not(target_os = "linux"))]
    let (desktop, xwayland) = (deskdive::desktop::platform_desktop()?, false);
    let caps = desktop.capabilities();
    let monitoring = caps.physical_input_monitoring
        && !matches!(
            desktop.events().next().now_or_never(),
            Some(None | Some(Err(_)))
        );
    report.check(
        if cfg!(target_os = "linux") {
            CheckText::translated("XI2 physical input monitoring", DoctorCheckInputMonitor)
                .with_context("XI2")
        } else {
            CheckText::from(DoctorCheckInputMonitor)
        },
        monitoring,
        if monitoring {
            DoctorDetailActive
        } else {
            DoctorDetailUnavailable
        },
        DISPLAY_FIX,
    );
    report.check(
        DoctorCheckInputInjection,
        caps.input_injection,
        if caps.input_injection {
            if xwayland {
                CheckText::from("available for XWayland windows only")
            } else {
                CheckText::from(DoctorDetailAvailable)
            }
        } else {
            CheckText::from(DoctorDetailUnavailable)
        },
        if xwayland {
            "use an Xorg session for full desktop control"
        } else {
            DISPLAY_FIX
        },
    );
    let obs = desktop.observe(request.clone()).await?;
    for monitor in &obs.monitors {
        let bounds = monitor.bounds;
        report.check(
            CheckText::translated(format!("Monitor {}", monitor.id), DoctorCheckMonitor)
                .with_arg("{id}", &monitor.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.1} DPI ({:.2}x){}",
                bounds.width,
                bounds.height,
                bounds.x,
                bounds.y,
                monitor.scale_factor * 96.,
                monitor.scale_factor,
                if monitor.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    let overlay = overlay::platform_overlay_with_options(hud)?;
    overlay
        .present_hud(
            Scene {
                revision: 0,
                bounds: obs.bounds,
                shapes: vec![],
                pill: PillState::Ready,
            },
            Default::default(),
        )
        .await?;
    overlay.hide_for_capture().await?;
    let requested = overlay.hud_diagnostics().map(|(_, strategy)| strategy);
    let capture = desktop.observe(request).await;
    overlay.restore_after_capture().await?;
    let clean = capture?;
    let diag = overlay.hud_diagnostics();
    let mode = if let Some((scale, strategy)) = diag {
        report.check(DoctorCheckHudScale, true, format!("{scale:.2}x"), "");
        if requested == Some(overlay::CaptureStrategy::Reconstruct)
            && strategy == overlay::CaptureStrategy::Hide
        {
            "Reconstruct used the Hide fallback for this cycle check".to_owned()
        } else if strategy == overlay::CaptureStrategy::Hide && !caps.capture_exclusion {
            "Hide fallback capture cycle check (HUD hidden during capture)".to_owned()
        } else {
            format!("{strategy:?} capture cycle check")
        }
    } else {
        "No native HUD".to_owned()
    };
    let exclusion_ok = clean.bounds == obs.bounds
        && !clean.frame.is_empty()
        && (caps.capture_exclusion
            || matches!(
                diag,
                Some((
                    _,
                    overlay::CaptureStrategy::Native
                        | overlay::CaptureStrategy::Hide
                        | overlay::CaptureStrategy::Reconstruct
                ))
            ));
    report.check(DoctorCheckCaptureExclusion, exclusion_ok, mode, DISPLAY_FIX);
    Ok(())
}

fn key_fix(key: &str) -> String {
    if cfg!(windows) {
        format!(
            "$env:{key} = [System.Net.NetworkCredential]::new('', (Read-Host '{key}' -AsSecureString)).Password"
        )
    } else {
        format!("read -rs -p '{key} ' {key} && export {key}")
    }
}

use deskdive::diagnostics::PROBE_TIMEOUT;
pub use deskdive::diagnostics::{ProbeFailure, probe};

fn probe_detail(error: &ProbeFailure) -> CheckText {
    let key = match error {
        ProbeFailure::Endpoint => ModelsInvalidEndpoint,
        ProbeFailure::Dns => ProbeDns,
        ProbeFailure::Tcp => ProbeTcp,
        ProbeFailure::Tls => ProbeTls,
        ProbeFailure::Http => ProbeHttp,
        ProbeFailure::WebSocket => ProbeWebSocket,
        ProbeFailure::Status(status) | ProbeFailure::WebSocketStatus(status) => {
            return CheckText::translated(error.to_string(), ProbeStatus)
                .with_arg("{status}", status);
        }
    };
    CheckText::translated(error.to_string(), key)
}

fn local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn selected_providers(
    config: &AppConfig,
    all_routes: bool,
) -> Result<Vec<(&str, deskdive::config::ProviderConfig)>, ModelError> {
    let mut selected = Vec::new();
    for (role, route) in config.routing.iter() {
        if let Some(provider) = config.active_provider(role, route)? {
            let resolved = (route.provider(), provider);
            if !selected.contains(&resolved) {
                selected.push(resolved);
            }
        }
    }
    if all_routes {
        for (name, provider) in &config.providers {
            if !selected.iter().any(|(active, _)| active == name) {
                selected.push((name, provider.clone()));
            }
        }
    }
    Ok(selected)
}

pub(crate) async fn models(
    report: &mut Report,
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
) -> Result<(), ModelError> {
    let selected = selected_providers(config, all_routes)?;
    let audio = all_routes || config.routing.speech.provider() != "disabled";
    let mut endpoints = BTreeSet::new();
    let mut dexter = all_routes;
    let mut vlx = all_routes;
    for (_, provider) in &selected {
        let profile = provider.legacy_profile();
        let key = profile.credential_env();
        let fix = key
            .map(key_fix)
            .unwrap_or_else(|| "Check provider credentials".into());
        let label = provider
            .credential_name
            .as_ref()
            .map(KeyRef::as_str)
            .or(key)
            .map(CheckText::from)
            .unwrap_or_else(|| DoctorCheckCredentials.into());
        match store.resolve(provider) {
            Ok((Some(_), _)) => report.check(label, true, DoctorDetailPresent, ""),
            Ok((None, _)) => {}
            Err(ModelError::MissingEnv { .. }) => {
                report.check(label, false, DoctorDetailMissing, fix)
            }
            Err(_) => report.check(
                label,
                false,
                CheckText::translated("credentials file unavailable", DoctorDetailUnavailable),
                "Check credentials file ownership and permissions",
            ),
        }
        if matches!(
            profile.adapter.as_str(),
            "disabled" | "os" | "direct" | "passthrough"
        ) {
            continue;
        }
        let Ok(url) = profile.probe_url() else {
            report.check(
                DoctorCheckEndpoint,
                false,
                DoctorDetailMissing,
                "Configure the provider endpoint",
            );
            continue;
        };
        if local(&url) {
            dexter |= profile.adapter == "vla-msgpack";
            vlx |= matches!(provider.kind.as_str(), "vlx" | "os_then_vlx");
        }
        // Public probes intentionally exclude model query parameters.
        let mut url = url;
        url.set_query(None);
        endpoints.insert(url);
    }
    #[cfg(target_os = "linux")]
    if audio {
        for program in ["arecord", "aplay"] {
            report.check(
                program,
                executable(Command::new(program).arg("--version")).await,
                "voice audio tool",
                "sudo apt-get install alsa-utils",
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = audio;
    if dexter {
        worker(
            report,
            "dexter",
            13,
            "torch transformers lerobot dexter_server vla_protocol msgpack websockets PIL",
        )
        .await;
    }
    if vlx {
        worker(
            report,
            "vlx",
            12,
            "torch transformers fla fastapi uvicorn PIL",
        )
        .await;
    }
    if dexter || vlx {
        report.check(
            "nvidia-smi",
            executable(Command::new("nvidia-smi").arg("-L")).await,
            "CUDA workers",
            "Check local worker GPU drivers",
        );
    }
    let probes = endpoints.into_iter().map(|url| async move {
        let result = probe(&url).await;
        (url.origin().ascii_serialization(), result)
    });
    for (origin, result) in futures::future::join_all(probes).await {
        match result {
            Ok(()) => report.check(origin, true, DoctorDetailConnected, ""),
            // Public probes intentionally send zero credentials; an HTTP/WS 401 or 403
            // proves DNS + TCP + TLS + API gateway reachability (credentials themselves
            // are checked above via `store.resolve`).
            Err(ProbeFailure::Status(code @ (401 | 403))) => report.check(
                origin,
                true,
                format!("reachable (HTTP {code}; auth required on public probe)"),
                "",
            ),
            Err(ProbeFailure::WebSocketStatus(code @ (401 | 403))) => report.check(
                origin,
                true,
                format!("reachable (WS HTTP {code}; auth required on public probe)"),
                "",
            ),
            Err(error) => report.check(
                origin,
                false,
                probe_detail(&error),
                "Check the configured provider endpoint and network",
            ),
        }
    }
    Ok(())
}

fn desktop_error_fix(message: &str) -> &'static str {
    if message.contains("GNOME XWayland") || message.contains("--session wayland") {
        "use an X11 session for full desktop control"
    } else {
        DISPLAY_FIX
    }
}

pub async fn run_with_options(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), Error> {
    config.validate()?;
    let locale = hud.locale;
    let mut report = Report::default();
    let request = CaptureRequest {
        monitor_id: config.control.monitor_id.clone(),
        ..Default::default()
    };
    if let Err(e) = display(&mut report, hud, request).await {
        let message = e.to_string();
        let fix = desktop_error_fix(&message);
        report.check(DoctorCheckDesktop, false, message, fix);
    }
    models(&mut report, config, store, all_routes).await?;
    // Recording is optional. Its availability never changes the route verdict.
    let detail = match recording::platform_backend().probe(&config.recording) {
        Ok(encoder) => CheckText::translated(&encoder, DoctorDetailAvailable).with_context(encoder),
        Err(error) => match error.code {
            RecordingErrorCode::NoFfmpeg => RecNoFfmpeg.into(),
            RecordingErrorCode::CleanUnsupported => RecCleanUnsupported.into(),
            RecordingErrorCode::PermissionDenied => TuiPermissionDenied.into(),
            _ => CheckText::translated(error.detail, DoctorDetailUnavailable),
        },
    };
    report.check(DoctorCheckRecording, true, detail, "");
    report.print(json, locale)?;
    Ok(())
}

pub async fn run(
    config: &AppConfig,
    all_routes: bool,
    auth: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), Error> {
    let path = deskdive::config::default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("env");
    let all_routes =
        all_routes || std::env::var("DESKDIVE_DOCTOR_ALL_ROUTES").as_deref() == Ok("1");
    let store = EnvFileStore::new(path);
    if auth {
        let selected = selected_providers(config, all_routes)?;
        let mut report = Report::default();
        for (name, provider) in selected {
            if !matches!(
                provider.legacy_profile().adapter.as_str(),
                "gemini-live" | "qwen-omni-realtime" | "openai-realtime"
            ) {
                continue;
            }
            let ok = timeout(
                PROBE_TIMEOUT,
                deskdive::models::routing::authenticate_realtime(&provider, &store),
            )
            .await
            .unwrap_or(false);
            report.check(
                CheckText::translated("realtime_auth", DoctorCheckRealtimeAuth),
                ok,
                if ok {
                    CheckText::translated(format!("{name} authenticated"), CheckPassed)
                        .with_context(name)
                } else {
                    CheckText::translated(format!("{name} handshake failed"), CheckAuthFailed)
                        .with_arg("{name}", name)
                },
                "Check the realtime model, endpoint and API key",
            );
        }
        if report.0.is_empty() {
            report.check(
                CheckText::translated("realtime_auth", DoctorCheckRealtimeAuth),
                false,
                CheckText::translated("No realtime route selected", DoctorDetailMissing),
                "Select a realtime provider",
            );
        }
        report.print(json, hud.locale)?;
        return Ok(());
    }
    run_with_options(config, &store, all_routes, json, hud).await
}

#[cfg(test)]
mod tests {
    use super::{DISPLAY_FIX, Report, desktop_error_fix, models};
    use deskdive::{
        config::{AppConfig, CredentialsStore, ProviderConfig, SecretSource, SecretValue},
        models::ModelError,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    struct PresentStore;

    impl CredentialsStore for PresentStore {
        fn resolve(
            &self,
            _provider: &ProviderConfig,
        ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
            Ok((
                Some(SecretValue::new("sk-test-valid")),
                SecretSource::EnvVar,
            ))
        }

        fn store(&self, _: &str, _: &SecretValue) -> Result<(), ModelError> {
            unreachable!()
        }

        fn remove(&self, _: &str) -> Result<(), ModelError> {
            unreachable!()
        }
    }

    #[test]
    fn gnome_masked_root_error_avoids_xvfb_suggestion() {
        let masked = desktop_error_fix("GNOME XWayland returned a blank desktop.");
        assert!(!masked.contains("xvfb-run"));
        assert!(masked.contains("X11"));
        assert_eq!(desktop_error_fix("display vanished"), DISPLAY_FIX);
    }

    #[tokio::test]
    async fn public_probe_401_from_auth_gated_deepseek_endpoint_reports_reachable_while_503_fails() {
        for (status_line, expect_ok) in [
            ("401 Unauthorized", true),
            ("503 Service Unavailable", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let serve = async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                assert!(
                    !req.contains("authorization:"),
                    "public doctor probe must not transmit credentials"
                );
                sock.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            };

            let config = AppConfig::from_toml_str(&format!(
                r#"
                [routing]
                brain = "deepseek"
                [providers.deepseek]
                kind = "deepseek-chat"
                endpoint = "http://{addr}"
                model = "deepseek-chat"
            "#
            ))
            .unwrap();

            let mut report = Report::default();
            let (res, ()) = tokio::join!(
                models(&mut report, &config, &PresentStore, false),
                serve
            );
            res.unwrap();

            let origin = format!("http://{addr}");
            let endpoint_check = report
                .0
                .iter()
                .find(|c| c.name.english == origin)
                .unwrap_or_else(|| panic!("missing endpoint check for {origin}"));
            assert_eq!(
                endpoint_check.ok, expect_ok,
                "status {status_line} detail={}",
                endpoint_check.detail.english
            );
            if expect_ok {
                assert!(endpoint_check.detail.english.contains("401"));
                assert!(endpoint_check.fix.is_none());
            } else {
                assert!(endpoint_check.fix.is_some());
            }
        }
    }
}
