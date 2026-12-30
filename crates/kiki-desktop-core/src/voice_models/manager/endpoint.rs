//! Where an artifact is fetched from: origins, mirrors, credentials.

use std::collections::HashSet;
use std::path::Path;

use kiki_dive_contract::voice_hub::{
    Artifact, Origin, VoiceDefinitionKind, VoiceError, VoiceSourceDefinition,
};
use kiki_dive_runtime::config::EnvFileStore;
use kiki_dive_runtime::models::voice::definitions::VoiceDefinitionStore;

use super::VoiceModelManager;
use super::super::downloader::DownloadTimeouts;

impl VoiceModelManager {
    pub(super) fn resolve_source_override(&self, source_ref: Option<&str>) -> Result<SourceOverride, VoiceError> {
        let Some(raw) = source_ref.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(SourceOverride::default());
        };
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok(SourceOverride {
                base_url: Some(raw.trim_end_matches('/').to_owned()),
                ..Default::default()
            });
        }
        let store = VoiceDefinitionStore::for_config_dir(&self.inner.config_dir);
        let record = store.get(VoiceDefinitionKind::Source, raw, None).map_err(|e| {
            if e.code == "not_found" {
                VoiceError::new("not_found", "download", format!("download source '{raw}' not found"), false)
                    .with_field("sourceRef")
            } else {
                e
            }
        })?;
        let def = record.source.ok_or_else(|| {
            VoiceError::new("invalid_input", "download", format!("source '{raw}' has no source definition"), false)
                .with_field("sourceRef")
        })?;
        let mut headers: Vec<(String, String)> = def
            .headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect();
        if token_from_headers(&headers).is_none() {
            if let Some(token) =
                token_from_source(&self.inner.config_dir, &headers, def.auth_ref.as_deref())
            {
                headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
            }
        }
        Ok(SourceOverride {
            base_url: def.base_url.clone(),
            mirrors_first: def.mirrors_first,
            headers,
            proxy: def.proxy.clone(),
            auth_ref: def.auth_ref.clone(),
        })
    }

    fn source_definition(&self, source_ref: Option<&str>) -> Result<Option<VoiceSourceDefinition>, VoiceError> {
        let Some(raw) = source_ref.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok(None);
        }
        let store = VoiceDefinitionStore::for_config_dir(&self.inner.config_dir);
        match store.get(VoiceDefinitionKind::Source, raw, None) {
            Ok(record) => Ok(record.source),
            Err(e) if e.code == "not_found" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Resolve the endpoint/headers/token for a Hugging Face source reference.
    /// Only application source definitions (saved mirror definitions) or direct
    /// http(s) endpoints are accepted; host-global tokens/environment are never
    /// consulted.
    pub(super) fn hf_endpoint_for_ref(&self, endpoint_ref: Option<&str>) -> Result<HfEndpoint, VoiceError> {
        let Some(raw) = endpoint_ref.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(HfEndpoint::default_public());
        };
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok(HfEndpoint {
                endpoint: raw.trim_end_matches('/').to_owned(),
                headers: Vec::new(),
                token: None,
                source_ref: Some(raw.to_owned()),
            });
        }
        let def = self.source_definition(Some(raw))?.ok_or_else(|| {
            VoiceError::new("not_found", "download", format!("download source '{raw}' not found"), false)
                .with_field("sourceRef")
        })?;
        let headers: Vec<(String, String)> = def
            .headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect();
        let endpoint = def
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_HF_ENDPOINT)
            .trim_end_matches('/')
            .to_owned();
        let token = token_from_source(&self.inner.config_dir, &headers, def.auth_ref.as_deref());
        Ok(HfEndpoint {
            endpoint,
            headers,
            token,
            source_ref: Some(raw.to_owned()),
        })
    }

    fn resolve_hf_target_endpoint(
        &self,
        endpoint_ref: Option<&str>,
        source_override: &SourceOverride,
    ) -> Result<HfEndpoint, VoiceError> {
        if let Some(base) = source_override
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let headers = source_override.headers.clone();
            let token = token_from_source(
                &self.inner.config_dir,
                &headers,
                source_override.auth_ref.as_deref(),
            );
            return Ok(HfEndpoint {
                endpoint: base.trim_end_matches('/').to_owned(),
                headers,
                token,
                source_ref: None,
            });
        }
        let mut endpoint = if let Some(reference) = endpoint_ref {
            self.hf_endpoint_for_ref(Some(reference))?
        } else {
            HfEndpoint::default_public()
        };
        if !source_override.headers.is_empty() || source_override.auth_ref.is_some() {
            endpoint.headers = source_override.headers.clone();
            endpoint.token = token_from_source(
                &self.inner.config_dir,
                &source_override.headers,
                source_override.auth_ref.as_deref(),
            );
        }
        Ok(endpoint)
    }

    fn http_mirror_base(
        &self,
        source_ref: &str,
    ) -> Result<(String, Vec<(String, String)>, Option<String>), VoiceError> {
        let raw = source_ref.trim();
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok((raw.trim_end_matches('/').to_owned(), Vec::new(), None));
        }
        let def = self.source_definition(Some(raw))?.ok_or_else(|| {
            VoiceError::new(
                "invalid_source",
                "download",
                format!("unknown source definition '{}'", sanitize_url_for_summary(raw)),
                false,
            )
        })?;
        let base = def
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                VoiceError::new(
                    "invalid_source",
                    "download",
                    format!("source '{raw}' has no baseUrl"),
                    false,
                )
            })?
            .trim_end_matches('/')
            .to_owned();
        let headers = def
            .headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect();
        Ok((base, headers, def.proxy.clone()))
    }

    /// Build the ordered download targets for an artifact. Non-HF artifacts keep
    /// the existing Reqwest range transport (all URLs handled by one
    /// `download_resumable` call). HF artifacts and artifacts with HF mirrors
    /// use per-origin targets so `hf-hub` transfers can fall back across mirror
    /// endpoints.
    pub(super) fn build_download_targets(
        &self,
        artifact: &Artifact,
        source_override: &SourceOverride,
    ) -> Result<Vec<DownloadTarget>, VoiceError> {
        let primary_is_hf = matches!(artifact.source, Origin::Hf { .. });
        let has_hf_mirror = artifact
            .mirrors
            .iter()
            .any(|m| matches!(m, Origin::Hf { .. }));
        if !primary_is_hf && !has_hf_mirror {
            let urls = build_artifact_urls(artifact, source_override)?;
            return Ok(vec![DownloadTarget {
                kind: DownloadTargetKind::Http {
                    urls,
                    headers: source_override.headers.clone(),
                    proxy: source_override.proxy.clone(),
                },
            }]);
        }
        let primary_hf: Option<(String, String, String)> = match &artifact.source {
            Origin::Hf {
                repo,
                revision,
                path,
                ..
            } => Some((repo.clone(), revision.clone(), path.clone())),
            _ => None,
        };
        let mirrors = artifact
            .mirrors
            .iter()
            .map(|mirror| {
                self.download_target_for_mirror(mirror, artifact, source_override, primary_hf.as_ref())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let primary = self.download_target_for_origin(&artifact.source, artifact, source_override)?;
        let mut out = Vec::new();
        if source_override.mirrors_first {
            out.extend(mirrors);
            out.push(primary);
        } else {
            out.push(primary);
            out.extend(mirrors);
        }
        if out.is_empty() {
            return Err(VoiceError::new(
                "invalid_source",
                "download",
                "artifact has no usable source URL",
                false,
            ));
        }
        Ok(out)
    }

    fn download_target_for_origin(
        &self,
        origin: &Origin,
        artifact: &Artifact,
        source_override: &SourceOverride,
    ) -> Result<DownloadTarget, VoiceError> {
        match origin {
            Origin::Hf {
                repo,
                revision,
                path,
                endpoint_ref,
            } => {
                let endpoint = self.resolve_hf_target_endpoint(endpoint_ref.as_deref(), source_override)?;
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Hf {
                        repo: repo.clone(),
                        revision: revision.clone(),
                        path: path.clone(),
                        endpoint: endpoint.endpoint,
                        token: endpoint.token,
                    },
                })
            }
            Origin::Release { .. } => {
                let url = origin_url(origin, artifact)?;
                let url = url_with_base(&url, source_override);
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Http {
                        urls: vec![url],
                        headers: source_override.headers.clone(),
                        proxy: source_override.proxy.clone(),
                    },
                })
            }
            Origin::Url { source_ref, path } => {
                let (base, def_headers, proxy) = self.http_mirror_base(source_ref)?;
                let rel = path.as_deref().map(str::trim).unwrap_or("");
                let raw = if rel.is_empty() {
                    base
                } else {
                    format!("{}/{}", base, rel.trim_start_matches('/'))
                };
                let url = url_with_base(&raw, source_override);
                let headers = if !source_override.headers.is_empty() {
                    source_override.headers.clone()
                } else {
                    def_headers
                };
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Http {
                        urls: vec![url],
                        headers,
                        proxy: source_override.proxy.clone().or(proxy),
                    },
                })
            }
            Origin::Local { .. } => Err(VoiceError::new(
                "invalid_source",
                "download",
                "local-only source cannot be downloaded",
                false,
            )),
        }
    }

    fn download_target_for_mirror(
        &self,
        origin: &Origin,
        artifact: &Artifact,
        source_override: &SourceOverride,
        primary_hf: Option<&(String, String, String)>,
    ) -> Result<DownloadTarget, VoiceError> {
        match origin {
            Origin::Hf {
                repo,
                revision,
                path,
                endpoint_ref,
            } => {
                let endpoint = self.resolve_hf_target_endpoint(endpoint_ref.as_deref(), source_override)?;
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Hf {
                        repo: repo.clone(),
                        revision: revision.clone(),
                        path: path.clone(),
                        endpoint: endpoint.endpoint,
                        token: endpoint.token,
                    },
                })
            }
            Origin::Url { source_ref, path } => {
                let rel = path.as_deref().map(str::trim).filter(|p| !p.is_empty());
                if let Some(rel) = rel {
                    let (base, def_headers, proxy) = self.http_mirror_base(source_ref)?;
                    let raw = format!("{}/{}", base, rel.trim_start_matches('/'));
                    let url = url_with_base(&raw, source_override);
                    let headers = if !source_override.headers.is_empty() {
                        source_override.headers.clone()
                    } else {
                        def_headers
                    };
                    return Ok(DownloadTarget {
                        kind: DownloadTargetKind::Http {
                            urls: vec![url],
                            headers,
                            proxy: source_override.proxy.clone().or(proxy),
                        },
                    });
                }
                if let Some((repo, revision, file_path)) = primary_hf {
                    let endpoint = self.resolve_hf_target_endpoint(Some(source_ref), source_override)?;
                    return Ok(DownloadTarget {
                        kind: DownloadTargetKind::Hf {
                            repo: repo.clone(),
                            revision: revision.clone(),
                            path: file_path.clone(),
                            endpoint: endpoint.endpoint,
                            token: endpoint.token,
                        },
                    });
                }
                let (base, def_headers, proxy) = self.http_mirror_base(source_ref)?;
                let url = url_with_base(&base, source_override);
                let headers = if !source_override.headers.is_empty() {
                    source_override.headers.clone()
                } else {
                    def_headers
                };
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Http {
                        urls: vec![url],
                        headers,
                        proxy: source_override.proxy.clone().or(proxy),
                    },
                })
            }
            Origin::Release { .. } => {
                let url = origin_url(origin, artifact)?;
                let url = url_with_base(&url, source_override);
                Ok(DownloadTarget {
                    kind: DownloadTargetKind::Http {
                        urls: vec![url],
                        headers: source_override.headers.clone(),
                        proxy: source_override.proxy.clone(),
                    },
                })
            }
            Origin::Local { .. } => Err(VoiceError::new(
                "invalid_source",
                "download",
                "local-only source cannot be downloaded",
                false,
            )),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct SourceOverride {
    pub(super) base_url: Option<String>,
    pub(super) mirrors_first: bool,
    pub(super) headers: Vec<(String, String)>,
    pub(super) proxy: Option<String>,
    pub(super) auth_ref: Option<String>,
}

