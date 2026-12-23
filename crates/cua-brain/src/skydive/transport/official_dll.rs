//! Official Windows `SkydiveRTC.dll` RFD transport loaded with `libloading`.
//!
//! The DLL owns the WebRTC peer connection, DTLS/SCTP stack, and RTP senders.
//! This module mirrors OpenDive's verified FFI surface: 12 exported functions,
//! 48 kHz mono 16-bit PCM audio gated at 960..=9600 samples (20–200 ms in
//! 20 ms multiples), and H.264 Annex-B access units split into SPS/PPS headers
//! plus slice bodies.

#![allow(clippy::missing_safety_doc)]

use std::path::PathBuf;
#[cfg(windows)]
use std::sync::{Mutex, MutexGuard};

use super::{
    RtcTrackSelection, RtcTransportConfig, SkydiveRtcTransport, TransportError, TransportEvent,
    TransportFuture, TransportStats, VideoPixelFormat,
};

#[cfg(not(windows))]
const DLL_UNSUPPORTED: &str = "SkydiveRTC.dll is Windows x64 only";
const OPUS_FRAME_SAMPLES: usize = 960;

#[cfg(windows)]
fn lock_or_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Returns `true` when `num_samples` is a valid `skydive_rtc_audio_v2` sample
/// count: a multiple of 960 samples (20 ms at 48 kHz) in 960..=9600.
#[must_use]
pub fn is_valid_audio_sample_count(num_samples: usize) -> bool {
    (OPUS_FRAME_SAMPLES..=(OPUS_FRAME_SAMPLES * 10)).contains(&num_samples)
        && num_samples % OPUS_FRAME_SAMPLES == 0
}

/// Splits an H.264 Annex-B access unit into SPS/PPS header bytes, slice body
/// bytes, and whether the access unit contains an IDR slice.
#[must_use]
pub fn split_annexb_au(au: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut index = 0usize;
    let len = au.len();
    while index + 2 < len {
        if index + 3 < len
            && au[index] == 0
            && au[index + 1] == 0
            && au[index + 2] == 0
            && au[index + 3] == 1
        {
            starts.push((index, 4));
            index += 4;
        } else if au[index] == 0 && au[index + 1] == 0 && au[index + 2] == 1 {
            starts.push((index, 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    let mut hdr = Vec::new();
    let mut body = Vec::new();
    let mut is_idr = false;
    for (position, &(start, prefix_len)) in starts.iter().enumerate() {
        let end = starts
            .get(position + 1)
            .map_or(len, |next| next.0);
        if start + prefix_len >= end {
            continue;
        }
        match au[start + prefix_len] & 0x1f {
            7 | 8 => hdr.extend_from_slice(&au[start..end]),
            5 => {
                is_idr = true;
                body.extend_from_slice(&au[start..end]);
            }
            1 => body.extend_from_slice(&au[start..end]),
            _ => {}
        }
    }
    if !is_idr {
        hdr.clear();
    }
    (hdr, body, is_idr)
}

/// Discovers the directory containing `SkydiveRTC.dll`.
///
/// Search order: `SKYDIVE_RTC_DIR`, sibling of the current executable, the
/// official `OpenAI.Codex` Appx package location via PowerShell, then
/// `C:\Program Files\WindowsApps\OpenAI.Codex_*`.
#[cfg(not(windows))]
pub fn discover_dll_dir() -> Result<PathBuf, TransportError> {
    Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
}

/// Discovers the directory containing `SkydiveRTC.dll` on Windows.
#[cfg(windows)]
pub fn discover_dll_dir() -> Result<PathBuf, TransportError> {
    let dll_name = "SkydiveRTC.dll";
    if let Ok(dir) = std::env::var("SKYDIVE_RTC_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.join(dll_name).is_file() {
                return Ok(path);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join(dll_name).is_file() {
                return Ok(dir.to_path_buf());
            }
        }
    }
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if let Ok(output) = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-AppxPackage OpenAI.Codex | Sort-Object Version -Descending | Select-Object -First 1).InstallLocation",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let location = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !location.is_empty() {
                let candidate = std::path::Path::new(&location)
                    .join("app")
                    .join("resources")
                    .join("skydive");
                if candidate.join(dll_name).is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    let root = std::path::Path::new(r"C:\Program Files\WindowsApps");
    let mut best: Option<PathBuf> = None;
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with("OpenAI.Codex_") {
                continue;
            }
            let candidate = entry.path().join("app").join("resources").join("skydive");
            if !candidate.join(dll_name).is_file() {
                continue;
            }
            if best.as_ref().is_none_or(|current| candidate > *current) {
                best = Some(candidate);
            }
        }
    }
    if let Some(path) = best {
        return Ok(path);
    }
    Err(TransportError::DllNotFound(
        "SkydiveRTC.dll not found. Install the OpenAI Codex desktop app or set SKYDIVE_RTC_DIR."
            .into(),
    ))
}

