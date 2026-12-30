//! The overlay a plugin describes and the app draws.
//!
//! A plugin has no code. Its `runtime-overlay` entry is a JSON file that says
//! how the hints of pressed keys and typed text look:
//!
//! ```json
//! { "kind": "key-hints", "maxVisible": 3, "keyColor": "#ffffff" }
//! ```
//!
//! What it leaves out follows the user's own input hints. A field of the
//! manifest's `settingsSchema` sets the parameter that has its key.

use std::collections::BTreeMap;

use divekit_contract::{InputFeedbackConfig, KeystrokeAnimation};
use kiki_dive_contract::{PluginManifest, PluginSettingField, PluginSettingType, PluginSlot, PluginTier, RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic};
pub use cua_hud_overlay::is_modifier_key;
use cua_hud_overlay::{KeystrokeHud, PillKind};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

const KIND: &str = "key-hints";

/// How key hints look.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyHints {
    #[serde(deserialize_with = "whole")]
    pub max_visible: u32,
    #[serde(deserialize_with = "whole")]
    pub hold_ms: u32,
    #[serde(deserialize_with = "whole")]
    pub fade_ms: u32,
    pub animation: KeystrokeAnimation,
    pub scale: f32,
    /// Modifier keys have colors of their own.
    #[serde(default = "yes")]
    pub modifier_contrast: bool,
    /// Shown before the keys.
    #[serde(default)]
    pub caption: String,
    /// Colors are `#rrggbb` or `#rrggbbaa`; one left out is the app's own.
    #[serde(default)]
    pub panel_color: Option<String>,
    #[serde(default)]
    pub border_color: Option<String>,
    #[serde(default)]
    pub text_color: Option<String>,
    #[serde(default)]
    pub key_color: Option<String>,
    #[serde(default)]
    pub key_text_color: Option<String>,
    #[serde(default)]
    pub modifier_color: Option<String>,
    #[serde(default)]
    pub modifier_text_color: Option<String>,
}

const fn yes() -> bool {
    true
}

/// A slider reports `3.0`.
fn whole<'de, D: Deserializer<'de>>(value: D) -> Result<u32, D::Error> {
    f64::deserialize(value).map(|v| v.round() as u32)
}

impl KeyHints {
    fn check(&self) -> Result<(), String> {
        let within = |name: &str, value: f64, min: f64, max: f64| {
            if (min..=max).contains(&value) {
                Ok(())
            } else {
                Err(format!("{name} 应在 {min} 到 {max} 之间"))
            }
        };
        within("maxVisible", self.max_visible.into(), 1.0, 32.0)?;
        within("holdMs", self.hold_ms.into(), 100.0, 60_000.0)?;
        within("fadeMs", self.fade_ms.into(), 50.0, 10_000.0)?;
        within("scale", self.scale.into(), 0.5, 2.5)?;
        for color in [
            &self.panel_color,
            &self.border_color,
            &self.text_color,
            &self.key_color,
            &self.key_text_color,
            &self.modifier_color,
            &self.modifier_text_color,
        ] {
            if let Some(color) = color
                && !is_color(color)
            {
                return Err(format!("「{color}」不是 #rrggbb 或 #rrggbbaa 颜色"));
            }
        }
        Ok(())
    }
}

