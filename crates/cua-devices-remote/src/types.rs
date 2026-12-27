//! Shared canonical types for `cua-devices-remote`.
//!
//! Reuses `cua_contract::{InputDomain, MouseButton, Rect}` directly rather than
//! duplicating mirror definitions.

use std::fmt;

use cua_contract::InputDomain;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::error::RemoteDriverError;

/// Memory-only secret wrapper that zeroes its buffer on drop and NEVER reveals
/// its contents in `Debug`, `Display`, or logs.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Stable canonical key for remote desktop targets (per `unified_dive_design_63a.md` §4.2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteTargetKey {
    /// Paired NetEase UU Remote device (`uu-device:<id>`).
    UuDevice { device_id: String },
    /// Unpaired / transient UU window alias (`uu:<hwnd>`).
    UuWindow { hwnd: isize },
    /// Proxmox VE QEMU VM (`pve:<ssh_host>:<vmid>`).
    PveVm { ssh_host: String, vmid: u64 },
    /// Direct or SSH-tunneled VNC endpoint.
    Vnc {
        host: String,
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh_host: Option<String>,
    },
    /// Vibe42 remote desktop keyed by `(namespace, computer_id)` — never by display label.
    V42Desktop {
        namespace: String,
        computer_id: String,
    },
}

impl RemoteTargetKey {
    /// External display/canonical string representation.
    ///
    /// For tunneled VNC targets, includes the SSH route qualifier when present
    /// so two tunnels to `localhost:5900` never collapse to the same key.
    #[must_use]
    pub fn canonical_id(&self) -> String {
        match self {
            Self::UuDevice { device_id } => format!("uu-device:{device_id}"),
            Self::UuWindow { hwnd } => format!("uu:{hwnd}"),
            Self::PveVm { ssh_host, vmid } => format!("pve:{ssh_host}:{vmid}"),
            Self::Vnc {
                host,
                port,
                ssh_host,
            } => {
                let formatted_host = if host.contains(':') && !host.starts_with('[') {
                    format!("[{host}]")
                } else {
                    host.clone()
                };
                match ssh_host.as_deref().filter(|s| !s.is_empty()) {
                    Some(via) => format!("vnc:{formatted_host}:{port}@ssh:{via}"),
                    None => format!("vnc:{formatted_host}:{port}"),
                }
            }
            Self::V42Desktop {
                namespace,
                computer_id,
            } => {
                if namespace.is_empty() {
                    format!("v42:{computer_id}:desktop")
                } else {
                    format!("v42:{namespace}/{computer_id}:desktop")
                }
            }
        }
    }

    /// Required input domains that MUST be claimed atomically before executing
    /// write actions on this target (per §7.1).
    ///
    /// UU foreground input ALWAYS requires BOTH `Remote(uu-device:<id>)` and
    /// `Local` (`local:desktop`) simultaneously because `SendInput` targets the
    /// shared local desktop focus. PVE, VNC, and V42 native transports only
    /// require their own remote domain.
    #[must_use]
    pub fn write_input_domains(&self) -> InputDomainRequirement {
        match self {
            Self::UuDevice { .. } | Self::UuWindow { .. } => InputDomainRequirement {
                domains: vec![
                    InputDomain::new(format!("remote:{}", self.canonical_id())),
                    InputDomain::local_desktop(),
                ],
                requires_local_desktop: true,
            },
            Self::PveVm { .. } | Self::Vnc { .. } | Self::V42Desktop { .. } => {
                InputDomainRequirement {
                    domains: vec![InputDomain::new(format!("remote:{}", self.canonical_id()))],
                    requires_local_desktop: false,
                }
            }
        }
    }
}

/// Input domains required for a mutating operation on a remote target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDomainRequirement {
    pub domains: Vec<InputDomain>,
    pub requires_local_desktop: bool,
}

