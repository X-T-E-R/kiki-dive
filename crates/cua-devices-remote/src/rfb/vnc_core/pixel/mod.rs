//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/pixel/mod.rs` and `crates/remote-pixel/src/{format,convert}.rs`.

pub mod convert;
pub mod format;
pub mod framebuffer;

pub use convert::{
    convert_to_rgba, convert_to_rgba_mapped, pixel_to_rgba, raw_pixel_value, scale_channel,
    value_to_rgba, ColourMap,
};
pub use format::PixelFormat;
pub use framebuffer::Framebuffer;
