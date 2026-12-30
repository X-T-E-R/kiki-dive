//! What the voice contract's values are called on this page.

use std::collections::BTreeMap;

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, CleanupItemKind, DeleteOutcome, DeleteVoiceModelResult, DownloadJob, DownloadJobPhase,
    InputCapability, InstalledPackageReceipt, ModelCatalogEntry, ModelPackageSpec, OutputCapability, PackageRef,
    VoiceBinding, VoiceInventory, VoiceSlotPhase, VoiceSlotState,
};
use serde_json::Value;

use crate::ui::Tone;

pub fn bytes(count: Option<u64>) -> String {
    const KB: f64 = 1024.0;
    let Some(count) = count else {
        return "待获取".to_owned();
    };
    let n = count as f64;
    if n < KB {
        format!("{count} B")
    } else if n < KB * KB {
        format!("{:.1} KB", n / KB)
    } else if n < 100.0 * KB * KB {
        format!("{:.1} MB", n / (KB * KB))
    } else if n < KB * KB * KB {
        format!("{:.0} MB", n / (KB * KB))
    } else {
        format!("{:.2} GB", n / (KB * KB * KB))
    }
}

pub fn speed(bytes_per_second: f64) -> String {
    let whole = if bytes_per_second.is_finite() {
        bytes_per_second.max(0.0) as u64
    } else {
        0
    };
    format!("{}/s", bytes(Some(whole)))
}

/// The bytes of every file of `package`, when each is known.
pub fn package_bytes(package: &ModelPackageSpec, expanded: bool) -> Option<u64> {
    if package.sources.is_empty() {
        return None;
    }
    package
        .sources
        .iter()
        .map(|a| if expanded { a.expanded_bytes } else { a.bytes })
        .sum()
}

pub fn engine(id: &str) -> &str {
    match id {
        "sherpa" => "Sherpa",
        "transcribe_cpp" => "Handy (transcribe.cpp)",
        "audio_cpp" => "audio.cpp",
        "winrt" => "本机系统语音",
        "script" => "自定义脚本",
        "http" => "自定义 HTTP API",
        other => other,
    }
}

pub const fn kind(kind: CatalogEntryKind) -> &'static str {
    match kind {
        CatalogEntryKind::Asr => "识别",
        CatalogEntryKind::Tts => "合成",
        CatalogEntryKind::Runtime => "运行时",
        CatalogEntryKind::Asset => "辅助件",
    }
}

pub const fn cleanup(kind: CleanupItemKind) -> &'static str {
    match kind {
        CleanupItemKind::OrphanPackage => "未引用旧版包",
        CleanupItemKind::UncommittedStaging => "未提交暂存目录",
        CleanupItemKind::FailedTemp => "失败残留文件",
        CleanupItemKind::ResumablePartial => "可续传断点",
        CleanupItemKind::PendingDelete => "待清理旧文件",
    }
}

pub const fn job_phase(phase: DownloadJobPhase) -> &'static str {
    match phase {
        DownloadJobPhase::Queued => "排队中",
        DownloadJobPhase::Resolving => "解析源",
        DownloadJobPhase::Downloading => "下载中",
        DownloadJobPhase::Verifying => "校验中",
        DownloadJobPhase::Extracting => "解包中",
        DownloadJobPhase::Committing => "写入收据",
        DownloadJobPhase::Installed => "已安装",
        DownloadJobPhase::Cancelling => "正在取消",
        DownloadJobPhase::Paused => "已暂停",
        DownloadJobPhase::Cancelled => "已取消",
        DownloadJobPhase::Failed => "失败",
    }
}

/// Where a job is. One stopped with its part kept is paused, whatever stopped it.
pub fn job_state(job: &DownloadJob) -> &'static str {
    job_phase(job.phase)
}

/// A language by its code, or the code when it has no name here.
pub fn language(code: &str) -> String {
    LANGUAGES
        .iter()
        .find(|(known, _)| *known == code)
        .map_or_else(|| code.to_owned(), |(_, name)| (*name).to_owned())
}

