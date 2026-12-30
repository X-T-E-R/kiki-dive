//! transcribe.cpp entries from the bundled Handy catalog.

use std::collections::{BTreeMap, BTreeSet};

use kiki_dive_contract::voice_hub::{
    ArchiveKind, Artifact, CatalogEntryKind, InputCapability, ModelCapabilities, ModelCatalogEntry,
    ModelPackageSpec, Origin, OutputCapability,
};
use serde::Deserialize;

use super::ENGINE_TRANSCRIBE_CPP;
use super::build::{load_map, single_layout};

/// Handy catalog snapshot the transcribe.cpp entries were generated from.
pub const HANDY_CATALOG_REVISION: &str = "da0efb5";
/// Handy's static mirror: `{mirror}/{repo_id}/{revision}/{filename}`.
pub const HANDY_MIRROR: &str = "https://blob.handy.computer";

const HANDY_SCHEMA: u32 = 2;

/// Handy's editorial list order: `(id, rank, recommended)`.
const HANDY_RANKING: &[(&str, u32, bool)] = &[
    ("parakeet-unified-en-0.6b", 1, true),
    ("nemotron-3.5-asr-streaming-0.6b", 2, true),
    ("canary-180m-flash", 3, true),
    ("cohere-transcribe-03-2026", 4, true),
    ("whisper-medium", 5, true),
    ("Voxtral-Mini-4B-Realtime-2602", 6, false),
    ("parakeet-tdt-0.6b-v3", 7, false),
    ("parakeet-tdt-0.6b-v2", 8, false),
    ("Qwen3-ASR-0.6B", 9, false),
    ("Fun-ASR-MLT-Nano-2512", 10, false),
];

