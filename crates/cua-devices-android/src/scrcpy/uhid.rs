//! Virtual UHID touchscreen protocol over scrcpy v4 control channel (`CREATE=12`,
//! `INPUT=13`, `DESTROY=14`).
//!
//! Aligns byte-for-byte with:
//! - scrcpy v4.0 `ControlMessageReader` (big-endian outer headers: CREATE=12, INPUT=13, DESTROY=14)
//! - `deskflow-bridge/src/bridge.c:263-273,554-574` (8-byte single-finger Digitizer baseline,
//!   device ID 4, Report ID 1, X/Y 0..=32767)
//! - Project 14-byte extended candidate descriptor adding Digitizers `Tip Pressure (0x30)`
//!   (`0..=1023`), `Width (0x48)` and `Height (0x49)` (`0..=32767`), mutually exclusive with 8 B.

use serde::{Deserialize, Serialize};

use crate::error::AndroidError;
use crate::scrcpy::protocol::ControlMsgType;

/// Outer scrcpy UHID device ID for virtual touchscreen (`deskflow-bridge` `OTG_HID_ID_TOUCH = 4`).
pub const UHID_TOUCH_DEVICE_ID: u16 = 4;
/// Inner HID Report ID inside the 8 B / 14 B touchscreen report (`0x01`).
pub const UHID_TOUCH_REPORT_ID: u8 = 1;
/// Maximum logical X / Y / Width / Height value in HID touchscreen reports (`0x7FFF`).
pub const UHID_ABSOLUTE_MAX: u16 = 32_767;
/// Maximum logical Tip Pressure value in 14 B extended touchscreen reports (`0..=1023`).
pub const UHID_PRESSURE_MAX: u16 = 1_023;
/// Own virtual device name (never spoofing physical `fts` or `synaptics`).
pub const UHID_TOUCH_DEVICE_NAME: &str = "KikiDive UHID touch";
/// Product ID distinguishing virtual touch device from mouse/keyboard (`deskflow-bridge` uses 2).
pub const UHID_TOUCH_VENDOR_ID: u16 = 0x0000;
pub const UHID_TOUCH_PRODUCT_ID: u16 = 0x0002;
/// Maximum UHID device name length allowed by scrcpy `ControlMessageReader::parseString(1)`.
pub const MAX_UHID_NAME_BYTES: usize = 127;
/// Maximum HID report descriptor length allowed by scrcpy `UhidManager`.
pub const MAX_UHID_DESC_BYTES: usize = 4_096;

/// Verbatim 8-byte baseline single-contact HID touchscreen descriptor
/// (`deskflow-bridge/src/bridge.c:263-273`).
///
/// Report layout (8 bytes):
/// `[report_id=1, tip_switch(1b)+pad(7b), contact_id(u8), x(le16), y(le16), contact_count(u8)]`
pub const UHID_TOUCH_REPORT_DESC_8B: &[u8] = &[
    0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x85, 0x01, // Usage Page (Digitizers), Touch Screen, App, Report ID 1
    0x09, 0x22, 0xA1, 0x02, // Usage (Finger), Collection (Logical)
    0x09, 0x42, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, // Tip Switch (1b)
    0x75, 0x07, 0x95, 0x01, 0x81, 0x03, // 7b Constant padding
    0x09, 0x51, 0x15, 0x00, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, // Contact ID (8b)
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x7F, // Generic Desktop X, Y (0..32767)
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0xC0, // 16b x 2, End Finger
    0x05, 0x0D, 0x09, 0x54, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, // Digitizers Contact Count (8b, 0..1)
    0x95, 0x01, 0x81, 0x02, 0xC0, // Input, End Application
];

