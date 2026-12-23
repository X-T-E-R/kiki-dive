//! Global clipboard guard for authorised foreground paste paths.
//!
//! `CODING_STANDARDS.md §4.7`: `BackgroundStrict` never touches the user's
//! clipboard; an authorised path that borrows the clipboard verifies every
//! present format can be read as global memory and losslessly restored inside
//! the same clipboard ownership hold before calling `EmptyClipboard` (failing
//! closed if any format is non-HGLOBAL/unreadable or if the clipboard sequence
//! changed), marks the written content with
//! `ExcludeClipboardContentFromMonitorProcessing`,
//! `CanIncludeInClipboardHistory = 0` and `CanUploadToCloudClipboard = 0`, and
//! checks `GetClipboardSequenceNumber()` (including inside the restore hold) so
//! any fresh copy the user made is never overwritten.
//!
//! The Win32 clipboard entry points are declared here with `#[link]` because
//! the root crate's `windows-sys` feature set does not include
//! `Win32_System_DataExchange` / `Win32_System_Memory`.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, TranslateMessage, WM_QUIT,
};

use super::delivery_chain::{ActionError, ActionErrorCode, DeliveryDisposition, InteractionEffect, InteractionPolicy};

type Handle = *mut c_void;

const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_PALETTE: u32 = 9;
const CF_UNICODETEXT: u32 = 13;
const CF_ENHMETAFILE: u32 = 14;
const CF_OWNERDISPLAY: u32 = 0x0080;
const CF_DSPBITMAP: u32 = 0x0082;
const CF_DSPMETAFILEPICT: u32 = 0x0083;
const CF_DSPENHMETAFILE: u32 = 0x008E;

const GMEM_MOVEABLE: u32 = 0x0002;
const OPEN_ATTEMPTS: u32 = 10;
const OPEN_RETRY_MS: u64 = 5;
const OWNER_TIMEOUT: Duration = Duration::from_secs(5);

const EXCLUDE_FORMAT: &str = "ExcludeClipboardContentFromMonitorProcessing";
const HISTORY_FORMAT: &str = "CanIncludeInClipboardHistory";
const CLOUD_FORMAT: &str = "CanUploadToCloudClipboard";
const TX_TOKEN_FORMAT: &str = "RustCua.ClipboardTransactionToken";

static NEXT_TX_ID: AtomicU64 = AtomicU64::new(1);

fn next_tx_token() -> [u8; 16] {
    let mut token = [0u8; 16];
    let pid = u64::from(std::process::id());
    let id = NEXT_TX_ID.fetch_add(1, Ordering::Relaxed);
    token[..8].copy_from_slice(&pid.to_le_bytes());
    token[8..].copy_from_slice(&id.to_le_bytes());
    token
}

fn tx_token_format_id() -> Option<u32> {
    let id = register_format(TX_TOKEN_FORMAT);
    (id != 0).then_some(id)
}

/// Standard Win32 clipboard formats backed by GDI/owner handles rather than
/// lockable `HGLOBAL` buffers. They cannot be losslessly copied via
/// `GlobalLock`/`GlobalAlloc`.
const fn is_non_hglobal_standard_format(format: u32) -> bool {
    matches!(
        format,
        CF_BITMAP
            | CF_METAFILEPICT
            | CF_PALETTE
            | CF_ENHMETAFILE
            | CF_OWNERDISPLAY
            | CF_DSPBITMAP
            | CF_DSPMETAFILEPICT
            | CF_DSPENHMETAFILE
    )
}

#[link(name = "user32")]
unsafe extern "system" {
    #[link_name = "GetClipboardSequenceNumber"]
    fn get_clipboard_sequence_number() -> u32;
    #[link_name = "OpenClipboard"]
    fn open_clipboard(new_owner: Handle) -> i32;
    #[link_name = "CloseClipboard"]
    fn close_clipboard() -> i32;
    #[link_name = "EmptyClipboard"]
    fn empty_clipboard() -> i32;
    #[link_name = "RegisterClipboardFormatW"]
    fn register_clipboard_format_w(name: *const u16) -> u32;
    #[link_name = "SetClipboardData"]
    fn set_clipboard_data(format: u32, memory: Handle) -> Handle;
    #[link_name = "GetClipboardData"]
    fn get_clipboard_data(format: u32) -> Handle;
    #[link_name = "EnumClipboardFormats"]
    fn enum_clipboard_formats(format: u32) -> u32;
    #[link_name = "GetClipboardOwner"]
    fn get_clipboard_owner() -> Handle;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GlobalAlloc"]
    fn global_alloc(flags: u32, bytes: usize) -> Handle;
    #[link_name = "GlobalLock"]
    fn global_lock(memory: Handle) -> *mut c_void;
    #[link_name = "GlobalUnlock"]
    fn global_unlock(memory: Handle) -> i32;
    #[link_name = "GlobalSize"]
    fn global_size(memory: Handle) -> usize;
    #[link_name = "GlobalFree"]
    fn global_free(memory: Handle) -> Handle;
}

/// Registered ids of the three clipboard guard formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardFormatIds {
    /// `ExcludeClipboardContentFromMonitorProcessing`
    pub exclude: u32,
    /// `CanIncludeInClipboardHistory`
    pub history: u32,
    /// `CanUploadToCloudClipboard`
    pub cloud: u32,
}

/// The current clipboard sequence number; it changes on every clipboard write.
pub fn clipboard_sequence_number() -> u32 {
    // SAFETY: no arguments, no failure mode beyond returning 0.
    unsafe { get_clipboard_sequence_number() }
}

/// Registers `name` as a clipboard format, returning its id or 0 on failure.
fn register_format(name: &str) -> u32 {
    let wide = wide_null(name);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string alive for the call.
    unsafe { register_clipboard_format_w(wide.as_ptr()) }
}

/// Registers the three guard formats. `None` if any registration fails.
pub fn guard_format_ids() -> Option<GuardFormatIds> {
    let exclude = register_format(EXCLUDE_FORMAT);
    let history = register_format(HISTORY_FORMAT);
    let cloud = register_format(CLOUD_FORMAT);
    (exclude != 0 && history != 0 && cloud != 0).then_some(GuardFormatIds {
        exclude,
        history,
        cloud,
    })
}

