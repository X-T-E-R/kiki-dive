//! Field-level fault isolation for `AppConfig`.
//!
//! A bad entry falls back to its default and is reported; everything else in
//! the file still loads. Only a file that is not TOML at all is unreadable. A bad
//! `local_only` counts as on: whoever wrote it wanted nothing sent out.
use super::{AppConfig, FieldIssue, config_detail, is_v1, legacy, looks_secret};
use crate::models::{ModelError, RoutingConfig};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};
use toml_edit::{DocumentMut, Item, TableLike};

/// One configuration entry that was not loaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidField {
    /// Dotted TOML key of the offending entry, quoted where TOML requires it.
    pub path: String,
    /// Sentence for the user explaining why it was rejected.
    pub reason: String,
    /// Redacted, shortened rendering of the rejected value; empty when the
    /// entry is missing rather than wrong.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    /// Dotted key of the subtree that is running on defaults because of it.
    /// Differs from `path` when a connection entry loses its identity.
    pub isolated_path: String,
}

impl InvalidField {
    /// `path：reason`, ready for a log line or an error list.
    #[must_use]
    pub fn describe(&self) -> String {
        format!("{}：{}", self.path, self.reason)
    }
}

/// A configuration with every broken entry replaced by its default, or by the
/// safe value where the default is not one.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedConfig {
    pub config: AppConfig,
    pub invalid_fields: Vec<InvalidField>,
}

/// Load `path`, isolating broken entries. Fails only when the file cannot be
/// read or is not valid TOML.
pub fn load_app_config_lenient(path: &Path) -> Result<LoadedConfig, ModelError> {
    let source = fs::read_to_string(path)
        .map_err(|e| ModelError::Config(format!("Cannot read configuration ({})", e.kind())))?;
    load_app_config_lenient_str(&source)
}

/// [`load_app_config_lenient`] for text already in memory.
pub fn load_app_config_lenient_str(source: &str) -> Result<LoadedConfig, ModelError> {
    let mut doc = parse_document(source)?;
    let (config, isolated) = isolate(&mut doc)?;
    Ok(LoadedConfig {
        config,
        invalid_fields: isolated.into_iter().map(|entry| entry.field).collect(),
    })
}

/// [`load_app_config_lenient`] for a command-line process: names each broken
/// entry on stderr, once.
pub fn load_app_config_announced(path: &Path) -> Result<LoadedConfig, ModelError> {
    static ANNOUNCE: std::sync::Once = std::sync::Once::new();
    let loaded = load_app_config_lenient(path)?;
    if !loaded.invalid_fields.is_empty() {
        ANNOUNCE.call_once(|| {
            for field in &loaded.invalid_fields {
                eprintln!("Setting ignored: {}", field.describe());
            }
        });
    }
    Ok(loaded)
}

pub(super) fn parse_document(source: &str) -> Result<DocumentMut, ModelError> {
    source
        .parse::<DocumentMut>()
        .map_err(|_| ModelError::Config("Invalid configuration TOML".into()))
}

/// Why one strict pass over a document failed.
#[derive(Debug, PartialEq)]
pub(super) enum Problem {
    /// serde rejected the shape of an entry.
    Shape { segments: Vec<String>, message: String },
    /// The typed configuration breaks a rule.
    Rule(FieldIssue),
    /// A pre-v1 file failed; its parser names no key.
    Legacy(String),
}

impl Problem {
    pub(super) fn into_strict_error(self) -> ModelError {
        match self {
            Self::Shape { segments, message } => {
                let path = dotted(&segments);
                let detail = shape_detail(&message);
                ModelError::Config(if path.is_empty() {
                    format!("Invalid configuration fields: {detail}")
                } else {
                    format!("Invalid configuration fields: {path}: {detail}")
                })
            }
            Self::Rule(issue) => issue.into_error(),
            Self::Legacy(detail) => ModelError::Config(detail),
        }
    }
}

/// Neither the current format nor merely empty.
pub(super) fn is_pre_v1(doc: &DocumentMut) -> bool {
    !is_v1(doc)
        && ["routing", "profiles", "verify_roi"]
            .iter()
            .any(|key| doc.contains_key(key))
}

