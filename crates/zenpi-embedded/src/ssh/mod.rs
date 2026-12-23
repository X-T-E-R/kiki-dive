//! Hardened SSH transport, `~/.ssh/config` parser, fail-closed `known_hosts`
//! verification, remote PTY/headless command bridges, and SFTP reader.
//!
//! Strictly wraps system OpenSSH (`ssh`, `sftp`, `ssh-keyscan`) with argv-only
//! execution, zero shell interpolation, zero disabled host-key checking, and
//! zero inline credential persistence or logging.
#![forbid(unsafe_code)]

pub mod fleet;
pub mod known_hosts;
pub mod reconnect;
pub mod recovery;
pub mod transport;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

pub use known_hosts::{
    HostKeyVerification, HostPattern, KnownHostEntry, KnownHostMarker, KnownHostsError,
    KnownHostsFile, format_host_token, parse_known_hosts, record_tofu_entry, sha256_fingerprint,
    verify_host_key,
};
pub use transport::{
    CommandRequest, CommandResponse, PresentedHostKey, RemoteHeadlessLaunch, RemoteSessionTarget,
    SftpEntry, SshInvocationOptions, SshRunner, SshTransport, SystemSshRunner,
    build_host_key_fetch_request, build_remote_headless_argv, build_remote_headless_launch,
    build_remote_pty_argv, build_remote_resume_request, build_sftp_argv, build_ssh_argv,
};

pub const DEFAULT_SSH_PORT: u16 = 22;
pub const DEFAULT_SERVER_ALIVE_INTERVAL: u32 = 10;
pub const DEFAULT_SERVER_ALIVE_COUNT_MAX: u32 = 3;
pub const DEFAULT_CONNECT_TIMEOUT: u32 = 10;
pub const MAX_PROXY_JUMP_HOPS: usize = 8;
pub const MAX_CONFIG_INCLUDE_DEPTH: usize = 8;
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;
pub const MAX_INCLUDE_FILES: usize = 128;
pub const MAX_SFTP_READ_BYTES: usize = 1024 * 1024;
pub const MAX_SFTP_ENTRIES: usize = 4096;
pub const MAX_SSH_WORD_BYTES: usize = 512;
pub const MAX_PATH_BYTES: usize = 4096;

/// Errors produced while parsing or loading OpenSSH client configuration.
#[derive(Debug, Error)]
pub enum SshConfigError {
    #[error("ssh config exceeds maximum include depth ({MAX_CONFIG_INCLUDE_DEPTH})")]
    IncludeDepthExceeded,
    #[error("ssh config include cycle detected at `{0}`")]
    IncludeCycle(PathBuf),
    #[error("ssh config exceeded maximum included file count ({MAX_INCLUDE_FILES})")]
    TooManyIncludes,
    #[error("ssh config file `{path}` exceeded {MAX_CONFIG_BYTES} bytes")]
    FileTooLarge { path: PathBuf },
    #[error("invalid ssh config value for `{key}` on line {line}: {reason}")]
    InvalidValue {
        key: String,
        line: usize,
        reason: String,
    },
    #[error("i/o error reading ssh config `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// One parsed `Host` stanza from `~/.ssh/config`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SshHostEntry {
    pub patterns: Vec<String>,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Option<String>,
    /// Parsed conservatively; the transport always enforces `ForwardAgent=no`.
    pub forward_agent: Option<bool>,
    pub server_alive_interval: Option<u32>,
    pub server_alive_count_max: Option<u32>,
    pub connect_timeout: Option<u32>,
    pub user_known_hosts_file: Option<PathBuf>,
}

/// Parsed OpenSSH client config containing ordered `Host` stanzas.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SshConfig {
    pub entries: Vec<SshHostEntry>,
}

/// Concrete host connection settings produced by applying matching `Host` stanzas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHost {
    pub alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: u16,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Option<String>,
    pub forward_agent: bool,
    pub server_alive_interval: u32,
    pub server_alive_count_max: u32,
    pub connect_timeout: u32,
    pub user_known_hosts_file: Option<PathBuf>,
}