/// Reads the bytes of one clipboard format, if present and backed by global
/// memory that can be locked.
pub fn read_clipboard_format(format: u32) -> Option<Vec<u8>> {
    let session = ClipboardSession::open_for_read().ok()?;
    let bytes = read_format_bytes(format);
    drop(session);
    bytes
}

/// Whether `format` is present on the clipboard.
pub fn clipboard_has_format(format: u32) -> bool {
    let Ok(session) = ClipboardSession::open_for_read() else {
        return false;
    };
    let mut found = false;
    let mut current = 0u32;
    loop {
        // SAFETY: EnumClipboardFormats enumerates the open clipboard; 0 ends.
        current = unsafe { enum_clipboard_formats(current) };
        if current == 0 {
            break;
        }
        if current == format {
            found = true;
            break;
        }
    }
    drop(session);
    found
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotFormat {
    format: u32,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
struct ClipboardSnapshot {
    sequence: u32,
    formats: Vec<SnapshotFormat>,
    unreadable_formats: Vec<u32>,
}

/// What happened when a guard tried to give the clipboard back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RestoreOutcome {
    /// The snapshot was written back because the clipboard had not changed
    /// since this guard wrote it.
    Restored { formats_restored: usize },
    /// The clipboard sequence number changed after this guard wrote it (the
    /// user copied something new): the snapshot was not restored.
    SkippedUserCopiedNewContent {
        expected_sequence: u32,
        current_sequence: u32,
    },
    /// This guard never mutated the clipboard.
    SkippedNeverWritten,
    /// Restoring failed; the clipboard may be partial.
    RestoreFailed { detail: String },
}

/// Internal OS abstraction allowing the guard transaction protocol to be unit
/// tested deterministically without touching the host desktop clipboard.
trait ClipboardOs {
    #[cfg(test)]
    fn sequence_number(&self) -> u32;
    fn guard_ids(&self) -> Option<GuardFormatIds>;
    fn tx_token_format_id(&self) -> Option<u32>;
    fn with_read_hold<T>(&self, f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>)
    -> Result<T, ActionError>;
    fn with_write_hold<T>(
        &self,
        f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>,
    ) -> Result<T, ActionError>;
}

trait ClipboardHold {
    fn sequence_number(&self) -> u32;
    fn enum_formats(&self) -> Vec<u32>;
    fn read_format_bytes(&self, format: u32) -> Option<Vec<u8>>;
    fn empty(&self) -> Result<(), ActionError>;
    fn set_format_bytes(&self, format: u32, bytes: &[u8]) -> Result<(), ActionError>;
    fn set_null_marker(&self, format: u32);
    fn owner_still_held(&self) -> bool;
}

#[derive(Clone, Copy, Debug, Default)]
struct Win32ClipboardOs;

struct Win32ClipboardHold {
    _session: ClipboardSession,
    expected_owner: Option<isize>,
}

impl ClipboardHold for Win32ClipboardHold {
    fn sequence_number(&self) -> u32 {
        clipboard_sequence_number()
    }

    fn enum_formats(&self) -> Vec<u32> {
        let mut formats = Vec::new();
        let mut current = 0u32;
        loop {
            // SAFETY: EnumClipboardFormats enumerates the open clipboard; 0 ends.
            current = unsafe { enum_clipboard_formats(current) };
            if current == 0 {
                break;
            }
            formats.push(current);
        }
        formats
    }

    fn read_format_bytes(&self, format: u32) -> Option<Vec<u8>> {
        read_format_bytes(format)
    }

    fn empty(&self) -> Result<(), ActionError> {
        // SAFETY: the clipboard is open on this thread through `_session`.
        if unsafe { empty_clipboard() } == 0 {
            // SAFETY: GetLastError reads the error of EmptyClipboard above.
            let last = unsafe { GetLastError() };
            return Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                format!("EmptyClipboard failed before any format was published (GetLastError={last})"),
            )
            .not_delivered());
        }
        Ok(())
    }

    fn set_format_bytes(&self, format: u32, bytes: &[u8]) -> Result<(), ActionError> {
        MoveableMemory::from_bytes(bytes)?.set_clipboard_data(format)
    }

    fn set_null_marker(&self, format: u32) {
        // Documented pattern: a NULL data handle marks the format present for
        // ExcludeClipboardContentFromMonitorProcessing.
        // SAFETY: the clipboard is open on this thread and `format` was
        // registered by the caller.
        unsafe {
            let _ = set_clipboard_data(format, null_mut());
        }
    }

    fn owner_still_held(&self) -> bool {
        let Some(owner) = self.expected_owner else {
            return true;
        };
        // SAFETY: GetClipboardOwner takes no arguments.
        unsafe { get_clipboard_owner() == owner as Handle }
    }
}

impl ClipboardOs for Win32ClipboardOs {
    #[cfg(test)]
    fn sequence_number(&self) -> u32 {
        clipboard_sequence_number()
    }

    fn guard_ids(&self) -> Option<GuardFormatIds> {
        guard_format_ids()
    }

    fn tx_token_format_id(&self) -> Option<u32> {
        tx_token_format_id()
    }

    fn with_read_hold<T>(
        &self,
        f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>,
    ) -> Result<T, ActionError> {
        let session = ClipboardSession::open_for_read()?;
        let hold = Win32ClipboardHold {
            _session: session,
            expected_owner: None,
        };
        f(&hold)
    }

    fn with_write_hold<T>(
        &self,
        f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>,
    ) -> Result<T, ActionError> {
        let owner = clipboard_owner_hwnd()?;
        let session = ClipboardSession::open_for_write(owner)?;
        let hold = Win32ClipboardHold {
            _session: session,
            expected_owner: Some(owner),
        };
        f(&hold)
    }
}

fn snapshot_on_hold(hold: &dyn ClipboardHold) -> ClipboardSnapshot {
    let sequence = hold.sequence_number();
    let mut formats = Vec::new();
    let mut unreadable_formats = Vec::new();
    for format in hold.enum_formats() {
        match hold.read_format_bytes(format) {
            Some(bytes) => formats.push(SnapshotFormat { format, bytes }),
            None => unreadable_formats.push(format),
        }
    }
    ClipboardSnapshot {
        sequence,
        formats,
        unreadable_formats,
    }
}

