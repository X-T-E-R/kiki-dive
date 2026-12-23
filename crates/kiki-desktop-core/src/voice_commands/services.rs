//! Speech services the user added, and how listening works.

use cua_contract::{TtsBackendKind, TtsProfileConfig};
use deskdive::config::AppConfig;

use super::source::{SpeechOutputSource, service_backend};
use crate::{
    commands::{ConfigChangeReceipt, change_config},
    host::DesktopApp,
};

/// A deleted speech service, to put back if the user changes their mind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedSpeechService {
    pub id: String,
    pub profile: TtsProfileConfig,
    /// It was reading replies aloud, which is off now.
    pub was_in_use: bool,
}

/// Adds or replaces the service `id`. Its key is stored apart as the credential
/// `tts:<id>`.
pub async fn save_speech_service(
    app: &DesktopApp,
    id: String,
    profile: TtsProfileConfig,
) -> Result<ConfigChangeReceipt, String> {
    change_config(app, |cfg| {
        cfg.tts_profiles.insert(id, profile);
        Ok(())
    })
    .await
}

/// Deletes a speech service and turns reading aloud off if it was in use. Its key
/// stays stored, so [`restore_speech_service`] brings all of it back.
pub async fn remove_speech_service(
    app: &DesktopApp,
    id: String,
) -> Result<RemovedSpeechService, String> {
    let mut removed = None;
    change_config(app, |cfg| {
        if let Some(channel) = channel_using(cfg, &id) {
            return Err(format!("渠道「{channel}」单独设置了这个语音服务，请先在那里换掉它。"));
        }
        let profile = cfg.tts_profiles.remove(&id).ok_or("找不到这个语音服务，它可能已被删除。")?;
        let was_in_use =
            SpeechOutputSource::of(cfg) == SpeechOutputSource::Service { profile: id.clone() };
        if let Some(tts) = &mut cfg.delivery.tts
            && tts.profile.as_deref() == Some(&id)
        {
            tts.profile = None;
            if was_in_use {
                tts.backend = Some(TtsBackendKind::Disabled);
            }
        }
        removed = Some(RemovedSpeechService {
            id,
            profile,
            was_in_use,
        });
        Ok(())
    })
    .await?;
    removed.ok_or_else(|| "没有删除。".to_owned())
}

/// Puts a deleted speech service back, in use again unless another source was
/// chosen since.
pub async fn restore_speech_service(
    app: &DesktopApp,
    removed: RemovedSpeechService,
) -> Result<ConfigChangeReceipt, String> {
    change_config(app, |cfg| {
        if cfg.tts_profiles.contains_key(&removed.id) {
            return Err("同名的语音服务已经存在。".to_owned());
        }
        let tts = cfg.delivery.tts.get_or_insert_default();
        if removed.was_in_use && tts.backend.unwrap_or_default() == TtsBackendKind::Disabled {
            tts.backend = Some(service_backend(&removed.profile));
            tts.profile = Some(removed.id.clone());
        }
        cfg.tts_profiles.insert(removed.id, removed.profile);
        Ok(())
    })
    .await
}

fn channel_using<'a>(cfg: &'a AppConfig, id: &str) -> Option<&'a str> {
    cfg.channels
        .iter()
        .find(|(_, channel)| {
            channel
                .delivery
                .as_ref()
                .and_then(|delivery| delivery.tts.as_ref())
                .is_some_and(|tts| tts.profile.as_deref() == Some(id))
        })
        .map(|(name, _)| name.as_str())
}

/// When a pause counts as the end of what the user says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeechTiming {
    /// Silence after which recognition starts ahead of time.
    pub early_asr_ms: u64,
    /// Silence that ends an utterance.
    pub min_silence_ms: u64,
    /// Shorter sounds are not speech.
    pub min_speech_ms: u64,
}

impl SpeechTiming {
    #[must_use]
    pub fn of(cfg: &AppConfig) -> Self {
        Self {
            early_asr_ms: cfg.control.early_asr_ms,
            min_silence_ms: cfg.control.min_silence_ms,
            min_speech_ms: cfg.control.min_speech_ms,
        }
    }

    /// Why these cannot be used together.
    pub fn check(self) -> Result<(), String> {
        if self.min_speech_ms == 0 {
            return Err("最短发声时间至少 1 毫秒。".to_owned());
        }
        if self.early_asr_ms > self.min_silence_ms {
            return Err(format!(
                "提前识别起点（{} 毫秒）不能晚于最短静默时间（{} 毫秒），否则提前识别不会发生。",
                self.early_asr_ms, self.min_silence_ms
            ));
        }
        Ok(())
    }
}

/// Turns wake words on or off and saves the list.
///
/// # Errors
/// Wake words cannot work with the rest of the configuration; the text says
/// what to change. Nothing was saved.
pub async fn set_wake_words(
    app: &DesktopApp,
    enabled: bool,
    words: Vec<String>,
) -> Result<ConfigChangeReceipt, String> {
    let words: Vec<String> = words
        .into_iter()
        .map(|word| word.trim().to_owned())
        .filter(|word| !word.is_empty())
        .collect();
    if enabled && words.is_empty() {
        return Err("请至少添加一个唤醒词。".to_owned());
    }
    change_config(app, |cfg| {
        cfg.control.wake_enabled = enabled;
        cfg.control.wake_words = words;
        if enabled && turn_end_service_is_remote(cfg) {
            return Err(
                "配置文件里的句末判定服务（control.speech_eot）不在这台电脑上，而唤醒词要求声音不离开本机。请先关闭它或换成本机地址。"
                    .to_owned(),
            );
        }
        Ok(())
    })
    .await
}

fn turn_end_service_is_remote(cfg: &AppConfig) -> bool {
    let Some(endpoint) = cfg
        .control
        .speech_eot
        .as_ref()
        .filter(|eot| eot.enabled)
        .and_then(|eot| eot.endpoint.as_deref())
    else {
        return false;
    };
    url::Url::parse(endpoint).is_ok_and(|url| match url.host() {
        Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
        Some(url::Host::Domain(name)) => name != "localhost",
        None => true,
    })
}