const DEFAULT_HF_ENDPOINT: &str = "https://huggingface.co";

#[derive(Clone)]
pub(super) struct HfEndpoint {
    pub(super) endpoint: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) token: Option<String>,
    pub(super) source_ref: Option<String>,
}

impl HfEndpoint {
    fn default_public() -> Self {
        Self {
            endpoint: DEFAULT_HF_ENDPOINT.to_owned(),
            headers: Vec::new(),
            token: None,
            source_ref: None,
        }
    }
}

#[derive(Clone)]
pub(super) struct DownloadTarget {
    pub(super) kind: DownloadTargetKind,
}

#[derive(Clone)]
pub(super) enum DownloadTargetKind {
    Hf {
        repo: String,
        revision: String,
        path: String,
        endpoint: String,
        token: Option<String>,
    },
    Http {
        urls: Vec<String>,
        headers: Vec<(String, String)>,
        proxy: Option<String>,
    },
}

pub(super) fn http_client(timeouts: DownloadTimeouts, proxy: Option<&str>) -> Result<reqwest::Client, VoiceError> {
    let mut builder = reqwest::Client::builder();
    if let Some(connect) = timeouts.connect() {
        builder = builder.connect_timeout(connect);
    }
    if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
        let proxy = reqwest::Proxy::all(p)
            .map_err(|e| VoiceError::new("invalid_proxy", "resolve", format!("invalid proxy: {e}"), false))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| VoiceError::new("network_error", "resolve", format!("HTTP client init failed: {e}"), true))
}