pub(super) fn parse_strict(source: &str) -> Result<AppConfig, Problem> {
    let doc = parse_document(source).map_err(|e| Problem::Legacy(config_detail(e)))?;
    if is_pre_v1(&doc) {
        return RoutingConfig::from_toml_str(source)
            .and_then(|routes| legacy::normalize_v03(&routes))
            .map_err(|e| Problem::Legacy(config_detail(e)));
    }
    let mut config: AppConfig = toml::from_str(source).map_err(|error| Problem::Shape {
        segments: error
            .span()
            .and_then(|span| path_at_span(source, &span))
            .unwrap_or_default(),
        message: error.message().to_owned(),
    })?;
    config.version.get_or_insert(1);
    config.first_issue().map_err(Problem::Rule)?;
    Ok(config)
}

/// Smallest entry whose key or value covers `span`.
fn path_at_span(source: &str, span: &std::ops::Range<usize>) -> Option<Vec<String>> {
    fn covers(outer: Option<std::ops::Range<usize>>, inner: &std::ops::Range<usize>) -> Option<usize> {
        outer
            .filter(|outer| outer.start <= inner.start && inner.end <= outer.end)
            .map(|outer| outer.len())
    }
    fn walk(
        table: &dyn TableLike,
        span: &std::ops::Range<usize>,
        at: &mut Vec<String>,
        best: &mut Option<(usize, Vec<String>)>,
    ) {
        for (name, item) in table.iter() {
            at.push(name.to_owned());
            let key_span = table.key(name).and_then(toml_edit::Key::span);
            for width in [covers(key_span, span), covers(item.span(), span)]
                .into_iter()
                .flatten()
            {
                if best.as_ref().is_none_or(|(smallest, _)| width <= *smallest) {
                    *best = Some((width, at.clone()));
                }
            }
            if let Some(child) = item.as_table_like() {
                walk(child, span, at, best);
            }
            at.pop();
        }
    }
    let doc = toml_edit::Document::parse(source).ok()?;
    let mut best = None;
    walk(doc.as_table(), span, &mut Vec::new(), &mut best);
    best.map(|(_, path)| path)
}

const LOCAL_ONLY: &str = "local_only";

/// An entry taken out of the document, with the exact subtree that went.
pub(super) struct Isolated {
    pub field: InvalidField,
    pub segments: Vec<String>,
}

/// Take broken entries out of `doc` until the rest is a valid configuration.
pub(super) fn isolate(doc: &mut DocumentMut) -> Result<(AppConfig, Vec<Isolated>), ModelError> {
    let mut isolated = Vec::new();
    loop {
        let problem = match parse_strict(&doc.to_string()) {
            Ok(config) => return Ok((config, isolated)),
            Err(problem) => problem,
        };
        let Some(culprit) = locate(doc, &problem) else {
            return Err(problem.into_strict_error());
        };
        let segments = isolation_root(&culprit);
        let missing = match &problem {
            Problem::Shape { message, .. } => missing_field(message),
            _ => None,
        };
        let (path, value) = match missing {
            Some(name) => {
                let mut path = culprit.clone();
                path.push(name.to_owned());
                (path, String::new())
            }
            None => {
                let value = entry(doc, &culprit).map(|item| safe_value(&culprit, item));
                (culprit, value.unwrap_or_default())
            }
        };
        let mut reason = human_reason(&problem);
        let shut = segments == [LOCAL_ONLY] && entry(doc, &segments).is_some_and(|item| item.as_bool().is_none());
        if shut {
            reason.push_str("；改好之前按已开启处理，模型只用本机服务");
        }
        isolated.push(Isolated {
            field: InvalidField {
                path: dotted(&path),
                reason,
                value,
                isolated_path: dotted(&segments),
            },
            segments: segments.clone(),
        });
        if shut {
            doc[LOCAL_ONLY] = toml_edit::value(true);
        } else if remove(doc, &segments).is_none() {
            return Err(problem.into_strict_error());
        }
    }
}