/// Extended 14-byte single-contact HID touchscreen descriptor adding Digitizers
/// `Tip Pressure (0x30)` (`0..=1023`), `Width (0x48)` and `Height (0x49)` (`0..=32767`).
///
/// Report layout (14 bytes):
/// `[0]=1, [1]=tip, [2]=contact_id, [3..5]=x_le16, [5..7]=y_le16,
///  [7..9]=pressure_le16, [9..11]=width_le16, [11..13]=height_le16, [13]=contact_count`
pub const UHID_TOUCH_REPORT_DESC_14B: &[u8] = &[
    0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x85, 0x01, // Usage Page (Digitizers), Touch Screen, App, Report ID 1
    0x09, 0x22, 0xA1, 0x02, // Usage (Finger), Collection (Logical)
    0x09, 0x42, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, // Tip Switch (1b)
    0x75, 0x07, 0x95, 0x01, 0x81, 0x03, // 7b Constant padding
    0x09, 0x51, 0x15, 0x00, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, // Contact ID (8b)
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x7F, // Generic Desktop X, Y (0..32767)
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // 16b x 2
    0x05, 0x0D, // Explicitly switch back to Usage Page (Digitizers)
    0x09, 0x30, 0x15, 0x00, 0x26, 0xFF, 0x03, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, // Tip Pressure (0..1023, 16b)
    0x09, 0x48, 0x09, 0x49, 0x15, 0x00, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // Width & Height (0..32767, 16b x 2)
    0xC0, // End Finger
    0x05, 0x0D, 0x09, 0x54, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, // Digitizers Contact Count (8b, 0..1)
    0x95, 0x01, 0x81, 0x02, 0xC0, // Input, End Application
];

/// Mutually exclusive UHID touchscreen descriptor version registered on a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UhidDescriptorVersion {
    /// 8-byte Deskflow baseline (X/Y + tip + contact ID + count).
    #[default]
    Baseline8B,
    /// 14-byte extended candidate (adds Tip Pressure 0x30, Width 0x48, Height 0x49).
    Extended14B,
}

impl UhidDescriptorVersion {
    #[must_use]
    pub const fn report_descriptor(self) -> &'static [u8] {
        match self {
            Self::Baseline8B => UHID_TOUCH_REPORT_DESC_8B,
            Self::Extended14B => UHID_TOUCH_REPORT_DESC_14B,
        }
    }

    #[must_use]
    pub const fn report_len(self) -> usize {
        match self {
            Self::Baseline8B => 8,
            Self::Extended14B => 14,
        }
    }
}

/// Live registration state of the virtual UHID touchscreen on one scrcpy session.
///
/// `Mapped` ONLY means the kernel/server registered the device; it NEVER fabricates
/// receiver-side [`UhidTestedAxes`] verification.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UhidState {
    #[default]
    Absent,
    Creating {
        descriptor: UhidDescriptorVersion,
    },
    Mapped {
        descriptor: UhidDescriptorVersion,
        device_id: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kernel_node: Option<String>,
        display_id: u32,
    },
    Failed {
        reason: String,
    },
}

/// Receiver-verified axis capabilities recorded from real M6 probe readback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UhidTestedAxes {
    pub xy: bool,
    pub pressure: bool,
    pub touch_major: bool,
    pub touch_minor: bool,
    pub max_contacts: u8,
}

/// Persisted/session-scoped capability evidence for UHID auto-promotion on one device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UhidTouchCapability {
    pub device_key: String,
    pub android_build: String,
    pub server_sha256: String,
    pub descriptor_version: UhidDescriptorVersion,
    pub display_id: u32,
    pub supported_rotations: Vec<u16>,
    /// `None` until actually verified on the target device via receiver readback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested: Option<UhidTestedAxes>,
}