pub(super) async fn send_with_metadata_timeout<F>(
    future: F,
    timeouts: DownloadTimeouts,
    label: &str,
    phase: &str,
) -> Result<reqwest::Response, VoiceError>
where
    F: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    match timeouts.metadata() {
        Some(limit) => match tokio::time::timeout(limit, future).await {
            Ok(result) => result.map_err(|e| {
                VoiceError::new(
                    "network_error",
                    phase,
                    format!("{label} failed: {}", e.without_url()),
                    true,
                )
            }),
            Err(_) => Err(VoiceError::new(
                "network_error",
                phase,
                format!("{label} timed out after {}s", timeouts.metadata_secs),
                true,
            )),
        },
        None => future.await.map_err(|e| {
            VoiceError::new(
                "network_error",
                phase,
                format!("{label} failed: {}", e.without_url()),
                true,
            )
        }),
    }
}

fn token_from_headers(headers: &[(String, String)]) -> Option<String> {
    for (name, value) in headers {
        let val = value.trim();
        if val.is_empty() {
            continue;
        }
        let lower = name.trim().to_ascii_lowercase();
        if lower == "authorization" {
            let token = match val.split_once(' ') {
                Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
                _ => val,
            };
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        } else if matches!(
            lower.as_str(),
            "x-hf-token" | "x-auth-token" | "x-huggingface-token"
        ) {
            return Some(val.to_owned());
        }
    }
    None
}

