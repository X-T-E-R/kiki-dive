//! Monitors, audio devices, the microphone test and focusable windows.

use std::time::Duration;

use divekit_contract::{CoreIpcRequest, CoreIpcResponse, MonitorInfo};
use kiki_dive_runtime::{
    audio::{AudioDeviceDirection, list_audio_devices as list_system_audio_devices},
    daemon::ipc::CoreLocalIpcClient,
    desktop::platform_desktop,
};
use serde::{Deserialize, Serialize};

use super::DesktopAppState;
use crate::{
    host::DesktopApp,
    mic_test::{MicLevelTestStartReceipt, MicLevelTestStopReceipt},
};

const MONITOR_IPC_TIMEOUT: Duration = Duration::from_millis(600);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInventoryDto {
    pub devices: Vec<AudioDeviceDto>,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub default_input_device_name: Option<String>,
    pub default_output_device_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorTargetDto {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub primary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceDto {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub is_default: bool,
    pub online: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusWindowTargetDto {
    pub id: String,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub bounds: String,
}

pub async fn list_monitors(state: &DesktopAppState) -> Result<Vec<MonitorTargetDto>, String> {
    let client = CoreLocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(MONITOR_IPC_TIMEOUT);
    if let Ok(CoreIpcResponse::Monitors(topology)) = client.request(CoreIpcRequest::ListMonitors).await {
        return Ok(topology
            .monitors
            .iter()
            .enumerate()
            .map(|(index, monitor)| monitor_to_dto(index, monitor))
            .collect());
    }
    let desktop = platform_desktop().map_err(|_| "无法读取显示设备列表。".to_owned())?;
    let topology = desktop
        .display_topology()
        .await
        .map_err(|_| "无法读取显示设备列表。".to_owned())?;
    Ok(topology
        .monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| monitor_to_dto(index, monitor))
        .collect())
}

fn monitor_to_dto(index: usize, monitor: &MonitorInfo) -> MonitorTargetDto {
    MonitorTargetDto {
        id: monitor.id.clone(),
        name: format!("显示器 {}", index + 1),
        x: monitor.bounds.x,
        y: monitor.bounds.y,
        width: monitor.bounds.width,
        height: monitor.bounds.height,
        scale_factor: monitor.scale_factor,
        primary: monitor.primary,
    }
}

/// Starts measuring a microphone; levels arrive as [`DesktopEvent::MicLevel`](crate::DesktopEvent).
pub async fn start_mic_level_test(app: &DesktopApp, device_name: Option<String>) -> MicLevelTestStartReceipt {
    app.mic_tester.start(app, device_name).await
}

pub async fn stop_mic_level_test(state: &DesktopAppState) -> MicLevelTestStopReceipt {
    state.mic_tester.stop().await
}

pub async fn list_audio_devices() -> Result<AudioDeviceInventoryDto, String> {
    tokio::task::spawn_blocking(collect_audio_device_inventory)
        .await
        .map_err(|err| format!("枚举音频设备任务异常：{err}"))
}

pub fn collect_audio_device_inventory() -> AudioDeviceInventoryDto {
    let raw_inputs = list_system_audio_devices(AudioDeviceDirection::Input);
    let raw_outputs = list_system_audio_devices(AudioDeviceDirection::Output);
    let default_input_device_name = raw_inputs
        .iter()
        .find(|d| d.is_default)
        .map(|d| d.name.clone());
    let default_output_device_name = raw_outputs
        .iter()
        .find(|d| d.is_default)
        .map(|d| d.name.clone());
    let inputs: Vec<String> = raw_inputs.iter().map(|d| d.name.clone()).collect();
    let outputs: Vec<String> = raw_outputs.iter().map(|d| d.name.clone()).collect();
    let devices = build_audio_devices_dto(&raw_inputs, &raw_outputs);
    AudioDeviceInventoryDto {
        devices,
        inputs,
        outputs,
        default_input_device_name,
        default_output_device_name,
    }
}

fn build_audio_devices_dto(
    inputs: &[kiki_dive_runtime::audio::AudioDeviceInfo],
    outputs: &[kiki_dive_runtime::audio::AudioDeviceInfo],
) -> Vec<AudioDeviceDto> {
    let mut devices = Vec::new();
    if !inputs.is_empty() || !outputs.is_empty() {
        devices.push(AudioDeviceDto {
            id: "default".to_owned(),
            label: "跟随系统默认麦克风".to_owned(),
            kind: "input".to_owned(),
            is_default: true,
            online: true,
        });
        devices.push(AudioDeviceDto {
            id: "default".to_owned(),
            label: "跟随系统默认声音输出".to_owned(),
            kind: "output".to_owned(),
            is_default: true,
            online: true,
        });
        #[cfg(target_os = "windows")]
        devices.push(AudioDeviceDto {
            id: "default".to_owned(),
            label: "跟随系统默认声音输出（系统声音）".to_owned(),
            kind: "loopback".to_owned(),
            is_default: true,
            online: true,
        });
    }
    for device in inputs {
        devices.push(AudioDeviceDto {
            id: device.id.clone(),
            label: device.name.clone(),
            kind: "input".to_owned(),
            is_default: device.is_default,
            online: true,
        });
    }
    for device in outputs {
        devices.push(AudioDeviceDto {
            id: device.id.clone(),
            label: device.name.clone(),
            kind: "output".to_owned(),
            is_default: device.is_default,
            online: true,
        });
        #[cfg(target_os = "windows")]
        devices.push(AudioDeviceDto {
            id: device.id.clone(),
            label: format!("{}（系统声音）", device.name),
            kind: "loopback".to_owned(),
            is_default: device.is_default,
            online: true,
        });
    }
    devices
}

pub async fn list_focus_targets() -> Result<Vec<FocusWindowTargetDto>, String> {
    let desktop = platform_desktop().map_err(|_| "无法读取窗口列表。".to_owned())?;
    let windows = desktop
        .list_windows()
        .await
        .map_err(|_| "无法读取窗口列表。".to_owned())?;
    Ok(windows
        .unwrap_or_default()
        .into_iter()
        .map(|candidate| {
            let app_id = candidate.app.clone().unwrap_or_default();
            let app_name = candidate.class.clone().or(candidate.app).unwrap_or_default();
            FocusWindowTargetDto {
                id: candidate.id,
                app_id,
                app_name,
                title: candidate.title,
                bounds: String::new(),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[tokio::test]
    async fn list_audio_devices_and_monitors_return_real_host_entries_without_panic() {
        let audio = collect_audio_device_inventory().devices;
        for device in &audio {
            assert!(
                matches!(device.kind.as_str(), "input" | "output" | "loopback"),
                "unexpected audio kind: {}",
                device.kind
            );
            assert!(!device.label.trim().is_empty());
            assert!(!device.id.trim().is_empty());
        }
        if !audio.is_empty() {
            assert!(
                audio.iter().any(|device| device.id == "default" && device.is_default),
                "non-empty device lists must include a default entry"
            );
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = PathBuf::from(format!(
            r"\\.\pipe\kiki-dive-nonexistent-monitor-{}",
            std::process::id()
        ));
        match list_monitors(&state).await {
            Ok(monitors) => {
                for monitor in &monitors {
                    assert!(!monitor.id.trim().is_empty());
                    assert!(monitor.width > 0 && monitor.height > 0);
                    assert!(monitor.scale_factor > 0.0);
                    assert!(!monitor.name.trim().is_empty());
                }
            }
            Err(err) => assert!(!err.trim().is_empty(), "errors must be user-facing"),
        }
    }
}
