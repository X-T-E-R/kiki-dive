//! Public checks send no credentials. Only --auth opens authenticated realtime sessions.
//!
//! Ported from `donors/DeskDive/src/doctor.rs` for the single-binary crate.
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
        let fix_str = fix.into();
        self.0.push(Check {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: (!fix_str.trim().is_empty()).then_some(fix_str),
        });
    }

    fn print(&self, json: bool, locale: Locale) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            let mut next = Vec::new();
            let has_failures = self.0.iter().any(|c| !c.ok);
            for fix in self
                .0
                .iter()
                .filter(|c| !c.ok)
                .filter_map(|c| c.fix.as_deref())
            {
                if !next.contains(&fix) {
                    next.push(fix);
                }
            }
            let status = if !has_failures { "ok" } else { "issues" };
            if next.is_empty() {
                next.push("kikidive run");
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

fn is_placeholder_skydive_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        lower == "relay.example.invalid" || lower.ends_with(".invalid")
    })
}

async fn probe_skydive_route_checks(
    report: &mut Report,
    endpoint_check_name: &str,
    route_check_name: &str,
    route_label: &str,
    resolved_endpoint: &str,
    key_env: &str,
) {
    let cred_present = crate::skydive_cli::skydive_credential_with_env(Some(key_env)).is_ok();
    let validated = crate::skydive_cli::validate_skydive_endpoint(resolved_endpoint);
    let parsed_url = validated.as_ref().ok().and_then(|u| Url::parse(u).ok());
    let endpoint_ready = match (&validated, &parsed_url) {
        (Ok(normalized), Some(url)) if !is_placeholder_skydive_host(url) => {
            report.check(
                endpoint_check_name,
                true,
                format!("{normalized} ({route_label})"),
                "",
            );
            Some(normalized.clone())
        }
        (Ok(_), Some(_)) => {
            report.check(
                endpoint_check_name,
                false,
                format!("placeholder endpoint ({resolved_endpoint}, {route_label})"),
                "Configure [ui.skydive_gateway].base_url in config.toml with your SkyDive gateway URL",
            );
            None
        }
        _ => {
            report.check(
                endpoint_check_name,
                false,
                format!("invalid SkyDive endpoint ({resolved_endpoint}, {route_label})"),
                "Configure a valid https:// [ui.skydive_gateway].base_url in config.toml",
            );
            None
        }
    };

    report.check(
        format!("skydive_credentials ({key_env}, {route_label})"),
        cred_present,
        if cred_present {
            DoctorDetailPresent
        } else {
            DoctorDetailMissing
        },
        key_fix(key_env),
    );

    if let Some(base_url) = endpoint_ready {
        use cua_brain::skydive::cpr_http::{SkydiveRouteProbe, probe_skydive_signaling_route};
        match probe_skydive_signaling_route(&base_url).await {
            SkydiveRouteProbe::ReachableAuthRequired { url, status } => {
                report.check(
                    route_check_name,
                    true,
                    format!(
                        "POST {url} reachable ({route_label}; HTTP {status}; auth/payload required on unauthenticated probe)"
                    ),
                    "",
                );
            }
            SkydiveRouteProbe::MethodNotAllowed { url, status, allow } => {
                let allow_str = allow
                    .as_deref()
                    .map(|a| format!(" (allow={a})"))
                    .unwrap_or_default();
                report.check(
                    route_check_name,
                    false,
                    format!(
                        "POST {url} returned HTTP {status}{allow_str} ({route_label}); route mismatch (does not accept SkyDive POST /realtime/sd)"
                    ),
                    "Verify SkyDive endpoint URL points to the API prefix that accepts POST /realtime/sd",
                );
            }
            SkydiveRouteProbe::HtmlResponse {
                url,
                status,
                content_type,
            } => {
                let ct = content_type
                    .as_deref()
                    .map(|v| format!(", {v}"))
                    .unwrap_or_default();
                report.check(
                    route_check_name,
                    false,
                    format!(
                        "POST {url} returned HTML (HTTP {status}{ct}, {route_label}); route mismatch (points to a web page instead of the SkyDive API)"
                    ),
                    "Set SkyDive endpoint URL to the API gateway origin/prefix, not a web UI",
                );
            }
            SkydiveRouteProbe::NotFound { url, status } => {
                report.check(
                    route_check_name,
                    false,
                    format!(
                        "POST {url} returned HTTP {status} ({route_label}); /realtime/sd route not found"
                    ),
                    "Check SkyDive endpoint path prefix",
                );
            }
            SkydiveRouteProbe::UnexpectedStatus { url, status, allow } => {
                let allow_str = allow
                    .as_deref()
                    .map(|a| format!(" (allow={a})"))
                    .unwrap_or_default();
                report.check(
                    route_check_name,
                    false,
                    format!("POST {url} returned unexpected HTTP {status}{allow_str} ({route_label})"),
                    "Check SkyDive endpoint health and URL",
                );
            }
            SkydiveRouteProbe::NetworkError { url, message } => {
                report.check(
                    route_check_name,
                    false,
                    format!("POST {url} unreachable ({route_label}): {message}"),
                    "Check network connectivity, proxy, and SkyDive endpoint URL",
                );
            }
        }
    }
}