impl SshConfig {
    /// Parse an in-memory OpenSSH config snippet without following `Include` directives.
    pub fn parse(input: &str) -> Result<Self, SshConfigError> {
        let mut config = Self::default();
        let mut current: Option<usize> = None;
        let mut state = LoadState::default();
        parse_config_lines(input, None, 0, &mut config, &mut current, &mut state)?;
        Ok(config)
    }

    /// Load an OpenSSH config file from disk, expanding `Include` directives
    /// with bounded recursion depth, globbing, tilde expansion, and cycle checks.
    pub fn load(path: &Path) -> Result<Self, SshConfigError> {
        let mut config = Self::default();
        let mut current: Option<usize> = None;
        let mut state = LoadState::default();
        load_config_file(path, 0, &mut config, &mut current, &mut state)?;
        Ok(config)
    }

    /// Resolve a host alias using OpenSSH first-match-wins semantics for scalar
    /// directives and accumulation order for `IdentityFile`.
    pub fn resolve(&self, alias: &str) -> ResolvedHost {
        let mut hostname = None;
        let mut user = None;
        let mut port = None;
        let mut identity_files = Vec::new();
        let mut proxy_jump = None;
        let mut server_alive_interval = None;
        let mut server_alive_count_max = None;
        let mut connect_timeout = None;
        let mut user_known_hosts_file = None;

        for entry in &self.entries {
            if !host_patterns_match(&entry.patterns, alias) {
                continue;
            }
            if hostname.is_none() {
                hostname = entry.hostname.clone();
            }
            if user.is_none() {
                user = entry.user.clone();
            }
            if port.is_none() {
                port = entry.port;
            }
            identity_files.extend(entry.identity_files.iter().cloned());
            if proxy_jump.is_none() {
                proxy_jump = entry.proxy_jump.clone();
            }
            if server_alive_interval.is_none() {
                server_alive_interval = entry.server_alive_interval;
            }
            if server_alive_count_max.is_none() {
                server_alive_count_max = entry.server_alive_count_max;
            }
            if connect_timeout.is_none() {
                connect_timeout = entry.connect_timeout;
            }
            if user_known_hosts_file.is_none() {
                user_known_hosts_file = entry.user_known_hosts_file.clone();
            }
        }

        ResolvedHost {
            alias: alias.to_owned(),
            hostname: hostname.unwrap_or_else(|| alias.to_owned()),
            user,
            port: port.unwrap_or(DEFAULT_SSH_PORT),
            identity_files,
            proxy_jump,
            // Agent forwarding stays disabled by default regardless of config.
            forward_agent: false,
            server_alive_interval: server_alive_interval.unwrap_or(DEFAULT_SERVER_ALIVE_INTERVAL),
            server_alive_count_max: server_alive_count_max
                .unwrap_or(DEFAULT_SERVER_ALIVE_COUNT_MAX),
            connect_timeout: connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            user_known_hosts_file,
        }
    }