/// Route-level identity for RFB/PVE transports and in-memory credential isolation.
///
/// Crucially includes `ssh_host` for tunneled VNC so `localhost:5900` via
/// `bastion-a` and `localhost:5900` via `bastion-b` are distinct routes and
/// never share sessions, framebuffers, or cached passwords.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum CanonicalRouteIdentity {
    DirectVnc {
        host: String,
        port: u16,
    },
    SshTunnelVnc {
        ssh_host: String,
        vnc_host: String,
        vnc_port: u16,
    },
    PveVncProxy {
        ssh_host: String,
        vmid: u64,
    },
}

impl CanonicalRouteIdentity {
    #[must_use]
    pub fn target_id(&self) -> String {
        match self {
            Self::DirectVnc { host, port } => {
                let h = format_host_for_id(host);
                format!("vnc:{h}:{port}")
            }
            Self::SshTunnelVnc {
                ssh_host,
                vnc_host,
                vnc_port,
            } => {
                let h = format_host_for_id(vnc_host);
                format!("vnc:{h}:{vnc_port}@ssh:{ssh_host}")
            }
            Self::PveVncProxy { ssh_host, vmid } => format!("pve:{ssh_host}:{vmid}"),
        }
    }

    /// Legacy short target ID (`vnc:<host>:<port>` without `@ssh:` suffix) for
    /// display/conflict detection only — NEVER used as a credential cache key.
    #[must_use]
    pub fn short_id(&self) -> String {
        match self {
            Self::DirectVnc { host, port } => format!("vnc:{}:{port}", format_host_for_id(host)),
            Self::SshTunnelVnc {
                vnc_host, vnc_port, ..
            } => format!("vnc:{}:{vnc_port}", format_host_for_id(vnc_host)),
            Self::PveVncProxy { ssh_host, vmid } => format!("pve:{ssh_host}:{vmid}"),
        }
    }

