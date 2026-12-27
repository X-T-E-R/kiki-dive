//! Wave 3 local voice hub: offline model catalog, resumable package downloader,
//! local GGUF/ONNX importer, and the model package manager.
//!
//! Gated behind the desktop crate's default `voice-hub` feature so
//! `--no-default-features` builds keep compiling without voice support.

#![cfg(feature = "voice-hub")]

pub mod catalog;
pub mod downloader;
pub mod importer;
pub mod manager;

pub use catalog::{catalog_entries, find_catalog_entry, find_package, CATALOG_REVISION, HOST_TARGET};
pub use downloader::{
    download_resumable, extract_archive_safe, extract_gz_file, sha256_file, ResumableDownload,
    StopFlag, StopReason, TransferEvent, TransferOutcome,
};
pub use importer::{
    import_local_model, parse_header, probe_file, probe_gguf_file, read_header_metadata,
    CapabilityProbe, Compatibility, GgufError, GgufMetadata, GgufValue, KNOWN_ARCHES,
};
pub use manager::{DownloadObserver, VoiceModelManager};