/// The languages looked for most, first.
pub const LANGUAGES: [(&str, &str); 20] = [
    ("zh", "中文"),
    ("en", "英语"),
    ("yue", "粤语"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("es", "西班牙语"),
    ("pt", "葡萄牙语"),
    ("it", "意大利语"),
    ("ru", "俄语"),
    ("nl", "荷兰语"),
    ("pl", "波兰语"),
    ("ar", "阿拉伯语"),
    ("hi", "印地语"),
    ("vi", "越南语"),
    ("th", "泰语"),
    ("id", "印尼语"),
    ("tr", "土耳其语"),
    ("multilingual", "多语种"),
];

/// A few of an entry's languages, and how many there are.
pub fn languages(codes: &[String]) -> String {
    const SHOWN: usize = 4;
    if codes.is_empty() {
        return "通用".to_owned();
    }
    let mut ordered: Vec<&String> = codes.iter().collect();
    ordered.sort_by_key(|code| {
        LANGUAGES
            .iter()
            .position(|(known, _)| known == code)
            .unwrap_or(LANGUAGES.len())
    });
    let names: Vec<String> = ordered.iter().take(SHOWN).map(|c| language(c)).collect();
    let names = names.join("、");
    if codes.len() > SHOWN {
        format!("{names} 等 {} 种", codes.len())
    } else {
        names
    }
}

/// Whether `job` is still in the queue: at work, paused or failed.
pub fn queued(job: &DownloadJob) -> bool {
    !matches!(job.phase, DownloadJobPhase::Installed | DownloadJobPhase::Cancelled)
}

pub fn progress(job: &DownloadJob) -> String {
    let mut text = match job.total_bytes.filter(|total| *total > 0) {
        Some(total) => {
            let percent = (job.received_bytes as f64 / total as f64 * 100.0).min(100.0);
            format!(
                "{percent:.0}% · {} / {}",
                bytes(Some(job.received_bytes)),
                bytes(Some(total))
            )
        }
        None => format!("已接收 {} · 总大小待获取", bytes(Some(job.received_bytes))),
    };
    if job.phase == DownloadJobPhase::Downloading {
        text.push_str(" · ");
        text.push_str(&speed(job.bytes_per_second));
    }
    text
}

/// A package id without the prefix that tells its engine.
fn plain_id(id: &str) -> String {
    let bare = match id.split_once(':') {
        Some((engine, rest)) if !engine.is_empty() && engine.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            rest
        }
        _ => id,
    };
    bare.replace('/', " · ")
}

pub fn receipt<'a>(inventory: &'a VoiceInventory, package: &PackageRef) -> Option<&'a InstalledPackageReceipt> {
    inventory.installed.iter().find(|r| r.package == *package)
}

pub fn entry<'a>(inventory: &'a VoiceInventory, package: &PackageRef) -> Option<&'a ModelCatalogEntry> {
    inventory
        .entries
        .iter()
        .find(|e| e.id == package.id && e.revision == package.revision)
        .or_else(|| inventory.entries.iter().find(|e| e.id == package.id))
}

pub fn package_name(inventory: &VoiceInventory, package: &PackageRef) -> String {
    receipt(inventory, package)
        .map(|r| r.name.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| entry(inventory, package).map(|e| e.name.clone()))
        .unwrap_or_else(|| plain_id(&package.id))
}

/// A package with the build of it that is meant.
pub fn package_title(inventory: &VoiceInventory, package: &PackageRef) -> String {
    let name = package_name(inventory, package);
    if package.package_key.is_empty() {
        name
    } else {
        format!("{name} · {}", package.package_key)
    }
}