fn refuse_unreadable(unreadable: &[u32]) -> ActionError {
    ActionError::new(
        ActionErrorCode::ActionFailed,
        format!(
            "clipboard contains {} format(s) that cannot be losslessly restored; refusing to borrow",
            unreadable.len()
        ),
    )
    .with_suggestion(
        "Preserve the user's clipboard and use a semantic text write or ask the user to clear non-text clipboard items",
    )
    .with_details(json!({ "unreadable_formats": unreadable }))
    .not_delivered()
}

struct GuardCore<O: ClipboardOs> {
    os: O,
    policy: InteractionPolicy,
    snapshot: ClipboardSnapshot,
    mutated: bool,
    written_sequence: Option<u32>,
    written_tx_token: Option<(u32, [u8; 16])>,
    written_unicode_bytes: Option<Vec<u8>>,
    restored: bool,
}

impl<O: ClipboardOs> GuardCore<O> {
    fn begin(policy: InteractionPolicy, os: O) -> Result<Self, ActionError> {
        policy.require(InteractionEffect::GlobalClipboard, "clipboard guard")?;
        let snapshot = os.with_read_hold(|hold| Ok(snapshot_on_hold(hold)))?;
        if !snapshot.unreadable_formats.is_empty() {
            return Err(refuse_unreadable(&snapshot.unreadable_formats));
        }
        Ok(Self {
            os,
            policy,
            snapshot,
            mutated: false,
            written_sequence: None,
            written_tx_token: None,
            written_unicode_bytes: None,
            restored: false,
        })
    }

    fn write_unicode_text(&mut self, text: &str) -> Result<(), ActionError> {
        self.policy
            .require(InteractionEffect::GlobalClipboard, "writing the user's clipboard")?;
        if text.contains('\0') {
            return Err(ActionError::new(
                ActionErrorCode::InvalidArgs,
                "clipboard text cannot contain a NUL character",
            )
            .not_delivered());
        }
        let mut bytes = Vec::with_capacity((text.encode_utf16().count() + 1) * 2);
        for unit in text.encode_utf16().chain(Some(0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let ids = self.os.guard_ids().ok_or_else(|| {
            ActionError::new(
                ActionErrorCode::Backend,
                "RegisterClipboardFormatW failed for a clipboard guard format",
            )
            .not_delivered()
        })?;
        let tx_format_id = self.os.tx_token_format_id().ok_or_else(|| {
            ActionError::new(
                ActionErrorCode::Backend,
                "RegisterClipboardFormatW failed for the clipboard transaction token format",
            )
            .not_delivered()
        })?;
        let tx_token = next_tx_token();
        let expected_snapshot_seq = self.snapshot.sequence;
        let mut mutated_in_hold = false;
        let mut committed_seq_in_hold: Option<u32> = None;
        let write_result = self.os.with_write_hold(|hold| {
            // Re-verify sequence AND full format readability inside the same
            // clipboard ownership hold before calling EmptyClipboard, so an
            // external copy or an unrecoverable format is never wiped out.
            let current_seq = hold.sequence_number();
            if current_seq != expected_snapshot_seq {
                return Err(ActionError::new(
                    ActionErrorCode::ActionFailed,
                    "clipboard changed after snapshot was taken; refusing to overwrite new content",
                )
                .with_details(json!({
                    "snapshot_sequence": expected_snapshot_seq,
                    "current_sequence": current_seq,
                }))
                .not_delivered());
            }
            let live_snapshot = snapshot_on_hold(hold);
            if !live_snapshot.unreadable_formats.is_empty() {
                return Err(refuse_unreadable(&live_snapshot.unreadable_formats));
            }
            hold.empty()?;
            mutated_in_hold = true;
            hold.set_format_bytes(CF_UNICODETEXT, &bytes)?;
            let zero = 0u32.to_le_bytes();
            hold.set_format_bytes(ids.history, &zero)?;
            hold.set_format_bytes(ids.cloud, &zero)?;
            hold.set_null_marker(ids.exclude);
            // Publish an immutable per-transaction ownership token inside the
            // same write hold so `restore_inner` proves ownership atomically
            // even across `CloseClipboard`'s OS format-synthesis sequence bump.
            hold.set_format_bytes(tx_format_id, &tx_token)?;
            if !hold.owner_still_held() {
                return Err(ActionError::new(
                    ActionErrorCode::ActionFailed,
                    "clipboard ownership was lost before the write finished",
                )
                .delivered_unverified());
            }
            committed_seq_in_hold = Some(hold.sequence_number());
            Ok(())
        });
        if mutated_in_hold {
            self.mutated = true;
            self.written_sequence = committed_seq_in_hold;
            self.written_tx_token = Some((tx_format_id, tx_token));
            self.written_unicode_bytes = Some(bytes);
        }
        write_result.map_err(|error| {
            if mutated_in_hold && error.delivery == DeliveryDisposition::NotDelivered {
                error.delivered_unverified()
            } else {
                error
            }
        })
    }

    fn restore_inner(&mut self) -> RestoreOutcome {
        if self.restored {
            return RestoreOutcome::SkippedNeverWritten;
        }
        self.restored = true;
        if !self.mutated {
            return RestoreOutcome::SkippedNeverWritten;
        }
        let Some(expected_seq) = self.written_sequence else {
            return RestoreOutcome::RestoreFailed {
                detail: "post-write clipboard sequence was never recorded; refusing to overwrite the clipboard"
                    .to_string(),
            };
        };
        let Some((tx_format_id, expected_token)) = self.written_tx_token else {
            return RestoreOutcome::RestoreFailed {
                detail: "post-write clipboard transaction token was never recorded; refusing to overwrite".to_string(),
            };
        };
        let Some(expected_bytes) = self.written_unicode_bytes.as_deref() else {
            return RestoreOutcome::RestoreFailed {
                detail: "post-write clipboard payload fingerprint was never recorded; refusing to overwrite"
                    .to_string(),
            };
        };
        let mut skipped_by_race: Option<u32> = None;
        let result = self.os.with_write_hold(|hold| {
            let live = hold.sequence_number();
            // Atomically verify three ownership invariants under OpenClipboard
            // before calling EmptyClipboard():
            // 1. GetClipboardOwner() is still our owner HWND (no external EmptyClipboard).
            // 2. Our unique per-transaction token format still matches verbatim.
            // 3. CF_UNICODETEXT still matches the exact bytes this transaction wrote.
            let still_owned = hold.owner_still_held()
                && hold.read_format_bytes(tx_format_id).as_deref() == Some(expected_token.as_slice())
                && hold.read_format_bytes(CF_UNICODETEXT).as_deref() == Some(expected_bytes);
            if !still_owned {
                skipped_by_race = Some(live);
                return Ok(0usize);
            }
            hold.empty()?;
            let mut restored = 0usize;
            for saved in &self.snapshot.formats {
                hold.set_format_bytes(saved.format, &saved.bytes)?;
                restored += 1;
            }
            Ok(restored)
        });
        if let Some(live) = skipped_by_race {
            return RestoreOutcome::SkippedUserCopiedNewContent {
                expected_sequence: expected_seq,
                current_sequence: live,
            };
        }
        match result {
            Ok(formats_restored) => RestoreOutcome::Restored { formats_restored },
            Err(error) => RestoreOutcome::RestoreFailed { detail: error.message },
        }
    }
}

impl<O: ClipboardOs> Drop for GuardCore<O> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore_inner();
        }
    }
}

