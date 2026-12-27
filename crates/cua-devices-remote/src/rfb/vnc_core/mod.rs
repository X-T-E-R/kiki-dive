//! Ported from DeskVNC (https://github.com/psmux/DeskVNC) `crates/vnc-core/src/`
//! (UI/transport-agnostic protocol core) and `crates/remote-pixel/src/` (pixel helpers).
//!
//! Source-level port of the UI/transport-agnostic protocol modules in
//! `crates/vnc-core/src/` and the zero-dependency pixel helpers from
//! `crates/remote-pixel/src/`:
//!
//! - `proto`: version/handshake/messages/pseudo-encodings
//! - `security::vnc_auth`: RFC 6143 VncAuth DES challenge/response
//! - `encodings`: Raw, CopyRect, persistent-stream Zlib + `DecoderState`
//! - `pixel`: `remote-pixel` format conversion + RGBA framebuffer
//! - `input`: X11 keysym / XT set-1 scancode tables and wire encoders
//! - `clipboard`: legacy Latin-1 + Extended Clipboard framing/bounded inflate
//!
//! Trimmed of DeskVNC's UI, Apple Screen Sharing, H.264/Tight/JPEG, quality
//! presets, `vnc-transport`/`remote-core` and `tracing` coupling so it stays
//! inside the `rfb` Cargo feature dependency set.
#![forbid(unsafe_code)]

pub mod clipboard;
pub mod encodings;
pub mod error;
pub mod input;
pub mod pixel;
pub mod proto;
pub mod security;
pub mod types;

pub use error::{Result, VncError};
pub use types::*;
