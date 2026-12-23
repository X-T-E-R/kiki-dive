//! Credential-free CPR Skydive WebRTC worker binary.
//!
//! Reads length-prefixed packets from stdin (JSON control messages, raw
//! RGB24/I420 video frames, repeat-frame markers, and PCM16 audio) and emits
//! one JSON event per line on stdout. The parent process owns CPR credentials,
//! signaling HTTP, and command execution; this binary owns only the WebRTC
//! peer connection and OpenH264/Opus codecs.

fn main() {
    if let Err(err) = cua_brain::skydive::transport::native_worker::run_worker_process() {
        eprintln!("cua-skydive-rtc fatal: {err}");
        std::process::exit(1);
    }
}