    /// Return concrete non-wildcard `Host` aliases declared in this config.
    pub fn aliases(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            for pattern in &entry.patterns {
                if !pattern.starts_with('!')
                    && !pattern.contains('*')
                    && !pattern.contains('?')
                    && ssh_word_safe(pattern)
                {
                    seen.insert(pattern.clone());
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Resolve `host` together with its ordered `ProxyJump` hop chain
    /// `[jump_0, ..., jump_k, final_host]` using OpenSSH alias precedence,
    /// cycle detection, and a strict [`MAX_PROXY_JUMP_HOPS`] bound.
    ///
    /// Every entry carries the canonicalized `proxy_jump` prefix of its
    /// preceding hops so host-key verification and `build_ssh_argv` resolve
    /// the exact same destinations and ports.
    pub fn resolve_jump_chain(&self, host: &ResolvedHost) -> Result<Vec<ResolvedHost>, String> {
        let mut chain = Vec::new();
        let mut active = BTreeSet::new();
        active.insert(host.alias.to_ascii_lowercase());
        if let Some(spec) = &host.proxy_jump {
            self.expand_proxy_jump_spec(spec, &mut active, &mut chain)?;
        }
        let mut final_host = host.clone();
        final_host.forward_agent = false;
        final_host.proxy_jump = format_jump_prefix(&chain);
        chain.push(final_host);
        Ok(chain)
    }

    fn expand_proxy_jump_spec(
        &self,
        spec: &str,
        active: &mut BTreeSet<String>,
        chain: &mut Vec<ResolvedHost>,
    ) -> Result<(), String> {
        for hop in parse_proxy_jump_hops(spec)? {
            let key = hop.host.to_ascii_lowercase();
            if !active.insert(key.clone()) {
                return Err(format!("ProxyJump cycle detected at `{}`", hop.host));
            }
            let mut resolved = self.resolve(&hop.host);
            if let Some(user) = hop.user {
                resolved.user = Some(user);
            }
            if let Some(port) = hop.port {
                resolved.port = port;
            }
            resolved.forward_agent = false;
            if let Some(nested) = resolved.proxy_jump.take() {
                self.expand_proxy_jump_spec(&nested, active, chain)?;
            }
            active.remove(&key);
            if chain.len() >= MAX_PROXY_JUMP_HOPS {
                return Err(format!(
                    "ProxyJump exceeds maximum hop count ({MAX_PROXY_JUMP_HOPS})"
                ));
            }
            resolved.proxy_jump = format_jump_prefix(chain);
            chain.push(resolved);
        }
        Ok(())
    }
}

/// One parsed hop from an OpenSSH `ProxyJump` specification (`[user@]host[:port]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyJumpHop {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

impl ProxyJumpHop {
    /// Format as a canonical OpenSSH `-J` hop token (`[user@]host[:port]`),
    /// bracketing IPv6 addresses and omitting default port 22.
    pub fn format_canonical(&self) -> String {
        let host_fmt = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let port_fmt = match self.port {
            Some(port) if port != DEFAULT_SSH_PORT => format!(":{port}"),
            _ => String::new(),
        };
        match &self.user {
            Some(user) => format!("{user}@{host_fmt}{port_fmt}"),
            None => format!("{host_fmt}{port_fmt}"),
        }
    }
}

/// Parse and validate an OpenSSH `ProxyJump` comma-separated hop list.
pub fn parse_proxy_jump_hops(spec: &str) -> Result<Vec<ProxyJumpHop>, String> {
    if spec.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    if !ssh_word_safe(spec) {
        return Err(format!("unsafe ProxyJump value `{spec}`"));
    }
    let mut hops = Vec::new();
    for raw_hop in spec.split(',') {
        if raw_hop.is_empty() {
            return Err("ProxyJump contains an empty hop".to_owned());
        }
        if hops.len() >= MAX_PROXY_JUMP_HOPS {
            return Err(format!(
                "ProxyJump exceeds maximum hop count ({MAX_PROXY_JUMP_HOPS})"
            ));
        }
        let (user, host_port) = match raw_hop.split_once('@') {
            Some((u, rest)) => {
                validate_user(u)?;
                (Some(u.to_owned()), rest)
            }
            None => (None, raw_hop),
        };
        let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
            let (host, after) = rest
                .split_once(']')
                .ok_or_else(|| format!("unterminated IPv6 hop `{raw_hop}`"))?;
            validate_host(host)?;
            let port = if after.is_empty() {
                None
            } else {
                let port_str = after
                    .strip_prefix(':')
                    .ok_or_else(|| format!("invalid ProxyJump hop `{raw_hop}`"))?;
                Some(parse_nonzero_port(port_str)?)
            };
            (host.to_owned(), port)
        } else if let Some((host, port_str)) = host_port.rsplit_once(':') {
            validate_host(host)?;
            (host.to_owned(), Some(parse_nonzero_port(port_str)?))
        } else {
            validate_host(host_port)?;
            (host_port.to_owned(), None)
        };
        hops.push(ProxyJumpHop { user, host, port });
    }
    Ok(hops)
}

pub(crate) fn format_jump_prefix(hops: &[ResolvedHost]) -> Option<String> {
    if hops.is_empty() {
        return None;
    }
    let tokens: Vec<String> = hops
        .iter()
        .map(|h| {
            ProxyJumpHop {
                user: h.user.clone(),
                host: h.hostname.clone(),
                port: (h.port != DEFAULT_SSH_PORT).then_some(h.port),
            }
            .format_canonical()
        })
        .collect();
    Some(tokens.join(","))
}

pub fn parse_ssh_config(input: &str) -> Result<SshConfig, SshConfigError> {
    SshConfig::parse(input)
}

pub fn load_ssh_config(path: &Path) -> Result<SshConfig, SshConfigError> {
    SshConfig::load(path)
}

pub fn resolve_host(config: &SshConfig, alias: &str) -> ResolvedHost {
    config.resolve(alias)
}

/// Returns `true` when `value` is a safe SSH CLI operand free of option
/// injection (leading `-`), whitespace, control characters, and oversize lengths.
pub fn ssh_word_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SSH_WORD_BYTES
        && !value.starts_with('-')
        && !value.chars().any(char::is_whitespace)
        && !value.chars().any(char::is_control)
}

pub(crate) fn validate_host(host: &str) -> Result<(), String> {
    if !ssh_word_safe(host) {
        return Err(format!("unsafe ssh host `{host}`"));
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '[' | ']' | '-'))
    {
        return Err(format!("host `{host}` contains disallowed characters"));
    }
    Ok(())
}