/// A clipboard write transaction bound to the interaction policy.
///
/// `begin` refuses under `BackgroundStrict` before touching the clipboard, and
/// fails closed whenever any pre-existing clipboard format cannot be read as
/// lockable `HGLOBAL` memory. `write_unicode_text` re-verifies the clipboard
/// sequence and full format readability inside the same clipboard hold before
/// calling `EmptyClipboard`, then publishes the text together with the three
/// guard formats and a per-transaction ownership token. `restore` (and `Drop`)
/// writes the snapshot back only when three ownership invariants all hold
/// inside the restore hold: `GetClipboardOwner()` is still this guard's owner
/// HWND, the per-transaction token format matches verbatim, and
/// `CF_UNICODETEXT` still matches the exact bytes this guard wrote.
pub struct ClipboardGuard {
    core: GuardCore<Win32ClipboardOs>,
}

impl ClipboardGuard {
    /// Starts a guarded clipboard transaction.
    ///
    /// Under `BackgroundStrict` (and fail-closed `Isolated`) this returns
    /// `PolicyDenied` before any Win32 clipboard call, including the snapshot.
    /// If any existing format is not losslessly restorable as `HGLOBAL`,
    /// returns `ActionFailed` (`NotDelivered`) without emptying the clipboard.
    pub fn begin(policy: InteractionPolicy) -> Result<Self, ActionError> {
        Ok(Self {
            core: GuardCore::begin(policy, Win32ClipboardOs)?,
        })
    }

    /// Atomically snapshots, validates full format restorability, and writes
    /// `text` + the three guard formats under the policy.
    pub fn borrow_unicode_text(policy: InteractionPolicy, text: &str) -> Result<Self, ActionError> {
        let mut guard = Self::begin(policy)?;
        guard.write_unicode_text(text)?;
        Ok(guard)
    }

    /// The policy this guard was opened under.
    pub fn policy(&self) -> InteractionPolicy {
        self.core.policy
    }

    /// How many readable formats the pre-write snapshot holds.
    pub fn snapshot_format_count(&self) -> usize {
        self.core.snapshot.formats.len()
    }

    /// How many pre-existing formats could not be read as global memory (always
    /// 0 on an admitted guard because unreadable formats fail closed).
    pub fn snapshot_unreadable_count(&self) -> usize {
        self.core.snapshot.unreadable_formats.len()
    }

    /// The clipboard sequence number recorded right after this guard's own
    /// write, before any later change.
    pub fn written_sequence(&self) -> Option<u32> {
        self.core.written_sequence
    }

    /// Replaces the clipboard with `text` (CF_UNICODETEXT) plus the three
    /// guard formats. Refuses NUL characters, sequence drift since `begin`, or
    /// any unreadable format inside the same clipboard hold before calling
    /// `EmptyClipboard`.
    pub fn write_unicode_text(&mut self, text: &str) -> Result<(), ActionError> {
        self.core.write_unicode_text(text)
    }

    /// Restores the snapshot if and only if the user has not changed the
    /// clipboard since this guard's write.
    pub fn restore(mut self) -> RestoreOutcome {
        self.core.restore_inner()
    }
}

fn read_format_bytes(format: u32) -> Option<Vec<u8>> {
    if is_non_hglobal_standard_format(format) {
        return None;
    }
    // SAFETY: the clipboard is open on this thread by the caller.
    let handle = unsafe { get_clipboard_data(format) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: `handle` was returned by GetClipboardData; GlobalSize reads its
    // allocation size and returns 0 for handles that are not global memory.
    let size = unsafe { global_size(handle) };
    if size == 0 {
        return None;
    }
    // SAFETY: GMEM_MOVEABLE clipboard data is locked for reading and unlocked
    // after the copy; `size` bounds the copy.
    let locked = unsafe { global_lock(handle) };
    if locked.is_null() {
        return None;
    }
    let mut bytes = vec![0u8; size];
    unsafe {
        std::ptr::copy_nonoverlapping(locked.cast::<u8>(), bytes.as_mut_ptr(), size);
        let _ = global_unlock(handle);
    }
    Some(bytes)
}

struct MoveableMemory {
    handle: Handle,
    transferred: bool,
}

impl MoveableMemory {
    fn from_bytes(bytes: &[u8]) -> Result<Self, ActionError> {
        if bytes.is_empty() {
            return Err(ActionError::new(
                ActionErrorCode::InvalidArgs,
                "clipboard payload refused an empty buffer",
            ));
        }
        // SAFETY: GlobalAlloc allocates `bytes.len()` moveable bytes.
        let handle = unsafe { global_alloc(GMEM_MOVEABLE, bytes.len()) };
        if handle.is_null() {
            // SAFETY: GetLastError reads the error of GlobalAlloc above.
            let last = unsafe { GetLastError() };
            return Err(ActionError::new(
                ActionErrorCode::Backend,
                format!("GlobalAlloc failed for a clipboard payload (GetLastError={last})"),
            ));
        }
        // SAFETY: the handle is a freshly allocated GMEM_MOVEABLE block.
        let locked = unsafe { global_lock(handle) };
        if locked.is_null() {
            // SAFETY: the allocation has not been transferred; free it.
            unsafe {
                let _ = global_free(handle);
            }
            return Err(ActionError::new(
                ActionErrorCode::Backend,
                "GlobalLock failed for a clipboard payload",
            ));
        }
        // SAFETY: the locked block is at least `bytes.len()` bytes and is
        // unlocked immediately after the copy.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
            let _ = global_unlock(handle);
        }
        Ok(Self {
            handle,
            transferred: false,
        })
    }

    fn set_clipboard_data(mut self, format: u32) -> Result<(), ActionError> {
        // SAFETY: the clipboard is open on this thread and `handle` is a
        // GMEM_MOVEABLE allocation owned by this call until it succeeds.
        let result = unsafe { set_clipboard_data(format, self.handle) };
        if result.is_null() {
            // SAFETY: GetLastError reads the error of SetClipboardData above.
            let error = unsafe { GetLastError() };
            return Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                "SetClipboardData failed after the clipboard was emptied",
            )
            .with_details(json!({ "format": format, "win32_error": error })));
        }
        self.transferred = true;
        Ok(())
    }
}