impl UhidTouchCapability {
    /// Returns `true` ONLY when real receiver testing confirmed `xy == true` for this
    /// exact device identity, Android build, non-empty server SHA-256, display ID,
    /// non-empty supported rotation set, and required contact count.
    #[must_use]
    pub fn can_auto_promote(
        &self,
        device_key: &str,
        android_build: &str,
        server_sha256: &str,
        display_id: u32,
        rotation_deg: u16,
        required_contacts: u8,
    ) -> bool {
        let Some(tested) = self.tested else {
            return false;
        };
        if !tested.xy || required_contacts == 0 || required_contacts > tested.max_contacts {
            return false;
        }
        let dk = device_key.trim();
        let build = android_build.trim();
        let sha = server_sha256.trim();
        if dk.is_empty() || self.device_key.trim().is_empty() || self.device_key.trim() != dk {
            return false;
        }
        if build.is_empty()
            || self.android_build.trim().is_empty()
            || self.android_build.trim() != build
        {
            return false;
        }
        if sha.is_empty()
            || self.server_sha256.trim().is_empty()
            || !self.server_sha256.trim().eq_ignore_ascii_case(sha)
        {
            return false;
        }
        if self.display_id != display_id {
            return false;
        }
        if self.supported_rotations.is_empty() || !self.supported_rotations.contains(&rotation_deg)
        {
            return false;
        }
        if self.descriptor_version == UhidDescriptorVersion::Extended14B
            && !(tested.pressure || tested.touch_major || tested.touch_minor)
        {
            return false;
        }
        true
    }
}

/// Maps one pixel coordinate along `[0, extent)` into HID `[0, UHID_ABSOLUTE_MAX]`.
/// Single-pixel edges (`extent <= 1`) map deterministically to `0`.
#[must_use]
pub fn logical_to_uhid_axis(value: i32, extent: u32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    let clamped = value.clamp(0, (extent - 1) as i32) as u64;
    let denom = (extent - 1) as u64;
    ((clamped * u64::from(UHID_ABSOLUTE_MAX) + denom / 2) / denom)
        .min(u64::from(UHID_ABSOLUTE_MAX)) as u16
}

/// Maps a logical screen point `(x, y)` on `(logical_width, logical_height)` with display
/// rotation `rotation_deg` (`0`, `90`, `180`, `270`) into natural-orientation HID coordinates
/// `(tx, ty)` in `0..=32767` (`deskflow-bridge/src/bridge.c:558-566`).
#[must_use]
pub fn map_logical_to_uhid_natural(
    x: i32,
    y: i32,
    logical_width: u32,
    logical_height: u32,
    rotation_deg: u16,
) -> (u16, u16) {
    let sx = logical_to_uhid_axis(x, logical_width);
    let sy = logical_to_uhid_axis(y, logical_height);
    match rotation_deg % 360 {
        90 => (UHID_ABSOLUTE_MAX.saturating_sub(sy), sx),
        180 => (
            UHID_ABSOLUTE_MAX.saturating_sub(sx),
            UHID_ABSOLUTE_MAX.saturating_sub(sy),
        ),
        270 => (sy, UHID_ABSOLUTE_MAX.saturating_sub(sx)),
        _ => (sx, sy),
    }
}

/// Converts a normalized Q16 pressure (`0..=65535`) to UHID 14 B pressure (`0..=1023`).
#[must_use]
pub const fn q16_to_uhid_pressure(pressure_q16: u16) -> u16 {
    if pressure_q16 == 0 {
        return 0;
    }
    let scaled = ((pressure_q16 as u32) * (UHID_PRESSURE_MAX as u32) + 32_767) / 65_535;
    if scaled == 0 {
        1
    } else if scaled > UHID_PRESSURE_MAX as u32 {
        UHID_PRESSURE_MAX
    } else {
        scaled as u16
    }
}

/// Encodes one 8-byte baseline single-finger HID touchscreen report.
///
/// Layout: `[1, tip_down, contact_id, x_le[0], x_le[1], y_le[0], y_le[1], count]`
#[must_use]
pub fn encode_uhid_touch_report_8b(
    tip_down: bool,
    contact_id: u8,
    x_abs: u16,
    y_abs: u16,
) -> [u8; 8] {
    let x = x_abs.min(UHID_ABSOLUTE_MAX).to_le_bytes();
    let y = y_abs.min(UHID_ABSOLUTE_MAX).to_le_bytes();
    let tip = u8::from(tip_down);
    [
        UHID_TOUCH_REPORT_ID,
        tip,
        contact_id & 0x7F,
        x[0],
        x[1],
        y[0],
        y[1],
        tip,
    ]
}