pub(crate) async fn check_skydive_gateway(
    report: &mut Report,
    config: &AppConfig,
    all_routes: bool,
) {
    let default_is_skydive =
        config.control.default_engine == Some(deskdive::config::DefaultEngine::Skydive);
    let gateway_configured = !config.ui.skydive_gateway.base_url.trim().is_empty();
    let active_method = config.skydive.access_method;
    let (active_endpoint, active_key_env) =
        crate::skydive_cli::resolve_skydive_endpoint_and_key_env(config, None);
    let active_cred_present =
        crate::skydive_cli::skydive_credential_with_env(Some(&active_key_env)).is_ok();
    let should_check = default_is_skydive
        || active_cred_present
        || all_routes
        || (active_method == deskdive::config::SkydiveAccessMethod::Relay
            && config.ui.skydive_gateway.enabled
            && gateway_configured);
    if !should_check {
        return;
    }

    let active_label = match active_method {
        deskdive::config::SkydiveAccessMethod::LocalOauth => "direct",
        deskdive::config::SkydiveAccessMethod::Relay => "relay",
    };
    probe_skydive_route_checks(
        report,
        "skydive_endpoint",
        "skydive_gateway_route",
        active_label,
        &active_endpoint,
        &active_key_env,
    )
    .await;

    // When `--all-routes` is requested, also inspect the inactive route under its own
    // distinct check names so it never overrides or misdiagnoses the active route.
    if all_routes {
        match active_method {
            deskdive::config::SkydiveAccessMethod::LocalOauth if gateway_configured => {
                let mut relay_cfg = config.clone();
                relay_cfg.skydive.access_method = deskdive::config::SkydiveAccessMethod::Relay;
                let (relay_endpoint, relay_key_env) =
                    crate::skydive_cli::resolve_skydive_endpoint_and_key_env(&relay_cfg, None);
                probe_skydive_route_checks(
                    report,
                    "skydive_relay_endpoint",
                    "skydive_relay_route",
                    "relay (inactive)",
                    &relay_endpoint,
                    &relay_key_env,
                )
                .await;
            }
            deskdive::config::SkydiveAccessMethod::Relay => {
                let mut direct_cfg = config.clone();
                direct_cfg.skydive.access_method =
                    deskdive::config::SkydiveAccessMethod::LocalOauth;
                let (direct_endpoint, direct_key_env) =
                    crate::skydive_cli::resolve_skydive_endpoint_and_key_env(&direct_cfg, None);
                probe_skydive_route_checks(
                    report,
                    "skydive_direct_endpoint",
                    "skydive_direct_route",
                    "direct (inactive)",
                    &direct_endpoint,
                    &direct_key_env,
                )
                .await;
            }
            _ => {}
        }
    }
}

