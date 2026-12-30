//! Adding a service that speaks OpenAI's protocol, for hearing, speaking or
//! looking at pictures.

use kiki_dive_contract::{TtsBackendKind, TtsProfileConfig, TtsResponseFormat, voice_hub::VoiceSlot};
use kiki_dive_runtime::{
    config::{AppConfig, KeyRef, ProviderConfig, RoleRoute},
    models::{CapabilityRole, Catalog},
};
use kiki_desktop_core::{
    DesktopApp, commands,
    voice_commands::{self, SpeechInputSource, SpeechOutputSource},
};
use nsh_core::prelude::*;

use super::{
    Voice,
    api::{self, Changed},
};
use crate::{
    settings::job::failure,
    theme,
    ui::{ButtonTone, Choice, Icon, button, cell, icon_button, text_field},
};

/// What the service is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    Speech,
    Recognition,
    Vision,
    Reading,
}

impl ServiceKind {
    const fn title(self) -> &'static str {
        match self {
            ServiceKind::Speech => "添加 OpenAI 兼容语音服务",
            ServiceKind::Recognition => "添加语音识别（ASR）服务",
            ServiceKind::Vision => "添加视觉看图服务",
            ServiceKind::Reading => "添加文字识别（OCR）服务",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            ServiceKind::Speech => "",
            ServiceKind::Recognition => "语音识别服务",
            ServiceKind::Vision => "视觉识别服务",
            ServiceKind::Reading => "文字识别服务",
        }
    }

    const fn model(self) -> &'static str {
        match self {
            ServiceKind::Speech => "tts-1",
            ServiceKind::Recognition => "whisper-1",
            ServiceKind::Vision => "gpt-4o",
            ServiceKind::Reading => "gpt-4o-mini",
        }
    }
}

/// A provider's name as people know it.
pub fn shown_name(config: &AppConfig, id: &str) -> SharedString {
    config
        .providers
        .get(id)
        .and_then(|p| p.display_name.clone().or_else(|| p.model.clone()))
        .unwrap_or_else(|| id.to_owned())
        .into()
}

/// The providers that can take `role`.
pub fn providers(config: &AppConfig, role: CapabilityRole) -> Vec<Choice> {
    let catalog = Catalog::builtin();
    config
        .providers
        .iter()
        .filter(|(_, p)| catalog.supports_role(p, role) && (role != CapabilityRole::Verify || p.vision != Some(false)))
        .map(|(id, p)| {
            let name = shown_name(config, id);
            Choice::new(
                id.clone(),
                match &p.model {
                    Some(model) if name != *model.as_str() => format!("{name} · {model}"),
                    _ => name.to_string(),
                },
            )
        })
        .collect()
}

