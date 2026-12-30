//! audio.cpp: the runtime, and entries built from the seed tables.

use std::collections::BTreeMap;

use kiki_dive_contract::voice_hub::{
    ArchiveKind, Artifact, CatalogEntryKind, InputCapability, LayoutEntry, ModelCapabilities,
    ModelCatalogEntry, ModelPackageSpec, Origin, OutputCapability,
};
use serde_json::json;

use super::ENGINE_AUDIO_CPP;
use super::audiocpp_seeds::AC_TTS_SEEDS;
use super::build::{load_map, single_layout};

/// audio.cpp desktop runtime entry and the six bundled package choices.
pub const AC_RUNTIME_ID: &str = "ac:runtime-windows-x64";
pub const AC_RUNTIME_REVISION: &str = "v0.9.9";
pub const AC_RUNTIME_REPO: &str = "0xShug0/audio.cpp";
/// The only target upstream builds the runtime for.
pub const AC_RUNTIME_TARGET: &str = "win-x64";
/// Package keys of `ac:runtime-windows-x64`, in preference order (CPU first so
/// a machine without Vulkan/CUDA still gets a working runtime).
pub const AC_RUNTIME_CHOICES: &[&str] = &[
    "cpu",
    "cpu-portable",
    "vulkan",
    "vulkan-portable",
    "cuda12.4",
    "cuda13.3",
];

/// Build one runtime package with explicit GitHub artifact entries.
fn runtime_artifact(role: &str, asset_id: &str, asset: &str, bytes: u64, expanded: u64, sha: &str) -> Artifact {
    Artifact {
        role: role.to_owned(),
        source: Origin::Release {
            repo: AC_RUNTIME_REPO.to_owned(),
            tag: AC_RUNTIME_REVISION.to_owned(),
            asset_id: asset_id.to_owned(),
            asset: asset.to_owned(),
        },
        mirrors: vec![],
        install_as: ".".to_owned(),
        archive: ArchiveKind::Zip,
        bytes: Some(bytes),
        expanded_bytes: Some(expanded),
        sha256: Some(sha.to_owned()),
    }
}

fn runtime_package(key: &str, sources: Vec<Artifact>) -> ModelPackageSpec {
    ModelPackageSpec {
        key: key.to_owned(),
        quant: None,
        format: "runtime".to_owned(),
        sources,
        requires: vec![],
        runtime_choices: vec![],
        layout: single_layout(&[
            ("server", "audiocpp_server.exe"),
            ("cli", "audiocpp_cli.exe"),
            ("gguf", "audiocpp_gguf.exe"),
        ]),
        load: BTreeMap::new(),
        session: BTreeMap::new(),
        defaults: BTreeMap::new(),
    }
}

