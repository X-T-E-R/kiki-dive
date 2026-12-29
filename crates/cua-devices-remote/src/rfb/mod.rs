//! Pure-Rust RFB 3.8 client driver.
//!
//! Supports direct TCP, OpenSSH `-W` tunnels, and Proxmox VE `qm vncproxy`
//! bridges, with Raw/Zlib/CopyRect/DesktopSize decoding, ExtendedClipboard,
//! QEMU Extended Key Event, Fence, ContinuousUpdates, and explicit action
//! delivery classification.

pub mod client;
pub mod passwords;
pub mod scancode;
pub mod session;
pub mod transport;
pub mod vnc_core;

pub use passwords::RoutePasswordStore;
pub use client::{
    CLIENT_ENCODINGS, DirtyRect, DirtyRectFrameOptions, DirtyRectPacket, DirtyRectRef, DirtyRegion,
    Framebuffer, FramebufferDeltaView, FramebufferMeta, MAX_CLIPBOARD_BYTES, PixelFormat, RfbAction, RfbActionBatch,
    RfbBatchResult, RfbClient, RfbClientOptions, RfbScreen, RfbStepResult, RfbSupports, RfbTiming,
    SharedFramebuffer, apply_dirty_rect_packet, copy_rect_overlaps, extract_rgba_subrect,
    merge_dirty_regions, pack_dirty_rect_frame, pack_dirty_rect_frame_borrowed,
    unpack_dirty_rect_frame, vnc_auth_response, vnc_des_key,
};
pub use scancode::{
    ALL_MODIFIER_KEYS, AsciiRfbKey, RfbKey, SHIFT_LEFT_KEY, ascii_char_to_rfb_key,
    is_ascii_only_text, keysyms, normalize_rfb_key_chord,
    resolve_key_token,
};
pub use session::{
    PveGuestCapabilities, RfbSessionConfig, RfbSessionInfo, RfbSessionManager, RfbStream,
};
pub use transport::{
    ChildKillHandle, ChildStdioStream, ParsedPveTarget, ParsedVncTarget, assert_valid_pve_vmid,
    assert_valid_ssh_host, assert_valid_vnc_host, assert_valid_vnc_port, build_pve_vncproxy_ssh_args,
    build_ssh_bridge_args, build_vnc_ssh_tunnel_args, extract_pve_ticket, is_pve_target_id,
    is_valid_rfb_banner, is_vnc_target_id, open_direct_tcp, open_pve_vncproxy_bridge,
    open_pve_vncproxy_bridge_with_bin, open_ssh_vnc_tunnel, open_ssh_vnc_tunnel_with_bin,
    parse_pve_target_id, parse_vnc_target_id, redact_bridge_diagnostic,
};