/// Whether `address` is of this computer.
pub fn is_local(address: &str) -> bool {
    let host = address
        .split_once("://")
        .map_or(address, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = host
        .strip_prefix('[')
        .map_or_else(
            || host.split(':').next().unwrap_or_default(),
            |v6| v6.split(']').next().unwrap_or_default(),
        )
        .to_ascii_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// What was typed in the form.
#[derive(Clone, Debug, Default, PartialEq)]
struct Typed {
    name: String,
    address: String,
    model: String,
    voice: String,
    key: String,
}

impl Typed {
    /// Without the spaces around, or what is missing.
    fn checked(&self, kind: ServiceKind) -> Result<Typed, &'static str> {
        let trimmed = |text: &str| text.trim().to_owned();
        let typed = Typed {
            name: trimmed(&self.name),
            address: trimmed(&self.address).trim_end_matches('/').to_owned(),
            model: trimmed(&self.model),
            voice: trimmed(&self.voice),
            key: trimmed(&self.key),
        };
        if typed.address.is_empty() {
            return Err("请填写兼容服务地址（例如 https://api.openai.com/v1）。");
        }
        let host = typed
            .address
            .strip_prefix("https://")
            .or_else(|| typed.address.strip_prefix("http://"));
        if host.is_none_or(|host| host.is_empty() || host.starts_with('/')) {
            return Err("服务地址要以 http:// 或 https:// 开头。");
        }
        if typed.model.is_empty() {
            return Err("请填写模型名称。");
        }
        if kind == ServiceKind::Speech {
            // The name is the service's id.
            if typed.name.is_empty() {
                return Err("请填写名称。");
            }
            if typed.voice.is_empty() {
                return Err("请填写音色名称。");
            }
        }
        Ok(typed)
    }
}

/// Puts what was just saved to use. It stays saved when that fails.
fn used(done: Result<Changed, String>) -> Changed {
    done.unwrap_or_else(|why| Changed::new("已添加，但还没有用上。", vec![why]))
}

async fn add_speech(app: DesktopApp, typed: Typed) -> Result<Changed, String> {
    let id = typed.name.clone();
    let (key, key_ref) = (format!("tts:{id}"), commands::default_key_name("TTS", &id));
    // Names that differ in a sign only would share a key.
    let taken = app.load_config().tts_profiles.iter().any(|(other, p)| {
        let theirs = p.key_ref.clone().unwrap_or_else(|| commands::default_key_name("TTS", other));
        *other == id || theirs == key_ref
    });
    if taken {
        return Err(format!("已有名为「{id}」的语音服务，请换一个名称。"));
    }
    let has_key = !typed.key.is_empty();
    if has_key {
        commands::save_secret(&app, key.clone(), typed.key).await?;
    }
    let profile = TtsProfileConfig {
        backend: TtsBackendKind::OpenAiCompatible,
        endpoint: Some(typed.address),
        model: Some(typed.model),
        voice: Some(typed.voice),
        format: TtsResponseFormat::Pcm,
        verified_pcm_24k_stream: false,
        key_ref: has_key.then_some(key_ref),
    };
    let saved = voice_commands::save_speech_service(&app, id.clone(), profile).await;
    if let Err(message) = api::kept("", saved) {
        if has_key && !app.load_config().tts_profiles.contains_key(&id) {
            // Nothing else knows of the key.
            let _ = commands::remove_secret(&app, key).await;
        }
        return Err(message);
    }
    Ok(used(
        api::speak_with(app, SpeechOutputSource::Service { profile: id }).await,
    ))
}

async fn add_provider(app: DesktopApp, kind: ServiceKind, typed: Typed) -> Result<Changed, String> {
    let known = app.load_config().providers;
    let id = (1..)
        .map(|n| format!("openai-compat-{n}"))
        .find(|id| !known.contains_key(id))
        .unwrap_or_default();
    let key = format!("provider:{id}");
    let has_key = !typed.key.is_empty();
    let credential_name = has_key
        .then(|| KeyRef::new(commands::default_key_name("PROVIDER", &id)))
        .transpose()
        .map_err(|_| "密钥名称无效。".to_owned())?;
    if has_key {
        commands::save_secret(&app, key.clone(), typed.key).await?;
    }
    let looks = matches!(kind, ServiceKind::Vision | ServiceKind::Reading);
    let provider = ProviderConfig {
        kind: "openai-compat".to_owned(),
        display_name: Some(typed.name).filter(|n| !n.is_empty()),
        endpoint: Some(typed.address),
        model: Some(typed.model),
        credential_name,
        vision: looks.then_some(true),
        ..ProviderConfig::default()
    };
    let saved = id.clone();
    let done = api::change(&app, "已添加。", move |c| {
        c.providers.insert(saved.clone(), provider);
        match kind {
            ServiceKind::Vision => c.assist.vision = Some(RoleRoute::Named(saved)),
            ServiceKind::Reading => c.assist.ocr = Some(RoleRoute::Named(saved)),
            ServiceKind::Recognition | ServiceKind::Speech => {}
        }
        Ok(())
    })
    .await;
    if done.is_err() && has_key && !app.load_config().providers.contains_key(&id) {
        let _ = commands::remove_secret(&app, key).await;
    }
    let done = done?;
    if looks {
        return Ok(done);
    }
    Ok(used(api::listen_with(app, SpeechInputSource::Provider { id }).await))
}

/// A form for a new service, which is put to use as it is saved.
pub fn form(voice: Voice, kind: ServiceKind, close: impl Fn() + Clone + 'static) -> impl IntoElement {
    let typed = signal(Typed {
        name: kind.name().to_owned(),
        model: kind.model().to_owned(),
        voice: if kind == ServiceKind::Speech {
            "alloy".to_owned()
        } else {
            String::new()
        },
        ..Typed::default()
    });
    let saving = signal(false);
    let error = signal(None::<SharedString>);
    let submit = {
        let close = close.clone();
        move || {
            if saving.get_untracked() {
                return;
            }
            let checked = match typed.with_untracked(|t| t.checked(kind)) {
                Ok(checked) => checked,
                Err(message) => {
                    error.set(Some(message.into()));
                    return;
                }
            };
            saving.set(true);
            error.set(None);
            let done = voice.store.call(move |app| async move {
                match kind {
                    ServiceKind::Speech => add_speech(app, checked).await,
                    _ => add_provider(app, kind, checked).await,
                }
            });
            let close = close.clone();
            let slot = match kind {
                ServiceKind::Speech => Some(VoiceSlot::Tts),
                ServiceKind::Recognition => Some(VoiceSlot::Asr),
                ServiceKind::Vision | ServiceKind::Reading => None,
            };
            voice.store.task(async move {
                let done = done.await;
                voice.store.refresh();
                // The form may be closed by now.
                let gone = saving.try_get().is_none();
                if !gone {
                    saving.set(false);
                }
                match done {
                    Ok(changed) => {
                        voice.saved(changed);
                        if let Some(slot) = slot {
                            voice.settled(slot);
                        }
                        if !gone {
                            close();
                        }
                    }
                    Err(message) if gone => voice.store.fail(format!("服务没有添加：{message}")),
                    Err(message) => error.set(Some(message.into())),
                }
            });
        }
    };
    let field = move |label: &'static str,
                      placeholder: &'static str,
                      mono: bool,
                      get: fn(&Typed) -> &String,
                      set: fn(&mut Typed) -> &mut String| {
        labelled(
            label,
            text_field()
                .label(label)
                .placeholder(SharedString::from(placeholder))
                .mono(mono)
                .immediate(true)
                .value(move || typed.with(|t| SharedString::from(get(t).clone())))
                .on_change(move |text: &SharedString| {
                    typed.update(|t| *set(t) = text.to_string());
                }),
        )
    };
    let speech = kind == ServiceKind::Speech;
    cell()
        .bg(theme::SURFACE_SUBTLE)
        .child(
            text(kind.title())
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(10.0))
                .child(field(
                    "名称",
                    if speech { "例如：女声" } else { "" },
                    false,
                    |t| &t.name,
                    |t| &mut t.name,
                ))
                .child(field(
                    "服务地址",
                    "https://api.example.com/v1",
                    true,
                    |t| &t.address,
                    |t| &mut t.address,
                ))
                .child(field("模型名称", kind.model(), true, |t| &t.model, |t| &mut t.model))
                .child(speech.then(|| field("音色名称", "alloy", true, |t| &t.voice, |t| &mut t.voice))),
        )
        .child(labelled(
            "服务密钥（可选）",
            hidden_field(
                "服务密钥（可选）".into(),
                "输入服务 API 密钥".into(),
                move || typed.with(|t| SharedString::from(t.key.clone())),
                move |text| typed.update(|t| t.key = text.to_string()),
            ),
        ))
        .child(failure(error))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || {
                            if saving.get() {
                                "保存中…"
                            } else {
                                "保存并使用"
                            }
                        })
                        .tone(ButtonTone::Primary)
                        .small(true)
                        .busy(saving)
                        .on_press(submit),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .disabled(saving)
                        .on_press(close),
                ),
        )
}

