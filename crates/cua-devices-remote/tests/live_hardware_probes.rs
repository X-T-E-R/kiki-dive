//! Live read-only hardware adjudication probes (Wave 1 reality_budget).
//!
//! All tests in this file are marked `#[ignore = "live remote hardware probe"]`
//! so default `cargo test` NEVER touches live SSH/PVE hosts, spawns live CLIs,
//! pops windows, or injects any input. Run explicitly with:
//!
//! ```text
//! cargo test -p cua-devices-remote --test live_hardware_probes -- --ignored --nocapture
//! ```
//!
//! Strictly read-only: ZERO keystrokes, mouse clicks, clipboard mutations, or
//! disconnect commands are sent to any remote or local device.

use std::process::Stdio;
use std::time::{Duration, Instant};

use cua_devices_remote::error::{RemoteDriverError, redact_diagnostic_text};
use cua_devices_remote::pve_qmp::{PveQmpBridge, check_pve_unicode_support};
use cua_devices_remote::rfb::client::{RfbAction, RfbActionBatch};
use cua_devices_remote::rfb::session::{
    PveGuestCapabilities, RfbSessionConfig, RfbSessionManager,
};
use cua_devices_remote::types::CanonicalRouteIdentity;
use cua_devices_remote::uu::cli::{discover_uuyc_cli, list_uuyc_devices};
use cua_devices_remote::v42::cli::{
    V42BinaryKind, V42GlobalOptions, discover_v42_binary, list_computers,
    parse_computer_list_json_with_context, probe_v42_cli,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use cua_devices_remote::CREATE_NO_WINDOW;

#[tokio::test]
#[ignore = "live remote hardware probe"]
async fn live_pve_xp_rfb_and_qmp_readonly_probe() {
    let ssh_host =
        std::env::var("KIKI_LIVE_PVE_SSH_HOST").unwrap_or_else(|_| "pve-lab".to_owned());
    let vmid = 103u64;
    let route = CanonicalRouteIdentity::PveVncProxy {
        ssh_host: ssh_host.clone(),
        vmid,
    };

    // 1. Read-only QMP status + QGA probe first.
    let qmp_start = Instant::now();
    let bridge = PveQmpBridge::with_real_transport();
    let status = bridge
        .probe_status(&ssh_host, vmid, true)
        .await
        .expect("PVE QMP status probe must succeed");
    let qmp_status_ms = qmp_start.elapsed().as_millis();

    let qga_start = Instant::now();
    let qga = bridge
        .qga_probe(&ssh_host, vmid)
        .await
        .expect("PVE QGA probe must return structured result");
    let qga_ms = qga_start.elapsed().as_millis();

    println!(
        "[LIVE PVE QMP] target=pve:{ssh_host}:{vmid} status={} running={} vm_name={:?} dims={:?}x{:?} vdagent_configured={} vdagent_connected={} qmp_status_ms={qmp_status_ms}",
        status.vm_status,
        status.running,
        status.vm_name,
        status.width,
        status.height,
        status.vdagent_configured,
        status.vdagent_connected
    );
    println!(
        "[LIVE PVE QGA] available={} socket_exists={} os_type={} os_version={:?} is_legacy_nt5={} qga_ms={qga_ms}",
        qga.available, qga.socket_exists, qga.os_type, qga.os_version, qga.is_legacy_nt5
    );

    assert!(
        status.running,
        "expected pve:{ssh_host}:{vmid} to be running for live RFB probe; got {:?}",
        status
    );

    // 2. Read-only pure-Rust RFB 3.8 handshake + initial framebuffer read over SSH + qm vncproxy.
    let mut cfg = RfbSessionConfig::default();
    cfg.connect_timeout = Duration::from_secs(15);
    cfg.banner_timeout = Duration::from_secs(15);
    cfg.initial_frame_timeout = Duration::from_secs(10);
    let mut mgr = RfbSessionManager::with_config(cfg);

    let rfb_start = Instant::now();
    let info = mgr
        .connect_pve(&ssh_host, vmid)
        .await
        .expect("pure-Rust RFB 3.8 handshake + initial frame on PVE XP must succeed");
    let rfb_handshake_and_frame_ms = rfb_start.elapsed().as_millis();

    let fb = mgr
        .framebuffer(&route)
        .await
        .expect("live framebuffer must exist");
    let non_black_pixels = fb
        .rgba
        .chunks_exact(4)
        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        .count();

    let unicode_verdict = check_pve_unicode_support(
        &route.target_id(),
        info.supports.extended_clipboard,
        status.vdagent_configured,
        status.vdagent_connected,
        qga.available,
    );

    // Also exercise the real production execution-path PVE Unicode gate (R4),
    // STRICTLY ONLY AFTER confirming the live VM has neither vdagent nor QGA so
    // this read-only probe can NEVER send a write to a guest that gained support.
    assert!(
        !status.vdagent_configured && !status.vdagent_connected && !qga.available,
        "live XP probe expects vdagent=false and qga=false before testing fail-closed rejection"
    );
    assert!(
        unicode_verdict.is_err(),
        "check_pve_unicode_support must reject when vdagent=false and qga=false"
    );
    mgr.set_pve_guest_capabilities(
        &route,
        PveGuestCapabilities {
            vdagent_configured: status.vdagent_configured,
            vdagent_connected: status.vdagent_connected,
            qga_available: qga.available,
            os_type: Some(qga.os_type.clone()),
            is_legacy_nt5: qga.is_legacy_nt5,
        },
    );
    let err = mgr
        .execute_actions(
            &route,
            &RfbActionBatch::new(vec![RfbAction::ClipboardSet {
                text: "测试".to_owned(),
            }]),
        )
        .await
        .expect_err("PVE execution path must fail-closed with UnicodeInputUnsupported before wire send");
    assert!(
        matches!(err, RemoteDriverError::UnicodeInputUnsupported { .. }),
        "expected UnicodeInputUnsupported from execute_actions, got {err:?}"
    );
    assert!(
        err.is_not_dispatched(),
        "Unicode gate rejection must happen strictly before wire send"
    );

    println!(
        "[LIVE PVE RFB] target={} desktop_name={:?} dims={}x{} rgba_bytes={} non_black_pixels={} frame_seq={} geometry_rev={} elapsed_ms={rfb_handshake_and_frame_ms}",
        info.target_id,
        info.desktop_name,
        info.width,
        info.height,
        fb.rgba.len(),
        non_black_pixels,
        info.frame_seq,
        info.geometry_rev
    );
    println!(
        "[LIVE PVE RFB EXTENSIONS] qemu_extended_key_event={} extended_clipboard={} unicode_clipboard={} extended_desktop_size={} continuous_updates={} extended_mouse_buttons={}",
        info.supports.qemu_extended_key_event,
        info.supports.extended_clipboard,
        info.supports.unicode_clipboard,
        info.supports.extended_desktop_size,
        info.supports.continuous_updates,
        info.supports.extended_mouse_buttons
    );
    println!("[LIVE PVE UNICODE GATE] verdict={unicode_verdict:?}");

    assert!(info.width > 0 && info.height > 0);
    assert_eq!(fb.rgba.len(), usize::from(info.width) * usize::from(info.height) * 4);
    assert!(
        info.frame_seq > 0,
        "expected at least one real framebuffer update from PVE XP"
    );
    assert!(
        non_black_pixels > 0,
        "expected non-black desktop pixels from running PVE XP VM"
    );

    // 3. Clean disconnect and verify in-memory ticket is scrubbed.
    mgr.disconnect(&route)
        .await
        .expect("clean disconnect must succeed");
    assert!(
        mgr.password_store().is_empty(),
        "PVE ticket must be cleared from memory on disconnect"
    );
}

#[tokio::test]
#[ignore = "live remote hardware probe"]
async fn live_local_v42_and_uuyc_cli_readonly_probe() {
    // 1. Official v42 CLI discovery + binary classification + production `list_computers`.
    let v42_path = discover_v42_binary(None).expect("local v42 CLI should be discovered");
    let v42_info = probe_v42_cli(&v42_path, 5_000)
        .await
        .expect("v42 CLI probe should succeed");
    println!(
        "[LIVE V42 PROBE] path={} version={:?} binary_kind={:?} independent_of_node={} has_desktop_control={} has_desktop_stream={} has_computer_list={} has_companion_root_flag={}",
        v42_info.path,
        v42_info.version,
        v42_info.binary_kind,
        v42_info.independent_of_node,
        v42_info.has_desktop_control,
        v42_info.has_desktop_stream,
        v42_info.has_computer_list,
        v42_info.has_companion_root_flag
    );
    assert_eq!(v42_info.binary_kind, V42BinaryKind::NativeExecutable);
    assert!(v42_info.independent_of_node);
    assert!(v42_info.has_desktop_control);
    assert!(v42_info.has_desktop_stream);

    // 1a. Call the real production `list_computers` entry point (V4).
    let prod_start = Instant::now();
    let prod_computers = list_computers(&v42_path, &V42GlobalOptions::default(), 15_000)
        .await
        .expect("production v42::cli::list_computers must succeed");
    let prod_ms = prod_start.elapsed().as_millis();
    assert!(
        !prod_computers.is_empty(),
        "expected at least one V42 computer from production list_computers"
    );
    println!(
        "[LIVE V42 PRODUCTION LIST] count={} elapsed_ms={prod_ms}",
        prod_computers.len()
    );

    // 1b. Node-stripped isolation check (`env_clear()` + minimal OS vars ONLY,
    // NO Node in PATH, NO KIKI_* vars); redact any stderr before logging (V3).
    let mut ver_cmd = Command::new(&v42_path);
    ver_cmd
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in ["SystemRoot", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            ver_cmd.env(key, val);
        }
    }
    #[cfg(windows)]
    {
        ver_cmd.env("PATH", r"C:\Windows\System32;C:\Windows");
        ver_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let ver_out = ver_cmd
        .output()
        .await
        .expect("v42 --version in Node-free env");
    let ver_stderr_safe = redact_diagnostic_text(&String::from_utf8_lossy(&ver_out.stderr), []);
    assert!(
        ver_out.status.success(),
        "v42 --version failed without Node: stderr={ver_stderr_safe}"
    );
    let ver_stdout = String::from_utf8_lossy(&ver_out.stdout).trim().to_owned();

    let mut list_cmd = Command::new(&v42_path);
    list_cmd
        .args(["--format", "json", "computer", "list"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in ["SystemRoot", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            list_cmd.env(key, val);
        }
    }
    #[cfg(windows)]
    {
        list_cmd.env("PATH", r"C:\Windows\System32;C:\Windows");
        list_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let list_start = Instant::now();
    let list_out = list_cmd
        .output()
        .await
        .expect("v42 computer list in Node-free env");
    let list_ms = list_start.elapsed().as_millis();
    let list_stdout = String::from_utf8_lossy(&list_out.stdout).into_owned();
    let list_stderr_safe = redact_diagnostic_text(
        String::from_utf8_lossy(&list_out.stderr).trim(),
        [],
    );
    println!(
        "[LIVE V42 NODE-FREE] version={ver_stdout:?} computer_list_exit={:?} elapsed_ms={list_ms} stderr={list_stderr_safe:?}",
        list_out.status.code(),
    );
    assert!(
        list_out.status.success(),
        "v42 computer list must succeed in Node-free env: stderr={list_stderr_safe}"
    );
    let computers =
        parse_computer_list_json_with_context(&list_stdout, &V42GlobalOptions::default())
            .expect("live v42 computer list JSON should parse");
    assert_eq!(
        computers.len(),
        prod_computers.len(),
        "Node-free computer list should match production list_computers count"
    );
    println!(
        "[LIVE V42 COMPUTERS] count={} entries={:?}",
        computers.len(),
        computers
            .iter()
            .map(|c| format!(
                "{} (label={}, online={}, has_desktop={})",
                c.target_id(),
                c.label,
                c.online,
                c.has_desktop
            ))
            .collect::<Vec<_>>()
    );

    // 2. Read-only uuyc-cli discovery + paired device list + live Win32 topology snapshot.
    let uuyc = discover_uuyc_cli(None, None);
    println!(
        "[LIVE UUYC PROBE] available={} source={} path={:?}",
        uuyc.available, uuyc.source, uuyc.path
    );
    assert!(
        uuyc.available,
        "local uuyc-cli should be discovered on this Windows host"
    );
    let cli_path = uuyc.path.as_deref().expect("uuyc-cli path");
    let uu_start = Instant::now();
    let devices = list_uuyc_devices(cli_path, Duration::from_secs(10), CancellationToken::new())
        .await
        .expect("uuyc-cli device list/status should succeed");
    let uu_ms = uu_start.elapsed().as_millis();
    assert!(
        !devices.is_empty(),
        "expected at least one paired UU device"
    );
    println!(
        "[LIVE UUYC DEVICES] count={} elapsed_ms={uu_ms} devices={:?}",
        devices.len(),
        devices
    );

    #[cfg(windows)]
    {
        use cua_devices_remote::uu::topology::{
            classify_uu_windows, enumerate_live_monitors, enumerate_live_uu_windows,
        };
        let raw_wins = enumerate_live_uu_windows().expect("enumerate_live_uu_windows");
        let monitors = enumerate_live_monitors().expect("enumerate_live_monitors");
        assert!(!monitors.is_empty(), "expected at least one Win32 monitor");
        let topo = classify_uu_windows(&raw_wins, &monitors);
        println!(
            "[LIVE UU TOPOLOGY] monitors={} sessions={} launchers={} ignored={}",
            monitors.len(),
            topo.sessions.len(),
            topo.launchers.len(),
            topo.ignored.len()
        );
        for s in &topo.sessions {
            assert_ne!(s.hwnd, 0);
            assert_ne!(s.instance.pid, 0);
            assert!(!s.label.is_empty());
            println!(
                "  session hwnd={:#x} stage_hwnd={:#x} pid={} start={} label={:?} state={:?} outer={:?} canvas={:?}",
                s.hwnd,
                s.stage_hwnd,
                s.instance.pid,
                s.instance.process_start_time_100ns,
                s.label,
                s.state,
                s.outer_bounds,
                s.canvas_bounds
            );
        }
    }
}
