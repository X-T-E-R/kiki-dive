//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/proto/` (version, handshake, messages, pseudo).

pub mod handshake;
pub mod messages;
pub mod pseudo;
pub mod version;

pub use handshake::{read_server_init, write_client_init, ServerInit};
pub use messages::{CutTextPayload, Screen};
pub use pseudo::{is_pseudo, PseudoRect};
pub use version::{negotiate, parse_server_banner, NegotiatedVersion, ProtocolVersion};