/// `None` for a slot that uses nothing.
pub fn binding(inventory: Option<&VoiceInventory>, binding: &VoiceBinding) -> Option<String> {
    Some(match binding {
        VoiceBinding::Package { package, .. } => match inventory {
            Some(inventory) => package_title(inventory, package),
            None => format!("{} · {}", plain_id(&package.id), package.package_key),
        },
        VoiceBinding::Profile { profile_id } => inventory
            .and_then(|i| i.providers.iter().find(|p| p.id == *profile_id))
            .map_or_else(|| profile_id.clone(), |p| p.name.clone()),
        VoiceBinding::SystemVoice { voice: Some(voice) } => format!("本机系统语音（{voice}）"),
        VoiceBinding::SystemVoice { voice: None } => "本机系统语音".to_owned(),
        VoiceBinding::NativeEngine => "引擎原音".to_owned(),
        VoiceBinding::Disabled => return None,
    })
}

pub fn slot_phase(state: Option<&VoiceSlotState>) -> (String, Tone) {
    let Some(state) = state else {
        return ("未配置".to_owned(), Tone::Neutral);
    };
    if state.active == VoiceBinding::Disabled && state.desired == VoiceBinding::Disabled {
        return ("未启用".to_owned(), Tone::Neutral);
    }
    match state.phase {
        VoiceSlotPhase::Active => (
            match state.device.as_ref().or(state.actual_backend.as_ref()) {
                Some(device) => format!("使用中 · {device}"),
                None => "使用中".to_owned(),
            },
            Tone::Ok,
        ),
        VoiceSlotPhase::Loading => ("正在切换".to_owned(), Tone::Neutral),
        VoiceSlotPhase::Unloading => ("正在卸载".to_owned(), Tone::Neutral),
        VoiceSlotPhase::Paused => ("已卸载 · 可恢复".to_owned(), Tone::Neutral),
        VoiceSlotPhase::Error => (
            match &state.error {
                Some(error) => format!("失败 · {}", error.message),
                None => "载入失败".to_owned(),
            },
            Tone::Danger,
        ),
        VoiceSlotPhase::Unloaded if state.desired != VoiceBinding::Disabled => {
            ("下次使用生效".to_owned(), Tone::Neutral)
        }
        VoiceSlotPhase::Unloaded => ("已卸载".to_owned(), Tone::Neutral),
    }
}

pub fn capabilities(entry: &ModelCatalogEntry) -> String {
    match entry.kind {
        CatalogEntryKind::Runtime if entry.hardware.is_empty() => "推理运行时".to_owned(),
        CatalogEntryKind::Runtime => entry.hardware.join(" / "),
        CatalogEntryKind::Asr => {
            let has = |feature: &str| entry.capabilities.features.iter().any(|f| f == feature);
            let mut text = if entry.capabilities.input == InputCapability::Online {
                "实时流式".to_owned()
            } else {
                "整句识别".to_owned()
            };
            let extras: Vec<&str> = [("punctuation", "带标点"), ("hotwords", "热词")]
                .into_iter()
                .filter(|(feature, _)| has(feature))
                .map(|(_, label)| label)
                .collect();
            if !extras.is_empty() {
                text.push_str(" · ");
                text.push_str(&extras.join("、"));
            }
            text
        }
        CatalogEntryKind::Tts => {
            let output = match entry.capabilities.output {
                OutputCapability::PcmStream => "流式合成",
                OutputCapability::Sentence => "分句合成",
                OutputCapability::Whole | OutputCapability::None => "整段合成",
            };
            if entry.variant.is_empty() {
                output.to_owned()
            } else {
                format!("{} · {output}", entry.variant)
            }
        }
        CatalogEntryKind::Asset if entry.variant.is_empty() => "辅助模型".to_owned(),
        CatalogEntryKind::Asset => entry.variant.clone(),
    }
}

/// What uses a package, by its name rather than its key.
fn reference(inventory: &VoiceInventory, raw: &str) -> String {
    let raw = raw.trim();
    if let Some(slot) = slot_name(raw) {
        return slot;
    }
    if let Some(package) = PackageRef::parse_canonical_key(raw) {
        return package_title(inventory, &package);
    }
    inventory
        .providers
        .iter()
        .find(|p| p.id == raw)
        .map(|p| p.name.clone())
        .or_else(|| inventory.entries.iter().find(|e| e.id == raw).map(|e| e.name.clone()))
        .unwrap_or_else(|| plain_id(raw))
}