/// Find the entry to blame. A rule may name a key that is absent (a required
/// partner) or a whole table (a nested validator), so candidates below the
/// nearest existing ancestor are confirmed by removing them.
fn locate(doc: &DocumentMut, problem: &Problem) -> Option<Vec<String>> {
    let named: &[String] = match problem {
        Problem::Shape { segments, .. } => {
            if !segments.is_empty() && entry(doc, segments).is_some() {
                return Some(segments.clone());
            }
            &[]
        }
        Problem::Rule(issue) => &issue.segments,
        Problem::Legacy(_) => &[],
    };
    let mut anchor = named;
    while !anchor.is_empty() && entry(doc, anchor).is_none() {
        anchor = &anchor[..anchor.len() - 1];
    }
    let table = match entry(doc, anchor) {
        None => Some(doc.as_table() as &dyn TableLike),
        Some(item) => item.as_table_like(),
    };
    let Some(table) = table else {
        return Some(anchor.to_vec());
    };
    let clears = |path: &Vec<String>| {
        let mut trial = doc.clone();
        remove(&mut trial, path);
        match parse_strict(&trial.to_string()) {
            Ok(_) => true,
            // Taking out a required key only trades one error for another.
            Err(Problem::Shape { message, .. }) if missing_field(&message).is_some() => false,
            Err(next) => next != *problem,
        }
    };
    let mut leaves = Vec::new();
    collect_leaves(table, &mut anchor.to_vec(), &mut leaves);
    if let Some(leaf) = leaves.iter().find(|leaf| clears(leaf)) {
        return Some(leaf.clone());
    }
    if anchor.is_empty() {
        return doc
            .iter()
            .map(|(name, _)| vec![name.to_owned()])
            .find(|path| clears(path));
    }
    Some(anchor.to_vec())
}

fn collect_leaves(table: &dyn TableLike, at: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    for (name, item) in table.iter() {
        at.push(name.to_owned());
        match item.as_table_like() {
            Some(child) => collect_leaves(child, at, out),
            None => out.push(at.clone()),
        }
        at.pop();
    }
}

/// Entries that describe a connection or a program: defaulting where data is
/// sent, which credential is used, or what gets launched would silently act on
/// something the user never configured, so those keys take the whole entry out.
/// Keys listed here are plain tuning and are isolated on their own.
const CONNECTION_TABLES: [(&[&str], &[&str]); 5] = [
    (
        &["providers"],
        &[
            "display_name",
            "dialect",
            "model",
            "thinking",
            "reasoning_effort",
            "vision",
            "vision_max_edge",
            "vision_detail",
            "cache",
            "timeout_secs",
        ],
    ),
    (
        &["tts_profiles"],
        &["model", "voice", "format", "verified_pcm_24k_stream"],
    ),
    (&["uplinks"], &[]),
    (&["tools", "mcp", "servers"], &[]),
    (&["targets", "devices"], &[]),
];

fn isolation_root(path: &[String]) -> Vec<String> {
    for (table, tunables) in CONNECTION_TABLES {
        let entry_len = table.len() + 1;
        if path.len() > entry_len
            && path.iter().zip(table).all(|(have, want)| have == want)
            && !tunables.contains(&path[entry_len].as_str())
        {
            return path[..entry_len].to_vec();
        }
    }
    path.to_vec()
}

pub(super) fn entry<'a>(doc: &'a DocumentMut, path: &[String]) -> Option<&'a Item> {
    let (last, parents) = path.split_last()?;
    let mut table = doc.as_table() as &dyn TableLike;
    for name in parents {
        table = table.get(name)?.as_table_like()?;
    }
    table.get(last)
}

pub(super) fn remove(doc: &mut DocumentMut, path: &[String]) -> Option<Item> {
    let (last, parents) = path.split_last()?;
    let mut table = doc.as_table_mut() as &mut dyn TableLike;
    for name in parents {
        table = table.get_mut(name)?.as_table_like_mut()?;
    }
    table.remove(last)
}

/// Join key segments the way they would be written in TOML.
pub(super) fn dotted(segments: &[impl AsRef<str>]) -> String {
    segments
        .iter()
        .map(|name| toml_edit::Key::new(name.as_ref()).to_string())
        .collect::<Vec<_>>()
        .join(".")
}

fn missing_field(message: &str) -> Option<&str> {
    message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split('`').next())
}

/// serde messages quote the rejected value; keep only what was expected.
fn shape_detail(message: &str) -> String {
    if let Some(name) = missing_field(message) {
        return format!("missing field `{name}`");
    }
    match message.split_once("expected ") {
        Some((_, expected)) if message.starts_with("invalid ") || message.starts_with("unknown ") => {
            format!("expected {}", expected.lines().next().unwrap_or_default())
        }
        _ => "unrecognized value".to_owned(),
    }
}

fn human_reason(problem: &Problem) -> String {
    match problem {
        Problem::Rule(issue) => issue.human.clone(),
        Problem::Legacy(_) => "旧版配置内容无效".to_owned(),
        Problem::Shape { message, .. } => human_shape(message),
    }
}