impl Drop for MoveableMemory {
    fn drop(&mut self) {
        if !self.transferred && !self.handle.is_null() {
            // SAFETY: ownership was never transferred to the clipboard.
            unsafe {
                let _ = global_free(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

struct ClipboardSession {
    open: bool,
}

impl ClipboardSession {
    fn open_for_read() -> Result<Self, ActionError> {
        Self::open_with_owner(null_mut())
    }

    fn open_for_write(owner: isize) -> Result<Self, ActionError> {
        Self::open_with_owner(owner as Handle)
    }

    fn open_with_owner(owner: Handle) -> Result<Self, ActionError> {
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: OpenClipboard admits only one holder per clipboard and
            // takes a valid HWND or NULL.
            if unsafe { open_clipboard(owner) } != 0 {
                return Ok(Self { open: true });
            }
            if attempt + 1 == OPEN_ATTEMPTS {
                break;
            }
            std::thread::sleep(Duration::from_millis(OPEN_RETRY_MS));
        }
        Err(ActionError::new(
            ActionErrorCode::Backend,
            "OpenClipboard failed after bounded retries; another window holds the clipboard",
        )
        .not_delivered())
    }
}

impl Drop for ClipboardSession {
    fn drop(&mut self) {
        if self.open {
            // SAFETY: this session opened the clipboard on this thread.
            unsafe {
                let _ = close_clipboard();
            }
            self.open = false;
        }
    }
}

fn clipboard_owner_hwnd() -> Result<isize, ActionError> {
    static OWNER: OnceLock<Result<isize, String>> = OnceLock::new();
    let stored = OWNER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<isize>();
        if let Err(error) = std::thread::Builder::new()
            .name("rustcua-clipboard-owner".into())
            .spawn(move || owner_thread_main(sender))
        {
            return Err(format!("clipboard owner thread failed to spawn: {error}"));
        }
        match receiver.recv_timeout(OWNER_TIMEOUT) {
            Ok(handle) if handle != 0 => Ok(handle),
            Ok(_) => Err("CreateWindowExW produced no HWND_MESSAGE clipboard owner".into()),
            Err(_) => Err("clipboard owner thread never published its HWND".into()),
        }
    });
    stored
        .clone()
        .map_err(|message| ActionError::new(ActionErrorCode::Backend, message).not_delivered())
}

fn owner_thread_main(sender: mpsc::Sender<isize>) {
    let class = wide_null("STATIC");
    let title = wide_null("rustcua-clipboard-owner");
    // SAFETY: creating a message-only window owned by this thread; the class
    // and title buffers are NUL-terminated and outlive the call.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    };
    let _ = sender.send(hwnd as isize);
    if hwnd.is_null() {
        return;
    }
    let mut message = MSG::default();
    loop {
        // SAFETY: standard message loop for the message-only clipboard owner
        // window created on this thread.
        let status = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if status <= 0 || message.message == WM_QUIT {
            break;
        }
        // SAFETY: `message` was filled by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::Mutex;

    use cua_contract::OperationMode;

    use super::*;

    const FAKE_EXCLUDE: u32 = 0xC001;
    const FAKE_HISTORY: u32 = 0xC002;
    const FAKE_CLOUD: u32 = 0xC003;
    const FAKE_TX_TOKEN: u32 = 0xC004;
    const FAKE_CUSTOM_A: u32 = 0xC100;
    const FAKE_CUSTOM_B: u32 = 0xC101;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum FakeFormatData {
        Bytes(Vec<u8>),
        NullMarker,
        Unreadable,
    }

    #[derive(Default)]
    struct FakeClipboardState {
        sequence: u32,
        owned_by_us: bool,
        formats: BTreeMap<u32, FakeFormatData>,
        empty_calls: usize,
        read_holds: usize,
        write_holds: usize,
        /// Optional one-shot hook invoked right when `with_write_hold` closes
        /// (simulating an external writer racing in immediately after `CloseClipboard`).
        on_write_hold_close: Option<WriteHoldCloseHook>,
    }

    type WriteHoldCloseHook = Box<dyn FnOnce(&mut FakeClipboardState)>;

    impl FakeClipboardState {
        fn seed_external(&mut self, items: impl IntoIterator<Item = (u32, FakeFormatData)>) {
            self.owned_by_us = false;
            self.formats.clear();
            for (fmt, data) in items {
                self.formats.insert(fmt, data);
            }
            self.sequence = self.sequence.wrapping_add(1);
        }

        fn unicode_text(&self) -> Option<String> {
            let FakeFormatData::Bytes(bytes) = self.formats.get(&CF_UNICODETEXT)? else {
                return None;
            };
            decode_utf16_bytes(bytes)
        }
    }

    #[derive(Clone)]
    struct FakeClipboardOs {
        state: Rc<RefCell<FakeClipboardState>>,
    }

    impl FakeClipboardOs {
        fn new() -> Self {
            Self {
                state: Rc::new(RefCell::new(FakeClipboardState {
                    sequence: 10,
                    ..Default::default()
                })),
            }
        }
    }

    struct FakeHold<'a>(&'a RefCell<FakeClipboardState>);

    impl ClipboardHold for FakeHold<'_> {
        fn sequence_number(&self) -> u32 {
            self.0.borrow().sequence
        }

        fn enum_formats(&self) -> Vec<u32> {
            self.0.borrow().formats.keys().copied().collect()
        }

        fn read_format_bytes(&self, format: u32) -> Option<Vec<u8>> {
            if is_non_hglobal_standard_format(format) {
                return None;
            }
            match self.0.borrow().formats.get(&format) {
                Some(FakeFormatData::Bytes(bytes)) => Some(bytes.clone()),
                _ => None,
            }
        }

        fn empty(&self) -> Result<(), ActionError> {
            let mut state = self.0.borrow_mut();
            state.empty_calls += 1;
            state.owned_by_us = true;
            state.formats.clear();
            state.sequence = state.sequence.wrapping_add(1);
            Ok(())
        }

        fn set_format_bytes(&self, format: u32, bytes: &[u8]) -> Result<(), ActionError> {
            let mut state = self.0.borrow_mut();
            state.formats.insert(format, FakeFormatData::Bytes(bytes.to_vec()));
            state.sequence = state.sequence.wrapping_add(1);
            Ok(())
        }

        fn set_null_marker(&self, format: u32) {
            let mut state = self.0.borrow_mut();
            state.formats.insert(format, FakeFormatData::NullMarker);
            state.sequence = state.sequence.wrapping_add(1);
        }

        fn owner_still_held(&self) -> bool {
            self.0.borrow().owned_by_us
        }
    }

    impl ClipboardOs for FakeClipboardOs {
        fn sequence_number(&self) -> u32 {
            self.state.borrow().sequence
        }

        fn guard_ids(&self) -> Option<GuardFormatIds> {
            Some(GuardFormatIds {
                exclude: FAKE_EXCLUDE,
                history: FAKE_HISTORY,
                cloud: FAKE_CLOUD,
            })
        }

        fn tx_token_format_id(&self) -> Option<u32> {
            Some(FAKE_TX_TOKEN)
        }

        fn with_read_hold<T>(
            &self,
            f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>,
        ) -> Result<T, ActionError> {
            self.state.borrow_mut().read_holds += 1;
            let hold = FakeHold(&self.state);
            f(&hold)
        }

        fn with_write_hold<T>(
            &self,
            f: impl FnOnce(&dyn ClipboardHold) -> Result<T, ActionError>,
        ) -> Result<T, ActionError> {
            self.state.borrow_mut().write_holds += 1;
            let result = {
                let hold = FakeHold(&self.state);
                f(&hold)
            };
            // Simulate `CloseClipboard` releasing ownership: fire any armed
            // immediate post-close race hook before returning to the caller.
            let hook = self.state.borrow_mut().on_write_hold_close.take();
            if let Some(hook) = hook {
                hook(&mut self.state.borrow_mut());
            }
            result
        }
    }

    fn encode_utf16_bytes(text: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16().chain(Some(0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    fn decode_utf16_bytes(bytes: &[u8]) -> Option<String> {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }

    fn preferred() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::Preferred)
    }

    fn foreground() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::Foreground)
    }

