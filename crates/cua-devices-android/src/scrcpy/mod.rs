//! Bidirectional scrcpy v4 video + control module.

pub mod assets;
#[cfg(feature = "openh264-decode")]
pub mod decoder;
pub mod protocol;
pub mod session;
pub mod uhid;
