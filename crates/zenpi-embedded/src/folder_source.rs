//! Folder sources for project tabs: a local directory or a read-only SSH
//! remote directory. Remote probing never mutates the remote host and never
//! persists credentials; explicit `user@host:port/path` and `~/.ssh/config`
//! aliases are both accepted and routed through hardened `crate::ssh` argv.
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

use crate::security::redact_text;
use crate::ssh::transport::{
    CommandRequest, SshInvocationOptions, SshRunner, SshTransport, SystemSshRunner, build_ssh_argv,
};
use crate::ssh::{ResolvedHost, SshConfig, load_ssh_config};

pub const MAX_REMOTE_ENTRIES: usize = 512;
pub const MAX_REMOTE_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_SPEC_BYTES: usize = 2 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FolderSourceError {
    #[error("folder spec is empty or too long")]
    InvalidSpec,
    #[error("local directory is not accessible: {0}")]
    Local(String),
    #[error("remote probe failed: {0}")]
    Remote(String),
    #[error("remote output exceeded the bound")]
    TooLarge,
}

/// A resolved folder source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderSource {
    Local { path: PathBuf },
    Remote { spec: RemoteSpec },
}

impl FolderSource {
    pub fn label(&self) -> String {
        match self {
            Self::Local { path } => format!("local:{}", path.display()),
            Self::Remote { spec } => format!("ssh:{}", spec.display()),
        }
    }
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    /// Resolve a user spec to a folder source: a local path when it has no
    /// remote marker, otherwise a remote spec.
    pub fn resolve(spec: &str) -> Result<FolderSource, FolderSourceError> {
        let spec = spec.trim();
        let looks_remote = spec.starts_with("ssh://")
            || spec.starts_with('[')
            || (spec.contains('@') && spec.contains(':'))
            || spec
                .split_once(':')
                .is_some_and(|(host, _)| !host.contains('/') && !host.contains('\\'));
        if looks_remote && let Ok(remote) = RemoteSpec::parse(spec) {
            return Ok(FolderSource::Remote { spec: remote });
        }
        let path = PathBuf::from(spec);
        if !path.is_dir() {
            return Err(FolderSourceError::Local(spec.to_owned()));
        }
        Ok(FolderSource::Local { path })
    }
}

/// One SSH remote directory. `host` may be an `~/.ssh/config` alias.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSpec {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PathBuf>,
    pub path: String,
}

impl RemoteSpec {
    pub fn display(&self) -> String {
        let user = self
            .user
            .as_deref()
            .map(|u| format!("{u}@"))
            .unwrap_or_default();
        let port = self.port.map(|p| format!(":{p}")).unwrap_or_default();
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{user}{host}{port}:{path}", path = self.path)
    }