fn human_shape(message: &str) -> String {
    if let Some(name) = missing_field(message) {
        return format!("缺少必填项 {name}");
    }
    let expected = message
        .split_once("expected ")
        .map_or("", |(_, rest)| rest.lines().next().unwrap_or_default());
    let wanted = match expected {
        "u8" => "0 到 255 的整数",
        "u16" => "0 到 65535 的整数",
        "u32" | "u64" | "u128" | "usize" => "非负整数",
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" => "整数",
        "f32" | "f64" => "数字",
        "a boolean" => "true 或 false",
        "a string" => "文本",
        other if other.starts_with("a sequence") => "列表",
        other if other.starts_with("struct ") || other.starts_with("a map") => "配置节",
        _ => "",
    };
    if message.starts_with("unknown variant") {
        let options = expected
            .trim_start_matches("one of ")
            .replace('`', "")
            .replace(" or ", "、")
            .replace(", ", "、");
        return if options.is_empty() {
            "不认识的取值".to_owned()
        } else {
            format!("不认识的取值，可选：{options}")
        };
    }
    let problem = if message.starts_with("invalid value") {
        "超出允许范围"
    } else if message.starts_with("invalid type") {
        "类型不对"
    } else {
        "内容无法识别"
    };
    if wanted.is_empty() {
        problem.to_owned()
    } else {
        format!("{problem}，应为{wanted}")
    }
}

/// Translate the wording shared by the nested validators and by what resolves a
/// model service.
#[must_use]
pub fn human_rule(detail: &str) -> String {
    let detail = ["invalid model configuration: ", "Invalid model configuration: "]
        .iter()
        .find_map(|prefix| detail.strip_prefix(prefix))
        .unwrap_or(detail);
    match detail {
        _ if detail.starts_with("Unsupported wire protocol") => return "不支持的协议".to_owned(),
        _ if detail.starts_with("Unsupported provider kind") => return "不支持的服务类型".to_owned(),
        _ if detail.ends_with("is missing a required 'model' field") => return "没有填模型".to_owned(),
        _ if detail.starts_with("Qwen Realtime requires") => {
            return "需要填写有效的工作空间 ID，或自定义服务地址".to_owned();
        }
        "A model endpoint is required" => return "没有填服务地址".to_owned(),
        "Provider does not support this role" => return "不能用于此处".to_owned(),
        "Model override cannot be empty" => return "模型不能为空".to_owned(),
        "Invalid vision detail setting" => return "需为 auto、high、low 或 original".to_owned(),
        "Invalid provider kind or model" => {
            return "类型和模型不能为空".to_owned();
        }
        _ if detail == "Invalid model endpoint" || detail.starts_with("Expected an HTTP") => {
            return "地址无效，需为不带账号和查询参数的 http(s) 或 ws(s) 地址".to_owned();
        }
        _ => {}
    }
    let lower = detail.to_ascii_lowercase();
    if ["credential", "secret"].iter().any(|word| lower.contains(word)) {
        return "疑似包含密钥，或密钥名称无效".to_owned();
    }
    let Some((_, rule)) = detail.split_once("must ") else {
        return "取值无效".to_owned();
    };
    let rule = rule.strip_prefix("be ").unwrap_or(rule);
    let (zero, rule) = match rule.strip_prefix("0 (") {
        Some(rest) => match rest.split_once(") or ") {
            Some((_, rest)) => ("0（自动或不限），或", rest),
            None => ("", rule),
        },
        None => ("", rule),
    };
    let range = rule
        .strip_prefix("between ")
        .and_then(|rest| rest.split_once(" and "))
        .or_else(|| rule.strip_prefix("within ").and_then(|rest| rest.split_once("..=")));
    if let Some((low, high)) = range {
        let high = high.split_whitespace().next().unwrap_or(high);
        return format!("需为{zero}在 {low} 到 {high} 之间");
    }
    if let Some(floor) = rule.strip_prefix("at least ") {
        let floor = floor.split_whitespace().next().unwrap_or(floor);
        return format!("不能小于 {floor}");
    }
    if let Some(other) = rule.strip_prefix("not exceed ") {
        return format!("不能超过 {other}");
    }
    if rule.starts_with("greater than 0") {
        return "必须大于 0".to_owned();
    }
    if rule.starts_with("not be empty") || rule.starts_with("not be blank") {
        return "不能为空".to_owned();
    }
    "取值无效".to_owned()
}