pub(crate) async fn check_active_daemon_host(report: &mut Report, ipc_endpoint: &std::path::Path) {
    use deskdive::daemon::DaemonIpc as _;
    let client = deskdive::daemon::LocalIpcClient::new(ipc_endpoint.to_path_buf())
        .with_timeout(Duration::from_secs(2));
    match client.request(deskdive::daemon::IpcRequest::Status).await {
        Ok(deskdive::daemon::IpcResponse::Status(status)) => {
            let host_kind = status.host_kind.as_deref().unwrap_or("unknown");
            let pid = status
                .instance
                .as_ref()
                .map(|i| i.pid.to_string())
                .unwrap_or_else(|| "?".to_owned());
            let version = status.build_version.as_deref().unwrap_or("unknown");
            let exe = status.host_exe.as_deref().unwrap_or("unknown");
            let op_vers = if status.operator_versions.is_empty() {
                status
                    .operator_version
                    .map(|v| format!("[{v}]"))
                    .unwrap_or_else(|| "none".to_owned())
            } else {
                format!("{:?}", status.operator_versions)
            };
            let device_ipc = status
                .device_ipc_endpoint
                .as_deref()
                .unwrap_or("unmounted");
            let device_handshake_state = if let Some(dev_ep) = status
                .device_ipc_endpoint
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let dev_client = cua_devices::DeviceIpcClient::new(std::path::PathBuf::from(dev_ep))
                    .with_timeout(Duration::from_secs(2));
                match dev_client.handshake("kikidive-doctor", Vec::new()).await {
                    Ok(_) => "ready".to_owned(),
                    Err(err) => format!("handshake_failed({err})"),
                }
            } else {
                "unmounted".to_owned()
            };
            let config_path = status.config_path.as_deref().unwrap_or("unknown");
            let ready = device_handshake_state == "ready" || device_ipc == "unmounted";
            report.check(
                "resident_daemon",
                ready,
                format!(
                    "ready (host_kind={host_kind}, pid={pid}, version={version}, operator_versions={op_vers}, device_ipc={device_ipc}, device_handshake={device_handshake_state}, config={config_path}, exe={exe})"
                ),
                if ready {
                    ""
                } else {
                    "Restart the resident Kiki Dive daemon with `kikidive daemon stop --json` followed by `kikidive daemon start --json`"
                },
            );
        }
        Ok(deskdive::daemon::IpcResponse::Error { code, message }) => {
            report.check(
                "resident_daemon",
                false,
                format!(
                    "protocol_mismatch on {} ({code}): {message}",
                    ipc_endpoint.display()
                ),
                "Upgrade and restart the resident Kiki Dive daemon so CLI and host share the same protocol",
            );
        }
        Ok(other) => {
            report.check(
                "resident_daemon",
                false,
                format!(
                    "protocol_mismatch on {}: unexpected response {other:?}",
                    ipc_endpoint.display()
                ),
                "Restart the resident Kiki Dive daemon or desktop app",
            );
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            report.check(
                "resident_daemon",
                true,
                format!("not_started on {} ({err})", ipc_endpoint.display()),
                "Start with `kikidive daemon start --json` or launch Kiki Dive desktop app when needed",
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            report.check(
                "resident_daemon",
                false,
                format!("timeout probing {} ({err})", ipc_endpoint.display()),
                "Inspect or restart the stalled Kiki Dive daemon with `kikidive daemon stop --json` followed by `kikidive daemon start --json`",
            );
        }
        Err(err) => {
            report.check(
                "resident_daemon",
                false,
                format!("protocol_or_ipc_error on {} ({err})", ipc_endpoint.display()),
                "Check resident Kiki Dive daemon logs or restart with `kikidive daemon stop --json` followed by `kikidive daemon start --json`",
            );
        }
    }
}