#[cfg(windows)]
mod win {
    use std::ffi::{c_char, c_void, CString};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use libloading::{Library, Symbol};
    use tokio::sync::mpsc;

    use super::super::native_worker::{H264FrameEncoder, NativeRtcConfig};
    use super::{
        TransportError, TransportEvent, TransportStats, VideoPixelFormat, discover_dll_dir,
        is_valid_audio_sample_count, lock_or_poison, split_annexb_au,
    };

    pub type Cb1 = unsafe extern "C" fn(*mut c_void, bool);
    pub type Cb2 = unsafe extern "C" fn(*mut c_void);
    pub type Cb3 = unsafe extern "C" fn(*mut c_void, *const u8, usize);
    pub type Cb4 = unsafe extern "C" fn(*mut c_void);
    pub type Cb5 = unsafe extern "C" fn(*mut c_void, bool);
    pub type StatCb = unsafe extern "C" fn(*mut c_void, *const u8);

    type FnGenCert = unsafe extern "C" fn(*mut u8, usize, *mut u8, usize) -> bool;
    type FnCreateV5 = unsafe extern "C" fn(
        i32,
        *const c_char,
        Cb1,
        Cb2,
        Cb3,
        Cb4,
        Cb5,
        *mut c_void,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> *mut c_void;
    type FnOffer = unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> i32;
    type FnAnswer = unsafe extern "C" fn(*mut c_void, *const c_char) -> bool;
    type FnConfigureVideo = unsafe extern "C" fn(*mut c_void, i32, i32) -> bool;
    type FnVideo =
        unsafe extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize, i32, i32, bool);
    type FnSendV2 = unsafe extern "C" fn(*mut c_void, *const u8, usize, bool) -> bool;
    type FnTakeKeyframe = unsafe extern "C" fn(*mut c_void) -> bool;
    type FnAudioReady = unsafe extern "C" fn(*mut c_void) -> bool;
    type FnAudioV2 = unsafe extern "C" fn(*mut c_void, *const i16, usize) -> bool;
    type FnStatisticsV4 = unsafe extern "C" fn(*mut c_void, StatCb, *mut c_void);
    type FnDestroy = unsafe extern "C" fn(*mut c_void);

    pub struct RtcShared {
        gather_done: AtomicBool,
        dc_open: AtomicBool,
        pc_connected: AtomicBool,
        closed_flag: AtomicBool,
        stats: Mutex<TransportStats>,
        tx: mpsc::UnboundedSender<TransportEvent>,
    }

    impl RtcShared {
        fn emit(&self, event: TransportEvent) {
            let _ = self.tx.send(event);
        }
    }

    unsafe extern "C" fn on_cb1(ctx: *mut c_void, flag: bool) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: ctx is the live Arc<RtcShared> pointer registered with create_v5; the DLL
        // may only invoke callbacks while the handle is alive, before destroy releases it.
        let shared = unsafe { &*(ctx as *const RtcShared) };
        if flag {
            shared.dc_open.store(true, Ordering::SeqCst);
            shared.emit(TransportEvent::DataChannelOpen);
        } else {
            shared.gather_done.store(true, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn on_cb2(_ctx: *mut c_void) {}

    unsafe extern "C" fn on_cb3(ctx: *mut c_void, ptr: *const u8, len: usize) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: ctx is the live Arc<RtcShared> pointer registered with create_v5.
        let shared = unsafe { &*(ctx as *const RtcShared) };
        if ptr.is_null() || len == 0 {
            shared.closed_flag.store(true, Ordering::SeqCst);
            shared.emit(TransportEvent::DataChannelClosed);
            return;
        }
        // SAFETY: the DLL passes a readable buffer of `len` bytes valid for this callback.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let text = String::from_utf8_lossy(slice).into_owned();
        shared.emit(TransportEvent::DataMessage(text));
    }

    unsafe extern "C" fn on_cb4(_ctx: *mut c_void) {}

    unsafe extern "C" fn on_cb5(ctx: *mut c_void, connected: bool) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: ctx is the live Arc<RtcShared> pointer registered with create_v5.
        let shared = unsafe { &*(ctx as *const RtcShared) };
        shared.pc_connected.store(connected, Ordering::SeqCst);
        shared.emit(TransportEvent::IceState(
            if connected { "connected" } else { "disconnected" }.into(),
        ));
    }

