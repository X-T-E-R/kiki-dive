//! What the voice engines on this machine can really do, found out without starting any of them.
//!
//! Only looks at the build and the file system, so it is cheap enough to repeat on every inspect:
//! a worker or runtime package can appear or vanish while the app is running.

use std::path::Path;

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, VoiceEngineStatus, VoiceError, VoiceHostCapabilities, VoiceHostKind,
};

use crate::models::tts::WinRtTts;

use super::audiocpp_server::{AUDIOCPP_SERVER_EXE_ENV, find_server_in_receipt, locate_server_exe};
use super::receipts::list_installed_receipts;
use super::transcribe_supervisor::locate_worker_exe;

pub const NOT_COMPILED: &str = "not_compiled";
pub const UNSUPPORTED_PLATFORM: &str = "unsupported_platform";
pub const WORKER_MISSING: &str = "worker_missing";
pub const RUNTIME_MISSING: &str = "runtime_missing";

/// Probe every engine this build knows about.
pub fn probe_host_capabilities(
    config_dir: &Path,
    host_kind: VoiceHostKind,
) -> VoiceHostCapabilities {
    VoiceHostCapabilities::from_engine_status(
        host_kind,
        vec![
            VoiceEngineStatus::available("sherpa"),
            status("transcribe_cpp", require_transcribe_worker(config_dir)),
            status("audio_cpp", audiocpp_server(config_dir)),
            status("winrt", require_system_voice()),
            VoiceEngineStatus::available("script"),
            VoiceEngineStatus::available("http"),
        ],
    )
}

fn status(engine: &str, outcome: Result<(), VoiceError>) -> VoiceEngineStatus {
    match outcome {
        Ok(()) => VoiceEngineStatus::available(engine),
        Err(err) => VoiceEngineStatus::unavailable(engine, err.code, err.message),
    }
}

/// `transcribe_cpp` runs in the separate `voice-transcribe` executable.
pub(crate) fn require_transcribe_worker(config_dir: &Path) -> Result<(), VoiceError> {
    locate_worker_exe(config_dir)
        .map(drop)
        .map_err(|err| VoiceError::new(WORKER_MISSING, "select", err.to_string(), false))
}

pub(crate) fn require_system_voice() -> Result<(), VoiceError> {
    if WinRtTts::is_supported_in_build() {
        return Ok(());
    }
    let (code, message) = if cfg!(target_os = "windows") {
        (NOT_COMPILED, "当前构建没有编入 Windows 系统语音")
    } else {
        (UNSUPPORTED_PLATFORM, "系统语音只支持 Windows")
    };
    Err(VoiceError::new(code, "select", message, false))
}

fn audiocpp_server(config_dir: &Path) -> Result<(), VoiceError> {
    match locate_server_exe(config_dir, None) {
        Ok(_) => return Ok(()),
        // The override wins over installed packages at launch, so a broken one is the answer.
        Err(err) if std::env::var_os(AUDIOCPP_SERVER_EXE_ENV).is_some_and(|v| !v.is_empty()) => {
            return Err(VoiceError::new(RUNTIME_MISSING, "select", err.to_string(), false));
        }
        Err(_) => {}
    }
    let installed = list_installed_receipts(config_dir).iter().any(|receipt| {
        receipt.kind == CatalogEntryKind::Runtime
            && receipt.engine == "audio_cpp"
            && find_server_in_receipt(receipt).is_some()
    });
    if installed {
        return Ok(());
    }
    Err(if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        VoiceError::new(
            RUNTIME_MISSING,
            "select",
            "还没有安装 audio.cpp 运行时，先在语音模型页安装它",
            false,
        )
    } else {
        VoiceError::new(
            UNSUPPORTED_PLATFORM,
            "select",
            format!(
                "audio.cpp 没有适用于当前平台的预编译运行时；可以自行编译 audiocpp_server，再用环境变量 {AUDIOCPP_SERVER_EXE_ENV} 指定它的位置"
            ),
            false,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_lists_an_engine_only_when_it_can_run_and_explains_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let caps = probe_host_capabilities(tmp.path(), VoiceHostKind::Embedded);
        assert!(caps.supported && caps.supports_custom_providers);
        assert_eq!(caps.engine_status.len(), 6);
        for status in &caps.engine_status {
            assert_eq!(caps.engines.contains(&status.engine), status.available);
            assert_eq!(status.reason.is_none(), status.available, "{status:?}");
            assert_eq!(status.code.is_none(), status.available, "{status:?}");
        }
        assert_eq!(
            caps.engines.iter().any(|engine| engine == "winrt"),
            WinRtTts::is_supported_in_build()
        );
    }

    #[test]
    fn probe_notices_a_worker_installed_later() {
        if std::env::var_os("KIKI_VOICE_TRANSCRIBE_EXE").is_some() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let engines = || {
            let caps = probe_host_capabilities(tmp.path(), VoiceHostKind::Embedded);
            caps.engines.contains(&"transcribe_cpp".to_owned())
        };
        let before = engines();
        let bin = tmp.path().join("voice").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let name = format!("voice-transcribe{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(bin.join(name), b"").unwrap();
        assert!(engines());
        // A worker built in this checkout is found first; only a clean tree shows the change.
        if !before {
            std::fs::remove_dir_all(&bin).unwrap();
            assert!(!engines());
        }
    }
}