pub(super) fn ac_runtime_entry() -> ModelCatalogEntry {
    let packages = vec![
        runtime_package(
            "cpu",
            vec![runtime_artifact(
                "runtime",
                "918398671",
                "audio-v0.9.9-bin-windows-x64-cpu.zip",
                40_423_811,
                97_532_147,
                "a1c073ad7432b6be30cea5c0067faeb474f53464fcc0bbc9a615c4bb1debfd52",
            )],
        ),
        runtime_package(
            "cpu-portable",
            vec![runtime_artifact(
                "runtime",
                "918398676",
                "audio-v0.9.9-bin-windows-x64-cpu-portable.zip",
                42_075_187,
                101_723_891,
                "ff5bd6f59d5ab11b765f0b1253df74da63b4edf153845d68064ddfa2decc410f",
            )],
        ),
        runtime_package(
            "vulkan",
            vec![runtime_artifact(
                "runtime",
                "918399050",
                "audio-v0.9.9-bin-windows-x64-vulkan.zip",
                92_304_926,
                270_549_235,
                "5e85e515f4d0e61bc4ed531633ace5c424e9ff502e826f8a1d202cba3dd91d2b",
            )],
        ),
        runtime_package(
            "vulkan-portable",
            vec![runtime_artifact(
                "runtime",
                "918398871",
                "audio-v0.9.9-bin-windows-x64-vulkan-portable.zip",
                59_411_087,
                159_491_315,
                "99e8a05111441e504b9c3df7a4f8c4a3d79abc3fd2c4ea14e50d09e11718295f",
            )],
        ),
        runtime_package(
            "cuda12.4",
            vec![
                runtime_artifact(
                    "bin",
                    "918398675",
                    "audio-v0.9.9-bin-windows-x64-cuda12.4.zip",
                    479_185_945,
                    1_252_399_219,
                    "76410953f6097e766d4d2c7898839da9de444da4ce47e0853f9caeca9c512645",
                ),
                runtime_artifact(
                    "cudart",
                    "918399249",
                    "audio-v0.9.9-cudart-windows-x64-cuda12.4.zip",
                    607_273_675,
                    865_923_072,
                    "e395a4bbbb25222abc8af420d5cc29f8dedd0795a23ee3bd675c737572338dc4",
                ),
            ],
        ),
        runtime_package(
            "cuda13.3",
            vec![
                runtime_artifact(
                    "bin",
                    "918398680",
                    "audio-v0.9.9-bin-windows-x64-cuda13.3.zip",
                    289_479_192,
                    364_376_179,
                    "fa125a53e4218e71927d7aaa2e879e0c619fa911a4f56adf2c680632992cd3f0",
                ),
                runtime_artifact(
                    "cudart",
                    "918399353",
                    "audio-v0.9.9-cudart-windows-x64-cuda13.3.zip",
                    575_457_454,
                    768_815_552,
                    "a93baa4b3807e32eac5aa7024fbaff2a7a4091d1b65cfac15b84e91382375c89",
                ),
            ],
        ),
    ];
    ModelCatalogEntry {
        id: AC_RUNTIME_ID.to_owned(),
        revision: AC_RUNTIME_REVISION.to_owned(),
        name: "audio.cpp Runtime (Windows x64)".to_owned(),
        description: Some("audio.cpp v0.9.9 server/CLI runtime for local TTS and GGUF models.".to_owned()),
        kind: CatalogEntryKind::Runtime,
        engine: ENGINE_AUDIO_CPP.to_owned(),
        family: "runtime".to_owned(),
        variant: "windows-x64".to_owned(),
        min_engine: Some("0.9.9".to_owned()),
        languages: vec![],
        license: Some("MIT".to_owned()),
        hardware: vec!["cpu".to_owned(), "vulkan".to_owned(), "cuda12.4".to_owned(), "cuda13.3".to_owned()],
        targets: vec![AC_RUNTIME_TARGET.to_owned()],
        recommended_rank: None,
        recommended: false,
        capabilities: ModelCapabilities {
            input: InputCapability::None,
            output: OutputCapability::None,
            voices: None,
            features: vec!["server".to_owned(), "cli".to_owned(), "gguf".to_owned()],
            requires: vec![],
            options: None,
        },
        default_package: "cpu".to_owned(),
        packages,
    }
}

#[derive(Clone, Copy)]
pub(super) struct AcSeedEntry {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) description: Option<&'static str>,
    pub(super) family: &'static str,
    pub(super) variant: &'static str,
    pub(super) revision: &'static str,
    pub(super) languages: &'static [&'static str],
    pub(super) tasks: &'static [&'static str],
    pub(super) modes: &'static [&'static str],
    pub(super) requires: &'static [&'static str],
    pub(super) voices: &'static [&'static str],
    pub(super) default_package: &'static str,
    pub(super) recommended_rank: Option<u32>,
    pub(super) recommended: bool,
    pub(super) packages: &'static [AcSeedPkg],
}

#[derive(Clone, Copy)]
pub(super) struct AcSeedPkg {
    pub(super) key: &'static str,
    pub(super) quant: &'static str,
    pub(super) files: &'static [AcSeedFile],
}

#[derive(Clone, Copy)]
pub(super) struct AcSeedFile {
    pub(super) role: &'static str,
    pub(super) repo: &'static str,
    pub(super) revision: &'static str,
    pub(super) path: &'static str,
    pub(super) install_as: &'static str,
    pub(super) bytes: u64,
    pub(super) sha256: Option<&'static str>,
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|v| v == value) {
        list.push(value.to_owned());
    }
}

/// Every runtime choice, in preference order.
fn ac_runtime_choice_keys() -> Vec<String> {
    AC_RUNTIME_CHOICES
        .iter()
        .map(|choice| format!("{AC_RUNTIME_ID}@{AC_RUNTIME_REVISION}/{choice}"))
        .collect()
}

