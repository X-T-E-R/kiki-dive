//! Tier S pure-vision runtime hard guardrail (`vision_guard`).
//!
//! Enforces the runtime invariant from `skills/phone-control/SKILL.md` §2 and
//! `unified_dive_design_63a.md` §5.2:
//! - Strict anti-bot apps (Taobao, Xianyu, WeChat, Alipay, banking, plus any
//!   user-configured package patterns) NEVER trigger accessibility tree dumps,
//!   UIAutomator calls, or `ACTION_SET_TEXT`.
//! - Unknown or transitioning foreground states default to `vision_only = true`
//!   (never dump the tree first to find out what app is open).
//! - Risk walls (CAPTCHA / baxia / punish / forced login) stop with `0` retries.
//! - Exposes an atomic `a11y_requests_count` counter so tests can prove both
//!   positive (`com.android.settings` -> count > 0) and negative (Tier S -> count == 0)
//!   enforcement at the exact same observation point.

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::AndroidError;

/// Optional preset of strict anti-bot / high-sensitivity package patterns.
///
/// Not enabled by default (`VisionPolicy::default().tier_s_packages` is empty);
/// callers or user configs may opt into this preset or supply custom package patterns.
/// Patterns match exact package names or dot-delimited package prefixes (case-insensitive).
pub const DEFAULT_TIER_S_PACKAGES: &[&str] = &[
    // Taobao & Xianyu
    "com.taobao.taobao",
    "com.taobao.idlefish",
    "com.taobao.litetao",
    // WeChat, Alipay, Xiaohongshu & Meituan
    "com.tencent.mm",
    "com.eg.android.AlipayGphone",
    "com.xingin.xhs",
    "com.sankuai.meituan",
    // Major Chinese banking & payment apps
    "com.icbc",
    "com.chinamworld.main",
    "com.chinamworld.bocmbci",
    "com.cmbchina.pb",
    "com.bankcomm.Bankcomm",
    "com.android.bankabc",
    "com.pingan.paces.ccms",
    "com.unionpay",
];

/// Operating mode of the vision guardrail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionMode {
    /// Enforce pure vision whenever the foreground app is in `tier_s_packages`,
    /// or when foreground state is unknown or transitioning.
    #[default]
    AutoByForeground,
    /// Force pure vision unconditionally (zero accessibility tree calls allowed).
    VisionOnly,
    /// Standard mode: allows explicit accessibility tree calls when `allow_a11y_tree = true`
    /// and the foreground package is not in `tier_s_packages` (still fails closed if
    /// foreground is a Tier S app).
    Standard,
}

/// Known foreground state of the Android device before deciding whether an explicit
/// accessibility tree dump is permitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ForegroundState {
    /// Foreground package has not been verified; defaults to pure vision.
    #[default]
    Unknown,
    /// App launch / window transition is currently in progress; defaults to pure vision.
    Transitioning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_package: Option<String>,
    },
    /// Confirmed settled foreground package.
    Settled {
        package: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activity: Option<String>,
    },
}

impl ForegroundState {
    /// Helper for a confirmed settled foreground package.
    #[must_use]
    pub fn settled(package: impl Into<String>) -> Self {
        Self::Settled {
            package: package.into(),
            activity: None,
        }
    }

    /// Returns the package name if known.
    #[must_use]
    pub fn package(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Transitioning { target_package } => target_package.as_deref(),
            Self::Settled { package, .. } => Some(package.as_str()),
        }
    }
}

/// Configurable runtime policy for Tier S pure-vision enforcement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisionPolicy {
    pub mode: VisionMode,
    /// Configurable package names/prefixes treated as Tier S pure-vision only.
    pub tier_s_packages: Vec<String>,
    /// Whether explicit accessibility tree dumps are permitted on non-Tier-S apps.
    pub allow_a11y_tree: bool,
    /// Maximum retries on detected anti-bot risk walls (default `0`: zero retries).
    pub risk_wall_max_retries: u32,
}

impl Default for VisionPolicy {
    fn default() -> Self {
        Self {
            mode: VisionMode::AutoByForeground,
            tier_s_packages: Vec::new(),
            allow_a11y_tree: true,
            risk_wall_max_retries: 0,
        }
    }
}

