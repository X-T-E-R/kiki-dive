//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/security/` (VncAuth only; VeNCrypt/Tight/Apple removed).

pub mod vnc_auth;

/// RFB security type numbers (RFC 6143 §7.1.2).
pub mod security_type {
    pub const INVALID: u8 = 0;
    pub const NONE: u8 = 1;
    pub const VNC_AUTH: u8 = 2;
}