/// Encodes one 14-byte extended single-finger HID touchscreen report.
///
/// Layout:
/// `[0]=1, [1]=tip, [2]=contact_id, [3..5]=x_le16, [5..7]=y_le16,
///  [7..9]=pressure_le16(0..=1023), [9..11]=width_le16(0..=32767),
///  [11..13]=height_le16(0..=32767), [13]=contact_count`
#[must_use]
pub fn encode_uhid_touch_report_14b(
    tip_down: bool,
    contact_id: u8,
    x_abs: u16,
    y_abs: u16,
    pressure: u16,
    width: u16,
    height: u16,
) -> [u8; 14] {
    let x = x_abs.min(UHID_ABSOLUTE_MAX).to_le_bytes();
    let y = y_abs.min(UHID_ABSOLUTE_MAX).to_le_bytes();
    let tip = u8::from(tip_down);
    let p = if tip_down {
        // Keep active contact pressure >= 1 so MultiTouchInputMapper never treats it as hover.
        pressure.clamp(1, UHID_PRESSURE_MAX).to_le_bytes()
    } else {
        0u16.to_le_bytes()
    };
    let w = if tip_down {
        width.min(UHID_ABSOLUTE_MAX).to_le_bytes()
    } else {
        0u16.to_le_bytes()
    };
    let h = if tip_down {
        height.min(UHID_ABSOLUTE_MAX).to_le_bytes()
    } else {
        0u16.to_le_bytes()
    };
    [
        UHID_TOUCH_REPORT_ID,
        tip,
        contact_id & 0x7F,
        x[0],
        x[1],
        y[0],
        y[1],
        p[0],
        p[1],
        w[0],
        w[1],
        h[0],
        h[1],
        tip,
    ]
}

/// Encodes scrcpy v4 `UHID_CREATE` (type `12`, big-endian outer header).
///
/// Wire format (`ControlMessageReader.java:152-159`):
/// `[12, id:be16, vendor_id:be16, product_id:be16, name_len:u8, name_utf8, desc_len:be16, desc]`
pub fn encode_uhid_create(
    id: u16,
    vendor_id: u16,
    product_id: u16,
    name: &str,
    report_desc: &[u8],
) -> Result<Vec<u8>, AndroidError> {
    let name_bytes = name.as_bytes();
    if name_bytes.len() > MAX_UHID_NAME_BYTES {
        return Err(AndroidError::InvalidArguments(format!(
            "UHID device name length {} exceeds max {MAX_UHID_NAME_BYTES}",
            name_bytes.len()
        )));
    }
    if report_desc.is_empty() || report_desc.len() > MAX_UHID_DESC_BYTES {
        return Err(AndroidError::InvalidArguments(format!(
            "UHID report descriptor length {} must be in 1..={MAX_UHID_DESC_BYTES}",
            report_desc.len()
        )));
    }
    let mut pkt = Vec::with_capacity(10 + name_bytes.len() + report_desc.len());
    pkt.push(ControlMsgType::UhidCreate as u8);
    pkt.extend_from_slice(&id.to_be_bytes());
    pkt.extend_from_slice(&vendor_id.to_be_bytes());
    pkt.extend_from_slice(&product_id.to_be_bytes());
    pkt.push(name_bytes.len() as u8);
    pkt.extend_from_slice(name_bytes);
    pkt.extend_from_slice(&(report_desc.len() as u16).to_be_bytes());
    pkt.extend_from_slice(report_desc);
    Ok(pkt)
}