#[derive(Deserialize)]
struct HandyCatalogRoot {
    schema: u32,
    models: Vec<HandyModel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandyModel {
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    repository: String,
    revision: String,
    #[serde(default)]
    license: Option<String>,
    family: String,
    #[serde(default)]
    languages: Vec<String>,
    capabilities: HandyCaps,
    /// Key of the default file in `files`.
    quant: String,
    role: String,
    #[serde(default)]
    min_engine: Option<String>,
    files: BTreeMap<String, HandyFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandyCaps {
    streaming: bool,
    translate: bool,
    language_detection: bool,
    #[serde(default)]
    timestamps: bool,
}

#[derive(Deserialize)]
struct HandyFile {
    filename: String,
    size: u64,
    sha256: String,
}

/// Normalize a language label to its base identity (`zh-CN` -> `zh`).
fn language_identity(language: &str) -> String {
    let lower = language.trim().to_ascii_lowercase();
    let base = lower.split(['-', '_']).next().unwrap_or("").to_owned();
    match base.as_str() {
        "english" => "en".to_owned(),
        "chinese" | "mandarin" => "zh".to_owned(),
        "japanese" => "ja".to_owned(),
        "korean" => "ko".to_owned(),
        "french" => "fr".to_owned(),
        "german" => "de".to_owned(),
        "spanish" => "es".to_owned(),
        "russian" => "ru".to_owned(),
        other => other.to_owned(),
    }
}

/// Factual one-liner for Handy models without editorial copy (ported from the
/// donor `catalog/mod.rs` `generated_description`).
fn handy_generated_description(model: &HandyModel) -> String {
    let mut features = Vec::new();
    if model.capabilities.translate {
        features.push("translation");
    }
    if model.capabilities.language_detection {
        features.push("auto language detection");
    }
    if model.capabilities.streaming {
        features.push("streaming");
    }
    if model.capabilities.timestamps {
        features.push("timestamps");
    }
    let languages: BTreeSet<String> = model.languages.iter().map(|l| language_identity(l)).collect();
    let base = if languages.len() > 1 {
        format!("{}-language speech-to-text", languages.len())
    } else {
        let name = match languages.iter().next().map(String::as_str) {
            None | Some("en") => "English",
            Some("ar") => "Arabic",
            Some("ja") => "Japanese",
            Some("ko") => "Korean",
            Some("ru") => "Russian",
            Some("uk") => "Ukrainian",
            Some("vi") => "Vietnamese",
            Some("zh") => "Chinese",
            Some(other) => other,
        };
        format!("{name} speech-to-text")
    };
    if features.is_empty() {
        format!("{base}.")
    } else {
        format!("{base} with {}.", features.join(", "))
    }
}

fn handy_entry(model: &HandyModel) -> ModelCatalogEntry {
    let ranking = HANDY_RANKING.iter().find(|(id, _, _)| *id == model.id);
    let description = if model.description.trim().is_empty() {
        handy_generated_description(model)
    } else {
        model.description.clone()
    };
    // Largest file first so the package list reads F32 -> Q4 (deterministic ties by key).
    let mut files: Vec<(&String, &HandyFile)> = model.files.iter().collect();
    files.sort_by(|a, b| b.1.size.cmp(&a.1.size).then_with(|| a.0.cmp(b.0)));
    let packages = files
        .iter()
        .map(|(quant, file)| ModelPackageSpec {
            key: (*quant).clone(),
            quant: Some((*quant).clone()),
            format: "gguf".to_owned(),
            sources: vec![Artifact {
                role: "model".to_owned(),
                source: Origin::Hf {
                    repo: model.repository.clone(),
                    revision: model.revision.clone(),
                    path: file.filename.clone(),
                    endpoint_ref: None,
                },
                mirrors: vec![Origin::Url {
                    source_ref: HANDY_MIRROR.to_owned(),
                    path: Some(format!("{}/{}/{}", model.repository, model.revision, file.filename)),
                }],
                install_as: file.filename.clone(),
                archive: ArchiveKind::None,
                bytes: Some(file.size),
                expanded_bytes: None,
                sha256: Some(file.sha256.to_ascii_lowercase()),
            }],
            requires: vec![],
            runtime_choices: vec![],
            layout: single_layout(&[("model", file.filename.as_str())]),
            load: load_map(&model.family, "gguf"),
            session: BTreeMap::new(),
            defaults: BTreeMap::new(),
        })
        .collect();
    let mut features = Vec::new();
    if model.capabilities.streaming {
        features.push("streaming".to_owned());
    }
    if model.capabilities.translate {
        features.push("translate".to_owned());
    }
    if model.capabilities.language_detection {
        features.push("language_detection".to_owned());
    }
    if model.capabilities.timestamps {
        features.push("timestamps".to_owned());
    }
    ModelCatalogEntry {
        id: format!("tc:{}", model.id),
        revision: HANDY_CATALOG_REVISION.to_owned(),
        name: model.name.clone(),
        description: Some(description),
        kind: CatalogEntryKind::Asr,
        engine: ENGINE_TRANSCRIBE_CPP.to_owned(),
        family: model.family.clone(),
        variant: model.quant.clone(),
        min_engine: model.min_engine.clone(),
        languages: model.languages.clone(),
        license: model.license.clone(),
        hardware: vec!["cpu".to_owned(), "vulkan".to_owned()],
        targets: vec![],
        recommended_rank: ranking.map(|(_, rank, _)| *rank),
        recommended: ranking.is_some_and(|(_, _, recommended)| *recommended),
        capabilities: ModelCapabilities {
            input: if model.capabilities.streaming {
                InputCapability::Online
            } else {
                InputCapability::Segment
            },
            output: OutputCapability::None,
            voices: None,
            features,
            requires: vec![],
            options: None,
        },
        default_package: model.quant.clone(),
        packages,
    }
}

pub(super) fn handy_entries() -> Vec<ModelCatalogEntry> {
    let root: HandyCatalogRoot = serde_json::from_str(include_str!("../handy_catalog.json"))
        .expect("bundled handy_catalog.json must match the Handy catalog schema");
    assert_eq!(root.schema, HANDY_SCHEMA, "handy_catalog.json has an unsupported schema");
    root.models
        .iter()
        .filter(|m| m.role == "asr")
        .map(handy_entry)
        .collect()
}