    /// Single canonical parser for RFB/PVE route target IDs (round-trips with
    /// [`Self::target_id`] and [`RemoteTargetKey::canonical_id`]).
    ///
    /// Supported forms:
    /// - `pve:<ssh_host>:<vmid>`
    /// - `vnc:<host>:<port>@ssh:<ssh_host>`
    /// - `vnc:[<ipv6>]:<port>@ssh:<ssh_host>`
    /// - `vnc:<host>:<port>` (or `vnc:<host>` defaulting to port 5900)
    /// - `vnc:[<ipv6>]:<port>`
    ///
    /// Any stray `@` qualifier that is not `@ssh:<valid_alias>` is rejected.
    pub fn parse_target_id(raw: &str) -> Result<Self, RemoteDriverError> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("pve:") {
            let (ssh_raw, vmid_raw) = rest.rsplit_once(':').ok_or_else(|| {
                RemoteDriverError::InvalidArguments(format!(
                    "invalid PVE target id '{trimmed}': expected pve:<ssh_host>:<vmid>"
                ))
            })?;
            let ssh_host = validate_ssh_host_alias(ssh_raw)?;
            let vmid: u64 = vmid_raw.parse().map_err(|_| {
                RemoteDriverError::InvalidArguments(format!(
                    "invalid PVE vmid '{vmid_raw}' in '{trimmed}'"
                ))
            })?;
            if vmid == 0 {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "invalid PVE vmid 0 in '{trimmed}'"
                )));
            }
            return Ok(Self::PveVncProxy { ssh_host, vmid });
        }

        if let Some(rest) = trimmed.strip_prefix("vnc:") {
            let (endpoint_part, ssh_host) = if let Some((ep, suffix)) = rest.split_once("@ssh:") {
                let alias = validate_ssh_host_alias(suffix)?;
                (ep, Some(alias))
            } else if let Some(ep) = rest.strip_suffix("@direct") {
                (ep, None)
            } else if rest.contains('@') {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "invalid VNC route qualifier in '{trimmed}': expected @ssh:<alias> or @direct"
                )));
            } else {
                (rest, None)
            };

            let (host, port) = parse_vnc_endpoint_host_port(endpoint_part, 5900)?;
            return Ok(match ssh_host {
                Some(ssh_host) => Self::SshTunnelVnc {
                    ssh_host,
                    vnc_host: host,
                    vnc_port: port,
                },
                None => Self::DirectVnc { host, port },
            });
        }

        Err(RemoteDriverError::InvalidArguments(format!(
            "unsupported RFB/PVE target id '{trimmed}': expected vnc:... or pve:..."
        )))
    }

    /// Resolves a caller-supplied target ID against a set of known routes.
    ///
    /// - Explicit route-qualified IDs (`pve:<ssh>:<vmid>`,
    ///   `vnc:<host>:<port>@ssh:<alias>`, or explicit `vnc:<host>:<port>@direct`)
    ///   resolve by exact canonical match.
    /// - Bare short VNC IDs (`vnc:<host>:<port>` without `@direct` or `@ssh:`)
    ///   resolve ONLY when unambiguous across ALL known routes sharing that
    ///   short ID (including a `DirectVnc` + `SshTunnelVnc` pair on the same
    ///   `host:port`). When multiple routes share the short ID, returns
    ///   `InvalidArguments` listing the disambiguated `@direct` / `@ssh:<alias>`
    ///   choices rather than silently selecting `DirectVnc` or the first entry.
    pub fn resolve_known<'a>(
        raw: &str,
        known: &'a [Self],
    ) -> Result<&'a Self, RemoteDriverError> {
        let trimmed = raw.trim();
        let explicit_direct = trimmed.starts_with("vnc:") && trimmed.ends_with("@direct");
        let parsed = Self::parse_target_id(trimmed)?;

        // Bare short VNC id (`vnc:<host>:<port>`, neither `@ssh:` nor `@direct`):
        // check ALL routes with the same short_id so DirectVnc + SshTunnelVnc
        // on the same host:port is ALWAYS flagged as ambiguous.
        if matches!(parsed, Self::DirectVnc { .. }) && !explicit_direct {
            let short = parsed.short_id();
            let matches: Vec<&Self> = known.iter().filter(|r| r.short_id() == short).collect();
            return match matches.as_slice() {
                [only] => Ok(*only),
                [] => Err(RemoteDriverError::NotFound(format!(
                    "no registered RFB/PVE route matching '{raw}'"
                ))),
                many => Err(RemoteDriverError::InvalidArguments(format!(
                    "ambiguous short VNC target id '{raw}' matches {} routes ({}); specify explicit @direct or @ssh:<alias> id",
                    many.len(),
                    many.iter()
                        .map(|r| match r {
                            Self::DirectVnc { .. } => format!("{}@direct", r.target_id()),
                            _ => r.target_id(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ))),
            };
        }

        let exact = parsed.target_id();
        if let Some(found) = known.iter().find(|r| r.target_id() == exact) {
            return Ok(found);
        }
        Err(RemoteDriverError::NotFound(format!(
            "no registered RFB/PVE route matching '{raw}'"
        )))
    }
}

/// Validates an SSH host alias or hostname (rejects empty, whitespace, leading `-`,
/// control characters, and shell metacharacters while permitting standard OpenSSH
/// aliases, IPv4, IPv6, and `user@host` only if not ambiguous with `@ssh:`).
pub fn validate_ssh_host_alias(raw: &str) -> Result<String, RemoteDriverError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "ssh_host must not be empty".to_owned(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "ssh_host '{trimmed}' cannot start with '-'"
        )));
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '@' | ';' | '|' | '&' | '$' | '`' | '<' | '>' | '\'' | '"' | '\\' | '/'
            )
    }) {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "invalid ssh_host '{trimmed}': disallowed characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validates a VNC host (hostname, IPv4, or bracketed/unbracketed IPv6) and
/// rejects control characters, whitespace, leading `-`, or embedded `@`.
pub fn validate_vnc_host(raw: &str) -> Result<String, RemoteDriverError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if stripped.is_empty() || stripped.len() > 253 {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "invalid VNC host '{trimmed}'"
        )));
    }
    if stripped.starts_with('-') {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "invalid VNC host '{trimmed}': cannot start with '-'"
        )));
    }
    if stripped.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '@' | '/' | '\\' | ';' | '|' | '&' | '$' | '`' | '\'' | '"')
    }) {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "invalid VNC host '{trimmed}': disallowed characters"
        )));
    }
    Ok(stripped.to_owned())
}