/// A form's field under its name.
pub fn labelled(label: impl IntoReactive<SharedString>, field: impl IntoElement) -> impl IntoElement {
    view()
        // As high as what it holds where fields stand one under another.
        .flex_auto()
        .min_w(px(220.0))
        .gap(px(4.0))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK_SECONDARY),
        )
        .child(field)
}

/// A value that is not saved by itself and may be a key: hidden until asked
/// for, and copied as it is.
pub fn hidden_field(
    label: SharedString,
    placeholder: SharedString,
    value: impl Fn() -> SharedString + 'static,
    change: impl Fn(SharedString) + 'static,
) -> impl IntoElement {
    let value = computed(value);
    let shown = signal(false);
    view()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            view().flex_1().min_w(px(0.0)).child(
                text_field()
                    .label(label.clone())
                    .placeholder(placeholder)
                    .mono(true)
                    .immediate(true)
                    .masked(move || !shown.get())
                    .value(value)
                    .on_change(move |text: &SharedString| change(text.clone())),
            ),
        )
        .child(
            icon_button()
                .icon(move || if shown.get() { Icon::EyeOff } else { Icon::Eye })
                .label({
                    let label = label.clone();
                    move || {
                        SharedString::from(if shown.get() {
                            format!("隐藏{label}")
                        } else {
                            format!("查看{label}")
                        })
                    }
                })
                .on_press(move || shown.update(|s| *s = !*s)),
        )
        .child(copy_button(format!("复制{label}").into(), value))
}

pub fn copy_button(label: SharedString, value: Memo<SharedString>) -> impl IntoElement {
    let copied = signal(false);
    icon_button()
        .icon(move || if copied.get() { Icon::Check } else { Icon::Copy })
        .label(label)
        .disabled(move || value.with(|v| v.is_empty()))
        .on_press(move || {
            let text = value.get_untracked().to_string();
            spawn(async move {
                if set_clipboard_text(text).await != ClipboardWrite::Failed {
                    copied.set(true);
                    timer(std::time::Duration::from_millis(1_600)).await;
                    copied.set(false);
                }
            });
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(name: &str, address: &str) -> Typed {
        Typed {
            name: name.to_owned(),
            address: address.to_owned(),
            model: "m".to_owned(),
            voice: "v".to_owned(),
            key: " k ".to_owned(),
        }
    }

    #[test]
    fn an_incomplete_service_is_not_saved() {
        let speech = ServiceKind::Speech;
        assert!(typed("a", "").checked(speech).is_err());
        assert!(typed("a", "example.com").checked(speech).is_err());
        assert!(typed("a", "https:///v1").checked(speech).is_err());
        assert!(typed(" ", "https://x/v1").checked(speech).is_err());
        assert!(typed("女声", "https://x/v1").checked(speech).is_ok());
        assert!(typed("", "https://x/v1").checked(ServiceKind::Recognition).is_ok());
        let saved = typed("a-1", " http://127.0.0.1:9/v1/ ").checked(speech).unwrap();
        assert_eq!(saved.address, "http://127.0.0.1:9/v1");
        assert_eq!(saved.key, "k");
    }

    #[test]
    fn only_this_computer_is_local() {
        assert!(is_local("http://127.0.0.1:8080/v1"));
        assert!(is_local("http://localhost/v1"));
        assert!(is_local("ws://[::1]:9/x"));
        assert!(!is_local("https://localhost.example.com/v1"));
        assert!(!is_local("https://api.example.com"));
    }
}
