//! Builders shared by the catalog sections.

use std::collections::BTreeMap;

use kiki_dive_contract::voice_hub::{ArchiveKind, Artifact, LayoutEntry, ModelPackageSpec, Origin};
use serde_json::{Value, json};

/// GitHub release repository for Sherpa-ONNX model archives.
pub const SHERPA_RELEASE_REPO: &str = "k2-fsa/sherpa-onnx";

pub(super) fn single_layout(pairs: &[(&str, &str)]) -> BTreeMap<String, LayoutEntry> {
    pairs
        .iter()
        .map(|(slot, file)| ((*slot).to_owned(), LayoutEntry::Single((*file).to_owned())))
        .collect()
}

pub(super) fn load_map(family: &str, format: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("architecture".to_owned(), json!(family)),
        ("format".to_owned(), json!(format)),
    ])
}

fn as_sha(sha: Option<&str>) -> Option<String> {
    sha.map(|s| s.to_ascii_lowercase())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn release_pkg(
    key: &str,
    quant: &str,
    format: &str,
    tag: &str,
    asset_id: &str,
    asset: &str,
    archive: ArchiveKind,
    bytes: u64,
    expanded: Option<u64>,
    sha: &str,
    layout: &[(&str, &str)],
    requires: &[&str],
) -> ModelPackageSpec {
    ModelPackageSpec {
        key: key.to_owned(),
        quant: Some(quant.to_owned()),
        format: format.to_owned(),
        sources: vec![Artifact {
            role: if archive == ArchiveKind::None { "model".to_owned() } else { "archive".to_owned() },
            source: Origin::Release {
                repo: SHERPA_RELEASE_REPO.to_owned(),
                tag: tag.to_owned(),
                asset_id: asset_id.to_owned(),
                asset: asset.to_owned(),
            },
            mirrors: vec![],
            install_as: if archive == ArchiveKind::None { asset.to_owned() } else { ".".to_owned() },
            archive,
            bytes: Some(bytes),
            expanded_bytes: expanded,
            sha256: Some(sha.to_ascii_lowercase()),
        }],
        requires: requires.iter().map(|s| (*s).to_owned()).collect(),
        runtime_choices: vec![],
        layout: single_layout(layout),
        load: load_map(format, format),
        session: BTreeMap::new(),
        defaults: BTreeMap::new(),
    }
}

/// A single-file GitHub release asset (e.g. `silero_vad.onnx`).
pub(super) fn release_file_pkg(
    key: &str,
    quant: &str,
    format: &str,
    tag: &str,
    asset_id: &str,
    asset: &str,
    bytes: u64,
    sha: &str,
    layout: &[(&str, &str)],
    requires: &[&str],
) -> ModelPackageSpec {
    release_pkg(
        key,
        quant,
        format,
        tag,
        asset_id,
        asset,
        ArchiveKind::None,
        bytes,
        None,
        sha,
        layout,
        requires,
    )
}

/// Hugging Face file-set package: tuples are `(role, path, install_as, bytes, sha256)`.
pub(super) fn hf_pkg(
    key: &str,
    quant: &str,
    format: &str,
    repo: &str,
    revision: &str,
    files: &[(&str, &str, &str, u64, Option<&str>)],
    layout: &[(&str, &str)],
    requires: &[&str],
) -> ModelPackageSpec {
    let sources = files
        .iter()
        .map(|(role, path, install_as, bytes, sha)| Artifact {
            role: (*role).to_owned(),
            source: Origin::Hf {
                repo: repo.to_owned(),
                revision: revision.to_owned(),
                path: (*path).to_owned(),
                endpoint_ref: None,
            },
            mirrors: vec![],
            install_as: (*install_as).to_owned(),
            archive: ArchiveKind::None,
            bytes: Some(*bytes),
            expanded_bytes: None,
            sha256: as_sha(*sha),
        })
        .collect();
    ModelPackageSpec {
        key: key.to_owned(),
        quant: Some(quant.to_owned()),
        format: format.to_owned(),
        sources,
        requires: requires.iter().map(|s| (*s).to_owned()).collect(),
        runtime_choices: vec![],
        layout: single_layout(layout),
        load: load_map(format, format),
        session: BTreeMap::new(),
        defaults: BTreeMap::new(),
    }
}