/// Parses `<host>:<port>`, `[<ipv6>]:<port>`, or `<host>` (with `default_port`),
/// rejecting port 0.
pub fn parse_vnc_endpoint_host_port(
    raw: &str,
    default_port: u16,
) -> Result<(String, u16), RemoteDriverError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "VNC endpoint host must not be empty".to_owned(),
        ));
    }
    let (host_part, port_part) = if let Some(after_open) = trimmed.strip_prefix('[') {
        let (inside, rest) = after_open.split_once(']').ok_or_else(|| {
            RemoteDriverError::InvalidArguments(format!(
                "unclosed IPv6 bracket in VNC endpoint '{trimmed}'"
            ))
        })?;
        if rest.is_empty() {
            (inside, None)
        } else if let Some(p) = rest.strip_prefix(':') {
            (inside, Some(p))
        } else {
            return Err(RemoteDriverError::InvalidArguments(format!(
                "unexpected trailing characters in VNC endpoint '{trimmed}'"
            )));
        }
    } else if let Some((h, p)) = trimmed.rsplit_once(':') {
        // Distinguish unbracketed IPv6 (multiple colons) from host:port.
        if h.contains(':') {
            (trimmed, None)
        } else {
            (h, Some(p))
        }
    } else {
        (trimmed, None)
    };

    let host = validate_vnc_host(host_part)?;
    let port = match port_part {
        Some(p) => {
            let parsed: u16 = p.parse().map_err(|_| {
                RemoteDriverError::InvalidArguments(format!(
                    "invalid VNC port '{p}' in '{trimmed}'"
                ))
            })?;
            if parsed == 0 {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "VNC port must be non-zero in '{trimmed}'"
                )));
            }
            parsed
        }
        None => {
            if default_port == 0 {
                return Err(RemoteDriverError::InvalidArguments(
                    "VNC default port must be non-zero".to_owned(),
                ));
            }
            default_port
        }
    };
    Ok((host, port))
}

fn format_host_for_id(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// Presence state separate from active connection phase (§4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPresence {
    Configured,
    Paired,
    Discovered,
    Online,
    Offline,
    Unknown,
}

/// Active transport/session lifecycle phase (§4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPhase {
    Detached,
    Connecting,
    Verifying,
    Ready,
    NeedsAuth,
    Stopped,
    Ambiguous,
    Degraded,
    Lost,
    Disconnecting,
}

/// Control ownership holder (§7.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlHolder {
    #[default]
    Free,
    Agent,
    Human,
}

/// Kind of active takeover/lock (§7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeoverKind {
    Soft,
    ManualLock,
    AgentPause,
    ExternalLock,
}

/// Structured takeover state replacing flat `takeoverActive` booleans (§7.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TakeoverState {
    pub holder: ControlHolder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TakeoverKind>,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// Explicit action delivery classification (§2.3, §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// Failed before any wire byte or OS input was dispatched; caller may safely
    /// retry or switch transport (after invalidating stale geometry).
    NotDispatched,
    /// Dispatched to the underlying transport without independent post-frame proof yet.
    Accepted,
    /// Dispatched and corroborated by post-action observation/evidence.
    ExecutedWithEvidence,
    /// Transport dropped or timed out AFTER at least one byte/event was sent.
    /// Replay MUST be suppressed.
    Unknown,
}