/// A `scope:slot` key of the settings in words.
pub fn slot_name(key: &str) -> Option<String> {
    let (scope, slot) = key.split_once(':')?;
    let slot = match slot {
        "asr" => "识别",
        "refiner" => "二遍精修",
        "tts" => "播报",
        _ => return None,
    };
    Some(match scope {
        "all" => slot.to_owned(),
        "chat" => format!("通用对话的{slot}"),
        "skydive" => format!("SkyDive 的{slot}"),
        _ => return None,
    })
}

pub fn references(inventory: &VoiceInventory, raw: &[String]) -> String {
    let mut names: Vec<String> = Vec::new();
    for item in raw {
        let name = reference(inventory, item);
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        String::new()
    } else {
        format!("（引用方：{}）", names.join("、"))
    }
}

pub fn deleted(inventory: &VoiceInventory, result: &DeleteVoiceModelResult) -> String {
    let by = references(inventory, &result.referenced_by);
    match result.outcome {
        DeleteOutcome::Removed => {
            format!("已移除模型包，释放 {}。", bytes(Some(result.reclaimed_bytes)))
        }
        DeleteOutcome::Unregistered => "已从模型库解除外部登记（原文件未删除）。".to_owned(),
        DeleteOutcome::RetainedByReferences => {
            format!("该包仍被其他模型或任务引用，已保留{by}。")
        }
        DeleteOutcome::PendingCleanup => {
            format!("文件当前被进程占用，已标记为待清理，释放后可再次清理{by}。")
        }
    }
}

/// Models of one engine, kind and family.
#[derive(Clone, Debug, PartialEq)]
pub struct Family {
    pub key: String,
    pub engine: String,
    pub name: String,
    pub kind: CatalogEntryKind,
    pub entries: Vec<ModelCatalogEntry>,
}

/// `entries` by family, the recommended ones first.
pub fn families(entries: impl IntoIterator<Item = ModelCatalogEntry>) -> Vec<Family> {
    let order = |e: &ModelCatalogEntry| (!e.recommended, e.recommended_rank.unwrap_or(u32::MAX), e.name.clone());
    let mut families: BTreeMap<String, Family> = BTreeMap::new();
    for entry in entries {
        let name = if entry.family.is_empty() {
            entry.id.clone()
        } else {
            entry.family.clone()
        };
        let key = format!("{}::{}::{name}", entry.engine, kind(entry.kind));
        families
            .entry(key.clone())
            .or_insert_with(|| Family {
                key,
                engine: entry.engine.clone(),
                name,
                kind: entry.kind,
                entries: Vec::new(),
            })
            .entries
            .push(entry);
    }
    let mut families: Vec<Family> = families.into_values().collect();
    for family in &mut families {
        family.entries.sort_by_key(order);
    }
    families.sort_by_key(|family| order(&family.entries[0]));
    families
}

/// The package a catalog entry's build is installed as.
pub fn package_of(entry: &ModelCatalogEntry, spec: &ModelPackageSpec) -> PackageRef {
    PackageRef {
        id: entry.id.clone(),
        revision: entry.revision.clone(),
        package_key: spec.key.clone(),
        target: entry.targets.first().cloned().unwrap_or_default(),
    }
}

/// What the user picked for a package but has not put to use yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picks {
    pub runtime: Option<PackageRef>,
    /// `None` takes an option back to the package's own.
    pub options: BTreeMap<String, Option<Value>>,
}

/// What a package runs with.
#[derive(Clone, Debug, PartialEq)]
pub struct Setup {
    pub runtime: Option<PackageRef>,
    pub runtime_ready: bool,
    pub options: BTreeMap<String, Value>,
}