pub(crate) fn validate_user(user: &str) -> Result<(), String> {
    if !ssh_word_safe(user) {
        return Err(format!("unsafe ssh user `{user}`"));
    }
    if !user
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!("user `{user}` contains disallowed characters"));
    }
    Ok(())
}

pub(crate) fn validate_proxy_jump(spec: &str) -> Result<(), String> {
    parse_proxy_jump_hops(spec).map(|_| ())
}

pub(crate) fn validate_local_path(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.is_empty()
        || raw.len() > MAX_PATH_BYTES
        || raw.starts_with('-')
        || raw.chars().any(char::is_control)
        || raw.chars().any(char::is_whitespace)
    {
        return Err("unsafe local path operand".to_owned());
    }
    Ok(())
}

fn parse_nonzero_port(raw: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| format!("invalid port `{raw}`"))?;
    if port == 0 {
        return Err("port must be between 1 and 65535".to_owned());
    }
    Ok(port)
}

#[derive(Default)]
struct LoadState {
    active_stack: BTreeSet<PathBuf>,
    included_files: usize,
}

fn load_config_file(
    path: &Path,
    depth: usize,
    config: &mut SshConfig,
    current: &mut Option<usize>,
    state: &mut LoadState,
) -> Result<(), SshConfigError> {
    if depth > MAX_CONFIG_INCLUDE_DEPTH {
        return Err(SshConfigError::IncludeDepthExceeded);
    }
    if state.included_files >= MAX_INCLUDE_FILES {
        return Err(SshConfigError::TooManyIncludes);
    }
    let canonical = fs::canonicalize(path).map_err(|source| SshConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !state.active_stack.insert(canonical.clone()) {
        return Err(SshConfigError::IncludeCycle(canonical));
    }
    state.included_files += 1;

    let result = (|| {
        use std::io::Read;
        let file = fs::File::open(&canonical).map_err(|source| SshConfigError::Io {
            path: canonical.clone(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.take((MAX_CONFIG_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| SshConfigError::Io {
                path: canonical.clone(),
                source,
            })?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(SshConfigError::FileTooLarge {
                path: canonical.clone(),
            });
        }
        let text = String::from_utf8(bytes).map_err(|err| SshConfigError::Io {
            path: canonical.clone(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
        })?;
        parse_config_lines(&text, Some(&canonical), depth, config, current, state)
    })();

    state.active_stack.remove(&canonical);
    result
}

fn parse_config_lines(
    input: &str,
    source_path: Option<&Path>,
    depth: usize,
    config: &mut SshConfig,
    current: &mut Option<usize>,
    state: &mut LoadState,
) -> Result<(), SshConfigError> {
    let base_dir = source_path.and_then(Path::parent);
    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, rest)) = split_directive(line) else {
            continue;
        };
        let key_lower = key.to_ascii_lowercase();
        let args = split_args(rest);
        match key_lower.as_str() {
            "host" => {
                if args.is_empty() {
                    return Err(SshConfigError::InvalidValue {
                        key,
                        line: line_no,
                        reason: "expected at least one host pattern".to_owned(),
                    });
                }
                config.entries.push(SshHostEntry {
                    patterns: args,
                    ..Default::default()
                });
                *current = Some(config.entries.len() - 1);
            }
            // Do not allow directives inside a `Match` block to leak into the
            // preceding `Host` stanza.
            "match" => {
                *current = None;
            }
            "include" => {
                if depth >= MAX_CONFIG_INCLUDE_DEPTH {
                    return Err(SshConfigError::IncludeDepthExceeded);
                }
                if let Some(dir) = base_dir {
                    for pattern in args {
                        let expanded = expand_include_pattern(&pattern, dir)?;
                        for inc in expanded {
                            load_config_file(&inc, depth + 1, config, current, state)?;
                        }
                    }
                }
            }
            "hostname"
            | "user"
            | "port"
            | "identityfile"
            | "proxyjump"
            | "forwardagent"
            | "serveraliveinterval"
            | "serveralivecountmax"
            | "connecttimeout"
            | "userknownhostsfile" => {
                let entry_idx = match *current {
                    Some(index) => index,
                    None => {
                        config.entries.push(SshHostEntry {
                            patterns: vec!["*".to_owned()],
                            ..Default::default()
                        });
                        let index = config.entries.len() - 1;
                        *current = Some(index);
                        index
                    }
                };
                let entry = &mut config.entries[entry_idx];
                let value = args
                    .first()
                    .ok_or_else(|| SshConfigError::InvalidValue {
                        key: key.clone(),
                        line: line_no,
                        reason: "missing value".to_owned(),
                    })?
                    .as_str();
                apply_directive(entry, &key_lower, &key, value, line_no)?;
            }
            _ => {
                // Ignore unsupported directives conservatively (never execute Match/ProxyCommand).
            }
        }
    }
    Ok(())
}

fn apply_directive(
    entry: &mut SshHostEntry,
    key_lower: &str,
    key_raw: &str,
    value: &str,
    line: usize,
) -> Result<(), SshConfigError> {
    match key_lower {
        "hostname" if entry.hostname.is_none() => {
            validate_host(value).map_err(|reason| SshConfigError::InvalidValue {
                key: key_raw.to_owned(),
                line,
                reason,
            })?;
            entry.hostname = Some(value.to_owned());
        }
        "user" if entry.user.is_none() => {
            validate_user(value).map_err(|reason| SshConfigError::InvalidValue {
                key: key_raw.to_owned(),
                line,
                reason,
            })?;
            entry.user = Some(value.to_owned());
        }
        "port" if entry.port.is_none() => {
            let port =
                parse_nonzero_port(value).map_err(|reason| SshConfigError::InvalidValue {
                    key: key_raw.to_owned(),
                    line,
                    reason,
                })?;
            entry.port = Some(port);
        }
        "identityfile" => {
            let path = expand_tilde(value);
            validate_local_path(&path).map_err(|reason| SshConfigError::InvalidValue {
                key: key_raw.to_owned(),
                line,
                reason,
            })?;
            entry.identity_files.push(path);
        }
        "proxyjump" if entry.proxy_jump.is_none() => {
            validate_proxy_jump(value).map_err(|reason| SshConfigError::InvalidValue {
                key: key_raw.to_owned(),
                line,
                reason,
            })?;
            entry.proxy_jump = if value.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(value.to_owned())
            };
        }
        "forwardagent" if entry.forward_agent.is_none() => {
            entry.forward_agent =
                Some(
                    parse_ssh_bool(value).map_err(|reason| SshConfigError::InvalidValue {
                        key: key_raw.to_owned(),
                        line,
                        reason,
                    })?,
                );
        }
        "serveraliveinterval" if entry.server_alive_interval.is_none() => {
            let seconds = value
                .parse::<u32>()
                .map_err(|_| SshConfigError::InvalidValue {
                    key: key_raw.to_owned(),
                    line,
                    reason: format!("invalid integer `{value}`"),
                })?;
            entry.server_alive_interval = Some(seconds);
        }
        "serveralivecountmax" if entry.server_alive_count_max.is_none() => {
            let count = value
                .parse::<u32>()
                .map_err(|_| SshConfigError::InvalidValue {
                    key: key_raw.to_owned(),
                    line,
                    reason: format!("invalid integer `{value}`"),
                })?;
            entry.server_alive_count_max = Some(count);
        }
        "connecttimeout" if entry.connect_timeout.is_none() => {
            let seconds = value
                .parse::<u32>()
                .map_err(|_| SshConfigError::InvalidValue {
                    key: key_raw.to_owned(),
                    line,
                    reason: format!("invalid integer `{value}`"),
                })?;
            entry.connect_timeout = Some(seconds);
        }
        "userknownhostsfile" if entry.user_known_hosts_file.is_none() => {
            let path = expand_tilde(value);
            validate_local_path(&path).map_err(|reason| SshConfigError::InvalidValue {
                key: key_raw.to_owned(),
                line,
                reason,
            })?;
            entry.user_known_hosts_file = Some(path);
        }
        _ => {}
    }
    Ok(())
}

fn parse_ssh_bool(value: &str) -> Result<bool, String> {
    if value.eq_ignore_ascii_case("yes") || value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("no") || value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(format!("expected yes/no, got `{value}`"))
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '#' && !in_quotes {
            return &line[..idx];
        }
    }
    line
}

