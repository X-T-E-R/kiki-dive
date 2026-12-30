//! Turns a URL, repository or saved source into downloadable packages.

use std::collections::{BTreeMap, HashSet};

use kiki_dive_contract::voice_hub::{
    ArchiveKind, Artifact, CatalogEntryKind, InputCapability, LayoutEntry, ModelCapabilities,
    ModelCatalogEntry, ModelPackageSpec, Origin, OutputCapability, ResolveVoiceSourceRequest,
    ResolveVoiceSourceResult, ResolvedSourceFile, VoiceDefinitionKind, VoiceError,
    VoiceSourceDefinition,
};
use kiki_dive_runtime::models::voice::definitions::VoiceDefinitionStore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::VoiceModelManager;
use super::endpoint::{
    http_client, percent_decode, sanitize_url_for_summary, send_with_metadata_timeout,
};
use super::super::catalog::ENGINE_TRANSCRIBE_CPP;

impl VoiceModelManager {
    pub async fn resolve_source(&self, req: ResolveVoiceSourceRequest) -> Result<ResolveVoiceSourceResult, VoiceError> {
        let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(raw_url) = url {
            return self.resolve_url_or_hf(raw_url, &req).await;
        }
        let repo = req.repo.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(repo) = repo {
            let revision = req.revision.clone().unwrap_or_else(|| "main".to_owned());
            return self.resolve_hf_repo(repo, &revision, &req).await;
        }
        let source_ref = req.source_ref.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(source_ref) = source_ref {
            if source_ref.starts_with("http://") || source_ref.starts_with("https://") {
                let mut inner_req = req.clone();
                inner_req.source_ref = None;
                inner_req.url = Some(source_ref.to_owned());
                return Box::pin(self.resolve_url_or_hf(source_ref, &inner_req)).await;
            }
            let store = VoiceDefinitionStore::for_config_dir(&self.inner.config_dir);
            let record = store.get(VoiceDefinitionKind::Source, source_ref, None).map_err(|e| {
                if e.code == "not_found" {
                    VoiceError::new("not_found", "resolve", format!("download source '{source_ref}' not found"), false)
                        .with_field("sourceRef")
                } else {
                    e
                }
            })?;
            let def = record.source.ok_or_else(|| {
                VoiceError::new("invalid_input", "resolve", format!("source '{source_ref}' has no source definition"), false)
                    .with_field("sourceRef")
            })?;
            return self.resolve_from_source_definition(&def, &req).await;
        }
        Err(VoiceError::new(
            "invalid_input",
            "resolve",
            "one of url, repo, or sourceRef is required",
            false,
        ))
    }