impl VisionPolicy {
    /// Builds a strict pure-vision policy (`VisionMode::VisionOnly`, `allow_a11y_tree = false`)
    /// without injecting any hardcoded default package blocklist.
    #[must_use]
    pub fn strict_vision_only() -> Self {
        Self {
            mode: VisionMode::VisionOnly,
            tier_s_packages: Vec::new(),
            allow_a11y_tree: false,
            risk_wall_max_retries: 0,
        }
    }

    /// Returns `true` if `package` matches any configured Tier S package entry
    /// (exact match or dot-delimited prefix, case-insensitive).
    #[must_use]
    pub fn is_tier_s_package(&self, package: &str) -> bool {
        let pkg = package.trim().to_ascii_lowercase();
        if pkg.is_empty() {
            return false;
        }
        self.tier_s_packages.iter().any(|entry| {
            let pat = entry.trim().to_ascii_lowercase();
            if pat.is_empty() {
                return false;
            }
            pkg == pat
                || (pkg.starts_with(&pat)
                    && pkg.as_bytes().get(pat.len()).copied() == Some(b'.'))
        })
    }

    /// Determines whether `vision_only` is active for `foreground`.
    #[must_use]
    pub fn is_vision_only(&self, foreground: &ForegroundState) -> bool {
        if !self.allow_a11y_tree || matches!(self.mode, VisionMode::VisionOnly) {
            return true;
        }
        if self.tier_s_packages.is_empty() {
            return false;
        }
        match foreground {
            ForegroundState::Unknown | ForegroundState::Transitioning { .. } => true,
            ForegroundState::Settled { package, .. } => self.is_tier_s_package(package),
        }
    }
}

/// Risk wall categories that trigger immediate stop + human handoff with 0 retries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskWallKind {
    SliderCaptcha,
    BaxiaOrPunish,
    ForcedLoginWall,
    AbnormalEnvironment,
    Custom(String),
}

/// Deterministic decision returned when a risk wall is detected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskWallDecision {
    pub kind: RiskWallKind,
    pub allow_retry: bool,
    pub retries_remaining: u32,
    pub require_human_handoff: bool,
    pub cooldown_secs: u64,
    pub reason: String,
}

/// Runtime guardrail enforcing Tier S pure-vision boundaries and tracking
/// accessibility-tree invocation counts atomically.
#[derive(Debug)]
pub struct VisionGuard {
    policy: RwLock<VisionPolicy>,
    a11y_requests_count: AtomicU64,
    a11y_blocked_count: AtomicU64,
    risk_wall_stops_count: AtomicU64,
}

impl Default for VisionGuard {
    fn default() -> Self {
        Self::new(VisionPolicy::default())
    }
}

impl VisionGuard {
    /// Creates a new guardrail with `policy`.
    #[must_use]
    pub fn new(policy: VisionPolicy) -> Self {
        Self {
            policy: RwLock::new(policy),
            a11y_requests_count: AtomicU64::new(0),
            a11y_blocked_count: AtomicU64::new(0),
            risk_wall_stops_count: AtomicU64::new(0),
        }
    }

