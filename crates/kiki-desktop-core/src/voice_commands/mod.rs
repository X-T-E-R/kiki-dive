//! Commands for the local voice engine and the model download center.
//!
//! All command names, request/response shapes, and event names conform strictly to
//! `kiki_dive_contract::voice_hub` and `contracts/wave3_voice_hub_contract.md`.

mod definitions;
mod live;
mod models;
mod selection;
mod self_test;
mod services;
mod source;

pub use definitions::*;
pub use models::*;
pub use selection::*;
pub use self_test::*;
pub use services::*;
pub use source::*;

use std::time::Duration;

use kiki_dive_contract::voice_hub::{
    VoiceBinding, VoiceHostCapabilities, VoiceHostKind, VoiceInventoryChangedEvent,
    VoiceOperation, VoiceOperationEvent, VoiceScope, VoiceSlot, VoiceSlotPhase, VoiceSlotState,
    VoiceState,
};
use kiki_dive_runtime::{
    config::VoiceConfig,
    daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
};

#[cfg(feature = "voice-hub")]
use crate::voice_models::CATALOG_REVISION;
use crate::{
    commands::DesktopAppState,
    host::{DesktopApp, DesktopEvent},
};

const VOICE_IPC_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const VOICE_IPC_CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// `VoiceApply` may perform a real On-state model trial-load (multi-GB transcribe.cpp / audio.cpp
/// weights whose load budgets reach 180s+), so never truncate it at the 10s quick-control timeout
/// (`B0-3`). Client disconnect also propagates cancellation to the daemon so no late commit occurs.
const VOICE_IPC_APPLY_TIMEOUT: Duration = Duration::from_secs(240);

fn op_to_event(op: &VoiceOperation) -> VoiceOperationEvent {
    VoiceOperationEvent {
        operation_id: op.operation_id.clone(),
        revision: op.revision,
        phase: op.phase,
        elapsed_ms: op.elapsed_ms,
        stage: op.stage.clone(),
        error: op.error.clone(),
    }
}

fn emit_operation_event(app: Option<&DesktopApp>, op: &VoiceOperation) {
    if let Some(app) = app {
        app.emit(DesktopEvent::VoiceOperation(op_to_event(op)));
    }
}

fn emit_inventory_changed(
    app: Option<&DesktopApp>,
    changed_keys: Vec<String>,
    removed_keys: Vec<String>,
) {
    let Some(app_handle) = app else {
        return;
    };
    #[cfg(feature = "voice-hub")]
    let catalog_revision = CATALOG_REVISION.to_owned();
    #[cfg(not(feature = "voice-hub"))]
    let catalog_revision = "disabled".to_owned();
    let ev = VoiceInventoryChangedEvent {
        catalog_revision,
        changed_keys,
        removed_keys,
    };
    app_handle.emit(DesktopEvent::VoiceInventoryChanged(ev));
}

pub fn emit_runtime_state(app: Option<&DesktopApp>, voice_state: &VoiceState) {
    if let Some(app_handle) = app {
        app_handle.emit(DesktopEvent::VoiceRuntime(voice_state.clone()));
    }
}

#[cfg(not(feature = "voice-hub"))]
fn voice_hub_unsupported() -> kiki_dive_contract::voice_hub::VoiceError {
    kiki_dive_contract::voice_hub::VoiceError::new(
        "unsupported_host",
        "capabilities",
        "当前构建未编入 voice-hub 本地语音特性。",
        false,
    )
}

/// What this computer can do while no voice runtime is up to ask.
fn offline_capabilities(state: &DesktopAppState) -> VoiceHostCapabilities {
    #[cfg(feature = "voice-hub")]
    {
        kiki_dive_runtime::models::voice::probe_host_capabilities(
            &state.config_dir,
            VoiceHostKind::Embedded,
        )
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = state;
        VoiceHostCapabilities::unsupported(VoiceHostKind::Embedded, voice_hub_unsupported().message)
    }
}