    unsafe extern "C" fn on_stats(ctx: *mut c_void, ptr: *const u8) {
        if ctx.is_null() || ptr.is_null() {
            return;
        }
        // SAFETY: ctx is the live Arc<RtcShared> pointer registered with create_v5.
        let shared = unsafe { &*(ctx as *const RtcShared) };
        // SAFETY: skydive_rtc_statistics_v4 delivers a 0x90-byte statistics block.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, 0x90) };
        let u64_at = |index: usize| -> u64 {
            let offset = index * 8;
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&bytes[offset..offset + 8]);
            u64::from_le_bytes(raw)
        };
        let f64_at = |index: usize| -> f64 {
            let offset = index * 8;
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&bytes[offset..offset + 8]);
            f64::from_le_bytes(raw)
        };
        let snapshot = {
            let mut stats = lock_or_poison(&shared.stats);
            stats.bytes_sent = u64_at(1);
            stats.frames_sent = u64_at(5);
            stats.rtt_ms = f64_at(3);
            stats.packets_sent = u64_at(10);
            *stats
        };
        shared.emit(TransportEvent::Stats(snapshot));
    }

    fn load_symbol<'a, T>(
        lib: &'a Library,
        name: &[u8],
    ) -> Result<Symbol<'a, T>, TransportError> {
        // SAFETY: callers only request symbols whose C ABI matches the generic T. The
        // library stays loaded for the lifetime of the returned symbol.
        unsafe { lib.get::<T>(name) }.map_err(|err| {
            TransportError::Dll(format!(
                "missing SkydiveRTC export {}: {err}",
                String::from_utf8_lossy(name).trim_end_matches('\0')
            ))
        })
    }

    pub struct OfficialDllInner {
        _lib: Library,
        handle: *mut c_void,
        shared: Arc<RtcShared>,
        ctx_raw: *mut c_void,
        rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<TransportEvent>>>,
        fn_offer: FnOffer,
        fn_answer: FnAnswer,
        fn_configure_video: FnConfigureVideo,
        fn_video: FnVideo,
        fn_send_v2: FnSendV2,
        fn_take_keyframe: FnTakeKeyframe,
        fn_audio_ready: FnAudioReady,
        fn_audio_v2: FnAudioV2,
        fn_statistics_v4: FnStatisticsV4,
        fn_destroy: FnDestroy,
        call_lock: Mutex<()>,
        encoder: Mutex<H264FrameEncoder>,
        video_config: Mutex<Option<(u32, u32)>>,
        destroyed: AtomicBool,
    }

    // SAFETY: all mutable state is protected by mutexes or atomics; the raw DLL handle is
    // only dereferenced through the loaded function pointers while the library is alive.
    unsafe impl Send for OfficialDllInner {}
    // SAFETY: shared references only call DLL functions serialized by call_lock or atomics.
    unsafe impl Sync for OfficialDllInner {}

    impl OfficialDllInner {
        pub fn open(config: &super::RtcTransportConfig) -> Result<Self, TransportError> {
            let dir = discover_dll_dir()?;
            let dll_path: PathBuf = dir.join("SkydiveRTC.dll");
            // SAFETY: SkydiveRTC.dll is the vendor WebRTC engine loaded from the discovered
            // installation directory; the Library value is kept alive in the returned struct.
            let lib = unsafe { Library::new(&dll_path) }.map_err(|err| {
                TransportError::Dll(format!(
                    "failed loading {}: {err}",
                    dll_path.display()
                ))
            })?;
            let fn_gen_cert: FnGenCert =
                *load_symbol(&lib, b"skydive_rtc_generate_certificate\0")?;
            let fn_create_v5: FnCreateV5 = *load_symbol(&lib, b"skydive_rtc_create_v5\0")?;
            let fn_offer: FnOffer = *load_symbol(&lib, b"skydive_rtc_offer\0")?;
            let fn_answer: FnAnswer = *load_symbol(&lib, b"skydive_rtc_answer\0")?;
            let fn_configure_video: FnConfigureVideo =
                *load_symbol(&lib, b"skydive_rtc_configure_video\0")?;
            let fn_video: FnVideo = *load_symbol(&lib, b"skydive_rtc_video\0")?;
            let fn_send_v2: FnSendV2 = *load_symbol(&lib, b"skydive_rtc_send_v2\0")?;
            let fn_take_keyframe: FnTakeKeyframe =
                *load_symbol(&lib, b"skydive_rtc_take_keyframe_request\0")?;
            let fn_audio_ready: FnAudioReady = *load_symbol(&lib, b"skydive_rtc_audio_ready\0")?;
            let fn_audio_v2: FnAudioV2 = *load_symbol(&lib, b"skydive_rtc_audio_v2\0")?;
            let fn_statistics_v4: FnStatisticsV4 =
                *load_symbol(&lib, b"skydive_rtc_statistics_v4\0")?;
            let fn_destroy: FnDestroy = *load_symbol(&lib, b"skydive_rtc_destroy\0")?;

            let mut cert_buf = vec![0u8; 4096];
            let mut key_buf = vec![0u8; 4096];
            // SAFETY: both buffers are valid writable allocations of the passed lengths.
            let generated = unsafe {
                fn_gen_cert(
                    cert_buf.as_mut_ptr(),
                    cert_buf.len(),
                    key_buf.as_mut_ptr(),
                    key_buf.len(),
                )
            };
            if !generated {
                return Err(TransportError::Dll(
                    "skydive_rtc_generate_certificate failed".into(),
                ));
            }
            let cert_len = cert_buf
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| TransportError::Dll("certificate buffer not terminated".into()))?;
            let key_len = key_buf
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| TransportError::Dll("private key buffer not terminated".into()))?;
            if cert_len == 0 || key_len == 0 {
                return Err(TransportError::Dll(
                    "skydive_rtc_generate_certificate produced empty output".into(),
                ));
            }
            let cert_c = CString::new(&cert_buf[..cert_len])
                .map_err(|err| TransportError::Dll(format!("invalid certificate bytes: {err}")))?;
            let key_c = CString::new(&key_buf[..key_len])
                .map_err(|err| TransportError::Dll(format!("invalid private key bytes: {err}")))?;
            let empty_c = CString::new("")
                .map_err(|err| TransportError::Dll(format!("empty CString failed: {err}")))?;

            let (tx, rx) = mpsc::unbounded_channel::<TransportEvent>();
            let shared = Arc::new(RtcShared {
                gather_done: AtomicBool::new(false),
                dc_open: AtomicBool::new(false),
                pc_connected: AtomicBool::new(false),
                closed_flag: AtomicBool::new(false),
                stats: Mutex::new(TransportStats::default()),
                tx: tx.clone(),
            });
            let ctx_raw = Arc::into_raw(Arc::clone(&shared)) as *mut c_void;
            // SAFETY: the argument list and callback signatures match skydive_rtc_create_v5;
            // ctx_raw is the leaked extra Arc strong reference released in Drop.
            let handle = unsafe {
                fn_create_v5(
                    0,
                    empty_c.as_ptr(),
                    on_cb1,
                    on_cb2,
                    on_cb3,
                    on_cb4,
                    on_cb5,
                    ctx_raw,
                    cert_c.as_ptr(),
                    key_c.as_ptr(),
                    ptr::null(),
                )
            };
            if handle.is_null() {
                // SAFETY: ctx_raw was created with Arc::into_raw above and never handed off.
                unsafe { drop(Arc::from_raw(ctx_raw as *const RtcShared)) };
                return Err(TransportError::Dll("skydive_rtc_create_v5 returned null".into()));
            }
            let native = NativeRtcConfig::from_transport_config(config);
            let encoder = H264FrameEncoder::new(&native)?;
            Ok(Self {
                _lib: lib,
                handle,
                shared,
                ctx_raw,
                rx: tokio::sync::Mutex::new(Some(rx)),
                fn_offer,
                fn_answer,
                fn_configure_video,
                fn_video,
                fn_send_v2,
                fn_take_keyframe,
                fn_audio_ready,
                fn_audio_v2,
                fn_statistics_v4,
                fn_destroy,
                call_lock: Mutex::new(()),
                encoder: Mutex::new(encoder),
                video_config: Mutex::new(None),
                destroyed: AtomicBool::new(false),
            })
        }

        pub fn create_offer(&self) -> Result<String, TransportError> {
            let _guard = lock_or_poison(&self.call_lock);
            let mut buffer = vec![0u8; 65_536];
            // SAFETY: the handle is live, and the writable buffer spans buffer.len() bytes.
            let produced = unsafe { (self.fn_offer)(self.handle, buffer.as_mut_ptr(), buffer.len()) };
            if produced <= 0 {
                return Err(TransportError::Dll(
                    "skydive_rtc_offer failed to produce SDP".into(),
                ));
            }
            let produced = produced as usize;
            let end = buffer[..produced]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(produced);
            Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
        }

        pub fn set_answer(&self, sdp: &str) -> Result<(), TransportError> {
            let c_sdp = CString::new(sdp)
                .map_err(|err| TransportError::Dll(format!("invalid answer SDP: {err}")))?;
            let _guard = lock_or_poison(&self.call_lock);
            // SAFETY: the handle is live and c_sdp is a NUL-terminated C string.
            let accepted = unsafe { (self.fn_answer)(self.handle, c_sdp.as_ptr()) };
            if !accepted {
                return Err(TransportError::Dll(
                    "skydive_rtc_answer rejected remote SDP".into(),
                ));
            }
            Ok(())
        }

        pub fn send_event(&self, json: &str) -> Result<(), TransportError> {
            let bytes = json.as_bytes();
            let _guard = lock_or_poison(&self.call_lock);
            // SAFETY: the handle is live and bytes points to bytes.len() readable bytes.
            let sent = unsafe { (self.fn_send_v2)(self.handle, bytes.as_ptr(), bytes.len(), false) };
            if !sent {
                return Err(TransportError::DataChannel(
                    "skydive_rtc_send_v2 failed".into(),
                ));
            }
            Ok(())
        }

        pub fn push_video(
            &self,
            format: VideoPixelFormat,
            width: u32,
            height: u32,
            data: &[u8],
        ) -> Result<(), TransportError> {
            let expected = format.payload_len(width, height)?;
            if data.len() != expected {
                return Err(TransportError::Media(format!(
                    "raw frame payload size mismatch: got {}, expected {expected}",
                    data.len()
                )));
            }
            let encoded = {
                let mut encoder = lock_or_poison(&self.encoder);
                encoder.encode_frame(format, width, height, data)?
            };
            if encoded.is_empty() {
                return Ok(());
            }
            let (hdr, body, is_idr) = split_annexb_au(&encoded);
            if body.is_empty() {
                return Ok(());
            }
            let mut config = lock_or_poison(&self.video_config);
            if *config != Some((width, height)) {
                let _guard = lock_or_poison(&self.call_lock);
                // SAFETY: the handle is live; width and height are validated positive u32 values.
                let configured = unsafe {
                    (self.fn_configure_video)(self.handle, width as i32, height as i32)
                };
                if !configured {
                    return Err(TransportError::Dll(
                        "skydive_rtc_configure_video failed".into(),
                    ));
                }
                *config = Some((width, height));
            }
            drop(config);
            let _guard = lock_or_poison(&self.call_lock);
            // SAFETY: both slices are valid for their lengths; the handle is live.
            unsafe {
                (self.fn_video)(
                    self.handle,
                    hdr.as_ptr(),
                    hdr.len(),
                    body.as_ptr(),
                    body.len(),
                    width as i32,
                    height as i32,
                    is_idr,
                );
            }
            Ok(())
        }

        pub fn push_audio_pcm16(&self, samples: &[i16]) -> Result<(), TransportError> {
            if !is_valid_audio_sample_count(samples.len()) {
                return Err(TransportError::InvalidConfig(format!(
                    "audio sample count {} must be a multiple of 960 in 960..=9600",
                    samples.len()
                )));
            }
            let _guard = lock_or_poison(&self.call_lock);
            // SAFETY: the handle is live; audio_ready is a pure query.
            let _ready = unsafe { (self.fn_audio_ready)(self.handle) };
            // SAFETY: samples is valid for samples.len() i16 elements; the handle is live.
            let pushed = unsafe { (self.fn_audio_v2)(self.handle, samples.as_ptr(), samples.len()) };
            if !pushed {
                return Err(TransportError::DataChannel(
                    "skydive_rtc_audio_v2 rejected samples".into(),
                ));
            }
            Ok(())
        }

        pub fn request_keyframe(&self) {
            {
                let _guard = lock_or_poison(&self.call_lock);
                // SAFETY: the handle is live; take_keyframe_request only reads/clears a flag.
                let _dll_request = unsafe { (self.fn_take_keyframe)(self.handle) };
            }
            lock_or_poison(&self.encoder).request_keyframe();
        }

        pub fn stats(&self) -> TransportStats {
            {
                let _guard = lock_or_poison(&self.call_lock);
                if !self.destroyed.load(Ordering::SeqCst) && !self.handle.is_null() {
                    // SAFETY: the handle is live and ctx_raw is the Arc<RtcShared> pointer
                    // registered with create_v5; on_stats writes into its stats mutex.
                    unsafe {
                        (self.fn_statistics_v4)(self.handle, on_stats, self.ctx_raw);
                    }
                }
            }
            *lock_or_poison(&self.shared.stats)
        }

        pub async fn recv_event(&self) -> Option<TransportEvent> {
            let mut guard = self.rx.lock().await;
            let receiver = guard.as_mut()?;
            receiver.recv().await
        }

        pub fn close(&self) {
            if self.destroyed.swap(true, Ordering::SeqCst) {
                return;
            }
            let _guard = lock_or_poison(&self.call_lock);
            if !self.handle.is_null() {
                // SAFETY: handle was returned by create_v5 and is destroyed exactly once.
                unsafe { (self.fn_destroy)(self.handle) };
            }
        }
    }

    impl Drop for OfficialDllInner {
        fn drop(&mut self) {
            self.close();
            if !self.ctx_raw.is_null() {
                // SAFETY: ctx_raw is the extra Arc<RtcShared> strong reference created by
                // Arc::into_raw in open and never released elsewhere.
                unsafe { drop(Arc::from_raw(self.ctx_raw as *const RtcShared)) };
            }
        }
    }
}