    async fn resolve_from_source_definition(
        &self,
        def: &VoiceSourceDefinition,
        req: &ResolveVoiceSourceRequest,
    ) -> Result<ResolveVoiceSourceResult, VoiceError> {
        if let Some(repo) = def.repo.as_deref().filter(|s| !s.trim().is_empty()) {
            let revision = def
                .revision
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "main".to_owned());
            return self.resolve_hf_repo(repo, &revision, req).await;
        }
        if let Some(base) = def.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            let mut inner_req = req.clone();
            inner_req.source_ref = None;
            inner_req.url = Some(base.to_owned());
            return Box::pin(self.resolve_url_or_hf(base, &inner_req)).await;
        }
        Err(VoiceError::new(
            "invalid_input",
            "resolve",
            format!("source '{}' has neither a repo nor a baseUrl", def.id),
            false,
        )
        .with_field("sourceRef"))
    }

    async fn resolve_url_or_hf(
        &self,
        raw_url: &str,
        req: &ResolveVoiceSourceRequest,
    ) -> Result<ResolveVoiceSourceResult, VoiceError> {
        let parsed = url::Url::parse(raw_url).map_err(|e| {
            VoiceError::new("invalid_input", "resolve", format!("invalid URL: {e}"), false).with_field("url")
        })?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(VoiceError::new("invalid_input", "resolve", "only http(s) URLs are supported", false)
                .with_field("url"));
        }
        // Hugging Face file URLs: /{org}/{repo}/resolve|blob/{revision}/{path...}
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        if host.ends_with("huggingface.co") || host.ends_with("hf-mirror.com") {
            let segs: Vec<String> = parsed
                .path_segments()
                .map(|s| s.map(|p| p.to_owned()).collect())
                .unwrap_or_default();
            let marker = segs.iter().position(|s| s == "resolve" || s == "blob");
            if let Some(idx) = marker {
                if idx >= 2 && segs.len() > idx + 2 {
                    let repo = format!("{}/{}", segs[0], segs[1]);
                    let revision = segs[idx + 1].clone();
                    let file_path = segs[idx + 2..].join("/");
                    let mut hf_req = req.clone();
                    hf_req.repo = Some(repo.clone());
                    hf_req.revision = Some(revision.clone());
                    hf_req.paths = vec![file_path];
                    hf_req.url = None;
                    return Box::pin(self.resolve_hf_repo(&repo, &revision, &hf_req)).await;
                }
            }
        }
        self.resolve_direct_url(&parsed, req).await
    }

    async fn resolve_direct_url(
        &self,
        parsed: &url::Url,
        req: &ResolveVoiceSourceRequest,
    ) -> Result<ResolveVoiceSourceResult, VoiceError> {
        let client = http_client(self.inner.timeouts, None)?;
        let head = send_with_metadata_timeout(
            client.head(parsed.clone()).send(),
            self.inner.timeouts,
            "HEAD request",
            "resolve",
        )
        .await?;
        let status = head.status();
        if !status.is_success() {
            let retryable = status.is_server_error();
            return Err(VoiceError::new(
                "http_error",
                "resolve",
                format!("server returned HTTP {} for {}", status.as_u16(), head.url().host_str().unwrap_or("source")),
                retryable,
            )
            .with_field("url"));
        }
        let final_url = head.url().to_string();
        // For a HEAD response `Response::content_length()` reflects the empty
        // body (0); the real size is the Content-Length header itself.
        let bytes = head
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n > 0);
        let etag = head
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.starts_with("W/") && !v.starts_with("w/"))
            .map(|v| v.trim_matches('"').to_owned());

        let path = parsed.path();
        let raw_name = path.rsplit('/').next().unwrap_or("").to_owned();
        let filename = percent_decode(&raw_name);
        let filename = if filename.is_empty() { "download.bin".to_owned() } else { filename };
        let lower = filename.to_ascii_lowercase();
        let archive = archive_kind_from_name(&lower);
        let kind = req.kind_hint.unwrap_or_else(|| {
            if lower.contains("tts") || lower.contains("vocoder") {
                CatalogEntryKind::Tts
            } else if lower.ends_with(".onnx") || lower.ends_with(".ort") {
                CatalogEntryKind::Asr
            } else {
                CatalogEntryKind::Asr
            }
        });
        let engine = req
            .engine_hint
            .clone()
            .unwrap_or_else(|| {
                if lower.ends_with(".gguf") {
                    ENGINE_TRANSCRIBE_CPP.to_owned()
                } else if lower.ends_with(".onnx") || lower.ends_with(".ort") {
                    "sherpa".to_owned()
                } else {
                    "download".to_owned()
                }
            });
        let revision = etag.clone().unwrap_or_else(|| "direct".to_owned());
        let mut url_hash = Sha256::new();
        url_hash.update(final_url.as_bytes());
        let url_digest = format!("{:x}", url_hash.finalize());
        let slug = sanitize_slug(&filename_stem(&filename));
        let id = format!("url:{slug}-{}", &url_digest[..8]);

        let mut layout = BTreeMap::new();
        if archive == ArchiveKind::None {
            layout.insert("model".to_owned(), LayoutEntry::Single(filename.clone()));
        }
        let artifact = Artifact {
            role: if archive == ArchiveKind::None { "model".to_owned() } else { "archive".to_owned() },
            source: Origin::Url {
                source_ref: final_url.clone(),
                path: None,
            },
            mirrors: vec![],
            install_as: if archive == ArchiveKind::None { filename.clone() } else { ".".to_owned() },
            archive,
            bytes,
            expanded_bytes: None,
            sha256: None,
        };
        let capabilities = match kind {
            CatalogEntryKind::Tts => ModelCapabilities {
                input: InputCapability::None,
                output: OutputCapability::Whole,
                voices: None,
                features: vec![],
                requires: vec![],
                options: None,
            },
            _ => ModelCapabilities {
                input: InputCapability::Segment,
                output: OutputCapability::None,
                voices: None,
                features: vec![],
                requires: vec![],
                options: None,
            },
        };
        let entry = ModelCatalogEntry {
            id: id.clone(),
            revision: revision.clone(),
            name: filename.clone(),
            description: Some(format!("直接链接来源：{}", sanitize_url_for_summary(&final_url))),
            kind,
            engine,
            family: "remote".to_owned(),
            variant: "direct".to_owned(),
            min_engine: None,
            languages: vec![],
            license: None,
            hardware: vec!["cpu".to_owned()],
            targets: vec![self.inner.target.to_owned()],
            recommended_rank: None,
            recommended: false,
            capabilities,
            default_package: "default".to_owned(),
            packages: vec![ModelPackageSpec {
                key: "default".to_owned(),
                quant: None,
                format: "file".to_owned(),
                sources: vec![artifact],
                requires: vec![],
                runtime_choices: vec![],
                layout,
                load: BTreeMap::new(),
                session: BTreeMap::new(),
                defaults: BTreeMap::new(),
            }],
        };
        self.register_dynamic_entry(entry.clone());
        let files = vec![ResolvedSourceFile {
            path: filename,
            bytes,
            sha256: None,
            download_url: final_url,
        }];
        Ok(ResolveVoiceSourceResult {
            resolved_revision: revision,
            files,
            candidates: vec![entry],
        })
    }

    async fn resolve_hf_repo(
        &self,
        repo: &str,
        revision: &str,
        req: &ResolveVoiceSourceRequest,
    ) -> Result<ResolveVoiceSourceResult, VoiceError> {
        if repo.matches('/').count() != 1 || repo.starts_with('/') || repo.ends_with('/') {
            return Err(VoiceError::new("invalid_input", "resolve", format!("invalid Hugging Face repo '{repo}'"), false)
                .with_field("repo"));
        }
        let endpoint_info = self.hf_endpoint_for_ref(req.source_ref.as_deref())?;
        // Resolve metadata through the locked hf-hub donor as well, so endpoint,
        // revision encoding and token handling follow the same client path as
        // transfers and never touch host/global HF credentials.
        let api = hf_hub::api::tokio::ApiBuilder::from_cache(hf_hub::Cache::new(
            self.inner.paths.hf_cache_dir.clone(),
        ))
        .with_progress(false)
        .with_endpoint(endpoint_info.endpoint.clone())
        .with_token(endpoint_info.token.clone())
        .build()
        .map_err(|e| {
            VoiceError::new(
                "network_error",
                "resolve",
                format!("failed to initialize Hugging Face API: {e}"),
                true,
            )
        })?;
        let repo_handle = api.repo(hf_hub::Repo::with_revision(
            repo.to_owned(),
            hf_hub::RepoType::Model,
            revision.to_owned(),
        ));
        let mut request = repo_handle
            .info_request()
            .query(&[("blobs", "true")]);
        for (name, value) in &endpoint_info.headers {
            let lower = name.trim().to_ascii_lowercase();
            if endpoint_info.token.is_some()
                && (lower == "authorization"
                    || matches!(
                        lower.as_str(),
                        "x-hf-token" | "x-auth-token" | "x-huggingface-token"
                    ))
            {
                continue;
            }
            request = request.header(name.as_str(), value.as_str());
        }
        let response = send_with_metadata_timeout(
            request.send(),
            self.inner.timeouts,
            "Hugging Face API request",
            "resolve",
        )
        .await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(VoiceError::new(
                "not_found",
                "resolve",
                format!("Hugging Face repo '{repo}' or revision '{revision}' not found"),
                false,
            )
            .with_field("repo"));
        }
        if !status.is_success() {
            return Err(VoiceError::new(
                "http_error",
                "resolve",
                format!("Hugging Face API returned HTTP {}", status.as_u16()),
                status.is_server_error(),
            )
            .with_field("repo"));
        }
        let info: HfModelInfo = response.json().await.map_err(|e| {
            VoiceError::new("invalid_response", "resolve", format!("invalid Hugging Face API response: {e}"), true)
        })?;
        let resolved_sha = info.sha.clone();

        let requested: Vec<String> = req
            .paths
            .iter()
            .map(|p| p.trim().replace('\\', "/"))
            .filter(|p| !p.is_empty())
            .map(|p| p.trim_start_matches("./").to_owned())
            .collect();
        let siblings: Vec<&HfSibling> = if requested.is_empty() {
            info.siblings.iter().collect()
        } else {
            let mut found = Vec::new();
            let available: HashSet<&str> = info.siblings.iter().map(|s| s.rfilename.as_str()).collect();
            let missing: Vec<&String> = requested.iter().filter(|p| !available.contains(p.as_str())).collect();
            if !missing.is_empty() {
                return Err(VoiceError::new(
                    "not_found",
                    "resolve",
                    format!("files not found in {repo}@{resolved_sha}: {}", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")),
                    false,
                )
                .with_field("paths"));
            }
            for path in &requested {
                if let Some(s) = info.siblings.iter().find(|s| &s.rfilename == path) {
                    found.push(s);
                }
            }
            found
        };
        let mut selected: Vec<&HfSibling> = siblings;
        selected.sort_by(|a, b| a.rfilename.cmp(&b.rfilename));

        let mut files = Vec::new();
        let mut artifacts = Vec::new();
        let mut layout = BTreeMap::new();
        for sib in &selected {
            let bytes = sib.lfs.as_ref().and_then(|l| l.size).or(sib.size);
            let sha256 = sib
                .lfs
                .as_ref()
                .and_then(|l| l.sha256.clone())
                .map(|s| s.to_ascii_lowercase());
            let download_url = format!(
                "{}/{}/resolve/{}/{}",
                endpoint_info.endpoint, repo, resolved_sha, sib.rfilename
            );
            files.push(ResolvedSourceFile {
                path: sib.rfilename.clone(),
                bytes,
                sha256: sha256.clone(),
                download_url,
            });
            artifacts.push(Artifact {
                role: if sib.rfilename.to_ascii_lowercase().ends_with(".gguf") && artifacts.is_empty() {
                    "model".to_owned()
                } else {
                    "file".to_owned()
                },
                source: Origin::Hf {
                    repo: repo.to_owned(),
                    revision: resolved_sha.clone(),
                    path: sib.rfilename.clone(),
                    endpoint_ref: endpoint_info.source_ref.clone(),
                },
                mirrors: vec![],
                install_as: sib.rfilename.clone(),
                archive: ArchiveKind::None,
                bytes,
                expanded_bytes: None,
                sha256,
            });
        }
        if selected.len() == 1 {
            layout.insert("model".to_owned(), LayoutEntry::Single(selected[0].rfilename.clone()));
        } else if let Some(gguf) = selected
            .iter()
            .find(|s| s.rfilename.to_ascii_lowercase().ends_with(".gguf"))
        {
            layout.insert("model".to_owned(), LayoutEntry::Single(gguf.rfilename.clone()));
        }
        let kind = req.kind_hint.unwrap_or(CatalogEntryKind::Asr);
        let engine = req.engine_hint.clone().unwrap_or_else(|| "hf".to_owned());
        let entry = ModelCatalogEntry {
            id: format!("hf:{repo}"),
            revision: resolved_sha.clone(),
            name: repo.to_owned(),
            description: Some(format!("Hugging Face 仓库 {repo}")),
            kind,
            engine,
            family: "hf_repo".to_owned(),
            variant: revision.to_owned(),
            min_engine: None,
            languages: vec![],
            license: None,
            hardware: vec!["cpu".to_owned()],
            targets: vec![self.inner.target.to_owned()],
            recommended_rank: None,
            recommended: false,
            capabilities: ModelCapabilities {
                input: if kind == CatalogEntryKind::Asr { InputCapability::Segment } else { InputCapability::None },
                output: match kind {
                    CatalogEntryKind::Tts => OutputCapability::Whole,
                    _ => OutputCapability::None,
                },
                voices: None,
                features: vec![],
                requires: vec![],
                options: None,
            },
            default_package: "resolved".to_owned(),
            packages: vec![ModelPackageSpec {
                key: "resolved".to_owned(),
                quant: None,
                format: "files".to_owned(),
                sources: artifacts,
                requires: vec![],
                runtime_choices: vec![],
                layout,
                load: BTreeMap::new(),
                session: BTreeMap::new(),
                defaults: BTreeMap::new(),
            }],
        };
        self.register_dynamic_entry(entry.clone());
        Ok(ResolveVoiceSourceResult {
            resolved_revision: resolved_sha,
            files,
            candidates: vec![entry],
        })
    }
}

#[derive(Deserialize)]
struct HfModelInfo {
    sha: String,
    #[serde(default)]
    siblings: Vec<HfSibling>,
}

#[derive(Deserialize)]
struct HfSibling {
    rfilename: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    lfs: Option<HfLfs>,
}

#[derive(Deserialize)]
struct HfLfs {
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

fn filename_stem(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[..idx].to_owned(),
        _ => base.to_owned(),
    }
}

fn sanitize_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .take(24)
        .collect();
    let trimmed = slug.trim_matches('_').to_owned();
    if trimmed.is_empty() {
        "model".to_owned()
    } else {
        trimmed
    }
}

fn archive_kind_from_name(lower_name: &str) -> ArchiveKind {
    if lower_name.ends_with(".tar.bz2") || lower_name.ends_with(".tbz2") {
        ArchiveKind::TarBz2
    } else if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        ArchiveKind::TarGz
    } else if lower_name.ends_with(".tar") {
        ArchiveKind::Tar
    } else if lower_name.ends_with(".zip") {
        ArchiveKind::Zip
    } else if lower_name.ends_with(".gz") {
        ArchiveKind::Gz
    } else {
        ArchiveKind::None
    }
}
