//! Offline model catalog for the local voice hub.
//!
//! Three curated sources are merged, with zero network access at load time:
//!
//! 1. **Sherpa-ONNX** entries assembled from pinned release assets and HF
//!    repository revisions (`k2-fsa/sherpa-onnx` releases + `csukuangfj/*`,
//!    `lorneluo/*` HF repos). Sizes/hashes were read from the GitHub release
//!    API snapshots and the downloaded archives themselves.
//! 2. **transcribe.cpp / Handy** entries parsed from the bundled
//!    `handy_catalog.json` (Handy snapshot `da0efb5`, schema 2,
//!    transcribe.cpp 0.6.0). Only `role == "asr"` rows become entries.
//! 3. **audio.cpp** runtime (`v0.9.9`, GitHub release assets) and the TTS
//!    GGUF packages generated from the `v0.9.9` `model_specs` plus the pinned
//!    `audio-cpp/audio.cpp-gguf` HF snapshot. The generated seed tables are
//!    appended at the bottom of this file.
//!
//! Models are plain data and install on every host. The audio.cpp runtime is a
//! program and only exists for the targets it lists.

mod audiocpp;
mod audiocpp_seeds;
mod build;
mod handy;
mod sherpa;

pub use audiocpp::{
    AC_RUNTIME_CHOICES, AC_RUNTIME_ID, AC_RUNTIME_REPO, AC_RUNTIME_REVISION, AC_RUNTIME_TARGET,
};
pub use build::SHERPA_RELEASE_REPO;
pub use handy::{HANDY_CATALOG_REVISION, HANDY_MIRROR};

use std::{collections::BTreeMap, sync::Mutex};

use audiocpp::{ac_runtime_entry, ac_tts_entries};
use kiki_dive_contract::voice_hub::{ModelCatalogEntry, ModelPackageSpec, PackageRef};
use handy::handy_entries;
use sherpa::sherpa_entries;

/// Revision of the bundled catalog as a whole (matches the contract sample).
pub const CATALOG_REVISION: &str = "wave3-2026-12-22";
/// The machine this build runs on, as packages name it.
pub const HOST_TARGET: &str = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    "win-x64"
} else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
    "win-arm64"
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "macos-arm64"
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    "macos-x64"
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "linux-x64"
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    "linux-arm64"
} else {
    "other"
};

pub const ENGINE_SHERPA: &str = "sherpa";
pub const ENGINE_TRANSCRIBE_CPP: &str = "transcribe_cpp";
pub const ENGINE_AUDIO_CPP: &str = "audio_cpp";

/// Packages others need, without the target ([`build_catalog`] adds it).
pub const SILERO_PACKAGE: &str = "sherpa:silero-vad@2024-02-23/default";
pub const VOCOS_PACKAGE: &str = "sherpa:vocos-22khz-univ@vocoder-models/default";

fn build_catalog(target: &str) -> Vec<ModelCatalogEntry> {
    let mut entries = Vec::new();
    entries.extend(sherpa_entries());
    entries.extend(handy_entries());
    entries.push(ac_runtime_entry());
    entries.extend(ac_tts_entries());
    for entry in &mut entries {
        // The sections name targets only where an entry is tied to some.
        if entry.targets.is_empty() {
            entry.targets.push(target.to_owned());
        }
        let runs_here = entry.targets.iter().any(|t| t == target);
        for package in &mut entry.packages {
            if !runs_here {
                package.runtime_choices.clear();
            }
            for key in package.requires.iter_mut().chain(&mut package.runtime_choices) {
                *key = format!("{key}#{target}");
            }
        }
    }
    entries
}

/// The catalog as seen on `target`.
pub fn catalog_for(target: &'static str) -> &'static [ModelCatalogEntry] {
    static BUILT: Mutex<BTreeMap<&str, &[ModelCatalogEntry]>> = Mutex::new(BTreeMap::new());
    BUILT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(target)
        .or_insert_with(|| Vec::leak(build_catalog(target)))
}

/// Every statically known catalog entry (Sherpa, transcribe.cpp, audio.cpp).
pub fn catalog_entries() -> &'static [ModelCatalogEntry] {
    catalog_for(HOST_TARGET)
}

pub fn find_catalog_entry(id: &str) -> Option<&'static ModelCatalogEntry> {
    catalog_entries().iter().find(|entry| entry.id == id)
}

/// Look up a package inside one entry, verifying id, revision and package key.
pub fn find_package<'a>(entry: &'a ModelCatalogEntry, pkg: &PackageRef) -> Option<&'a ModelPackageSpec> {
    if entry.id != pkg.id || entry.revision != pkg.revision {
        return None;
    }
    entry.packages.iter().find(|spec| spec.key == pkg.package_key)
}

/// Canonical ref for `(entry, package_key)` at the host target.
pub fn package_ref_for(entry: &ModelCatalogEntry, package_key: &str) -> Option<PackageRef> {
    entry
        .packages
        .iter()
        .find(|spec| spec.key == package_key)
        .map(|spec| PackageRef {
            id: entry.id.clone(),
            revision: entry.revision.clone(),
            package_key: spec.key.clone(),
            target: HOST_TARGET.to_owned(),
        })
}