    /// Returns a snapshot of the active [`VisionPolicy`].
    #[must_use]
    pub fn policy(&self) -> VisionPolicy {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Updates the active [`VisionPolicy`] at runtime.
    pub fn set_policy(&self, policy: VisionPolicy) {
        *self.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Returns `true` when pure vision is enforced for `foreground`.
    #[must_use]
    pub fn is_vision_only(&self, foreground: &ForegroundState) -> bool {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_vision_only(foreground)
    }

    /// Checks whether an explicit accessibility tree / UIAutomator request may execute.
    ///
    /// When blocked, increments `a11y_blocked_count` and returns `Err(AndroidError::TierSBlocked)`
    /// without incrementing `a11y_requests_count`.
    pub fn check_a11y_allowed(&self, foreground: &ForegroundState) -> Result<(), AndroidError> {
        let policy = self.policy.read().unwrap_or_else(|e| e.into_inner());
        if !policy.allow_a11y_tree {
            self.a11y_blocked_count.fetch_add(1, Ordering::Relaxed);
            return Err(AndroidError::TierSBlocked {
                reason: "accessibility tree calls are disabled by VisionPolicy.allow_a11y_tree=false"
                    .to_owned(),
                foreground_package: foreground.package().map(str::to_owned),
            });
        }
        if matches!(policy.mode, VisionMode::VisionOnly) {
            self.a11y_blocked_count.fetch_add(1, Ordering::Relaxed);
            return Err(AndroidError::TierSBlocked {
                reason: "VisionPolicy.mode is VisionOnly; accessibility tree calls are forbidden"
                    .to_owned(),
                foreground_package: foreground.package().map(str::to_owned),
            });
        }
        if policy.tier_s_packages.is_empty() {
            return Ok(());
        }
        match foreground {
            ForegroundState::Unknown => {
                self.a11y_blocked_count.fetch_add(1, Ordering::Relaxed);
                Err(AndroidError::TierSBlocked {
                    reason: "foreground app is unknown; defaulting to pure vision (zero a11y tree)"
                        .to_owned(),
                    foreground_package: None,
                })
            }
            ForegroundState::Transitioning { target_package } => {
                self.a11y_blocked_count.fetch_add(1, Ordering::Relaxed);
                Err(AndroidError::TierSBlocked {
                    reason:
                        "foreground app is transitioning; defaulting to pure vision (zero a11y tree)"
                            .to_owned(),
                    foreground_package: target_package.clone(),
                })
            }
            ForegroundState::Settled { package, .. } => {
                if policy.is_tier_s_package(package) {
                    self.a11y_blocked_count.fetch_add(1, Ordering::Relaxed);
                    return Err(AndroidError::TierSBlocked {
                        reason: format!(
                            "foreground package '{package}' matches Tier S pure-vision policy"
                        ),
                        foreground_package: Some(package.clone()),
                    });
                }
                Ok(())
            }
        }
    }

    /// Records one real accessibility tree invocation right before dispatching to ADB/driver.
    pub fn record_a11y_request(&self) -> u64 {
        self.a11y_requests_count.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Number of accessibility tree requests actually dispatched past this guard.
    #[must_use]
    pub fn a11y_requests_count(&self) -> u64 {
        self.a11y_requests_count.load(Ordering::SeqCst)
    }

    /// Number of accessibility tree requests blocked by this guard.
    #[must_use]
    pub fn a11y_blocked_count(&self) -> u64 {
        self.a11y_blocked_count.load(Ordering::SeqCst)
    }

    /// Number of risk-wall stops triggered on this guard.
    #[must_use]
    pub fn risk_wall_stops_count(&self) -> u64 {
        self.risk_wall_stops_count.load(Ordering::SeqCst)
    }

    /// Evaluates a detected risk wall (`baxia`/`punish`/CAPTCHA/forced login) under policy.
    ///
    /// On Tier S / pure-vision contexts (`VisionMode::VisionOnly`, Tier S packages,
    /// unknown/transitioning foreground), retries are ALWAYS forced to `0` (`allow_retry = false`,
    /// `require_human_handoff = true`) regardless of `risk_wall_max_retries`.
    #[must_use]
    pub fn handle_risk_wall_for(
        &self,
        foreground: &ForegroundState,
        kind: RiskWallKind,
        attempts_so_far: u32,
    ) -> RiskWallDecision {
        let policy = self.policy.read().unwrap_or_else(|e| e.into_inner());
        let tier_s_enforced = policy.is_vision_only(foreground);
        let effective_max_retries = if tier_s_enforced {
            0
        } else {
            policy.risk_wall_max_retries
        };
        let allow_retry = !tier_s_enforced && attempts_so_far < effective_max_retries;
        if !allow_retry {
            self.risk_wall_stops_count.fetch_add(1, Ordering::SeqCst);
        }
        RiskWallDecision {
            reason: if allow_retry {
                format!("risk wall {kind:?} within configured retry budget")
            } else if tier_s_enforced {
                format!(
                    "Tier S pure-vision invariant enforces 0 retries on risk wall {kind:?}; stop immediately and hand off to user"
                )
            } else {
                format!(
                    "risk wall {kind:?} reached retry limit ({effective_max_retries}); stop immediately and hand off to user"
                )
            },
            kind,
            allow_retry,
            retries_remaining: effective_max_retries.saturating_sub(attempts_so_far),
            require_human_handoff: !allow_retry,
            cooldown_secs: 0,
        }
    }

    /// Evaluates a detected risk wall when no settled non-Tier-S foreground is known
    /// (fails closed to Tier S zero-retry stop + handoff).
    #[must_use]
    pub fn handle_risk_wall(&self, kind: RiskWallKind, attempts_so_far: u32) -> RiskWallDecision {
        self.handle_risk_wall_for(&ForegroundState::Unknown, kind, attempts_so_far)
    }
}