fn token_from_source(
    config_dir: &Path,
    headers: &[(String, String)],
    auth_ref: Option<&str>,
) -> Option<String> {
    if let Some(token) = token_from_headers(headers) {
        return Some(token);
    }
    let name = auth_ref?.trim();
    if name.is_empty() {
        return None;
    }
    let store = EnvFileStore::for_config_dir(config_dir);
    store
        .lookup(name)
        .ok()
        .flatten()
        .map(|secret| secret.expose().trim().to_owned())
        .filter(|token| !token.is_empty())
}

pub(super) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn sanitize_url_for_summary(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => raw.split(['?', '#']).next().unwrap_or("").to_owned(),
    }
}

fn build_artifact_urls(artifact: &Artifact, source: &SourceOverride) -> Result<Vec<String>, VoiceError> {
    let mut urls = Vec::new();
    for mirror in &artifact.mirrors {
        urls.push(origin_url(mirror, artifact)?);
    }
    let primary = origin_url(&artifact.source, artifact)?;
    if source.mirrors_first {
        urls.push(primary);
    } else {
        urls.insert(0, primary);
    }
        // Apply any configured base URL override (mirror / source definition).
        let urls: Vec<String> = urls.into_iter().map(|u| url_with_base(&u, source)).collect();
        let mut seen = HashSet::new();
        let mut urls = urls;
        urls.retain(|u| seen.insert(u.clone()));
    if urls.is_empty() {
        return Err(VoiceError::new("invalid_source", "download", "artifact has no usable source URL", false));
    }
    Ok(urls)
}

fn origin_url(origin: &Origin, artifact: &Artifact) -> Result<String, VoiceError> {
    match origin {
        Origin::Hf { .. } => Err(VoiceError::new(
            "invalid_source",
            "download",
            "Hugging Face origin must use hf-hub transfer",
            false,
        )),
        Origin::Release { repo, tag, asset, .. } => Ok(format!(
            "https://github.com/{repo}/releases/download/{tag}/{asset}"
        )),
        Origin::Url { source_ref, path } => {
            let base = source_ref.trim_end_matches('/');
            if !(base.starts_with("http://") || base.starts_with("https://")) {
                return Err(VoiceError::new(
                    "invalid_source",
                    "download",
                    format!("unsupported URL source reference '{}'", sanitize_url_for_summary(&artifact.install_as)),
                    false,
                ));
            }
            match path.as_deref().filter(|p| !p.trim().is_empty()) {
                Some(p) => Ok(format!("{base}/{}", p.trim_start_matches('/'))),
                None => Ok(base.to_owned()),
            }
        }
        Origin::Local { .. } => Err(VoiceError::new(
            "invalid_source",
            "download",
            "local-only source cannot be downloaded",
            false,
        )),
    }
}

fn url_with_base(url: &str, source: &SourceOverride) -> String {
    if let Some(base) = source.base_url.as_deref().filter(|b| !b.trim().is_empty()) {
        let base = base.trim_end_matches('/');
        if let Some(rest) = url.strip_prefix("https://huggingface.co/") {
            return format!("{base}/{rest}");
        }
        if let Some(rest) = url.strip_prefix("https://github.com/") {
            return format!("{base}/{rest}");
        }
    }
    url.to_owned()
}