/// Transport powered by the official Windows `SkydiveRTC.dll`.
pub struct OfficialDllTransport {
    #[cfg(windows)]
    inner: win::OfficialDllInner,
    #[cfg(not(windows))]
    _unsupported: (),
}

impl OfficialDllTransport {
    /// Loads the official DLL and creates a v5 RTC instance.
    pub fn open(config: &RtcTransportConfig) -> Result<Self, TransportError> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: win::OfficialDllInner::open(config)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = config;
            let _ = discover_dll_dir()?;
            Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
        }
    }
}

impl SkydiveRtcTransport for OfficialDllTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::OfficialDll
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.create_offer()
            }
            #[cfg(not(windows))]
            {
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.set_answer(&sdp)
            }
            #[cfg(not(windows))]
            {
                let _ = sdp;
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.send_event(&json)
            }
            #[cfg(not(windows))]
            {
                let _ = json;
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                Ok(self.inner.recv_event().await)
            }
            #[cfg(not(windows))]
            {
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn push_video_rgb_or_i420(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.push_video(format, width, height, &data)
            }
            #[cfg(not(windows))]
            {
                let _ = (format, width, height, data);
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.push_audio_pcm16(&samples)
            }
            #[cfg(not(windows))]
            {
                let _ = samples;
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.request_keyframe();
                Ok(())
            }
            #[cfg(not(windows))]
            {
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                Ok(self.inner.stats())
            }
            #[cfg(not(windows))]
            {
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(windows)]
            {
                self.inner.close();
                Ok(())
            }
            #[cfg(not(windows))]
            {
                Err(TransportError::UnsupportedPlatform(DLL_UNSUPPORTED.into()))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_sample_count_abi() {
        assert!(!is_valid_audio_sample_count(0));
        assert!(!is_valid_audio_sample_count(480));
        assert!(!is_valid_audio_sample_count(959));
        assert!(is_valid_audio_sample_count(960));
        assert!(is_valid_audio_sample_count(1920));
        assert!(is_valid_audio_sample_count(9600));
        assert!(!is_valid_audio_sample_count(10560));
    }

    #[test]
    fn annexb_split_separates_sps_pps_and_slices() {
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00]); // SPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]); // PPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR
        let (hdr, body, is_idr) = split_annexb_au(&au);
        assert!(is_idr);
        assert_eq!(hdr, vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0, 0, 0, 1, 0x68, 0xce]);
        assert_eq!(body, vec![0, 0, 0, 1, 0x65, 0x88, 0x84]);

        let mut p_au = Vec::new();
        p_au.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x01]); // non-IDR slice
        let (hdr, body, is_idr) = split_annexb_au(&p_au);
        assert!(!is_idr);
        assert!(hdr.is_empty());
        assert_eq!(body, p_au);
    }
}