fn build_offline_voice_state(
    state: &DesktopAppState,
    voice_cfg: &VoiceConfig,
    capabilities: VoiceHostCapabilities,
) -> VoiceState {
    let mut bindings = Vec::new();
    for slot in [VoiceSlot::Asr, VoiceSlot::Refiner, VoiceSlot::Tts] {
        let scope = VoiceScope::All;
        let desired = voice_cfg.desired_binding(scope, slot);
        let mic_route = if slot == VoiceSlot::Asr {
            Some(voice_cfg.mic_route_for(scope))
        } else {
            None
        };
        bindings.push(VoiceSlotState {
            scope,
            slot,
            desired,
            active: VoiceBinding::Disabled,
            resident: false,
            phase: VoiceSlotPhase::Unloaded,
            actual_backend: None,
            device: None,
            idle_unload_secs: voice_cfg.idle_unload_secs_for(scope, slot),
            mic_route,
            error: None,
        });
    }
    for (key, desired) in &voice_cfg.desired_bindings {
        if let Some((scope, slot)) = parse_slot_key(key)
            && scope != VoiceScope::All
        {
            bindings.push(VoiceSlotState {
                scope,
                slot,
                desired: desired.clone(),
                active: VoiceBinding::Disabled,
                resident: false,
                phase: VoiceSlotPhase::Unloaded,
                actual_backend: None,
                device: None,
                idle_unload_secs: voice_cfg.idle_unload_secs_for(scope, slot),
                mic_route: (slot == VoiceSlot::Asr).then(|| voice_cfg.mic_route_for(scope)),
                error: None,
            });
        }
    }
    VoiceState {
        host_id: format!("desktop-offline-{}", state.config_dir.display()),
        revision: voice_cfg.selection_revision,
        session_epoch: state.assistant_power.current_epoch(),
        selection_revision: voice_cfg.selection_revision,
        capabilities,
        bindings,
        operations: Vec::new(),
    }
}

fn parse_slot_key(key: &str) -> Option<(VoiceScope, VoiceSlot)> {
    let (s, sl) = key.split_once(':')?;
    let scope = match s {
        "all" => VoiceScope::All,
        "chat" => VoiceScope::Chat,
        "skydive" => VoiceScope::Skydive,
        _ => return None,
    };
    let slot = match sl {
        "asr" => VoiceSlot::Asr,
        "refiner" => VoiceSlot::Refiner,
        "tts" => VoiceSlot::Tts,
        _ => return None,
    };
    Some((scope, slot))
}

/// Fetches live `VoiceState` from embedded `VoiceRuntime` or an external daemon over IPC,
/// falling back cleanly to the single in-process `VoiceRuntime` snapshot when no daemon is active.
pub async fn fetch_voice_state(state: &DesktopAppState) -> VoiceState {
    #[cfg(feature = "voice-hub")]
    if let Some(rt) = state.embedded_voice_runtime() {
        return rt.snapshot();
    }

    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_PROBE_TIMEOUT);
    match client.request(IpcRequest::VoiceInspect).await {
        Ok(IpcResponse::VoiceState(snap)) => return snap,
        Ok(IpcResponse::VoiceError(err)) => {
            let (cfg, _, _) = state.load_config_checked();
            return build_offline_voice_state(
                state,
                &cfg.voice,
                VoiceHostCapabilities::unsupported(VoiceHostKind::External, err.message),
            );
        }
        Ok(IpcResponse::Error { code, message }) => {
            let (cfg, _, _) = state.load_config_checked();
            return build_offline_voice_state(
                state,
                &cfg.voice,
                VoiceHostCapabilities::unsupported(
                    VoiceHostKind::External,
                    format!("外部守护进程不支持本地语音协议（{code}）：{message}"),
                ),
            );
        }
        _ => {}
    }

    #[cfg(feature = "voice-hub")]
    if let Some(rt) = state.existing_fallback_voice_runtime() {
        return rt.snapshot();
    }

    let (cfg, _, _) = state.load_config_checked();
    build_offline_voice_state(state, &cfg.voice, offline_capabilities(state))
}