/// Encodes scrcpy v4 `UHID_INPUT` (type `13`, big-endian outer header).
///
/// Wire format (`ControlMessageReader.java:161-165`):
/// `[13, id:be16, len:be16, report_bytes]`
pub fn encode_uhid_input(id: u16, report: &[u8]) -> Result<Vec<u8>, AndroidError> {
    if report.is_empty() || report.len() > MAX_UHID_DESC_BYTES {
        return Err(AndroidError::InvalidArguments(format!(
            "UHID input report length {} must be in 1..={MAX_UHID_DESC_BYTES}",
            report.len()
        )));
    }
    let mut pkt = Vec::with_capacity(5 + report.len());
    pkt.push(ControlMsgType::UhidInput as u8);
    pkt.extend_from_slice(&id.to_be_bytes());
    pkt.extend_from_slice(&(report.len() as u16).to_be_bytes());
    pkt.extend_from_slice(report);
    Ok(pkt)
}

/// Encodes scrcpy v4 `UHID_DESTROY` (type `14`, big-endian outer header).
///
/// Wire format (`ControlMessageReader.java:167-170`): `[14, id:be16]`
#[must_use]
pub fn encode_uhid_destroy(id: u16) -> [u8; 3] {
    let bytes = id.to_be_bytes();
    [ControlMsgType::UhidDestroy as u8, bytes[0], bytes[1]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uhid_8b_baseline_packet_matches_deskflow_wire_layout() {
        let create = encode_uhid_create(
            UHID_TOUCH_DEVICE_ID,
            UHID_TOUCH_VENDOR_ID,
            UHID_TOUCH_PRODUCT_ID,
            UHID_TOUCH_DEVICE_NAME,
            UHID_TOUCH_REPORT_DESC_8B,
        )
        .expect("encode create");
        assert_eq!(create[0], 12);
        assert_eq!(u16::from_be_bytes([create[1], create[2]]), 4);
        assert_eq!(u16::from_be_bytes([create[3], create[4]]), 0);
        assert_eq!(u16::from_be_bytes([create[5], create[6]]), 2);
        let name_len = create[7] as usize;
        assert_eq!(&create[8..8 + name_len], UHID_TOUCH_DEVICE_NAME.as_bytes());
        let desc_len = u16::from_be_bytes([create[8 + name_len], create[9 + name_len]]) as usize;
        assert_eq!(desc_len, UHID_TOUCH_REPORT_DESC_8B.len());
        assert_eq!(&create[10 + name_len..], UHID_TOUCH_REPORT_DESC_8B);

        let report_down = encode_uhid_touch_report_8b(true, 0, 16_384, 24_576);
        assert_eq!(report_down.len(), 8);
        assert_eq!(report_down[0], 1);
        assert_eq!(report_down[1], 1);
        assert_eq!(report_down[2], 0);
        assert_eq!(u16::from_le_bytes([report_down[3], report_down[4]]), 16_384);
        assert_eq!(u16::from_le_bytes([report_down[5], report_down[6]]), 24_576);
        assert_eq!(report_down[7], 1);

        let input_pkt = encode_uhid_input(UHID_TOUCH_DEVICE_ID, &report_down).expect("input");
        assert_eq!(input_pkt[0], 13);
        assert_eq!(u16::from_be_bytes([input_pkt[1], input_pkt[2]]), 4);
        assert_eq!(u16::from_be_bytes([input_pkt[3], input_pkt[4]]), 8);
        assert_eq!(&input_pkt[5..], &report_down);

        let report_up = encode_uhid_touch_report_8b(false, 0, 16_384, 24_576);
        assert_eq!(report_up[1], 0);
        assert_eq!(report_up[7], 0);

        let destroy = encode_uhid_destroy(UHID_TOUCH_DEVICE_ID);
        assert_eq!(destroy, [14, 0, 4]);
    }

    #[test]
    fn uhid_14b_extended_packet_encodes_pressure_width_height_and_clears_on_up() {
        let down = encode_uhid_touch_report_14b(true, 0, 10_000, 20_000, 512, 256, 384);
        assert_eq!(down.len(), 14);
        assert_eq!(down[0], 1);
        assert_eq!(down[1], 1);
        assert_eq!(down[2], 0);
        assert_eq!(u16::from_le_bytes([down[3], down[4]]), 10_000);
        assert_eq!(u16::from_le_bytes([down[5], down[6]]), 20_000);
        assert_eq!(u16::from_le_bytes([down[7], down[8]]), 512);
        assert_eq!(u16::from_le_bytes([down[9], down[10]]), 256);
        assert_eq!(u16::from_le_bytes([down[11], down[12]]), 384);
        assert_eq!(down[13], 1);

        let up = encode_uhid_touch_report_14b(false, 0, 10_000, 20_000, 512, 256, 384);
        assert_eq!(up[1], 0);
        assert_eq!(u16::from_le_bytes([up[7], up[8]]), 0);
        assert_eq!(u16::from_le_bytes([up[9], up[10]]), 0);
        assert_eq!(u16::from_le_bytes([up[11], up[12]]), 0);
        assert_eq!(up[13], 0);
    }

    #[test]
    fn rotation_inverse_mapping_covers_all_four_quadrants() {
        // Point near top-left (10% x, 20% y)
        let (x0, y0) = map_logical_to_uhid_natural(108, 480, 1080, 2400, 0);
        let (x90, y90) = map_logical_to_uhid_natural(108, 480, 1080, 2400, 90);
        let (x180, y180) = map_logical_to_uhid_natural(108, 480, 1080, 2400, 180);
        let (x270, y270) = map_logical_to_uhid_natural(108, 480, 1080, 2400, 270);
        assert_eq!((x90, y90), (UHID_ABSOLUTE_MAX - y0, x0));
        assert_eq!((x180, y180), (UHID_ABSOLUTE_MAX - x0, UHID_ABSOLUTE_MAX - y0));
        assert_eq!((x270, y270), (y0, UHID_ABSOLUTE_MAX - x0));
        // Single-pixel edge never panics or divides by zero.
        assert_eq!(map_logical_to_uhid_natural(0, 0, 1, 1, 90), (UHID_ABSOLUTE_MAX, 0));
    }

    #[test]
    fn capability_never_auto_promotes_without_receiver_tested_xy() {
        let mut cap = UhidTouchCapability {
            device_key: "phone:ca03b197".to_owned(),
            android_build: "AP3A".to_owned(),
            server_sha256: "84924bd5".to_owned(),
            descriptor_version: UhidDescriptorVersion::Baseline8B,
            display_id: 0,
            supported_rotations: vec![0, 90, 180, 270],
            tested: None,
        };
        assert!(!cap.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 1));
        cap.tested = Some(UhidTestedAxes {
            xy: true,
            pressure: false,
            touch_major: false,
            touch_minor: false,
            max_contacts: 1,
        });
        assert!(cap.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 1));
        assert!(!cap.can_auto_promote("phone:other", "AP3A", "84924bd5", 0, 0, 1)); // wrong device
        assert!(!cap.can_auto_promote("phone:ca03b197", "UP1A", "84924bd5", 0, 0, 1)); // wrong build
        assert!(!cap.can_auto_promote("phone:ca03b197", "AP3A", "", 0, 0, 1)); // empty server sha
        assert!(!cap.can_auto_promote("phone:ca03b197", "AP3A", "deadbeef", 0, 0, 1)); // wrong server sha
        assert!(!cap.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 2, 0, 1)); // wrong display_id
        assert!(!cap.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 2)); // exceeds max_contacts

        // Empty supported_rotations must never be treated as wildcard pass.
        let mut empty_rot = cap.clone();
        empty_rot.supported_rotations.clear();
        assert!(!empty_rot.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 1));

        // Empty recorded server_sha256 must never pass.
        let mut empty_sha = cap.clone();
        empty_sha.server_sha256.clear();
        assert!(!empty_sha.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 1));

        // Extended14B without any tested extended axis (pressure/major/minor) must not auto-promote.
        let mut ext_untested = cap.clone();
        ext_untested.descriptor_version = UhidDescriptorVersion::Extended14B;
        assert!(!ext_untested.can_auto_promote("phone:ca03b197", "AP3A", "84924bd5", 0, 0, 1));
    }
}