    /// Accepts `ssh://[user@]host[:port]/path`, `[user@]host:/path`, and an
    /// optional `?identity=/path/to/key` query. A bare `alias:/path` resolves
    /// through the user's SSH config.
    pub fn parse(spec: &str) -> Result<Self, FolderSourceError> {
        let spec = spec.trim();
        if spec.is_empty() || spec.len() > MAX_SPEC_BYTES {
            return Err(FolderSourceError::InvalidSpec);
        }
        let (body, identity) = match spec.split_once("?identity=") {
            Some((body, key)) => (body, Some(PathBuf::from(key))),
            None => (spec, None),
        };
        if let Some(rest) = body.strip_prefix("ssh://") {
            let (authority, path) = rest.split_once('/').ok_or(FolderSourceError::InvalidSpec)?;
            let (user, host_port) = match authority.rsplit_once('@') {
                Some((user, host_port)) => {
                    if user.is_empty() {
                        return Err(FolderSourceError::InvalidSpec);
                    }
                    (Some(user.to_owned()), host_port)
                }
                None => (None, authority),
            };
            let (host, port) = parse_remote_host_port(host_port)?;
            return Ok(Self {
                host,
                user,
                port,
                identity,
                path: format!("/{path}"),
            });
        }
        // scp-like `[user@]host:path` or `[user@][ipv6]:path` (host may be an ssh alias).
        let (user, host_and_path) = match body.split_once('@') {
            Some((u, rest)) if !u.contains(':') && !u.contains('/') && !u.contains('[') => {
                if u.is_empty() {
                    return Err(FolderSourceError::InvalidSpec);
                }
                (Some(u.to_owned()), rest)
            }
            _ => (None, body),
        };
        let (host, path) = if let Some(rest) = host_and_path.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or(FolderSourceError::InvalidSpec)?;
            let path = after
                .strip_prefix(':')
                .ok_or(FolderSourceError::InvalidSpec)?;
            (host, path)
        } else {
            host_and_path
                .split_once(':')
                .ok_or(FolderSourceError::InvalidSpec)?
        };
        if host.is_empty() || path.is_empty() {
            return Err(FolderSourceError::InvalidSpec);
        }
        Ok(Self {
            host: host.to_owned(),
            user,
            port: None,
            identity,
            path: path.to_owned(),
        })
    }

    /// Resolve this remote spec against an optional `~/.ssh/config`, letting
    /// explicit spec fields override config defaults while preserving
    /// `ProxyJump`, keepalive settings, `UserKnownHostsFile`, and
    /// `ForwardAgent=no`.
    pub fn resolve_host(&self, ssh_config: Option<&SshConfig>) -> ResolvedHost {
        let mut resolved = ssh_config
            .map(|cfg| cfg.resolve(&self.host))
            .unwrap_or_else(|| SshConfig::default().resolve(&self.host));
        if let Some(user) = &self.user {
            resolved.user = Some(user.clone());
        }
        if let Some(port) = self.port {
            resolved.port = port;
        }
        if let Some(identity) = &self.identity
            && !resolved.identity_files.contains(identity)
        {
            resolved.identity_files.insert(0, identity.clone());
        }
        resolved.forward_agent = false;
        resolved
    }

    /// Build hardened argv via `crate::ssh::transport::build_ssh_argv` for a
    /// bounded, read-only `ls` probe using an optional `~/.ssh/config`.
    /// Resolves `ProxyJump` hop aliases consistently with `SshTransport`.
    pub fn probe_argv_with_config(
        &self,
        path: &str,
        ssh_config: Option<&SshConfig>,
    ) -> Result<Vec<String>, FolderSourceError> {
        let base_resolved = self.resolve_host(ssh_config);
        let resolved = match ssh_config {
            Some(cfg) => cfg
                .resolve_jump_chain(&base_resolved)
                .map_err(FolderSourceError::Remote)?
                .pop()
                .unwrap_or(base_resolved),
            None => base_resolved,
        };
        let opts = SshInvocationOptions {
            batch_mode: true,
            known_hosts_path: resolved.user_known_hosts_file.clone(),
            control_path: None,
            allocate_pty: false,
        };
        let cmd = [
            "ls".to_owned(),
            "-1Ap".to_owned(),
            "--".to_owned(),
            path.to_owned(),
        ];
        build_ssh_argv(&resolved, &opts, Some(&cmd))
            .map_err(|err| FolderSourceError::Remote(err.to_string()))
    }

    /// Build the argv for a bounded, read-only `ls` probe. Enforces hardened
    /// `crate::ssh` defaults (`StrictHostKeyChecking=yes`, `BatchMode=yes`,
    /// `ForwardAgent=no`, keepalive timeouts, `--` delimiter).
    pub fn probe_argv(&self, path: &str) -> Vec<String> {
        self.probe_argv_with_config(path, None).unwrap_or_default()
    }

    /// Read-only directory listing via hardened `build_ssh_argv` +
    /// `SystemSshRunner`, loading `$HOME/.ssh/config` read-only when present.
    /// Honors `ZENPI_SSH_BIN` so tests can substitute a deterministic stub.
    pub fn probe(&self, path: &str) -> Result<Vec<String>, FolderSourceError> {
        let config = load_optional_default_ssh_config()?;
        self.probe_with_config(path, config.as_ref())
    }

    /// Read-only directory listing resolved against an explicit `SshConfig`.
    pub fn probe_with_config(
        &self,
        path: &str,
        ssh_config: Option<&SshConfig>,
    ) -> Result<Vec<String>, FolderSourceError> {
        let argv = self.probe_argv_with_config(path, ssh_config)?;
        let ssh_bin = resolve_ssh_bin()?;
        let mut runner = SystemSshRunner {
            ssh_bin,
            ..SystemSshRunner::default()
        };
        let resp = runner
            .run(&CommandRequest {
                program: argv[0].clone(),
                args: argv[1..].to_vec(),
                stdin: Vec::new(),
            })
            .map_err(|err| FolderSourceError::Remote(err.to_string()))?;
        if resp.exit_code != 0 {
            let clean = redact_text(&String::from_utf8_lossy(&resp.stderr), &[]);
            return Err(FolderSourceError::Remote(clean.trim().to_owned()));
        }
        if resp.stdout.len() > MAX_REMOTE_OUTPUT_BYTES {
            return Err(FolderSourceError::TooLarge);
        }
        Ok(parse_listing(&resp.stdout))
    }

    /// Read-only directory listing over an already-connected persistent
    /// [`SshTransport`] SFTP session (no shell spawned).
    pub fn probe_with_transport(
        &self,
        host_id: &str,
        path: &str,
        transport: &mut SshTransport,
    ) -> Result<Vec<String>, FolderSourceError> {
        let mut entries: Vec<String> = transport
            .list_dir(host_id, path)
            .map_err(|err| FolderSourceError::Remote(err.to_string()))?
            .into_iter()
            .take(MAX_REMOTE_ENTRIES)
            .map(|entry| {
                if entry.is_dir {
                    format!("{}/", entry.name)
                } else {
                    entry.name
                }
            })
            .collect();
        entries.sort();
        Ok(entries)
    }
}

