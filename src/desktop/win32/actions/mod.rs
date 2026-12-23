//! Windows directed delivery operations: ordered delivery chain, native edit
//! replacement, semantic value write, dual-corroborated window click, and the
//! clipboard guard.
//!
//! UIA is never initialised here: the root crate owns no UI Automation
//! instance. UI Automation access enters through the `UiaValueBackend` and
//! `UiaClickBackend` traits in [`value_write`] and [`window_click`], which the
//! single-UIA bridge in `cua_a11y::win32_uia_bridge::Win32UiaBridge` backs
//! (wired by the crate owner once the root manifest depends on `cua-a11y`).

pub mod chain;
pub mod clipboard;
pub mod delivery_chain;
pub mod edit_replace;
pub mod value_write;
pub mod window_click;

use serde::{Deserialize, Serialize};
use serde_json::json;

use self::delivery_chain::{ActionError, ActionErrorCode};

/// Stable error code reported when an approval bound to an original UI element
/// is rejected after the element was destroyed and re-landed on a replacement.
pub const APPROVAL_INVALIDATED_CODE: &str = "approval_invalidated_on_replacement";

/// Neutral element target addressed by the action backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiaTarget {
    /// Top-level (or host) window the element belongs to.
    pub window_hwnd: isize,
    /// Owning process id of the element.
    pub pid: u32,
    /// Provider element handle (`xa11y_core::ElementData::handle`).
    pub handle: u64,
}

/// Whether a resolved target landed on the original element or on a
/// capture-proof replacement after the original was destroyed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetLanding {
    Original,
    Replacement,
}

/// A target that has cleared the mandatory replacement-approval gate and may be
/// handed to production directed-delivery entrypoints (`Win32Desktop::deliver_directed_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorizedTarget {
    target: UiaTarget,
    landing: TargetLanding,
}

impl AuthorizedTarget {
    /// Authorizes `target` for delivery, enforcing that a saved approval for
    /// the original element never carries over to a [`TargetLanding::Replacement`].
    pub fn authorize(
        target: UiaTarget,
        landing: TargetLanding,
        saved_approval: Option<&str>,
    ) -> Result<Self, ActionError> {
        if landing == TargetLanding::Replacement && saved_approval.is_some() {
            return Err(ActionError::new(
                ActionErrorCode::PermissionDenied,
                "approval invalidated on replacement: the original element was destroyed and the \
                 saved approval does not carry over to its replacement",
            )
            .with_suggestion("Obtain a fresh approval for the rebuilt element before writing")
            .with_details(json!({
                "code": APPROVAL_INVALIDATED_CODE,
                "landing": "replacement",
                "window_hwnd": target.window_hwnd,
                "pid": target.pid,
                "handle": target.handle,
            }))
            .not_delivered());
        }
        Ok(Self { target, landing })
    }

    pub const fn target(&self) -> &UiaTarget {
        &self.target
    }

    pub const fn landing(&self) -> TargetLanding {
        self.landing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::win32::actions::delivery_chain::DeliveryDisposition;

    #[test]
    fn authorized_target_blocks_saved_approval_on_replacement_and_allows_original() {
        let raw = UiaTarget {
            window_hwnd: 0x100,
            pid: 42,
            handle: 7,
        };
        let original = AuthorizedTarget::authorize(raw, TargetLanding::Original, Some("consent-v1"))
            .expect("original landing honors saved approval");
        assert_eq!(original.target(), &raw);
        assert_eq!(original.landing(), TargetLanding::Original);

        let err = AuthorizedTarget::authorize(raw, TargetLanding::Replacement, Some("consent-v1"))
            .expect_err("replacement landing must invalidate saved approval");
        assert_eq!(err.code, ActionErrorCode::PermissionDenied);
        assert_eq!(err.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(err.details["code"], json!(APPROVAL_INVALIDATED_CODE));

        let fresh = AuthorizedTarget::authorize(raw, TargetLanding::Replacement, None)
            .expect("replacement without stale saved approval is allowed after fresh decision");
        assert_eq!(fresh.landing(), TargetLanding::Replacement);
    }
}
