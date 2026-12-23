//! The cryptography of TLS connections.

use std::sync::Once;

/// Settles on one, before a WebSocket is opened. rustls chooses by itself only
/// where a single one is compiled in, and panics otherwise: the desktop app has
/// two, one of them by way of the MCP client. HTTP clients bring their own choice.
pub(crate) fn choose_cryptography() {
    static CHOSEN: Once = Once::new();
    CHOSEN.call_once(|| {
        // Someone else's earlier choice is as good.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