fn parse_nonzero_port(raw: &str) -> Result<u16, FolderSourceError> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| FolderSourceError::InvalidSpec)?;
    if port == 0 {
        return Err(FolderSourceError::InvalidSpec);
    }
    Ok(port)
}

fn parse_remote_host_port(host_port: &str) -> Result<(String, Option<u16>), FolderSourceError> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or(FolderSourceError::InvalidSpec)?;
        if host.is_empty() {
            return Err(FolderSourceError::InvalidSpec);
        }
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(parse_nonzero_port(p)?)
        } else {
            return Err(FolderSourceError::InvalidSpec);
        };
        Ok((host.to_owned(), port))
    } else if let Some((host, p)) = host_port.split_once(':') {
        if host.is_empty() || p.contains(':') {
            return Err(FolderSourceError::InvalidSpec);
        }
        Ok((host.to_owned(), Some(parse_nonzero_port(p)?)))
    } else {
        if host_port.is_empty() {
            return Err(FolderSourceError::InvalidSpec);
        }
        Ok((host_port.to_owned(), None))
    }
}

fn resolve_ssh_bin() -> Result<PathBuf, FolderSourceError> {
    let Ok(raw) = std::env::var("ZENPI_SSH_BIN") else {
        return Ok(PathBuf::from("ssh"));
    };
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(FolderSourceError::Remote(
            "invalid ZENPI_SSH_BIN override".to_owned(),
        ));
    }
    let path = PathBuf::from(&raw);
    if path == Path::new("ssh") {
        return Ok(path);
    }
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(FolderSourceError::Remote(
            "ZENPI_SSH_BIN must be `ssh` or an absolute path without `..`".to_owned(),
        ));
    }
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| FolderSourceError::Remote(format!("invalid ZENPI_SSH_BIN: {err}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(FolderSourceError::Remote(
            "ZENPI_SSH_BIN must be a regular non-symlink file".to_owned(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(FolderSourceError::Remote(
                "ZENPI_SSH_BIN must not be group- or world-writable".to_owned(),
            ));
        }
    }
    Ok(path)
}

