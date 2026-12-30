//! Silent self-tests and their operations.

use std::collections::BTreeMap;

use kiki_dive_contract::voice_hub::{
    CancelVoiceOperationRequest, DaemonVoiceSelfTestPayload, GetVoiceOperationRequest,
    TestCustomVoiceProviderRequest, TestVoiceModelRequest, VoiceError, VoiceOperation,
    VoiceOperationKind, VoiceOperationPhase,
};
use kiki_dive_runtime::daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient};
#[cfg(feature = "voice-hub")]
use kiki_dive_runtime::models::voice::self_test::{
    execute_daemon_self_test, execute_draft_self_test_with_sample,
};

use super::{
    VOICE_IPC_CONTROL_TIMEOUT, VOICE_IPC_PROBE_TIMEOUT, emit_operation_event,
    live::config_dir_id,
};
#[cfg(feature = "voice-hub")]
use super::live::{VoiceOwnerTarget, resolve_voice_owner};
use crate::{commands::DesktopAppState, host::DesktopApp};

#[cfg(feature = "voice-hub")]
fn spawn_local_draft_self_test(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: TestCustomVoiceProviderRequest,
    draft: kiki_dive_contract::voice_hub::VoiceProviderDefinition,
) -> VoiceOperation {
    // Draft secrets never cross external IPC; register, cancel, and complete the operation
    // on the single in-process `VoiceRuntime` owner (`embedded_voice_runtime` if running,
    // otherwise the persistent lazy per-config-dir fallback runtime). Public `VoiceState`
    // snapshots strip `test_receipt`, so private draft receipts only flow to targeted
    // `get_voice_operation` calls.
    let rt = state
        .embedded_voice_runtime()
        .unwrap_or_else(|| state.fallback_voice_runtime());
    let req_key = (!request.request_id.trim().is_empty()).then_some(request.request_id.as_str());
    let (op, cancel, reused) = rt.register_operation(req_key, VoiceOperationKind::Test);
    emit_operation_event(app, &op);
    if reused {
        return op;
    }

    let config_dir = state.config_dir.clone();
    let op_id = op.operation_id.clone();
    let app_owned = app.cloned();
    tokio::spawn(async move {
        let receipt = execute_draft_self_test_with_sample(
            config_dir,
            request.slot,
            draft,
            request.sample_id,
            request.sample_path,
            request.text,
            cancel.clone(),
        )
        .await;
        let (phase, err) = if receipt.ok {
            (VoiceOperationPhase::Succeeded, None)
        } else if cancel.is_cancelled()
            || receipt
                .error
                .as_ref()
                .is_some_and(|e| e.code == "cancelled")
        {
            (VoiceOperationPhase::Cancelled, receipt.error.clone())
        } else {
            (VoiceOperationPhase::Failed, receipt.error.clone())
        };
        let stage = Some(receipt.stage.clone());
        if let Some(updated) = rt.finish_operation(&op_id, phase, stage, Some(receipt), None, err) {
            emit_operation_event(app_owned.as_ref(), &updated);
        }
    });
    op
}

#[cfg(feature = "voice-hub")]
async fn dispatch_daemon_or_local_self_test(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request_id: &str,
    payload: DaemonVoiceSelfTestPayload,
) -> Result<VoiceOperation, VoiceError> {
    let target = resolve_voice_owner(state, app, true).await?;
    match target {
        VoiceOwnerTarget::InProcess(rt) => {
            let dedupe_key = if !request_id.trim().is_empty() {
                Some(request_id)
            } else {
                Some(payload.operation_id.as_str())
            };
            let (op, cancel, reused) = rt.register_operation(dedupe_key, VoiceOperationKind::Test);
            emit_operation_event(app, &op);
            if !reused {
                let rt_clone = std::sync::Arc::clone(&rt);
                let op_id = op.operation_id.clone();
                let app_owned = app.cloned();
                tokio::spawn(async move {
                    let receipt = execute_daemon_self_test(
                        std::sync::Arc::clone(&rt_clone),
                        payload,
                        cancel.clone(),
                    )
                    .await;
                    let phase = if receipt.ok {
                        VoiceOperationPhase::Succeeded
                    } else if cancel.is_cancelled()
                        || receipt
                            .error
                            .as_ref()
                            .is_some_and(|e| e.code == "cancelled")
                    {
                        VoiceOperationPhase::Cancelled
                    } else {
                        VoiceOperationPhase::Failed
                    };
                    let err = receipt.error.clone();
                    let stage = Some(receipt.stage.clone());
                    if let Some(updated) =
                        rt_clone.finish_operation(&op_id, phase, stage, Some(receipt), None, err)
                    {
                        emit_operation_event(app_owned.as_ref(), &updated);
                    }
                });
            }
            Ok(op)
        }
        VoiceOwnerTarget::ExternalIpc(client) => {
            match client.request(IpcRequest::VoiceSelfTest(payload)).await {
                Ok(IpcResponse::VoiceOperation(op)) => {
                    emit_operation_event(app, &op);
                    Ok(op)
                }
                Ok(IpcResponse::VoiceError(err)) => Err(err),
                Ok(IpcResponse::Error { code, message }) => Err(VoiceError::new(
                    if code == "unknown_request" {
                        "unsupported_host"
                    } else {
                        "ipc_error"
                    },
                    "test",
                    format!("外部守护进程不支持语音自检（{code}）：{message}"),
                    false,
                )),
                Ok(_) => Err(VoiceError::new(
                    "ipc_error",
                    "test",
                    "守护进程返回了非预期的自检响应。",
                    true,
                )),
                Err(err) => Err(VoiceError::new(
                    "ipc_error",
                    "test",
                    format!("发起守护进程语音自检失败：{err}"),
                    true,
                )),
            }
        }
    }
}