fn ac_tts_entry(seed: &AcSeedEntry) -> ModelCatalogEntry {
    let streaming = seed.modes.contains(&"streaming");
    let mut features = Vec::new();
    for task in seed.tasks {
        push_unique(&mut features, task);
    }
    for mode in seed.modes {
        push_unique(&mut features, mode);
    }
    push_unique(&mut features, "gguf");
    let voices = if seed.voices.is_empty() {
        None
    } else {
        Some(seed.voices.iter().map(|v| (*v).to_owned()).collect())
    };
    let runtime_choices = ac_runtime_choice_keys();
    let packages = seed
        .packages
        .iter()
        .map(|pkg| {
            let sources: Vec<Artifact> = pkg
                .files
                .iter()
                .map(|f| Artifact {
                    role: f.role.to_owned(),
                    source: Origin::Hf {
                        repo: f.repo.to_owned(),
                        revision: f.revision.to_owned(),
                        path: f.path.to_owned(),
                        endpoint_ref: None,
                    },
                    mirrors: vec![],
                    install_as: f.install_as.to_owned(),
                    archive: ArchiveKind::None,
                    bytes: Some(f.bytes),
                    expanded_bytes: None,
                    sha256: f.sha256.map(str::to_owned),
                })
                .collect();
            let mut layout = BTreeMap::new();
            let models: Vec<String> = pkg
                .files
                .iter()
                .filter(|f| f.role == "model" && f.install_as.ends_with(".gguf"))
                .map(|f| f.install_as.to_owned())
                .collect();
            if models.len() == 1 {
                layout.insert("model".to_owned(), LayoutEntry::Single(models[0].clone()));
            } else if models.len() > 1 {
                layout.insert("model".to_owned(), LayoutEntry::Multiple(models));
            }
            for f in pkg.files.iter().filter(|f| !(f.role == "model" && f.install_as.ends_with(".gguf"))) {
                let base = if f.role == "model" { "component" } else { f.role };
                let mut slot = base.to_owned();
                let mut n = 2;
                while layout.contains_key(&slot) {
                    slot = format!("{base}_{n}");
                    n += 1;
                }
                layout.insert(slot, LayoutEntry::Single(f.install_as.to_owned()));
            }
            let defaults = BTreeMap::from([(
                "mode".to_owned(),
                json!(if streaming { "streaming" } else { "offline" }),
            )]);
            ModelPackageSpec {
                key: pkg.key.to_owned(),
                quant: Some(pkg.quant.to_owned()),
                format: "gguf".to_owned(),
                sources,
                requires: vec![],
                runtime_choices: runtime_choices.clone(),
                layout,
                load: load_map(seed.family, "gguf"),
                session: BTreeMap::new(),
                defaults,
            }
        })
        .collect();
    ModelCatalogEntry {
        id: seed.id.to_owned(),
        revision: seed.revision.to_owned(),
        name: seed.name.to_owned(),
        description: seed.description.map(str::to_owned),
        kind: CatalogEntryKind::Tts,
        engine: ENGINE_AUDIO_CPP.to_owned(),
        family: seed.family.to_owned(),
        variant: seed.variant.to_owned(),
        min_engine: Some("0.9.9".to_owned()),
        languages: seed.languages.iter().map(|s| (*s).to_owned()).collect(),
        license: None,
        hardware: vec![
            "cpu".to_owned(),
            "vulkan".to_owned(),
            "cuda12.4".to_owned(),
            "cuda13.3".to_owned(),
        ],
        targets: vec![AC_RUNTIME_TARGET.to_owned()],
        recommended_rank: seed.recommended_rank,
        recommended: seed.recommended,
        capabilities: ModelCapabilities {
            input: InputCapability::None,
            output: if streaming { OutputCapability::PcmStream } else { OutputCapability::Whole },
            voices,
            features,
            requires: seed.requires.iter().map(|s| (*s).to_owned()).collect(),
            options: None,
        },
        default_package: seed.default_package.to_owned(),
        packages,
    }
}

pub(super) fn ac_tts_entries() -> Vec<ModelCatalogEntry> {
    AC_TTS_SEEDS.iter().map(|seed| ac_tts_entry(seed)).collect()
}