fn split_directive(line: &str) -> Option<(String, &str)> {
    let boundary = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    if boundary == 0 {
        return None;
    }
    let key = line[..boundary].to_owned();
    let rest = line[boundary..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .trim();
    Some((key, rest))
}

fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut token_started = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                token_started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if token_started {
                    args.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if token_started {
        args.push(current);
    }
    args
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn expand_include_pattern(pattern: &str, base_dir: &Path) -> Result<Vec<PathBuf>, SshConfigError> {
    let expanded = expand_tilde(pattern);
    let full = if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    };
    let full_str = full.to_string_lossy();
    if !full_str.contains('*') && !full_str.contains('?') {
        return Ok(if full.is_file() {
            vec![full]
        } else {
            Vec::new()
        });
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    let mut segments = Vec::new();
    for comp in full.components() {
        match comp {
            std::path::Component::RootDir => {
                if let Some(last) = roots.last_mut() {
                    last.push(std::path::MAIN_SEPARATOR_STR);
                } else {
                    roots.push(PathBuf::from(std::path::MAIN_SEPARATOR_STR));
                }
            }
            std::path::Component::Prefix(prefix) => roots.push(PathBuf::from(prefix.as_os_str())),
            std::path::Component::CurDir => {
                if roots.is_empty() {
                    roots.push(PathBuf::from("."));
                }
            }
            std::path::Component::ParentDir => segments.push("..".to_owned()),
            std::path::Component::Normal(name) => {
                segments.push(name.to_string_lossy().into_owned());
            }
        }
    }
    if roots.is_empty() {
        roots.push(base_dir.to_path_buf());
    }

    let mut current_paths = roots;
    for seg in segments {
        let mut next_paths = Vec::new();
        let has_wild = seg.contains('*') || seg.contains('?');
        for dir in current_paths {
            if !has_wild {
                let candidate = dir.join(&seg);
                if candidate.exists() {
                    next_paths.push(candidate);
                }
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut matched = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if wildcard_match(&seg, &name, false) {
                    matched.push(entry.path());
                }
            }
            matched.sort();
            next_paths.extend(matched);
        }
        current_paths = next_paths;
        if current_paths.len() > MAX_INCLUDE_FILES {
            return Err(SshConfigError::TooManyIncludes);
        }
    }
    current_paths.retain(|p| p.is_file());
    current_paths.sort();
    Ok(current_paths)
}

pub(crate) fn host_patterns_match(patterns: &[String], target: &str) -> bool {
    let mut matched = false;
    let mut saw_positive = false;
    for raw in patterns {
        if let Some(neg) = raw.strip_prefix('!') {
            if wildcard_match(neg, target, true) {
                return false;
            }
        } else {
            saw_positive = true;
            if wildcard_match(raw, target, true) {
                matched = true;
            }
        }
    }
    if saw_positive {
        matched
    } else {
        !patterns.is_empty()
    }
}

/// Linear-time wildcard matcher supporting `*` and `?` with zero backtracking DoS.
pub(crate) fn wildcard_match(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let pat: Vec<char> = if case_insensitive {
        pattern.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        pattern.chars().collect()
    };
    let txt: Vec<char> = if case_insensitive {
        text.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        text.chars().collect()
    };
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_after_star = 0usize;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = Some(pi);
            match_after_star = ti;
            pi += 1;
        } else if let Some(star_idx) = star {
            pi = star_idx + 1;
            match_after_star += 1;
            ti = match_after_star;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}