/// Whether `text` is a color as plugins write it: `#rrggbb` or `#rrggbbaa`.
#[must_use]
pub fn is_color(text: &str) -> bool {
    text.strip_prefix('#')
        .is_some_and(|hex| matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The ends of a slider and its step.
#[must_use]
pub fn slider(field: &PluginSettingField) -> (f64, f64, f64) {
    let min = field.min.unwrap_or(0.0);
    let max = field.max.unwrap_or(100.0);
    (min, max, field.step.unwrap_or(1.0))
}

/// The value of `field` in effect: the saved one if the field allows it.
#[must_use]
pub fn value_of(field: &PluginSettingField, saved: Option<&Value>) -> Value {
    saved
        .filter(|value| allows(field, value))
        .unwrap_or(&field.default)
        .clone()
}

fn allows(field: &PluginSettingField, value: &Value) -> bool {
    match field.kind {
        PluginSettingType::Boolean => value.is_boolean(),
        PluginSettingType::Slider => {
            let (min, max, _) = slider(field);
            value.as_f64().is_some_and(|v| (min..=max).contains(&v))
        }
        PluginSettingType::Select => value.as_str().is_some_and(|v| field.options.iter().any(|o| o == v)),
        PluginSettingType::Text => value.is_string(),
        PluginSettingType::Color => value.as_str().is_some_and(is_color),
    }
}

/// An overlay as its plugin describes it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Description(Map<String, Value>);

impl Description {
    /// Reads a `runtime-overlay` entry and tries every end of the manifest's
    /// settings on it, so that no setting does nothing and none breaks it.
    pub(super) fn parse(bytes: &[u8], fields: &[PluginSettingField]) -> Result<Self, String> {
        let mut look: Map<String, Value> =
            serde_json::from_slice(bytes).map_err(|err| format!("悬浮层说明无法读取：{err}"))?;
        match look.remove("kind") {
            Some(Value::String(kind)) if kind == KIND => {}
            Some(kind) => return Err(format!("不支持的悬浮层类型 {kind}")),
            None => return Err("悬浮层说明缺少 kind".to_owned()),
        }
        let this = Self(look);
        let feedback = InputFeedbackConfig::default();
        this.with(Map::new(), &feedback)
            .map_err(|err| format!("悬浮层说明无效：{err}"))?;
        for field in fields {
            let mut values = vec![field.default.clone()];
            match field.kind {
                PluginSettingType::Slider => {
                    let (min, max, step) = slider(field);
                    if min >= max || step <= 0.0 {
                        return Err(format!("设置项「{}」的范围无效", field.label));
                    }
                    values.extend([json!(min), json!(max)]);
                }
                PluginSettingType::Select => values.extend(field.options.iter().map(|o| json!(o))),
                _ => {}
            }
            for value in values {
                if !allows(field, &value) {
                    return Err(format!("设置项「{}」的默认值 {value} 无效", field.label));
                }
                this.with(Map::from_iter([(field.key.clone(), value)]), &feedback)
                    .map_err(|err| format!("设置项「{}」无效：{err}", field.label))?;
            }
        }
        Ok(this)
    }

    /// The look with the user's settings: `saved` for the plugin, `feedback` for
    /// what the plugin leaves out.
    pub(super) fn look(
        &self,
        fields: &[PluginSettingField],
        saved: Option<&BTreeMap<String, Value>>,
        feedback: &InputFeedbackConfig,
    ) -> Result<KeyHints, String> {
        let values = fields
            .iter()
            .map(|field| {
                let saved = saved.and_then(|values| values.get(&field.key));
                (field.key.clone(), value_of(field, saved))
            })
            .collect();
        self.with(values, feedback)
    }

    fn with(&self, values: Map<String, Value>, feedback: &InputFeedbackConfig) -> Result<KeyHints, String> {
        // The configuration's zero asks for the default.
        let or = |value: u32, default: u32| if value == 0 { default } else { value };
        let own = InputFeedbackConfig::default();
        let mut look = Map::from_iter([
            ("maxVisible".to_owned(), json!(feedback.max_visible_pills)),
            ("holdMs".to_owned(), json!(or(feedback.hold_ms, own.hold_ms))),
            ("fadeMs".to_owned(), json!(or(feedback.fade_ms, own.fade_ms))),
            ("animation".to_owned(), json!(feedback.keystroke_animation)),
            ("scale".to_owned(), json!(feedback.scale)),
        ]);
        look.extend(self.0.clone());
        look.extend(values);
        let hints: KeyHints = serde_json::from_value(Value::Object(look)).map_err(|err| err.to_string())?;
        hints.check()?;
        Ok(hints)
    }
}

/// Why this version has no way to run a plugin like `manifest`.
pub(super) fn unsupported(manifest: &PluginManifest) -> Option<(&'static str, String)> {
    let entry = manifest.entry.get(&PluginSlot::RuntimeOverlay);
    if manifest.tier == PluginTier::ExternalWs {
        return Some((
            "此版本不支持外部渲染器插件",
            "它要连接本机只读输出，桌面端没有提供这个服务。".to_owned(),
        ));
    }
    if manifest.tier == PluginTier::WebPlugin || entry.is_some_and(|path| !path.to_ascii_lowercase().ends_with(".json"))
    {
        return Some((
            "此版本不支持网页插件",
            match entry {
                Some(path) => format!("它的界面是网页文件（{path}），应用内没有网页引擎可以运行它。"),
                None => "应用内没有网页引擎可以运行它。".to_owned(),
            },
        ));
    }
    if manifest.slots.contains(&PluginSlot::AssistantPanel) {
        return Some((
            "此版本不支持助手面板插件",
            "它要在助手面板里显示内容，桌面端没有提供这个位置。".to_owned(),
        ));
    }
    if !manifest.slots.contains(&PluginSlot::RuntimeOverlay) || entry.is_none() || drawn_topics(manifest).is_empty() {
        return Some(("此版本不支持这个插件", "它没有可以显示的悬浮层。".to_owned()));
    }
    None
}

/// The runtime events an overlay of `manifest` draws.
pub(super) fn drawn_topics(manifest: &PluginManifest) -> Vec<RuntimeEventTopic> {
    use RuntimeEventTopic::{Hotkey, KeyDown, KeyUp, Text};
    [Hotkey, KeyDown, KeyUp, Text]
        .into_iter()
        .filter(|topic| {
            // A key shown while it is down has to go when it comes up.
            let asked = if *topic == KeyUp { &KeyDown } else { topic };
            manifest.subscribe.contains(asked)
        })
        .collect()
}

/// The built-in hints `manifest` replaces: of those it names, the ones its
/// overlay draws in full.
pub(super) fn replaced(manifest: &PluginManifest) -> Vec<String> {
    let draws = |topics: &[RuntimeEventTopic]| topics.iter().all(|t| manifest.subscribe.contains(t));
    manifest
        .replaces_native_feedback
        .iter()
        .filter(|key| match key.as_str() {
            "keystrokes" => draws(&[RuntimeEventTopic::Hotkey, RuntimeEventTopic::KeyDown]),
            "text_input" => draws(&[RuntimeEventTopic::Text]),
            _ => false,
        })
        .cloned()
        .collect()
}

/// A change to the hints on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyHint {
    Keys {
        keys: Vec<String>,
        repeat: u32,
        /// They stay until [`KeyHint::Released`].
        held: bool,
        /// How long they show, when what pressed them says so.
        hold_ms: Option<u32>,
    },
    Released(String),
    Text(String),
}

/// What `event` shows, within what the user lets hints show: which keys, in
/// which apps, and whether typed text is hidden.
#[must_use]
pub fn key_hint(event: &RuntimeEvent, feedback: &InputFeedbackConfig) -> Option<KeyHint> {
    // The built-in hints decide what may show; one built for each event has
    // nothing to merge with.
    let mut hud = KeystrokeHud::default();
    let mut hold = None;
    match &event.payload {
        RuntimeEventPayload::KeyUp { key } => return Some(KeyHint::Released(key.clone())),
        RuntimeEventPayload::KeyDown { key, repeat, app_name } => {
            hud.push_key_down(key.clone(), *repeat, app_name.as_deref(), feedback)
        }
        RuntimeEventPayload::Hotkey {
            chord,
            repeat,
            hold_ms,
            app_name,
            ..
        } => {
            hold = *hold_ms;
            hud.push_hotkey(chord.clone(), *repeat, *hold_ms, app_name.as_deref(), feedback);
        }
        RuntimeEventPayload::Text {
            preview,
            char_count,
            masked,
            app_name,
            ..
        } => hud.push_text(preview.clone(), *char_count, *masked, app_name.as_deref(), feedback),
        _ => return None,
    }
    let pill = hud.pills().first()?;
    match &pill.kind {
        PillKind::Hotkey { keys, held } => Some(KeyHint::Keys {
            keys: keys.clone(),
            repeat: pill.repeat,
            held: *held,
            hold_ms: hold,
        }),
        PillKind::Text { text, .. } => Some(KeyHint::Text(text.clone())),
        PillKind::BrowserStep { .. } => None,
    }
}