const VALUE_PREVIEW_CHARS: usize = 40;

/// Render a rejected value for display. Anything that could be a credential is
/// withheld; addresses keep only scheme and host.
pub(super) fn safe_value(path: &[String], item: &Item) -> String {
    const HIDDEN: &str = "（已隐藏）";
    let sensitive_key = path.iter().any(|name| {
        let name = name.to_ascii_lowercase();
        ["key", "token", "secret", "password", "credential", "auth", "env", "header"]
            .iter()
            .any(|word| name.contains(word))
    });
    if let Some(table) = item.as_table_like() {
        return format!("（配置节，{} 项）", table.len());
    }
    let Some(value) = item.as_value() else {
        return "（列表）".to_owned();
    };
    match value {
        toml_edit::Value::Array(list) => format!("（列表，{} 项）", list.len()),
        toml_edit::Value::String(text) => {
            let text = text.value();
            if sensitive_key || looks_secret(text) || super::prose_has_secret(text) {
                return HIDDEN.to_owned();
            }
            if let Some((scheme, rest)) = text.split_once("://") {
                let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
                return if host.contains('@') {
                    HIDDEN.to_owned()
                } else {
                    shorten(&format!("{scheme}://{host}"))
                };
            }
            shorten(&cua_contract::sanitize_preserving_whitespace(text, true))
        }
        other => other.clone().decorated("", "").to_string(),
    }
}