fn load_optional_default_ssh_config() -> Result<Option<SshConfig>, FolderSourceError> {
    let Some(path) = crate::ssh::fleet::default_ssh_config_path() else {
        return Ok(None);
    };
    match load_ssh_config(&path) {
        Ok(cfg) => Ok(Some(cfg)),
        Err(crate::ssh::SshConfigError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(err) => Err(FolderSourceError::Remote(err.to_string())),
    }
}

pub fn parse_listing(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "./" && *line != "../")
        .take(MAX_REMOTE_ENTRIES)
        .map(|line| line.to_owned())
        .collect()
}

/// Bounded local listing used to keep the picker and the remote probe
/// consistent.
pub fn list_local(path: &Path) -> Result<Vec<String>, FolderSourceError> {
    let mut entries = Vec::new();
    for entry in
        std::fs::read_dir(path).map_err(|error| FolderSourceError::Local(error.to_string()))?
    {
        if entries.len() >= MAX_REMOTE_ENTRIES {
            break;
        }
        if let Ok(entry) = entry {
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                name.push('/');
            }
            entries.push(name);
        }
    }
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::parse_ssh_config;

    #[test]
    fn probe_argv_enforces_hardening_proxy_jump_and_blocks_injection() {
        let cfg = parse_ssh_config(
            "Host lab\n  HostName 10.0.2.8\n  User alice\n  Port 2222\n  ProxyJump bastion.example:2200\n  ForwardAgent yes\n",
        )
        .unwrap();
        let spec = RemoteSpec::parse("lab:/srv/repo").unwrap();
        let argv = spec
            .probe_argv_with_config("/srv/my repo", Some(&cfg))
            .unwrap();
        assert_eq!(argv[0], "ssh");
        assert!(
            argv.windows(2)
                .any(|w| w == ["-o", "StrictHostKeyChecking=yes"])
        );
        assert!(argv.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "ForwardAgent=no"]));
        assert!(argv.windows(2).any(|w| w == ["-p", "2222"]));
        assert!(argv.windows(2).any(|w| w == ["-J", "bastion.example:2200"]));
        assert!(argv.contains(&"alice@10.0.2.8".to_owned()));
        assert_eq!(argv.last().unwrap(), "ls -1Ap -- '/srv/my repo'");

        let evil = RemoteSpec {
            host: "-oProxyCommand=id".to_owned(),
            user: None,
            port: None,
            identity: None,
            path: "/".to_owned(),
        };
        assert!(evil.probe_argv_with_config("/", None).is_err());
        assert!(evil.probe_argv("/").is_empty());
    }

    #[test]
    fn parse_supports_bracketed_ipv6_and_rejects_port_zero() {
        let spec = RemoteSpec::parse("ssh://alice@[::1]:2222/srv/repo").unwrap();
        assert_eq!(spec.user.as_deref(), Some("alice"));
        assert_eq!(spec.host, "::1");
        assert_eq!(spec.port, Some(2222));
        assert_eq!(spec.path, "/srv/repo");
        assert_eq!(spec.display(), "alice@[::1]:2222:/srv/repo");

        let spec_no_port = RemoteSpec::parse("ssh://[::1]/srv").unwrap();
        assert_eq!(spec_no_port.host, "::1");
        assert_eq!(spec_no_port.port, None);

        let scp_v6 = RemoteSpec::parse("bob@[2001:db8::1]:/data").unwrap();
        assert_eq!(scp_v6.user.as_deref(), Some("bob"));
        assert_eq!(scp_v6.host, "2001:db8::1");
        assert_eq!(scp_v6.path, "/data");

        let scp_v6_bare = RemoteSpec::parse("[::1]:/data").unwrap();
        assert_eq!(scp_v6_bare.host, "::1");
        assert_eq!(scp_v6_bare.path, "/data");

        assert!(RemoteSpec::parse("ssh://alice@host:0/srv").is_err());
        assert!(RemoteSpec::parse("ssh://alice@[::1]:0/srv").is_err());
        assert!(RemoteSpec::parse("ssh://alice@::1/srv").is_err());
        assert!(RemoteSpec::parse("ssh://@host/srv").is_err());
        assert!(RemoteSpec::parse("ssh://[::1]extra/srv").is_err());
        assert!(RemoteSpec::parse("[::1/srv").is_err());
    }
}