/// The runtime and options of `package`: what the user picked, else what the
/// slot uses it with, else the package's own.
pub fn setup(
    inventory: &VoiceInventory,
    package: &PackageRef,
    bound: Option<&VoiceBinding>,
    picks: Option<&Picks>,
) -> Setup {
    let spec = entry(inventory, package).and_then(|e| e.packages.iter().find(|p| p.key == package.package_key));
    let receipt = receipt(inventory, package);
    let choices: Vec<PackageRef> = spec
        .map(|s| {
            s.runtime_choices
                .iter()
                .filter_map(|raw| PackageRef::parse_canonical_key(raw))
                .collect()
        })
        .unwrap_or_default();
    let bound = bound.and_then(|b| match b {
        VoiceBinding::Package {
            package: used,
            runtime,
            options,
        } if used == package => Some((runtime, options)),
        _ => None,
    });
    let runtime = picks
        .and_then(|p| p.runtime.clone())
        .or_else(|| bound.and_then(|(runtime, _)| runtime.clone()))
        .or_else(|| {
            receipt
                .filter(|r| !r.missing_runtime)
                .and_then(|r| r.runtime_ref.clone())
        })
        .or_else(|| {
            // One that is here serves before one to download.
            choices
                .iter()
                .find(|c| self::receipt(inventory, c).is_some())
                .or(choices.first())
                .cloned()
        })
        .or_else(|| receipt.and_then(|r| r.runtime_ref.clone()));
    let runtime_ready = match &runtime {
        Some(runtime) => self::receipt(inventory, runtime).is_some(),
        None => !receipt.is_some_and(|r| r.missing_runtime),
    };
    let mut options = spec.map(|s| s.defaults.clone()).unwrap_or_default();
    if let Some((_, bound)) = bound {
        options.extend(bound.clone());
    }
    if let Some(picks) = picks {
        for (name, value) in &picks.options {
            match value {
                Some(value) => {
                    options.insert(name.clone(), value.clone());
                }
                None => {
                    options.remove(name);
                }
            }
        }
    }
    Setup {
        runtime,
        runtime_ready,
        options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, recommended_rank: Option<u32>, family: &str) -> ModelCatalogEntry {
        serde_json::from_value(serde_json::json!({
            "id": format!("tc:{name}"),
            "revision": "r1",
            "name": name,
            "kind": "asr",
            "engine": "transcribe_cpp",
            "family": family,
            "variant": "",
            "languages": ["zh"],
            "hardware": [],
            "targets": ["win-x64"],
            "recommendedRank": recommended_rank,
            "recommended": recommended_rank.is_some(),
            "capabilities": {},
            "defaultPackage": "q8",
            "packages": [],
        }))
        .unwrap()
    }

    #[test]
    fn sizes_read_as_people_write_them() {
        assert_eq!(bytes(None), "待获取");
        assert_eq!(bytes(Some(512)), "512 B");
        assert_eq!(bytes(Some(1_572_864)), "1.5 MB");
        assert_eq!(bytes(Some(300 * 1024 * 1024)), "300 MB");
        assert_eq!(bytes(Some(3 * 1024 * 1024 * 1024)), "3.00 GB");
        assert_eq!(speed(f64::NAN), "0 B/s");
    }

    #[test]
    fn recommended_families_come_first() {
        let families = families([
            named("b", None, "beta"),
            named("z", Some(2), "zeta"),
            named("a", Some(1), "alpha"),
            named("a-large", None, "alpha"),
        ]);
        let names: Vec<_> = families.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["alpha", "zeta", "beta"]);
        assert_eq!(families[0].entries[0].name, "a");
    }

    #[test]
    fn names_never_show_an_engine_prefix() {
        assert_eq!(plain_id("ac:Qwen/Qwen3-TTS"), "Qwen · Qwen3-TTS");
        assert_eq!(plain_id("plain"), "plain");
        assert_eq!(slot_name("skydive:tts").as_deref(), Some("SkyDive 的播报"));
        assert_eq!(slot_name("tc:tts"), None);
    }
}