fn shorten(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(VALUE_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(source: &str) -> LoadedConfig {
        load_app_config_lenient_str(source).expect("only TOML syntax errors are fatal")
    }

    fn paths(loaded: &LoadedConfig) -> Vec<&str> {
        loaded.invalid_fields.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn a_bad_field_only_resets_itself() {
        let source = r#"
version = 1
[ui]
skin = "reef"
hud_scale = "big"
[control]
wake_words = ["kiki", " "]
early_asr_ms = -5
execution_mode = "warp"
pacing = "fast"
[skydive]
model = "sd-fast"
history_retention_days = 70000
[skydive.video]
width = 1281
fps = 30
[chat]
auto_compact_tokens = -1
system_prompt = "keep"
"#;
        let loaded = load(source);
        let mut bad = paths(&loaded);
        bad.sort_unstable();
        assert_eq!(
            bad,
            [
                "chat.auto_compact_tokens",
                "control.early_asr_ms",
                "control.execution_mode",
                "control.wake_words",
                "skydive.history_retention_days",
                "skydive.video.width",
                "ui.hud_scale",
            ]
        );
        let defaults = AppConfig::default();
        let config = &loaded.config;
        assert_eq!(config.ui.skin.as_str(), "reef");
        assert_eq!(config.ui.hud_scale, None);
        assert_eq!(config.control.pacing, crate::control::ActionPacing::Fast);
        assert_eq!(config.control.execution_mode, defaults.control.execution_mode);
        assert_eq!(config.skydive.model, "sd-fast");
        assert_eq!(config.skydive.video.fps, 30);
        assert_eq!(config.skydive.video.width, defaults.skydive.video.width);
        assert_eq!(config.chat.system_prompt, "keep");
        for field in &loaded.invalid_fields {
            assert!(!field.reason.is_empty() && !field.reason.contains("expected"), "{field:?}");
            assert_eq!(field.path, field.isolated_path);
        }
        let retention = loaded
            .invalid_fields
            .iter()
            .find(|f| f.path == "skydive.history_retention_days")
            .unwrap();
        assert_eq!(retention.value, "70000");
        assert_eq!(retention.reason, "超出允许范围，应为0 到 65535 的整数");
    }

    #[test]
    fn a_broken_local_only_keeps_everything_local() {
        for bad in ["\"yes\"", "1", "\"flase\"", "[false]"] {
            let loaded = load(&format!(
                "version = 1\nlocal_only = {bad}\n[control]\nexecution_mode = \"loose\"\n[routing]\nbrain = \"cloud\"\n[providers.cloud]\nkind = \"openai\"\nmodel = \"gpt-4o\"\n"
            ));
            assert!(loaded.config.local_only, "{bad}");
            assert_eq!(paths(&loaded), ["control.execution_mode", "local_only"], "{bad}");
            assert!(loaded.invalid_fields[1].reason.contains("按已开启处理"), "{bad}");
            assert!(!loaded.invalid_fields[0].reason.contains("按已开启处理"));
            assert_eq!(loaded.config.control.execution_mode, Default::default());
            assert_eq!(loaded.config.routing.brain.provider(), "cloud", "the choice itself is kept");
        }
        assert!(!load("version = 1\n").config.local_only);
        assert!(!load("version = 1\nlocal_only = false\n").config.local_only);
    }

    #[test]
    fn a_bad_tool_result_budget_is_dropped_alone_and_survives_a_save() {
        for bad in ["-1", "\"64k\"", "1.5", "true", "[16384]"] {
            let source = format!(
                "version = 1\n[skydive]\nmax_tool_result_bytes = {bad} # mine\nreasoning_effort = \"low\"\nstroke_settle_ms = 9\n[control]\npacing = \"fast\"\n"
            );
            let loaded = load(&source);
            assert_eq!(paths(&loaded), ["skydive.max_tool_result_bytes"], "{bad}");
            let config = &loaded.config;
            assert_eq!(config.skydive.max_tool_result_bytes, None, "{bad}");
            assert_eq!(config.skydive.reasoning_effort, "low", "{bad}");
            assert_eq!(config.skydive.stroke_settle_ms, 9, "{bad}");
            assert_eq!(config.control.pacing, crate::control::ActionPacing::Fast);

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("deskdive.toml");
            std::fs::write(&path, &source).unwrap();
            let report = crate::config::persist::update_app_config(&path, |config| {
                config.skydive.reasoning_effort = "high".into();
                vec!["skydive.reasoning_effort".into()]
            })
            .unwrap();
            assert!(report.rejected.is_empty(), "{bad}: {:?}", report.rejected);
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(
                saved.contains(&format!("max_tool_result_bytes = {bad} # mine"))
                    && saved.contains("reasoning_effort = \"high\""),
                "{saved}"
            );
        }
        let kept = load("version = 1\n[skydive]\nmax_tool_result_bytes = 0\n");
        assert!(kept.invalid_fields.is_empty());
        assert_eq!(kept.config.skydive.max_tool_result_bytes, Some(0));
    }

    #[test]
    fn an_unknown_quality_policy_is_dropped_alone() {
        let loaded = load(
            "version = 1\n[skydive.video]\nquality_policy = \"best\"\nbitrate_bps = 2000000\n",
        );
        assert_eq!(paths(&loaded), ["skydive.video.quality_policy"]);
        let video = &loaded.config.skydive.video;
        assert_eq!(video.quality_policy, crate::config::SkydiveVideoQualityPolicy::Manual);
        assert_eq!(video.bitrate_bps, 2_000_000);
    }

    #[test]
    fn a_wrong_typed_section_keeps_the_other_sections() {
        let loaded = load("version = 1\nchat = 5\n[ui]\nskin = \"reef\"\n[control.verify_roi]\nx = 1\ny = 1\n");
        assert_eq!(paths(&loaded), ["chat", "control.verify_roi.width"]);
        assert_eq!(loaded.invalid_fields[1].isolated_path, "control.verify_roi");
        assert_eq!(loaded.config.ui.skin.as_str(), "reef");
        assert_eq!(loaded.config.control.verify_roi, None);
    }

    #[test]
    fn nested_validators_are_narrowed_to_the_leaf() {
        let loaded = load(
            "version = 1\n[ui.feedback]\nhold_ms = 7\nfade_ms = 900\nscale = 9.5\nstray = true\n[ui.plugins]\nenabled_plugins = [\"a\"]\nstray = 1\n[ui.media_transform]\njpeg_quality = 0\nmax_edge_px = 1600\n",
        );
        assert_eq!(
            paths(&loaded),
            ["ui.feedback.hold_ms", "ui.feedback.scale", "ui.media_transform.jpeg_quality"]
        );
        assert_eq!(loaded.config.ui.feedback.fade_ms, 900);
        assert_eq!(loaded.config.ui.plugins.enabled_plugins, ["a"]);
        assert_eq!(loaded.config.ui.media_transform.max_edge_px, 1600);
        assert_eq!(loaded.invalid_fields[0].reason, "需为0（自动或不限），或在 100 到 60000 之间");
    }

    #[test]
    fn what_is_wrong_with_a_service_is_told_apart() {
        for (setting, reason) in [
            ("protocol = \"smoke-signals\"", "不支持的协议"),
            ("vision_detail = \"huge\"", "需为 auto、high、low 或 original"),
            ("model = \"   \"", "类型和模型不能为空"),
        ] {
            let loaded = load(&format!("version = 1\n[providers.lan]\nkind = \"vllm\"\n{setting}\n"));
            assert_eq!(loaded.invalid_fields.len(), 1, "{setting}");
            assert_eq!(loaded.invalid_fields[0].reason, reason);
        }
        // `0` means unlimited timeout / no image downscaling and must load cleanly.
        let unlimited = load(
            "version = 1\n[control]\nmodel_timeout_secs = 0\n[providers.lan]\nkind = \"vllm\"\nmodel = \"m\"\ntimeout_secs = 0\nvision_max_edge = 0\n",
        );
        assert!(unlimited.invalid_fields.is_empty(), "{:?}", unlimited.invalid_fields);
        assert_eq!(unlimited.config.control.model_timeout_secs, Some(0));
        assert_eq!(unlimited.config.providers["lan"].timeout_secs, Some(0));
        assert_eq!(unlimited.config.providers["lan"].vision_max_edge, Some(0));
    }

    #[test]
    fn unknown_keys_in_feedback_and_plugins_are_not_errors() {
        let source = "version = 1\n[ui.feedback]\nretired_toggle = true\n[ui.feedback.scene_overrides.game]\nretired = 1\n[ui.plugins]\nretired = \"x\"\n";
        assert!(AppConfig::from_toml_str(source).is_ok());
        assert!(load(source).invalid_fields.is_empty());
    }

    #[test]
    fn a_route_to_a_deleted_provider_is_that_routes_own_error() {
        let loaded = load(
            "version = 1\n[routing]\nbrain = \"kept\"\ndecide = \"gone\"\nbrain_fallbacks = [\"gone\"]\n[assist]\nvision = \"gone\"\n[providers.kept]\nkind = \"ollama\"\nmodel = \"qwen\"\n",
        );
        let mut bad = paths(&loaded);
        bad.sort_unstable();
        assert_eq!(bad, ["assist.vision", "routing.brain_fallbacks", "routing.decide"]);
        assert_eq!(loaded.config.routing.brain.provider(), "kept");
        assert_eq!(loaded.config.routing.decide.provider(), "local");
        assert!(loaded.config.providers.contains_key("kept"));
        assert!(
            loaded.invalid_fields.iter().all(|f| f.reason == "指向的服务不存在"),
            "{:?}",
            loaded.invalid_fields
        );
    }

    #[test]
    fn a_connection_without_identity_is_dropped_whole_but_tuning_is_not() {
        let loaded = load(
            r#"version = 1
[routing]
brain = "bad"
[providers.bad]
kind = "openai-compat"
model = "m"
endpoint = 5
[providers."slow.one"]
kind = "openai-compat"
model = "m"
endpoint = "http://127.0.0.1:1/v1"
vision_detail = "huge"
[tools.mcp.servers.docs]
name = "Docs"
command = ["not", "a", "string"]
[uplinks.nokind]
executable = "editor"
"#,
        );
        let isolated: Vec<_> = loaded
            .invalid_fields
            .iter()
            .map(|f| (f.path.as_str(), f.isolated_path.as_str()))
            .collect();
        assert!(isolated.contains(&("providers.bad.endpoint", "providers.bad")), "{isolated:?}");
        assert!(isolated.contains(&("routing.brain", "routing.brain")), "{isolated:?}");
        assert!(
            isolated.contains(&(
                "providers.\"slow.one\".vision_detail",
                "providers.\"slow.one\".vision_detail"
            )),
            "{isolated:?}"
        );
        assert!(
            isolated.contains(&("tools.mcp.servers.docs.command", "tools.mcp.servers.docs")),
            "{isolated:?}"
        );
        assert!(isolated.contains(&("uplinks.nokind.kind", "uplinks.nokind")), "{isolated:?}");
        let slow = &loaded.config.providers["slow.one"];
        assert_eq!((slow.vision_detail.as_deref(), slow.model.as_deref()), (None, Some("m")));
        assert!(!loaded.config.providers.contains_key("bad"));
    }

    #[test]
    fn an_unnamed_server_does_not_take_the_others_with_it() {
        let loaded = load(
            r#"version = 1
[tools.mcp.servers.""]
name = "No id"
command = "a"
[tools.mcp.servers.blank]
name = " "
command = "b"
[tools.mcp.servers.docs]
name = "Docs"
command = "c"
[tools.mcp.servers.untitled]
command = "d"
"#,
        );
        let mut isolated: Vec<_> =
            loaded.invalid_fields.iter().map(|f| f.isolated_path.as_str()).collect();
        isolated.sort_unstable();
        assert_eq!(
            isolated,
            [
                "tools.mcp.servers.\"\"",
                "tools.mcp.servers.blank",
                "tools.mcp.servers.untitled"
            ]
        );
        let kept: Vec<_> = loaded.config.tools.mcp.servers.keys().collect();
        assert_eq!(kept, ["docs"]);
    }

    #[test]
    fn a_partner_requirement_disables_the_dependent_switch() {
        let loaded = load(
            "version = 1\n[control]\nwake_enabled = true\n[control.speech_eot]\nenabled = true\nendpoint = \"http://example.com/eot\"\nthreshold = 0.4\n",
        );
        assert_eq!(
            paths(&loaded),
            ["control.speech_eot.endpoint", "control.speech_eot.enabled"]
        );
        let eot = loaded.config.control.speech_eot.unwrap();
        assert!(!eot.enabled);
        assert_eq!(eot.threshold, Some(0.4));
    }

    #[test]
    fn channel_and_tts_rules_name_the_channel_key() {
        let loaded = load(
            "version = 1\n[channels.im.delivery]\nmode = \"sync_with_audio\"\n[channels.im.delivery.tts]\nbackend = \"openai_compatible\"\nprofile = \"ghost\"\n",
        );
        assert_eq!(loaded.invalid_fields[0].path, "channels.im.delivery.tts.profile");
        assert!(
            loaded
                .invalid_fields
                .iter()
                .all(|f| f.path.starts_with("channels.im.delivery.tts.")),
            "{:?}",
            loaded.invalid_fields
        );
    }

    #[test]
    fn reported_values_never_carry_credentials() {
        let loaded = load(
            r#"version = 1
[chat]
system_prompt = "Authorization: Bearer abcdef1234567890"
[providers.a]
kind = "openai-compat"
model = "m"
api_key_env = "sk-live-abcdef1234567890"
endpoint = "https://user:hunter2@example.com/v1?token=abc"
[providers.b]
kind = "openai-compat"
model = "m"
endpoint = "https://user:hunter2@example.com/v1?token=abc"
"#,
        );
        let report = serde_json::to_string(&loaded.invalid_fields).unwrap();
        for secret in ["abcdef1234567890", "hunter2", "token=abc"] {
            assert!(!report.contains(secret), "{report}");
        }
        assert!(paths(&loaded).contains(&"chat.system_prompt"));
        for name in ["a", "b"] {
            assert!(!loaded.config.providers.contains_key(name));
        }
        let strict = AppConfig::from_toml_str(
            "version = 1\n[control]\nexecution_mode = \"sk-live-abcdef1234567890\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(strict.contains("control.execution_mode") && !strict.contains("sk-live"), "{strict}");
    }

    #[test]
    fn ordinary_words_with_a_key_prefix_are_prose() {
        let source = "version = 1\n[chat]\nsystem_prompt = \"use sk-learn and sk-image, never eyjafjall\"\n[skydive]\ninstructions = \"prefer sk-learn\"\n";
        assert!(load(source).invalid_fields.is_empty());
    }

    #[test]
    fn unversioned_files_with_only_new_sections_are_read() {
        for (section, check) in [
            ("[media]\nmax_edge = 1234\n", "media"),
            ("[a11y]\nmax_depth = 9\n", "a11y"),
            ("[voice]\ndefault_idle_unload_secs = 0\n", "voice"),
        ] {
            let config = AppConfig::from_toml_str(section).unwrap_or_else(|e| panic!("{check}: {e}"));
            assert_eq!(config.version, Some(1), "{check}");
        }
        assert_eq!(
            AppConfig::from_toml_str("[media]\nmax_edge = 1234\n").unwrap().media.max_edge,
            Some(1234)
        );
    }

    #[test]
    fn broken_syntax_is_the_only_fatal_error() {
        assert!(load_app_config_lenient_str("version = 1\n[ui\nskin = 1").is_err());
        assert!(load_app_config_lenient_str("").unwrap().invalid_fields.is_empty());
        let future = load("version = 2\n[ui]\nskin = \"reef\"\n");
        assert_eq!(paths(&future), ["version"]);
        assert_eq!(future.config.ui.skin.as_str(), "reef");
    }
}