pub async fn test_custom_voice_provider_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: TestCustomVoiceProviderRequest,
) -> Result<VoiceOperation, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        if let Some(draft) = request.draft.clone() {
            return Ok(spawn_local_draft_self_test(state, app, request, draft));
        }
        let Some(profile_id) = request
            .profile_id
            .clone()
            .filter(|id| !id.trim().is_empty())
        else {
            return Err(VoiceError::new(
                "validation_failed",
                "validate",
                "自检必须提供 draft 草稿或已保存的 profileId。",
                false,
            )
            .with_field("draft"));
        };
        let op_id = if request.request_id.trim().is_empty() {
            format!("vop-test-{}", uuid::Uuid::new_v4())
        } else {
            format!("vop-test-{}", request.request_id)
        };
        let payload = DaemonVoiceSelfTestPayload {
            config_dir_id: config_dir_id(state),
            operation_id: op_id,
            slot: request.slot,
            profile_id: Some(profile_id),
            package: None,
            runtime: None,
            options: BTreeMap::new(),
            sample_id: request.sample_id,
            sample_path: request.sample_path,
            text: request.text,
        };
        dispatch_daemon_or_local_self_test(state, app, &request.request_id, payload).await
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn test_voice_model_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: TestVoiceModelRequest,
) -> Result<VoiceOperation, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let op_id = if request.request_id.trim().is_empty() {
            format!("vop-test-{}", uuid::Uuid::new_v4())
        } else {
            format!("vop-test-{}", request.request_id)
        };
        let payload = DaemonVoiceSelfTestPayload {
            config_dir_id: config_dir_id(state),
            operation_id: op_id,
            slot: request.slot,
            profile_id: None,
            package: Some(request.package),
            runtime: request.runtime,
            options: request.options,
            sample_id: request.sample_id,
            sample_path: request.sample_path,
            text: request.text,
        };
        dispatch_daemon_or_local_self_test(state, app, &request.request_id, payload).await
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn cancel_voice_operation_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: CancelVoiceOperationRequest,
) -> Result<VoiceOperation, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        if let Some(rt) = state.embedded_voice_runtime()
            && let Ok(op) = rt.cancel_operation(&request.operation_id)
        {
            emit_operation_event(app, &op);
            return Ok(op);
        }
        if let Some(rt) = state.existing_fallback_voice_runtime()
            && let Ok(op) = rt.cancel_operation(&request.operation_id)
        {
            emit_operation_event(app, &op);
            return Ok(op);
        }
        let client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_CONTROL_TIMEOUT);
        match client
            .request(IpcRequest::VoiceCancelTest {
                operation_id: request.operation_id.clone(),
            })
            .await
        {
            Ok(IpcResponse::VoiceOperation(op)) => {
                emit_operation_event(app, &op);
                Ok(op)
            }
            Ok(IpcResponse::VoiceError(err)) => Err(err),
            _ => Err(VoiceError::new(
                "not_found",
                "cancel",
                format!("未找到操作 {}", request.operation_id),
                false,
            )
            .with_operation_id(&request.operation_id)),
        }
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn get_voice_operation_impl(
    state: &DesktopAppState,
    request: GetVoiceOperationRequest,
) -> Result<VoiceOperation, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        if let Some(rt) = state.embedded_voice_runtime()
            && let Ok(op) = rt.get_operation(&request.operation_id)
        {
            return Ok(op);
        }
        if let Some(rt) = state.existing_fallback_voice_runtime()
            && let Ok(op) = rt.get_operation(&request.operation_id)
        {
            return Ok(op);
        }
        let client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_PROBE_TIMEOUT);
        match client
            .request(IpcRequest::VoiceGetOperation {
                operation_id: request.operation_id.clone(),
            })
            .await
        {
            Ok(IpcResponse::VoiceOperation(op)) => Ok(op),
            Ok(IpcResponse::VoiceError(err)) => Err(err),
            _ => Err(VoiceError::new(
                "not_found",
                "get",
                format!("未找到操作 {}", request.operation_id),
                false,
            )
            .with_operation_id(&request.operation_id)),
        }
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn test_custom_voice_provider(
    app: &DesktopApp,
    request: TestCustomVoiceProviderRequest,
) -> Result<VoiceOperation, VoiceError> {
    test_custom_voice_provider_impl(app, Some(app), request).await
}

pub async fn test_voice_model(
    app: &DesktopApp,
    request: TestVoiceModelRequest,
) -> Result<VoiceOperation, VoiceError> {
    test_voice_model_impl(app, Some(app), request).await
}

pub async fn cancel_voice_operation(
    app: &DesktopApp,
    request: CancelVoiceOperationRequest,
) -> Result<VoiceOperation, VoiceError> {
    cancel_voice_operation_impl(app, Some(app), request).await
}

pub async fn get_voice_operation(
    state: &DesktopAppState,
    request: GetVoiceOperationRequest,
) -> Result<VoiceOperation, VoiceError> {
    get_voice_operation_impl(state, request).await
}