pub(crate) async fn check_android_devices(
    report: &mut Report,
    config: &AppConfig,
    all_routes: bool,
) {
    let android_enabled =
        crate::tool_wiring::engine_permission(&config.tools, "skydive", "android_device")
            || crate::tool_wiring::engine_permission(&config.tools, "byok", "android_device")
            || crate::tool_wiring::engine_permission(&config.tools, "chat", "android_device");
    if !android_enabled && !all_routes {
        return;
    }

    let adb_found = cua_devices_android::adb::AndroidAdbClient::discover(
        &cua_devices_android::adb::AdbDiscoveryOptions::default(),
    );
    match &adb_found {
        Some((_, res)) => {
            report.check(
                "android_adb",
                true,
                format!("available ({})", res.path.display()),
                "",
            );
        }
        None => {
            report.check(
                "android_adb",
                false,
                "adb not found in PATH or Android SDK",
                "Install Android Platform-Tools (adb) and add it to PATH",
            );
        }
    }

    let scrcpy_res = timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(|| {
            cua_devices_android::scrcpy::assets::resolve_scrcpy_v4_asset(
                &cua_devices_android::scrcpy::assets::ScrcpyAssetDiscoveryOptions::default(),
            )
        }),
    )
    .await;
    match scrcpy_res {
        Ok(Ok(Ok(resolved))) => {
            let ver = match resolved.version.patch {
                Some(patch) => format!(
                    "{}.{}.{}",
                    resolved.version.major, resolved.version.minor, patch
                ),
                None => format!("{}.{}", resolved.version.major, resolved.version.minor),
            };
            report.check(
                "android_scrcpy",
                true,
                format!("scrcpy {ver} ({})", resolved.path.display()),
                "",
            );
        }
        Ok(Ok(Err(err))) => {
            report.check(
                "android_scrcpy",
                false,
                format!("scrcpy-server v4.0 asset unavailable: {err}"),
                "Install Kiki Dive release bundle (with assets/scrcpy-server-v4.0.jar) or set KIKI_SCRCPY_SERVER",
            );
        }
        Ok(Err(join_err)) => {
            report.check(
                "android_scrcpy",
                false,
                format!("scrcpy asset probe task failed: {join_err}"),
                "Verify scrcpy-server v4.0 asset or set KIKI_SCRCPY_SERVER",
            );
        }
        Err(_) => {
            report.check(
                "android_scrcpy",
                false,
                "scrcpy asset probe timed out",
                "Verify scrcpy installation in PATH",
            );
        }
    }

    if let Some((adb, _)) = adb_found {
        let dev_cancel = tokio_util::sync::CancellationToken::new();
        let dev_res = timeout(
            Duration::from_secs(2),
            adb.discover_canonical_devices(dev_cancel.clone()),
        )
        .await;
        dev_cancel.cancel();
        match dev_res {
            Ok(Ok(devices)) => {
                let online: Vec<_> = devices.into_iter().filter(|d| d.is_online()).collect();
                if online.is_empty() {
                    report.check(
                        "android_phones",
                        true,
                        "0 online Android devices (connect via USB or `adb connect`)",
                        "",
                    );
                } else {
                    let summary = online
                        .iter()
                        .map(|d| match d.model.as_deref() {
                            Some(model) if !model.trim().is_empty() => {
                                format!("{} ({model})", d.target_key)
                            }
                            _ => d.target_key.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    report.check(
                        "android_phones",
                        true,
                        format!("{} online: {summary}", online.len()),
                        "",
                    );
                }
            }
            Ok(Err(err)) => {
                report.check(
                    "android_phones",
                    false,
                    format!("ADB device enumeration failed: {err}"),
                    "Run `adb devices` to inspect ADB server health",
                );
            }
            Err(_) => {
                report.check(
                    "android_phones",
                    false,
                    "ADB device enumeration timed out",
                    "Run `adb devices` to inspect a stalled ADB server",
                );
            }
        }
    }
}

pub async fn run_with_options(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), Error> {
    run_with_options_ext(config, store, all_routes, false, json, hud, None).await
}

pub async fn run_with_options_ext(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    no_hud: bool,
    json: bool,
    hud: overlay::HudOptions,
    ipc_endpoint: Option<&std::path::Path>,
) -> Result<(), Error> {
    config.validate()?;
    let locale = hud.locale;
    let mut report = Report::default();
    if no_hud {
        report.check(
            DoctorCheckDesktop,
            true,
            "HUD overlay skipped (--no-hud windowless diagnostic mode)",
            "",
        );
    } else {
        let request = CaptureRequest {
            monitor_id: config.control.monitor_id.clone(),
            ..Default::default()
        };
        if let Err(e) = display(&mut report, hud, request).await {
            let message = e.to_string();
            let fix = desktop_error_fix(&message);
            report.check(DoctorCheckDesktop, false, message, fix);
        }
    }
    models(&mut report, config, store, all_routes).await?;
    check_skydive_gateway(&mut report, config, all_routes).await;
    check_android_devices(&mut report, config, all_routes).await;
    if let Some(ep) = ipc_endpoint {
        check_active_daemon_host(&mut report, ep).await;
    }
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
    run_with_endpoint(config, all_routes, auth, false, json, hud, None).await
}

pub async fn run_with_endpoint(
    config: &AppConfig,
    all_routes: bool,
    auth: bool,
    no_hud: bool,
    json: bool,
    hud: overlay::HudOptions,
    ipc_endpoint: Option<&std::path::Path>,
) -> Result<(), Error> {
    let config_dir = deskdive::config::default_config_dir()
        .ok_or("Home directory unavailable")?;
    let all_routes =
        all_routes || std::env::var("DESKDIVE_DOCTOR_ALL_ROUTES").as_deref() == Ok("1");
    let store = EnvFileStore::for_config_dir(&config_dir);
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
    run_with_options_ext(config, &store, all_routes, no_hud, json, hud, ipc_endpoint).await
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

    #[tokio::test]
    async fn doctor_skydive_gateway_flags_placeholder_405_html_and_accepts_401() {
        use super::check_skydive_gateway;

        // 1. Placeholder endpoint fails when default_engine = "skydive" with relay access_method
        let placeholder_cfg = AppConfig::from_toml_str(
            r#"
            [control]
            default_engine = "skydive"
            [skydive]
            access_method = "relay"
            "#,
        )
        .unwrap();
        let mut placeholder_report = Report::default();
        check_skydive_gateway(&mut placeholder_report, &placeholder_cfg, false).await;
        let ep = placeholder_report
            .0
            .iter()
            .find(|c| c.name.english == "skydive_endpoint")
            .expect("skydive_endpoint check");
        assert!(!ep.ok, "placeholder relay.example.invalid must fail");
        assert!(ep.detail.english.contains("relay.example.invalid"));

        // 2. Live loopback gateway responses: 405 Allow: GET,HEAD (fail), 200 HTML (fail), 401 JSON (ok)
        for (raw_resp, expect_ok, expected_substr) in [
            (
                "HTTP/1.1 405 Method Not Allowed\r\nAllow: GET,HEAD\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                false,
                "allow=GET,HEAD",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 27\r\nConnection: close\r\n\r\n<!DOCTYPE html><html></html>",
                false,
                "HTML",
            ),
            (
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                true,
                "HTTP 401",
            ),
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
                    "doctor SkyDive route probe must not send Authorization header"
                );
                sock.write_all(raw_resp.as_bytes()).await.unwrap();
            };
            let cfg = AppConfig::from_toml_str(&format!(
                r#"
                [skydive]
                access_method = "relay"
                [ui.skydive_gateway]
                enabled = true
                base_url = "http://{addr}"
                "#
            ))
            .unwrap();
            let mut report = Report::default();
            let ((), ()) = tokio::join!(check_skydive_gateway(&mut report, &cfg, false), serve);
            let route = report
                .0
                .iter()
                .find(|c| c.name.english == "skydive_gateway_route")
                .expect("skydive_gateway_route check");
            assert_eq!(
                route.ok, expect_ok,
                "expected ok={expect_ok}, detail={}",
                route.detail.english
            );
            assert!(
                route.detail.english.contains(expected_substr),
                "expected '{}' in '{}'",
                expected_substr,
                route.detail.english
            );
        }
    }

    #[tokio::test]
    async fn doctor_android_checks_run_when_skydive_android_device_enabled() {
        use super::check_android_devices;

        let enabled_cfg = AppConfig::from_toml_str(
            r#"
            [tools.permissions.skydive]
            android_device = true
            "#,
        )
        .unwrap();
        let mut report = Report::default();
        check_android_devices(&mut report, &enabled_cfg, false).await;
        assert!(
            report.0.iter().any(|c| c.name.english == "android_adb"),
            "android_adb check must be emitted when android_device = true"
        );
        assert!(
            report.0.iter().any(|c| c.name.english == "android_scrcpy"),
            "android_scrcpy check must be emitted when android_device = true"
        );

        let disabled_cfg = AppConfig::from_toml_str(
            r#"
            [tools.permissions.skydive]
            android_device = false
            "#,
        )
        .unwrap();
        let mut disabled_report = Report::default();
        check_android_devices(&mut disabled_report, &disabled_cfg, false).await;
        assert!(
            disabled_report.0.is_empty(),
            "android checks should not emit when android_device = false and all_routes = false"
        );
    }

    #[tokio::test]
    async fn doctor_honors_local_oauth_even_when_relay_gateway_url_saved_and_separates_all_routes() {
        use super::check_skydive_gateway;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();

        let direct_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let relay_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let dh = direct_hits.clone();
        let direct_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = direct_listener.accept().await.unwrap();
                dh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await;
            }
        });
        let rh = relay_hits.clone();
        let relay_srv = tokio::spawn(async move {
            let (mut sock, _) = relay_listener.accept().await.unwrap();
            rh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });

        struct EnvGuard(Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var(crate::skydive_cli::SKYDIVE_DIRECT_ENDPOINT_ENV, v),
                        None => std::env::remove_var(crate::skydive_cli::SKYDIVE_DIRECT_ENDPOINT_ENV),
                    }
                }
            }
        }
        let _direct_env = EnvGuard(std::env::var(crate::skydive_cli::SKYDIVE_DIRECT_ENDPOINT_ENV).ok());
        unsafe {
            std::env::set_var(
                crate::skydive_cli::SKYDIVE_DIRECT_ENDPOINT_ENV,
                format!("http://{direct_addr}"),
            );
        }

        let cfg = AppConfig::from_toml_str(&format!(
            r#"
            [control]
            default_engine = "skydive"
            [skydive]
            access_method = "local_oauth"
            [ui.skydive_gateway]
            enabled = true
            base_url = "http://{relay_addr}"
            "#
        ))
        .unwrap();

        // 1. Without --all-routes: LocalOauth MUST probe direct endpoint ONLY (0 hits to saved relay!)
        let mut active_only = Report::default();
        check_skydive_gateway(&mut active_only, &cfg, false).await;
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(relay_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let active_route = active_only
            .0
            .iter()
            .find(|c| c.name.english == "skydive_gateway_route")
            .expect("active direct route check");
        assert!(active_route.ok, "direct route should be ok: {}", active_route.detail.english);
        assert!(active_route.detail.english.contains("direct"));
        assert!(
            active_only.0.iter().all(|c| c.name.english != "skydive_relay_route"),
            "inactive relay route must not appear without --all-routes"
        );

        // 2. With --all-routes: active direct stays ok, inactive relay reported under distinct skydive_relay_route
        let mut both = Report::default();
        check_skydive_gateway(&mut both, &cfg, true).await;
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(relay_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        let direct_chk = both
            .0
            .iter()
            .find(|c| c.name.english == "skydive_gateway_route")
            .expect("active direct route");
        assert!(direct_chk.ok);
        let relay_chk = both
            .0
            .iter()
            .find(|c| c.name.english == "skydive_relay_route")
            .expect("inactive relay route");
        assert!(!relay_chk.ok);
        assert!(relay_chk.detail.english.contains("405"));

        direct_srv.await.unwrap();
        relay_srv.await.unwrap();
    }

    #[tokio::test]
    async fn doctor_active_daemon_host_reads_live_identity_and_no_hud_skips_overlay() {
        use super::check_active_daemon_host;
        use deskdive::daemon::HostIdentityInfo;
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("deskdive.toml");
        let pipe = std::path::PathBuf::from(format!(
            r"\\.\pipe\kikidive-doctor-ux08-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let desktop: Arc<dyn deskdive::desktop::DesktopBackend> = Arc::new(
            deskdive::desktop::FakeDesktop::with_monitors(vec![deskdive::desktop::MonitorInfo {
                id: "primary".into(),
                bounds: deskdive::desktop::Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        );
        let backends = crate::resident_daemon::Backends {
            overlay: Some(Arc::new(deskdive::overlay::NoopOverlay::new())),
            desktop: Some(desktop),
            ..Default::default()
        };
        let (server, _devices) = crate::resident_daemon::launch_resident_daemon_with_device_runtime(
            AppConfig::default(),
            deskdive::overlay::HudOptions::default(),
            Some(tmp.path().to_path_buf()),
            cfg_path,
            true,
            true,
            backends,
        )
        .await
        .expect("launch headless daemon");
        server.set_host_identity(HostIdentityInfo {
            host_kind: "desktop_gui".into(),
            host_exe: Some(r"C:\Program Files\KikiDive\kiki-dive.exe".into()),
            build_version: Some("0.6.0".into()),
        });
        let handle = deskdive::daemon::spawn_ipc_server(pipe.clone(), server.clone())
            .expect("spawn test daemon ipc");

        let mut report = Report::default();
        check_active_daemon_host(&mut report, &pipe).await;
        server.cancellation_token().cancel();
        let _ = handle.await;

        let daemon_chk = report
            .0
            .iter()
            .find(|c| c.name.english == "resident_daemon")
            .expect("resident_daemon check");
        assert!(daemon_chk.ok, "detail={}", daemon_chk.detail.english);
        assert!(daemon_chk.detail.english.contains("host_kind=desktop_gui"));
        assert!(daemon_chk.detail.english.contains("version=0.6.0"));
        assert!(daemon_chk.detail.english.contains("kiki-dive.exe"));
    }

    #[tokio::test]
    async fn probes_attempt_once_and_classify_http_ws_tls_and_tcp_errors() {
        use super::{ProbeFailure::*, probe};
        use std::time::Duration;
        use url::Url;

        for (scheme, expected) in [
            ("http", Status(503)),
            ("ws", WebSocketStatus(503)),
            ("https", Tls),
            ("wss", Tls),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!(
                "{scheme}://{}/service",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let size = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..size]).to_ascii_lowercase();
                assert!(!request.contains("authorization:"));
                socket
                    .write_all(
                        b"HTTP/1.1 503 private-sentinel\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(probe(&url), serve);
            assert_eq!(result.unwrap_err(), expected, "{scheme}");
            assert!(
                tokio::time::timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            drop(listener);
            assert_eq!(probe(&url).await, Err(Tcp));
        }
    }

    #[tokio::test]
    async fn doctor_checks_each_distinct_resolved_model_for_a_shared_provider() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Store(Mutex<Vec<String>>);
        impl CredentialsStore for Store {
            fn resolve(
                &self,
                provider: &ProviderConfig,
            ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
                self.0.lock().unwrap().push(provider.model.clone().unwrap());
                Ok((None, SecretSource::Keyless))
            }
            fn store(&self, _: &str, _: &SecretValue) -> Result<(), ModelError> {
                unreachable!()
            }
            fn remove(&self, _: &str) -> Result<(), ModelError> {
                unreachable!()
            }
        }
        let config = AppConfig::from_toml_str(
            r#"
            [routing]
            brain = "shared"
            decide = {provider="shared", model="risk"}
            verify = {provider="shared", model="base"}
            [providers.shared]
            kind = "openai-compat"
            endpoint = "http://127.0.0.1:1"
            model = "base"
        "#,
        )
        .unwrap();
        let store = Store::default();
        models(&mut Report::default(), &config, &store, false)
            .await
            .unwrap();
        let mut checked = store.0.into_inner().unwrap();
        checked.sort();
        assert_eq!(checked, ["base", "risk"]);
    }

    #[tokio::test]
    async fn doctor_accepts_successful_http_and_websocket_handshakes() {
        use super::{ProbeFailure, probe};
        use url::Url;

        for scheme in ["http", "ws"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url =
                Url::parse(&format!("{scheme}://{}/ws", listener.local_addr().unwrap())).unwrap();
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                if scheme == "ws" {
                    tokio_tungstenite::accept_async(socket).await.unwrap();
                } else {
                    let mut buf = [0; 1024];
                    assert!(socket.read(&mut buf).await.unwrap() > 0);
                    socket
                        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .await
                        .unwrap();
                }
            };
            let (result, ()) = tokio::join!(probe(&url), serve);
            result.unwrap();
        }
        let url = Url::parse("http://user:secret@localhost:80/private?token=sentinel").unwrap();
        assert_eq!(probe(&url).await, Err(ProbeFailure::Endpoint));
        // A DNS label longer than 63 bytes cannot be resolved.
        let url = Url::parse(&format!("http://{}.invalid/", "a".repeat(64))).unwrap();
        assert_eq!(probe(&url).await, Err(ProbeFailure::Dns));
    }

    #[tokio::test]
    async fn public_probes_recognize_post_only_routes_and_healthz_without_inference() {
        use super::probe;
        use std::time::Duration;
        use url::Url;

        for health in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!(
                "http://{}/v1/decider",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let serve = async {
                let mut paths = vec!["/v1/decider"];
                if health {
                    paths.extend(["/v1/models", "/healthz"]);
                }
                for path in paths {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut buf = [0; 2048];
                    let n = socket.read(&mut buf).await.unwrap();
                    let request = String::from_utf8_lossy(&buf[..n]);
                    assert!(request.starts_with(&format!("GET {path} ")), "{request}");
                    assert!(!request.to_ascii_lowercase().contains("authorization:"));
                    let status = match (health, path) {
                        (true, "/healthz") => "200 OK",
                        (true, _) => "404 Not Found",
                        (false, _) => "405 Method Not Allowed\r\nAllow: POST",
                    };
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(probe(&url), serve)
            })
            .await
            .unwrap();
            result.unwrap();
        }
    }

    #[tokio::test]
    async fn public_probes_fall_back_to_sibling_models_without_inference() {
        use super::probe;
        use std::time::Duration;
        use url::Url;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/inference/go/openai/v1/chat/completions",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let serve = async {
            for (path, status) in [
                ("/inference/go/openai/v1/chat/completions", "404 Not Found"),
                ("/inference/go/openai/v1/models", "200 OK"),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                assert!(request.starts_with(&format!("GET {path} ")), "{request}");
                assert!(!request.to_ascii_lowercase().contains("authorization:"));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(probe(&url), serve)
        })
        .await
        .unwrap();
        result.unwrap();
    }
}