    #[test]
    fn background_strict_and_isolated_refuse_before_any_clipboard_call() {
        let os = FakeClipboardOs::new();
        os.state
            .borrow_mut()
            .seed_external([(CF_UNICODETEXT, FakeFormatData::Bytes(encode_utf16_bytes("user-secret")))]);
        let before_seq = os.sequence_number();
        for mode in [OperationMode::BackgroundStrict, OperationMode::Isolated] {
            let error = GuardCore::begin(InteractionPolicy::from_operation_mode(mode), os.clone())
                .err()
                .expect("must be refused");
            assert_eq!(error.code, ActionErrorCode::PolicyDenied);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
            assert_eq!(error.details["effect_label"], json!("global_clipboard"));
            assert_eq!(error.details["operation_mode"], serde_json::to_value(mode).unwrap());
        }
        assert_eq!(os.sequence_number(), before_seq);
        assert_eq!(os.state.borrow().read_holds, 0);
        assert_eq!(os.state.borrow().write_holds, 0);
        assert_eq!(os.state.borrow().empty_calls, 0);

        // Also check the public Win32 entry refuses at the policy check
        // without issuing any host Win32 clipboard API call (not even sequence lookup).
        for mode in [OperationMode::BackgroundStrict, OperationMode::Isolated] {
            let error = ClipboardGuard::begin(InteractionPolicy::from_operation_mode(mode))
                .err()
                .expect("public begin must refuse");
            assert_eq!(error.code, ActionErrorCode::PolicyDenied);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        }
    }

    #[test]
    fn multi_format_borrow_publishes_guard_formats_and_restores_every_format_losslessly() {
        let os = FakeClipboardOs::new();
        os.state.borrow_mut().seed_external([
            (
                CF_UNICODETEXT,
                FakeFormatData::Bytes(encode_utf16_bytes("baseline-multi")),
            ),
            (FAKE_CUSTOM_A, FakeFormatData::Bytes(b"rich-html-payload".to_vec())),
            (FAKE_CUSTOM_B, FakeFormatData::Bytes(vec![1, 2, 3, 4, 5])),
        ]);

        for policy in [preferred(), foreground()] {
            let mut guard = GuardCore::begin(policy, os.clone()).expect("begin multi-format");
            assert_eq!(guard.snapshot.formats.len(), 3);
            assert!(guard.snapshot.unreadable_formats.is_empty());

            guard.write_unicode_text("rustcua-payload").expect("write guarded text");
            {
                let state = os.state.borrow();
                assert_eq!(state.unicode_text().as_deref(), Some("rustcua-payload"));
                assert_eq!(state.formats.get(&FAKE_EXCLUDE), Some(&FakeFormatData::NullMarker));
                assert_eq!(
                    state.formats.get(&FAKE_HISTORY),
                    Some(&FakeFormatData::Bytes(0u32.to_le_bytes().to_vec()))
                );
                assert_eq!(
                    state.formats.get(&FAKE_CLOUD),
                    Some(&FakeFormatData::Bytes(0u32.to_le_bytes().to_vec()))
                );
                assert!(!state.formats.contains_key(&FAKE_CUSTOM_A));
                assert!(!state.formats.contains_key(&FAKE_CUSTOM_B));
            }

            let outcome = guard.restore_inner();
            assert_eq!(outcome, RestoreOutcome::Restored { formats_restored: 3 });

            let state = os.state.borrow();
            assert_eq!(state.unicode_text().as_deref(), Some("baseline-multi"));
            assert_eq!(
                state.formats.get(&FAKE_CUSTOM_A),
                Some(&FakeFormatData::Bytes(b"rich-html-payload".to_vec()))
            );
            assert_eq!(
                state.formats.get(&FAKE_CUSTOM_B),
                Some(&FakeFormatData::Bytes(vec![1, 2, 3, 4, 5]))
            );
        }
    }

