//! Official Vibe42 (`v42`) CLI discovery, persistent NDJSON `desktop control`, and Annex B H.264 `desktop stream`.
//!
//! Reuses the official `v42` CLI as the only remote desktop transport (no Node
//! runtime, no legacy Workbench lease store). Key invariants:
//! - binary kind is classified by extension AND header magic so shell/Node
//!   wrappers are never misreported as native executables;
//! - a single [`V42GlobalOptions`] context derives CLI argv, canonical target
//!   key, input domain, and discovery records together;
//! - computers are keyed strictly by `(namespace, computer_id)` and never
//!   merged by display label;
//! - `desktop control` only serializes allowlisted ops/fields, waits for the
//!   startup `status` event, correlates requests by monotonic `id`, surfaces
//!   external human locks (`409` / `human_controlling`) without clearing them,
//!   classifies post-write EOF/bye/disconnect/timeout as `UnknownDelivery`,
//!   redacts unlock secrets across calls, and `disconnect()` closes only the
//!   local process/stdio;
//! - `desktop stream` uses Annex B H.264 natively and never requires `ffmpeg`.

pub mod cli;
pub mod control;
pub mod stream;

pub use cli::{
    DEFAULT_V42_COMMAND_TIMEOUT_MS, V42_DISCOVERY_TARGET_ID, V42BinaryKind, V42CliInfo,
    V42CliProbe, V42CommandOutput, V42ComputerCatalog, V42ComputerRecord, V42GlobalOptions,
    V42HelpCapabilities, V42Namespace, build_global_args, build_list_computers_args,
    build_program_and_args, build_resources_args, candidate_v42_paths, discover_v42_binary,
    list_computers, list_computers_with_runner, parse_computer_list_json,
    parse_computer_list_json_with_context, parse_help_outputs, parse_version_output,
    probe_v42_cli,
};
pub use control::{
    ALLOWED_CONTROL_OPS, DEFAULT_CONTROL_COMMAND_TIMEOUT_MS, DEFAULT_CONTROL_OPEN_TIMEOUT_MS,
    V42ControlConfig, V42ControlSession, allowed_control_fields, build_control_args,
    is_allowed_control_op, sanitize_control_op,
};
pub use stream::{
    ANNEX_B_START_CODE, AnnexBParser, V42AccessUnit, V42BinaryFrame, V42DesktopStream,
    V42StreamCaptureRect, V42StreamConfig, V42StreamStatus, V42StreamWindow, V42_PACKET_H264,
    V42_PACKET_JPEG, V42_STREAM_MAGIC_0, V42_STREAM_MAGIC_1, apply_stream_stderr_event,
    build_stream_args, derive_avc_codec_from_sps, is_idr_nal, is_pps_nal, is_sps_nal, nal_unit_type,
    pack_v42_binary_frame, split_annex_b_nal_units, unpack_v42_binary_frame,
};