    #[test]
    fn unreadable_or_gdi_format_refuses_borrow_fail_closed_without_emptying() {
        let os = FakeClipboardOs::new();
        os.state.borrow_mut().seed_external([
            (
                CF_UNICODETEXT,
                FakeFormatData::Bytes(encode_utf16_bytes("user-text-with-image")),
            ),
            (CF_BITMAP, FakeFormatData::Bytes(vec![0xDE, 0xAD])),
            (FAKE_CUSTOM_A, FakeFormatData::Unreadable),
        ]);
        let before_seq = os.sequence_number();
        let error = GuardCore::begin(preferred(), os.clone())
            .err()
            .expect("must fail closed on non-HGLOBAL / unreadable format");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["unreadable_formats"], json!([CF_BITMAP, FAKE_CUSTOM_A]));
        assert_eq!(os.state.borrow().empty_calls, 0, "clipboard must never be emptied");
        assert_eq!(os.sequence_number(), before_seq);
        assert_eq!(
            os.state.borrow().unicode_text().as_deref(),
            Some("user-text-with-image")
        );
        assert!(os.state.borrow().formats.contains_key(&CF_BITMAP));
    }

    #[test]
    fn snapshot_change_between_begin_and_write_refuses_in_same_hold_without_emptying() {
        let os = FakeClipboardOs::new();
        os.state.borrow_mut().seed_external([(
            CF_UNICODETEXT,
            FakeFormatData::Bytes(encode_utf16_bytes("original-before-begin")),
        )]);
        let mut guard = GuardCore::begin(preferred(), os.clone()).expect("begin");

        // External process copies new content (including a bitmap!) before write_unicode_text runs.
        os.state.borrow_mut().seed_external([
            (
                CF_UNICODETEXT,
                FakeFormatData::Bytes(encode_utf16_bytes("fresh-user-copy")),
            ),
            (CF_BITMAP, FakeFormatData::Unreadable),
        ]);
        let seq_after_copy = os.sequence_number();

        let error = guard
            .write_unicode_text("agent-payload")
            .expect_err("stale snapshot must refuse before EmptyClipboard");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(os.state.borrow().empty_calls, 0, "must never empty changed clipboard");
        assert_eq!(os.sequence_number(), seq_after_copy);
        assert_eq!(os.state.borrow().unicode_text().as_deref(), Some("fresh-user-copy"));
        assert!(os.state.borrow().formats.contains_key(&CF_BITMAP));
        assert_eq!(guard.restore_inner(), RestoreOutcome::SkippedNeverWritten);
    }

    #[test]
    fn external_copy_during_borrow_is_preserved_and_never_overwritten_by_restore() {
        let os = FakeClipboardOs::new();
        os.state.borrow_mut().seed_external([
            (CF_UNICODETEXT, FakeFormatData::Bytes(encode_utf16_bytes("original"))),
            (FAKE_CUSTOM_A, FakeFormatData::Bytes(b"orig-custom".to_vec())),
        ]);
        let mut guard = GuardCore::begin(preferred(), os.clone()).expect("begin");
        guard.write_unicode_text("guard-payload").expect("write");
        let expected_seq = guard.written_sequence.expect("written sequence");

        // User copies fresh multi-format content while the borrow is live.
        os.state.borrow_mut().seed_external([
            (
                CF_UNICODETEXT,
                FakeFormatData::Bytes(encode_utf16_bytes("user-fresh-copy")),
            ),
            (FAKE_CUSTOM_B, FakeFormatData::Bytes(b"fresh-custom".to_vec())),
        ]);
        let empty_before_restore = os.state.borrow().empty_calls;

        let outcome = guard.restore_inner();
        match outcome {
            RestoreOutcome::SkippedUserCopiedNewContent {
                expected_sequence,
                current_sequence,
            } => {
                assert_eq!(expected_sequence, expected_seq);
                assert_ne!(current_sequence, expected_seq);
            }
            other => panic!("expected SkippedUserCopiedNewContent, got {other:?}"),
        }
        assert_eq!(
            os.state.borrow().empty_calls,
            empty_before_restore,
            "restore must not empty the user's new copy"
        );
        assert_eq!(os.state.borrow().unicode_text().as_deref(), Some("user-fresh-copy"));
        assert_eq!(
            os.state.borrow().formats.get(&FAKE_CUSTOM_B),
            Some(&FakeFormatData::Bytes(b"fresh-custom".to_vec()))
        );
    }

    #[test]
    fn nul_text_and_unwritten_guard_leave_clipboard_untouched() {
        let os = FakeClipboardOs::new();
        os.state
            .borrow_mut()
            .seed_external([(CF_UNICODETEXT, FakeFormatData::Bytes(encode_utf16_bytes("untouched")))]);
        let before = os.sequence_number();
        {
            let mut guard = GuardCore::begin(preferred(), os.clone()).expect("begin");
            let error = guard.write_unicode_text("bad\0text").expect_err("NUL must be refused");
            assert_eq!(error.code, ActionErrorCode::InvalidArgs);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
            assert_eq!(guard.written_sequence, None);
        }
        assert_eq!(os.sequence_number(), before);
        assert_eq!(os.state.borrow().empty_calls, 0);
        assert_eq!(os.state.borrow().unicode_text().as_deref(), Some("untouched"));
    }

    #[test]
    fn external_copy_immediately_after_write_hold_close_never_empties_or_overwrites() {
        let os = FakeClipboardOs::new();
        os.state
            .borrow_mut()
            .seed_external([(CF_UNICODETEXT, FakeFormatData::Bytes(encode_utf16_bytes("original")))]);

        let mut guard = GuardCore::begin(preferred(), os.clone()).expect("begin");
        // Inject an external copy immediately as `CloseClipboard` releases the
        // write hold, BEFORE `with_write_hold` returns to `write_unicode_text`.
        os.state.borrow_mut().on_write_hold_close = Some(Box::new(|state| {
            state.seed_external([(
                CF_UNICODETEXT,
                FakeFormatData::Bytes(encode_utf16_bytes("user-copied-right-after-close")),
            )]);
        }));

        guard.write_unicode_text("temp-agent-text").expect("write");
        let empty_after_write = os.state.borrow().empty_calls;
        assert_eq!(empty_after_write, 1, "only the initial write emptied");
        let live_seq_after_race = os.sequence_number();
        assert_ne!(
            guard.written_sequence,
            Some(live_seq_after_race),
            "written_sequence must reflect the in-hold commit, never the post-close racer"
        );

        let outcome = guard.restore_inner();
        assert!(matches!(
            outcome,
            RestoreOutcome::SkippedUserCopiedNewContent {
                expected_sequence,
                current_sequence,
            } if expected_sequence != current_sequence && current_sequence == live_seq_after_race
        ));
        assert_eq!(
            os.state.borrow().empty_calls,
            empty_after_write,
            "restore must invoke empty() 0 times when an external copy raced right after CloseClipboard"
        );
        assert_eq!(
            os.state.borrow().unicode_text().as_deref(),
            Some("user-copied-right-after-close")
        );
    }

    #[test]
    fn same_sequence_content_mismatch_refuses_restore_without_emptying() {
        let os = FakeClipboardOs::new();
        os.state
            .borrow_mut()
            .seed_external([(CF_UNICODETEXT, FakeFormatData::Bytes(encode_utf16_bytes("original")))]);

        let mut guard = GuardCore::begin(foreground(), os.clone()).expect("begin");
        guard.write_unicode_text("temp-agent-text").expect("write");
        let empty_after_write = os.state.borrow().empty_calls;

        // Mutate CF_UNICODETEXT while leaving sequence unchanged (simulating sequence wrap
        // or clipboard-manager rewrite) — restore must still verify payload ownership.
        os.state.borrow_mut().formats.insert(
            CF_UNICODETEXT,
            FakeFormatData::Bytes(encode_utf16_bytes("unexpected-same-seq-content")),
        );

        let outcome = guard.restore_inner();
        assert!(matches!(outcome, RestoreOutcome::SkippedUserCopiedNewContent { .. }));
        assert_eq!(
            os.state.borrow().empty_calls,
            empty_after_write,
            "restore must invoke empty() 0 times when CF_UNICODETEXT no longer matches our written bytes"
        );
        assert_eq!(
            os.state.borrow().unicode_text().as_deref(),
            Some("unexpected-same-seq-content")
        );
    }

    // -------------------------------------------------------------------------
    // Isolated host desktop clipboard tests (never run by default `cargo test`).
    // -------------------------------------------------------------------------

    static HOST_CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());

    fn host_lock() -> std::sync::MutexGuard<'static, ()> {
        HOST_CLIPBOARD_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn host_clipboard_text() -> Option<String> {
        let bytes = read_clipboard_format(CF_UNICODETEXT)?;
        decode_utf16_bytes(&bytes)
    }

    fn host_write_formats(items: &[(u32, &[u8])]) {
        let owner = clipboard_owner_hwnd().expect("clipboard owner hwnd");
        let session = ClipboardSession::open_for_write(owner).expect("open clipboard for write");
        assert_ne!(unsafe { empty_clipboard() }, 0, "EmptyClipboard failed");
        for &(format, bytes) in items {
            MoveableMemory::from_bytes(bytes)
                .expect("allocate format bytes")
                .set_clipboard_data(format)
                .expect("set clipboard format");
        }
        drop(session);
    }

    #[test]
    #[ignore = "mutates host desktop clipboard; run explicitly with --ignored --test-threads=1"]
    fn host_clipboard_guard_roundtrips_multi_format_and_preserves_external_copy() {
        let _lock = host_lock();
        // Capture full host clipboard first; abort without modifying anything if
        // the user's current clipboard holds non-HGLOBAL formats.
        let saved_host = Win32ClipboardOs
            .with_read_hold(|hold| Ok(snapshot_on_hold(hold)))
            .expect("read host clipboard");
        assert!(
            saved_host.unreadable_formats.is_empty(),
            "host clipboard currently contains non-HGLOBAL formats {:?}; refusing to run destructive host test",
            saved_host.unreadable_formats
        );

        let custom_id = register_format("RustCua.ClipboardGuardHostTest");
        assert_ne!(custom_id, 0);
        let text_bytes = encode_utf16_bytes("baseline-multi");
        host_write_formats(&[(CF_UNICODETEXT, &text_bytes), (custom_id, b"custom-bytes")]);

        let mut guard = ClipboardGuard::begin(preferred()).expect("begin host guard");
        guard.write_unicode_text("rustcua-guard-payload").expect("write");
        let ids = guard_format_ids().expect("guard ids");
        assert!(clipboard_has_format(ids.exclude));
        assert_eq!(read_clipboard_format(ids.history).as_deref(), Some([0u8; 4].as_slice()));
        assert_eq!(read_clipboard_format(ids.cloud).as_deref(), Some([0u8; 4].as_slice()));
        assert_eq!(host_clipboard_text().as_deref(), Some("rustcua-guard-payload"));
        let outcome = guard.restore();
        assert!(matches!(outcome, RestoreOutcome::Restored { formats_restored } if formats_restored >= 2));
        assert_eq!(host_clipboard_text().as_deref(), Some("baseline-multi"));
        assert_eq!(
            read_clipboard_format(custom_id).as_deref(),
            Some(b"custom-bytes".as_slice())
        );

        // External copy during borrow must survive restore.
        let mut guard2 = ClipboardGuard::begin(foreground()).expect("begin guard2");
        guard2.write_unicode_text("guard2-payload").expect("write2");
        let fresh_bytes = encode_utf16_bytes("user-fresh-host-copy");
        host_write_formats(&[(CF_UNICODETEXT, &fresh_bytes)]);
        let outcome2 = guard2.restore();
        assert!(matches!(outcome2, RestoreOutcome::SkippedUserCopiedNewContent { .. }));
        assert_eq!(host_clipboard_text().as_deref(), Some("user-fresh-host-copy"));

        // Restore the user's exact pre-test multi-format snapshot.
        let pairs: Vec<(u32, &[u8])> = saved_host
            .formats
            .iter()
            .map(|entry| (entry.format, entry.bytes.as_slice()))
            .collect();
        host_write_formats(&pairs);
    }
}
