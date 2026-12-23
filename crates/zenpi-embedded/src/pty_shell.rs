//! A real interactive shell bound to a working directory (ZS1-166).
//!
//! The Shell pane is not a projection: it owns a pseudo-terminal running the
//! user's login shell with the pane's working directory, forwards keystrokes,
//! and paints a small terminal screen parsed from the PTY byte stream.
//!
//! The screen model is deliberately minimal but *correct* for interactive line
//! editing — notably, `\b` moves the cursor left (it does not erase), CSI
//! cursor movement and erase-to-end-of-line are honored, and East-Asian wide
//! characters occupy two cells. A naive "strip escapes" renderer corrupts CJK
//! editing; this one tracks a cell grid and the live cursor (ZS1-173).
//!
//! On non-unix targets the type exists but [`PtyShell::spawn`] always fails so
//! callers fall back to the last snapshot.

use std::path::PathBuf;

#[cfg(unix)]
pub use imp::{PtyShell, key_bytes};
#[cfg(unix)]
pub(crate) use imp::{current_euid, peer_uid};

#[cfg(not(unix))]
pub use fallback::{PtyShell, key_bytes};

/// Identity of an interactive CLI agent process guarded against PID reuse via
/// its OS start-time/generation token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgentProcess {
    pub pid: u32,
    pub start_token: u64,
}

/// 4-state Unix job-control classification for an interactive PTY agent
/// (`herdr` §4.2 clean-room contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AgentJobStatus {
    /// Held process is alive in a process group distinct from both the shell
    /// and the current foreground group (e.g. suspended via `Ctrl-Z`).
    Background,
    /// Held process died while backgrounded/suspended.
    ExitedInBackground,
    /// A different process (different `pid` or `start_token`) took the
    /// foreground while the held agent remains alive in the background.
    ReplacedInFront,
    /// Untracked, currently running in foreground, or exited cleanly in front.
    #[default]
    Unknown,
}

/// Lazy OS process-group liveness probe queried ONLY when foreground detection
/// misses or detects a replacement process.
pub trait ProcessGroupProbe {
    /// Return the live process group ID (`pgid`) of `process` iff that exact
    /// `(pid, start_token)` process is still alive (not a zombie and not a
    /// reused PID), else `None`.
    fn live_group(&mut self, shell_pid: u32, process: AgentProcess) -> Option<u32>;
}

/// Zero-render-cost lazy Unix job-control tracker preserving interactive agent
/// identity across `Ctrl-Z` suspensions without per-frame OS probing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundAgentTracker {
    tracked: Option<AgentProcess>,
    backgrounded: bool,
    last_status: AgentJobStatus,
}

impl BackgroundAgentTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Currently tracked agent identity (retained while in foreground or background).
    pub const fn tracked(&self) -> Option<AgentProcess> {
        self.tracked
    }

    /// Returns `true` when the held agent is currently suspended/backgrounded.
    pub const fn in_background(&self) -> bool {
        self.backgrounded
    }

    /// Most recent observed [`AgentJobStatus`].
    pub const fn status(&self) -> AgentJobStatus {
        self.last_status
    }

    /// Reset all tracked state.
    pub fn clear(&mut self) {
        self.tracked = None;
        self.backgrounded = false;
        self.last_status = AgentJobStatus::Unknown;
    }

    /// Update tracker state from foreground observation.
    ///
    /// When `foreground_agent` matches `self.tracked` (the steady-state common
    /// case) or starts fresh tracking, `probe.live_group` is NEVER called.
    pub fn observe(
        &mut self,
        shell_pid: u32,
        foreground_pgid: Option<u32>,
        foreground_agent: Option<AgentProcess>,
        probe: &mut dyn ProcessGroupProbe,
    ) -> AgentJobStatus {
        let is_bg_group =
            |pgid: u32| pgid != 0 && pgid != shell_pid && foreground_pgid != Some(pgid);

        match (self.tracked, foreground_agent) {
            (None, None) => {
                self.backgrounded = false;
                self.last_status = AgentJobStatus::Unknown;
            }
            (None, Some(fg)) => {
                self.tracked = Some(fg);
                self.backgrounded = false;
                self.last_status = AgentJobStatus::Unknown;
            }
            (Some(held), Some(fg)) if held == fg => {
                // Steady-state foreground hit (or resumed from Ctrl-Z via `fg`):
                // zero OS probes!
                self.backgrounded = false;
                self.last_status = AgentJobStatus::Unknown;
            }
            (Some(held), Some(fg)) => {
                // A different process took the foreground; lazily check if the
                // previously held agent is still alive in the background.
                if probe.live_group(shell_pid, held).is_some_and(is_bg_group) {
                    self.backgrounded = true;
                    self.last_status = AgentJobStatus::ReplacedInFront;
                } else {
                    self.tracked = Some(fg);
                    self.backgrounded = false;
                    self.last_status = AgentJobStatus::Unknown;
                }
            }
            (Some(held), None) => {
                // Foreground detection missed: lazily probe held process group.
                match probe.live_group(shell_pid, held) {
                    Some(pgid) if is_bg_group(pgid) => {
                        self.backgrounded = true;
                        self.last_status = AgentJobStatus::Background;
                    }
                    Some(_) => {
                        self.last_status = AgentJobStatus::Unknown;
                    }
                    None => {
                        let exited_in_bg = self.backgrounded;
                        self.tracked = None;
                        self.backgrounded = false;
                        self.last_status = if exited_in_bg {
                            AgentJobStatus::ExitedInBackground
                        } else {
                            AgentJobStatus::Unknown
                        };
                    }
                }
            }
        }
        self.last_status
    }
}

/// Real OS process-group probe backed by macOS `sysctl` / Linux `/proc`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessGroupProbe;

impl ProcessGroupProbe for OsProcessGroupProbe {
    fn live_group(&mut self, _shell_pid: u32, process: AgentProcess) -> Option<u32> {
        let (live, pgid) = os_process_identity(process.pid)?;
        if live.start_token == process.start_token {
            Some(pgid)
        } else {
            None
        }
    }
}

/// Query OS identity (`AgentProcess { pid, start_token }`) and process group ID
/// for a live, non-zombie process.
#[cfg(target_os = "macos")]
pub fn os_process_identity(pid: u32) -> Option<(AgentProcess, u32)> {
    let pid_i32 = i32::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is valid writable storage of `size` bytes matching
    // `PROC_PIDTBSDINFO`.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if filled < size {
        return None;
    }
    // Reject zombie processes (`SZOMB == 5` on macOS/BSD).
    const MACOS_SZOMB: u32 = 5;
    if info.pbi_status == MACOS_SZOMB {
        return None;
    }
    let start_token = info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec);
    Some((AgentProcess { pid, start_token }, info.pbi_pgid))
}

/// Query OS identity (`AgentProcess { pid, start_token }`) and process group ID
/// for a live, non-zombie process on Linux via `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
pub fn os_process_identity(pid: u32) -> Option<(AgentProcess, u32)> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1.trim_start();
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // Fields after `(comm)`: [0]=state, [1]=ppid, [2]=pgrp, ..., [19]=starttime.
    let state = *fields.first()?;
    if state == "Z" || state == "X" {
        return None;
    }
    let pgid = fields.get(2)?.parse::<u32>().ok()?;
    let start_token = fields.get(19)?.parse::<u64>().ok()?;
    Some((AgentProcess { pid, start_token }, pgid))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn os_process_identity(_pid: u32) -> Option<(AgentProcess, u32)> {
    None
}

#[cfg(unix)]
mod imp {
    use super::PathBuf;
    use std::{
        ffi::CString,
        fmt, io,
        os::{
            fd::RawFd,
            unix::{ffi::OsStrExt, fs::PermissionsExt},
        },
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc::{self, Receiver, SyncSender, TrySendError},
        },
        thread::JoinHandle,
        time::{Duration, Instant},
    };
    use unicode_width::UnicodeWidthChar;

    /// Upper bound on retained screen lines (scrollback) and columns.
    const MAX_LINES: usize = 4_000;
    const MAX_COLS: usize = 512;
    const MAX_COMBINING_MARKS_PER_CELL: usize = 16;
    const OUTPUT_CHUNK_BYTES: usize = 8192;
    const OUTPUT_QUEUE_CHUNKS: usize = 32;
    const PUMP_CHUNKS: usize = 8;
    const MAX_ESCAPE_BYTES: usize = 4096;
    const TEARDOWN_GRACE: Duration = Duration::from_millis(200);
    const TEARDOWN_POLL: Duration = Duration::from_millis(5);
    #[cfg(target_os = "macos")]
    const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;

    enum DiscardEscape {
        Csi,
        Osc { escape: bool },
    }

    fn queue_output(tx: &SyncSender<Vec<u8>>, mut chunk: Vec<u8>, stop: &AtomicBool) -> bool {
        loop {
            if stop.load(Ordering::Acquire) {
                return false;
            }
            match tx.try_send(chunk) {
                Ok(()) => return true,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(bytes)) => {
                    chunk = bytes;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
    }

    /// One screen cell. `width == 0` marks the second cell of a wide glyph.
    #[derive(Clone)]
    pub struct Cell {
        ch: char,
        width: u8,
        combining: Option<Box<str>>,
    }

    impl Cell {
        pub const BLANK: Self = Self {
            ch: ' ',
            width: 1,
            combining: None,
        };
    }

    struct SavedScreen {
        lines: Vec<Vec<Cell>>,
        soft_wrapped: Vec<bool>,
        row: usize,
        col: usize,
    }

    /// A bounded character grid produced by a minimal VT parser.
    pub struct Screen {
        pub lines: Vec<Vec<Cell>>,
        soft_wrapped: Vec<bool>,
        discard_escape: Option<DiscardEscape>,
        alt_screen: bool,
        saved_primary: Option<SavedScreen>,
        pub row: usize,
        pub col: usize,
    }

    impl Screen {
        pub fn new() -> Self {
            Self {
                lines: vec![Vec::new()],
                soft_wrapped: vec![false],
                discard_escape: None,
                alt_screen: false,
                saved_primary: None,
                row: 0,
                col: 0,
            }
        }

        /// Returns `true` while private CSI alternate screen (`?1049h`, `?1047h`,
        /// or `?47h`) is active.
        pub const fn in_alt_screen(&self) -> bool {
            self.alt_screen
        }

        fn enter_alt_screen(&mut self) {
            if self.alt_screen {
                return;
            }
            let saved_lines = std::mem::replace(&mut self.lines, vec![Vec::new()]);
            let saved_wrapped = std::mem::replace(&mut self.soft_wrapped, vec![false]);
            self.saved_primary = Some(SavedScreen {
                lines: saved_lines,
                soft_wrapped: saved_wrapped,
                row: self.row,
                col: self.col,
            });
            self.row = 0;
            self.col = 0;
            self.alt_screen = true;
        }

        fn leave_alt_screen(&mut self) {
            if !self.alt_screen {
                return;
            }
            self.alt_screen = false;
            if let Some(saved) = self.saved_primary.take() {
                self.lines = saved.lines;
                self.soft_wrapped = saved.soft_wrapped;
                self.row = saved.row;
                self.col = saved.col;
                self.ensure_row();
            }
        }

        fn ensure_row(&mut self) {
            while self.lines.len() <= self.row {
                self.lines.push(Vec::new());
                self.soft_wrapped.push(false);
            }
        }

        fn cell_mut(&mut self, row: usize, col: usize) -> &mut Cell {
            self.ensure_row();
            let line = &mut self.lines[row];
            while line.len() <= col {
                line.push(Cell::BLANK);
            }
            &mut line[col]
        }

        fn advance_line(&mut self, wrapped: bool) {
            self.row += 1;
            self.col = 0;
            self.ensure_row();
            self.soft_wrapped[self.row] = wrapped;
            while self.lines.len() > MAX_LINES {
                self.lines.remove(0);
                self.soft_wrapped.remove(0);
                self.row = self.row.saturating_sub(1);
            }
        }

        fn put(&mut self, ch: char) {
            let Some(raw_width) = UnicodeWidthChar::width(ch) else {
                return;
            };
            let width = raw_width as u8;
            if width == 0 {
                // Attach zero-width Unicode combining marks to the preceding
                // base cell (stepping back across wide-glyph continuation cells).
                if self.col == 0 {
                    return;
                }
                self.ensure_row();
                let line = &mut self.lines[self.row];
                let mut target_col = self.col - 1;
                if target_col < line.len() && line[target_col].width == 0 && target_col > 0 {
                    target_col -= 1;
                }
                if let Some(cell) = line.get_mut(target_col) {
                    let mut marks = cell
                        .combining
                        .as_deref()
                        .map(str::to_owned)
                        .unwrap_or_default();
                    if marks.chars().count() < MAX_COMBINING_MARKS_PER_CELL {
                        marks.push(ch);
                        cell.combining = Some(marks.into_boxed_str());
                    }
                }
                return;
            }
            let cells = usize::from(width.min(2));
            if self.col + cells > MAX_COLS {
                self.advance_line(true);
            }
            let base = self.cell_mut(self.row, self.col);
            base.ch = ch;
            base.width = width;
            base.combining = None;
            if cells == 2 {
                let continuation = self.cell_mut(self.row, self.col + 1);
                continuation.ch = ' ';
                continuation.width = 0;
                continuation.combining = None;
            }
            self.col += cells;
        }

        fn carriage_return(&mut self) {
            self.col = 0;
        }

        /// Backspace moves the cursor exactly one cell left; it never erases.
        /// Wide glyphs are crossed by the shell emitting two backspaces, so
        /// this must not skip a continuation cell on its own (ZS1-173).
        fn backspace(&mut self) {
            self.col = self.col.saturating_sub(1);
        }

        fn tab(&mut self) {
            let next = (self.col / 8 + 1) * 8;
            self.col = next.min(MAX_COLS.saturating_sub(1));
        }

        fn erase_line(&mut self, mode: usize) {
            self.ensure_row();
            let col = self.col;
            let line = &mut self.lines[self.row];
            match mode {
                0 => {
                    if col < line.len() {
                        line.truncate(col);
                    }
                }
                1 => {
                    for cell in line.iter_mut().take(col.saturating_add(1)) {
                        *cell = Cell::BLANK;
                    }
                }
                _ => line.clear(),
            }
        }

        fn erase_display(&mut self, mode: usize) {
            match mode {
                0 => {
                    self.erase_line(0);
                    self.lines.truncate(self.row + 1);
                    self.soft_wrapped.truncate(self.row + 1);
                }
                1 => {
                    for row in 0..self.row {
                        self.lines[row].clear();
                    }
                    self.erase_line(1);
                }
                _ => {
                    self.lines.clear();
                    self.lines.push(Vec::new());
                    self.soft_wrapped.clear();
                    self.soft_wrapped.push(false);
                    self.row = 0;
                    self.col = 0;
                }
            }
        }

        fn move_to(&mut self, row: usize, col: usize) {
            self.row = row.min(MAX_LINES.saturating_sub(1));
            self.col = col.min(MAX_COLS.saturating_sub(1));
            self.ensure_row();
        }

        fn csi(&mut self, params: &[u8], final_byte: u8) {
            if params.first() == Some(&b'?') {
                if matches!(final_byte, b'h' | b'l') {
                    for part in params[1..].split(|byte| *byte == b';') {
                        if let Some(mode) = std::str::from_utf8(part)
                            .ok()
                            .and_then(|text| text.parse::<u16>().ok())
                            && matches!(mode, 47 | 1047 | 1049)
                        {
                            if final_byte == b'h' {
                                self.enter_alt_screen();
                            } else {
                                self.leave_alt_screen();
                            }
                        }
                    }
                }
                return;
            }
            if params.first() == Some(&b'>') {
                return;
            }
            let numbers: Vec<usize> = params
                .split(|byte| *byte == b';')
                .map(|part| {
                    std::str::from_utf8(part)
                        .ok()
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(0)
                })
                .collect();
            let arg = |index: usize| -> usize {
                let value = numbers.get(index).copied().unwrap_or(0);
                if value == 0 { 1 } else { value }
            };
            match final_byte {
                b'A' => self.row = self.row.saturating_sub(arg(0)),
                b'B' => self.row = (self.row + arg(0)).min(MAX_LINES.saturating_sub(1)),
                b'C' => self.col = (self.col + arg(0)).min(MAX_COLS.saturating_sub(1)),
                b'D' => self.col = self.col.saturating_sub(arg(0)),
                b'E' => {
                    self.row = (self.row + arg(0)).min(MAX_LINES.saturating_sub(1));
                    self.col = 0;
                }
                b'F' => {
                    self.row = self.row.saturating_sub(arg(0));
                    self.col = 0;
                }
                b'G' | b'`' => self.col = (arg(0) - 1).min(MAX_COLS.saturating_sub(1)),
                b'd' => self.row = (arg(0) - 1).min(MAX_LINES.saturating_sub(1)),
                b'H' | b'f' => {
                    let row = numbers.first().copied().unwrap_or(0);
                    let col = numbers.get(1).copied().unwrap_or(0);
                    self.move_to(row.saturating_sub(1), col.saturating_sub(1));
                }
                b'J' => self.erase_display(numbers.first().copied().unwrap_or(0)),
                b'K' => self.erase_line(numbers.first().copied().unwrap_or(0)),
                _ => {}
            }
            self.ensure_row();
        }

        fn line_text(&self, row: usize) -> String {
            let mut text = String::new();
            if let Some(line) = self.lines.get(row) {
                for cell in line {
                    if cell.width == 0 {
                        continue;
                    }
                    text.push(cell.ch);
                    if let Some(combining) = cell.combining.as_deref() {
                        text.push_str(combining);
                    }
                }
            }
            text.trim_end().to_owned()
        }

        pub fn content(&self, rows: usize) -> String {
            let total = self.lines.len();
            let start = total.saturating_sub(rows.max(1));
            (start..total)
                .map(|row| self.line_text(row))
                .collect::<Vec<_>>()
                .join("\n")
        }

        pub fn remote_content(&self, rows: usize) -> String {
            let total = self.lines.len();
            let mut start = total.saturating_sub(rows.max(1));
            // Include a retained logical line's prefix before redaction, even
            // when the requested display window starts inside a soft wrap.
            while start > 0 && self.soft_wrapped[start] {
                start -= 1;
            }
            let mut text = String::new();
            let mut lost_prefix = self.soft_wrapped[start];
            for row in start..total {
                if row > start && !self.soft_wrapped[row] {
                    text.push('\n');
                    lost_prefix = false;
                }
                if lost_prefix {
                    if row == start {
                        text.push_str("<terminal line prefix unavailable>");
                    }
                } else {
                    text.push_str(&self.line_text(row));
                }
            }
            text
        }
    }

    fn utf8_len(byte: u8) -> usize {
        match byte {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        }
    }

    /// Parse one escape sequence starting at `bytes[0] == ESC`. Returns the
    /// number of bytes consumed, or `None` when the sequence is incomplete.
    fn parse_escape(screen: &mut Screen, bytes: &[u8]) -> Option<usize> {
        let next = *bytes.get(1)?;
        match next {
            b'[' => {
                let mut index = 2;
                while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                    index += 1;
                }
                if index >= bytes.len() {
                    return None;
                }
                screen.csi(&bytes[2..index], bytes[index]);
                Some(index + 1)
            }
            b']' => {
                let mut index = 2;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        return Some(index + 1);
                    }
                    if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                        return Some(index + 2);
                    }
                    index += 1;
                }
                None
            }
            _ => Some(2),
        }
    }

    /// Consume every complete sequence from `pending`, leaving a trailing
    /// partial UTF-8 or escape sequence for the next chunk.
    pub fn feed(screen: &mut Screen, pending: &mut Vec<u8>) {
        let mut index = 0;
        while index < pending.len() {
            let byte = pending[index];
            if let Some(discard) = &mut screen.discard_escape {
                let finished = match discard {
                    DiscardEscape::Csi => (0x40..=0x7e).contains(&byte),
                    DiscardEscape::Osc { escape } => {
                        let finished = byte == 0x07 || *escape && byte == b'\\';
                        *escape = byte == 0x1b;
                        finished
                    }
                };
                if finished {
                    screen.discard_escape = None;
                }
                index += 1;
                continue;
            }
            match byte {
                0x1b => match parse_escape(screen, &pending[index..]) {
                    Some(used) => index += used,
                    None if pending.len() - index > MAX_ESCAPE_BYTES => {
                        screen.discard_escape = Some(if pending.get(index + 1) == Some(&b']') {
                            DiscardEscape::Osc { escape: false }
                        } else {
                            DiscardEscape::Csi
                        });
                        index += 2;
                    }
                    None => break,
                },
                b'\n' => {
                    screen.advance_line(false);
                    index += 1;
                }
                b'\r' => {
                    screen.carriage_return();
                    index += 1;
                }
                0x08 => {
                    screen.backspace();
                    index += 1;
                }
                b'\t' => {
                    screen.tab();
                    index += 1;
                }
                0x00..=0x1f | 0x7f => index += 1,
                _ => {
                    let width = utf8_len(byte);
                    if index + width > pending.len() {
                        break;
                    }
                    match std::str::from_utf8(&pending[index..index + width]) {
                        Ok(text) => {
                            for character in text.chars() {
                                screen.put(character);
                            }
                            index += width;
                        }
                        Err(_) => index += 1,
                    }
                }
            }
        }
        pending.drain(..index);
    }

    pub struct PtyShell {
        inner: Arc<Mutex<Inner>>,
    }

    struct Inner {
        instance_id: String,
        local_size: Option<(u16, u16)>,
        master: RawFd,
        child: libc::pid_t,
        exited: bool,
        lifecycle_dirty: bool,
        cwd: PathBuf,
        screen: Screen,
        pending: Vec<u8>,
        /// Bytes accepted before the slave could read (early keystrokes, or a
        /// full kernel buffer). Flushed opportunistically, never blocking.
        input: Vec<u8>,
        rx: Receiver<Vec<u8>>,
        reader_stop: Arc<AtomicBool>,
        reader: Option<JoinHandle<()>>,
    }

    fn running(inner: &mut Inner) -> bool {
        if inner.exited {
            return false;
        }
        let mut status = 0;
        // Reap only this owned child, and never signal its PID after reaping.
        let result = loop {
            // SAFETY: `inner.child` is owned and unreaped (`!inner.exited`);
            // `status` is valid writable stack storage.
            let rc = unsafe { libc::waitpid(inner.child, &mut status, libc::WNOHANG) };
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        if result == inner.child
            || result < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
        {
            inner.exited = true;
            inner.lifecycle_dirty = true;
            inner.input.clear();
        }
        !inner.exited
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is an open descriptor owned by this call.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::FD_CLOEXEC == 0 {
            // SAFETY: `fd` is open and `flags` was returned by `F_GETFD`.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn open_pty_master() -> io::Result<RawFd> {
        // SAFETY: `posix_openpt` returns a fresh owned fd or -1.
        let mut master =
            unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            // Some platforms reject O_CLOEXEC in `posix_openpt`; retry and set FD_CLOEXEC below.
            // SAFETY: `posix_openpt` returns a fresh owned fd or -1.
            master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        }
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        if let Err(error) = set_cloexec(master) {
            // SAFETY: `master` is uniquely owned here and not yet shared.
            unsafe {
                libc::close(master);
            }
            return Err(error);
        }
        Ok(master)
    }

    #[cfg(target_os = "macos")]
    fn pty_slave_name(master: RawFd) -> io::Result<CString> {
        let mut buffer = [0u8; 128];
        // SAFETY: `master` is an unlocked PTY master owned by this call and
        // `buffer` provides the 128 bytes required by macOS `TIOCPTYGNAME`.
        if unsafe { libc::ioctl(master, TIOCPTYGNAME, buffer.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let nul = buffer
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated PTY name"))?;
        CString::new(&buffer[..nul])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PTY slave name"))
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "illumos"
    ))]
    fn pty_slave_name(master: RawFd) -> io::Result<CString> {
        let mut buffer = [0u8; 256];
        // SAFETY: `master` is an unlocked PTY master and `buffer` is valid writable
        // storage of `buffer.len()` bytes for reentrant `ptsname_r`.
        let rc = unsafe { libc::ptsname_r(master, buffer.as_mut_ptr().cast(), buffer.len()) };
        if rc != 0 {
            let error = if rc > 0 {
                io::Error::from_raw_os_error(rc)
            } else {
                io::Error::last_os_error()
            };
            return Err(error);
        }
        let nul = buffer
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated PTY name"))?;
        CString::new(&buffer[..nul])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PTY slave name"))
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "illumos"
    )))]
    fn pty_slave_name(master: RawFd) -> io::Result<CString> {
        use std::ffi::CStr;
        static PTSNAME_LOCK: Mutex<()> = Mutex::new(());
        let _guard = PTSNAME_LOCK
            .lock()
            .map_err(|_| io::Error::other("ptsname lock unavailable"))?;
        // SAFETY: `master` is unlocked and access to the non-reentrant `ptsname`
        // static buffer is serialized by `PTSNAME_LOCK` until copied into `CString`.
        let name = unsafe { libc::ptsname(master) };
        if name.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `name` is non-null and NUL-terminated while `PTSNAME_LOCK` is held.
        Ok(unsafe { CStr::from_ptr(name) }.to_owned())
    }

    fn resolve_shell_path(shell: &str) -> io::Result<PathBuf> {
        if shell.contains('/') {
            return Ok(PathBuf::from(shell));
        }
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(shell);
            if let Ok(meta) = std::fs::metadata(&candidate)
                && meta.is_file()
                && (meta.permissions().mode() & 0o111 != 0)
            {
                return Ok(candidate);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("shell `{shell}` not found in PATH"),
        ))
    }

    fn build_exec_env() -> (Vec<CString>, Vec<*const libc::c_char>) {
        let mut entries = Vec::new();
        for (key, value) in std::env::vars_os() {
            if key.as_bytes() == b"TERM" {
                continue;
            }
            let mut kv = Vec::with_capacity(key.len() + 1 + value.len());
            kv.extend_from_slice(key.as_bytes());
            kv.push(b'=');
            kv.extend_from_slice(value.as_bytes());
            if let Ok(entry) = CString::new(kv) {
                entries.push(entry);
            }
        }
        entries.push(CString::new("TERM=xterm-256color").expect("static TERM"));
        let mut ptrs = Vec::with_capacity(entries.len() + 1);
        for entry in &entries {
            ptrs.push(entry.as_ptr());
        }
        ptrs.push(std::ptr::null());
        (entries, ptrs)
    }

    fn signal_group_or_child(child: libc::pid_t, signal: libc::c_int) {
        if child > 1 {
            // SAFETY: `child > 1`, so `-child < -1` targets only the child's
            // dedicated process group created by `setsid()`, never self or all.
            let rc = unsafe { libc::kill(-child, signal) };
            if rc == 0 {
                return;
            }
            if io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                return;
            }
        }
        if child > 0 {
            // Fallback if the child has not yet called `setsid()`.
            // SAFETY: `child > 0` is an unreaped child owned by `Inner`.
            unsafe {
                libc::kill(child, signal);
            }
        }
    }

    /// Return the effective UID of the current process.
    pub(crate) fn current_euid() -> u32 {
        // SAFETY: `geteuid` takes no pointers and cannot fail.
        unsafe { libc::geteuid() as u32 }
    }

    /// Query the peer effective UID of a connected Unix domain socket.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    pub(crate) fn peer_uid(fd: RawFd) -> io::Result<u32> {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `fd` is an open connected Unix socket owned by the caller;
        // `euid` and `egid` are valid writable stack variables.
        let rc = unsafe { libc::getpeereid(fd, &mut euid, &mut egid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(euid as u32)
    }

    /// Query the peer effective UID of a connected Unix domain socket.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn peer_uid(fd: RawFd) -> io::Result<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `fd` is an open connected Unix socket owned by the caller;
        // `cred` and `len` match `SO_PEERCRED`.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len as usize != std::mem::size_of::<libc::ucred>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated SO_PEERCRED payload",
            ));
        }
        Ok(cred.uid as u32)
    }

    /// Fail-closed peer UID query on Unix targets without `getpeereid`/`SO_PEERCRED`.
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    pub(crate) fn peer_uid(_fd: RawFd) -> io::Result<u32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential inspection is unavailable on this platform",
        ))
    }

    /// Best-effort flush of buffered input. EAGAIN keeps the remainder queued.
    fn flush_input(inner: &mut Inner) -> io::Result<()> {
        while !inner.input.is_empty() {
            // SAFETY: `master` is an open fd for the lifetime of `Inner`.
            let written = unsafe {
                libc::write(
                    inner.master,
                    inner.input.as_ptr() as *const libc::c_void,
                    inner.input.len(),
                )
            };
            if written > 0 {
                inner.input.drain(..written as usize);
            } else {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => break,
                    _ => {
                        inner.input.clear();
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    impl Clone for PtyShell {
        fn clone(&self) -> Self {
            Self {
                inner: Arc::clone(&self.inner),
            }
        }
    }

    impl fmt::Debug for PtyShell {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.inner.lock() {
                Ok(inner) => formatter
                    .debug_struct("PtyShell")
                    .field("pid", &inner.child)
                    .field("cwd", &inner.cwd)
                    .finish(),
                Err(_) => formatter
                    .debug_struct("PtyShell")
                    .field("pid", &"<poisoned>")
                    .finish(),
            }
        }
    }

    impl PtyShell {
        /// Spawn `$SHELL` (or `/bin/sh`) in a fresh PTY rooted at `cwd`.
        pub fn spawn(cwd: PathBuf) -> io::Result<Self> {
            let mut nonce = [0u8; 32];
            getrandom::getrandom(&mut nonce)
                .map_err(|error| io::Error::other(error.to_string()))?;
            use sha2::{Digest, Sha256};
            let instance_id = format!("{:x}", Sha256::digest(nonce));
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
            let shell_path = resolve_shell_path(&shell)?;
            let shell_c = CString::new(shell_path.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid $SHELL"))?;
            let cwd_c = CString::new(cwd.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid cwd"))?;
            // Pre-build argv and env arrays before `fork()` so the child performs
            // zero heap allocations and never calls non-async-signal-safe `putenv`.
            let argv = [shell_c.as_ptr(), std::ptr::null()];
            let (env_entries, env_ptrs) = build_exec_env();
            let _keep_env_alive = &env_entries;

            let master = open_pty_master()?;
            // SAFETY: `master` is an open PTY master uniquely owned here.
            if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
                let error = io::Error::last_os_error();
                // SAFETY: `master` is uniquely owned here and not yet shared.
                unsafe { libc::close(master) };
                return Err(error);
            }
            let slave_name_c = match pty_slave_name(master) {
                Ok(name) => name,
                Err(error) => {
                    // SAFETY: `master` is uniquely owned here and not yet shared.
                    unsafe { libc::close(master) };
                    return Err(error);
                }
            };

            // Fork only after all strings and pointer arrays are ready so the
            // child executes exclusively async-signal-safe calls before `execve`.
            // SAFETY: called in normal process context (not a signal handler).
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                let error = io::Error::last_os_error();
                // SAFETY: `fork` failed, so `master` remains uniquely owned here.
                unsafe { libc::close(master) };
                return Err(error);
            }
            if pid == 0 {
                // SAFETY: child executes async-signal-safe setup calls using
                // pre-allocated NUL-terminated buffers and pointer arrays, then
                // replaces its image via `execve` or terminates via `_exit`.
                unsafe {
                    libc::setsid();
                    let mut slave =
                        libc::open(slave_name_c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
                    if slave < 0 {
                        slave = libc::open(slave_name_c.as_ptr(), libc::O_RDWR);
                    }
                    if slave < 0 {
                        libc::_exit(127);
                    }
                    let fd_flags = libc::fcntl(slave, libc::F_GETFD);
                    if fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) == 0 {
                        libc::fcntl(slave, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                    }
                    libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0);
                    if slave != 0 {
                        libc::dup2(slave, 0);
                    }
                    if slave != 1 {
                        libc::dup2(slave, 1);
                    }
                    if slave != 2 {
                        libc::dup2(slave, 2);
                    }
                    if slave <= 2 {
                        // `dup2(fd, fd)` is a no-op and preserves FD_CLOEXEC.
                        let stdio_flags = libc::fcntl(slave, libc::F_GETFD);
                        if stdio_flags >= 0 {
                            libc::fcntl(slave, libc::F_SETFD, stdio_flags & !libc::FD_CLOEXEC);
                        }
                    } else {
                        libc::close(slave);
                    }
                    libc::close(master);
                    let _ = libc::chdir(cwd_c.as_ptr());
                    libc::execve(shell_c.as_ptr(), argv.as_ptr(), env_ptrs.as_ptr());
                    libc::_exit(127);
                }
            }
            let _ = _keep_env_alive;

            // SAFETY: setting O_NONBLOCK on a master fd this process owns.
            unsafe {
                let flags = libc::fcntl(master, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }

            let (tx, rx) = mpsc::sync_channel(OUTPUT_QUEUE_CHUNKS);
            let reader_stop = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&reader_stop);
            let reader = std::thread::spawn(move || {
                let mut buffer = [0u8; OUTPUT_CHUNK_BYTES];
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    // SAFETY: `master` stays open until this thread is joined in
                    // `Inner::drop`, so it is never reused underneath us.
                    let read = unsafe {
                        libc::read(
                            master,
                            buffer.as_mut_ptr() as *mut libc::c_void,
                            buffer.len(),
                        )
                    };
                    if read > 0 {
                        if !queue_output(&tx, buffer[..read as usize].to_vec(), &stop) {
                            break;
                        }
                    } else if read == 0 {
                        break;
                    } else {
                        let error = io::Error::last_os_error();
                        match error.kind() {
                            io::ErrorKind::Interrupted => continue,
                            io::ErrorKind::WouldBlock => {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                            }
                            _ => break,
                        }
                    }
                }
            });

            Ok(Self {
                inner: Arc::new(Mutex::new(Inner {
                    instance_id,
                    local_size: None,
                    master,
                    child: pid,
                    exited: false,
                    lifecycle_dirty: false,
                    cwd,
                    screen: Screen::new(),
                    pending: Vec::new(),
                    input: Vec::new(),
                    rx,
                    reader_stop,
                    reader: Some(reader),
                })),
            })
        }

        pub fn cwd(&self) -> PathBuf {
            self.inner
                .lock()
                .map(|inner| inner.cwd.clone())
                .unwrap_or_default()
        }

        /// Drain pending output into the screen. Returns whether anything
        /// changed so the caller can mark the frame dirty.
        pub fn pump(&mut self) -> bool {
            let Ok(mut inner) = self.inner.lock() else {
                return false;
            };
            let mut changed = false;
            for _ in 0..PUMP_CHUNKS {
                let Ok(chunk) = inner.rx.try_recv() else {
                    break;
                };
                // Split the borrow so the parser can touch both fields.
                let Inner {
                    screen, pending, ..
                } = &mut *inner;
                pending.extend_from_slice(&chunk);
                feed(screen, pending);
                changed = true;
            }
            if running(&mut inner) {
                let _ = flush_input(&mut inner);
            }
            changed |= std::mem::take(&mut inner.lifecycle_dirty);
            changed
        }

        pub fn write_input(&mut self, bytes: &[u8]) {
            if bytes.is_empty() {
                return;
            }
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if !running(&mut inner) {
                return;
            }
            inner.input.extend_from_slice(bytes);
            let _ = flush_input(&mut inner);
        }

        pub fn instance_id(&self) -> String {
            self.inner
                .lock()
                .map(|inner| inner.instance_id.clone())
                .unwrap_or_default()
        }

        pub fn is_running(&self) -> bool {
            self.inner
                .lock()
                .map(|mut inner| running(&mut inner))
                .unwrap_or(false)
        }

        pub fn size(&self) -> io::Result<(u16, u16)> {
            let inner = self
                .inner
                .lock()
                .map_err(|_| io::Error::other("PTY lock unavailable"))?;
            let mut size = libc::winsize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: the owned master fd and output winsize stay valid under the lock.
            if unsafe { libc::ioctl(inner.master, libc::TIOCGWINSZ as libc::c_ulong, &mut size) }
                < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok((size.ws_row, size.ws_col))
        }

        /// Remote admission is bounded even when the slave is not reading.
        pub fn try_write_input(&mut self, bytes: &[u8]) -> io::Result<()> {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| io::Error::other("PTY lock unavailable"))?;
            if !running(&mut inner) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "PTY shell exited",
                ));
            }
            if bytes.is_empty()
                || bytes.len() > 4096
                || inner.input.len().saturating_add(bytes.len()) > 16 * 1024
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "PTY input queue full",
                ));
            }
            inner.input.extend_from_slice(bytes);
            flush_input(&mut inner)
        }

        pub fn try_resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
            if rows == 0 || cols == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid PTY size",
                ));
            }
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| io::Error::other("PTY lock unavailable"))?;
            if !running(&mut inner) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "PTY shell exited",
                ));
            }
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: the owned master fd and winsize remain valid under the lock.
            if unsafe { libc::ioctl(inner.master, libc::TIOCSWINSZ as libc::c_ulong, &size) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn resize(&mut self, rows: u16, cols: u16) {
            if rows == 0 || cols == 0 {
                return;
            }
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            // A remote size remains effective until desktop geometry changes,
            // rather than being immediately overwritten by the next redraw.
            if inner.local_size == Some((rows, cols)) {
                return;
            }
            inner.local_size = Some((rows, cols));
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: `master` is an open PTY master; `size` is a valid winsize.
            unsafe {
                libc::ioctl(inner.master, libc::TIOCSWINSZ as libc::c_ulong, &size);
            }
        }

        /// Bounded last `rows` lines of the screen.
        pub fn content(&self, rows: usize) -> String {
            let Ok(inner) = self.inner.lock() else {
                return String::new();
            };
            inner.screen.content(rows)
        }

        pub fn remote_content(&self, rows: usize) -> String {
            let Ok(inner) = self.inner.lock() else {
                return String::new();
            };
            inner.screen.remote_content(rows)
        }

        /// Live cursor as `(column, row)` in display cells.
        pub fn cursor(&self) -> (usize, usize) {
            let Ok(inner) = self.inner.lock() else {
                return (0, 0);
            };
            (inner.screen.col, inner.screen.row)
        }

        /// Number of screen lines (scrollback included).
        pub fn line_count(&self) -> usize {
            let Ok(inner) = self.inner.lock() else {
                return 1;
            };
            inner.screen.lines.len().max(1)
        }

        /// Returns `true` when the PTY application is using the alternate screen
        /// (`?1049h`, `?1047h`, or `?47h`), allowing chrome to reclaim the right
        /// scrollbar gutter automatically.
        pub fn in_alt_screen(&self) -> bool {
            let Ok(inner) = self.inner.lock() else {
                return false;
            };
            inner.screen.in_alt_screen()
        }

        /// Child shell leader PID, if still running.
        pub fn child_pid(&self) -> Option<u32> {
            let inner = self.inner.lock().ok()?;
            (!inner.exited).then(|| u32::try_from(inner.child).ok())?
        }

        /// Current foreground process group on the PTY slave (`tcgetpgrp`), if any.
        pub fn foreground_pgid(&self) -> Option<u32> {
            let inner = self.inner.lock().ok()?;
            if inner.exited {
                return None;
            }
            // SAFETY: `inner.master` is an open PTY master owned while locked.
            let pgid = unsafe { libc::tcgetpgrp(inner.master) };
            u32::try_from(pgid).ok().filter(|&id| id > 0)
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            // A slave descendant may keep the master readable/EAGAIN after the
            // shell exits. Stop the nonblocking reader before joining it.
            self.reader_stop.store(true, Ordering::Release);
            if running(self) {
                signal_group_or_child(self.child, libc::SIGHUP);
                signal_group_or_child(self.child, libc::SIGTERM);
                let deadline = Instant::now() + TEARDOWN_GRACE;
                while Instant::now() < deadline {
                    if !running(self) {
                        break;
                    }
                    std::thread::sleep(TEARDOWN_POLL);
                }
                if running(self) {
                    signal_group_or_child(self.child, libc::SIGKILL);
                    let mut status = 0;
                    loop {
                        // SAFETY: `self.child` is still unreaped and owned by `Inner`;
                        // `status` is valid writable stack storage.
                        let rc = unsafe { libc::waitpid(self.child, &mut status, 0) };
                        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                            continue;
                        }
                        break;
                    }
                    self.exited = true;
                }
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
            // SAFETY: closing a master fd owned exactly once.
            unsafe {
                libc::close(self.master);
            }
        }
    }

    /// Map a crossterm key to the bytes a terminal would send. Returns `None`
    /// for chords the TUI keeps for itself.
    pub fn key_bytes(
        code: &crossterm::event::KeyCode,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        if modifiers.contains(KeyModifiers::ALT) {
            return None;
        }
        let bytes = match code {
            KeyCode::Char(c) => {
                if ctrl {
                    // Only forward control chords a shell actually uses; the
                    // rest belong to the TUI (tabs, close pane, editor, ...).
                    let lower = c.to_ascii_lowercase();
                    match lower {
                        'c' | 'd' | 'z' | 'a' | 'e' | 'l' => vec![(lower as u8) - b'a' + 1],
                        _ => return None,
                    }
                } else {
                    c.to_string().into_bytes()
                }
            }
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            KeyCode::Esc => vec![0x1b],
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::PageUp => b"\x1b[5~".to_vec(),
            KeyCode::PageDown => b"\x1b[6~".to_vec(),
            KeyCode::Insert => b"\x1b[2~".to_vec(),
            KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::F(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => return None,
        };
        Some(bytes)
    }

    #[cfg(test)]
    mod output_bounds_tests {
        use super::*;

        #[test]
        fn queue_backpressure_preserves_bytes_and_stop_cancels_full_queue() {
            let (tx, rx) = mpsc::sync_channel(OUTPUT_QUEUE_CHUNKS);
            let stop = Arc::new(AtomicBool::new(false));
            for index in 0..OUTPUT_QUEUE_CHUNKS {
                assert!(queue_output(
                    &tx,
                    vec![index as u8; OUTPUT_CHUNK_BYTES],
                    &stop
                ));
            }
            assert!(matches!(tx.try_send(vec![255]), Err(TrySendError::Full(_))));
            let (ready_tx, ready_rx) = mpsc::channel();
            let worker_stop = Arc::clone(&stop);
            let worker = std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                queue_output(&tx, vec![255; OUTPUT_CHUNK_BYTES], &worker_stop)
            });
            ready_rx.recv().unwrap();
            assert_eq!(rx.recv().unwrap(), vec![0; OUTPUT_CHUNK_BYTES]);
            assert!(worker.join().unwrap());
            for index in 1..OUTPUT_QUEUE_CHUNKS {
                assert_eq!(rx.recv().unwrap(), vec![index as u8; OUTPUT_CHUNK_BYTES]);
            }
            assert_eq!(rx.recv().unwrap(), vec![255; OUTPUT_CHUNK_BYTES]);

            let (tx, _rx) = mpsc::sync_channel(1);
            tx.send(vec![1]).unwrap();
            let worker_stop = Arc::clone(&stop);
            let (done_tx, done_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                done_tx
                    .send(queue_output(&tx, vec![2], &worker_stop))
                    .unwrap();
            });
            stop.store(true, Ordering::Release);
            assert!(
                !done_rx
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .unwrap()
            );
            worker.join().unwrap();
        }

        #[test]
        fn oversized_incomplete_escape_is_bounded_and_not_reinterpreted_as_text() {
            for prefix in [b"\x1b]".as_slice(), b"\x1b[".as_slice()] {
                let mut screen = Screen::new();
                let mut pending = prefix.to_vec();
                pending.extend(vec![b'1'; MAX_ESCAPE_BYTES + 1]);
                feed(&mut screen, &mut pending);
                assert!(pending.is_empty());
                assert_eq!(screen.content(64), "");
                for _ in 0..20 {
                    pending.extend(vec![b'2'; OUTPUT_CHUNK_BYTES]);
                    feed(&mut screen, &mut pending);
                    assert!(pending.is_empty());
                }
                pending.extend(if prefix[1] == b']' {
                    b"\x1b".as_slice()
                } else {
                    b"m".as_slice()
                });
                feed(&mut screen, &mut pending);
                pending.extend(if prefix[1] == b']' {
                    b"\\visible".as_slice()
                } else {
                    b"visible".as_slice()
                });
                feed(&mut screen, &mut pending);
                assert_eq!(screen.content(64), "visible");
                assert!(pending.is_empty());
            }
        }

        #[test]
        fn one_pump_consumes_only_its_budget_and_keeps_the_remaining_fifo() {
            let root = tempfile::tempdir().unwrap();
            let mut shell = PtyShell::spawn(root.path().to_path_buf()).unwrap();
            let (tx, rx) = mpsc::sync_channel(OUTPUT_QUEUE_CHUNKS);
            shell.inner.lock().unwrap().rx = rx;
            for index in 0..OUTPUT_QUEUE_CHUNKS {
                tx.send(format!("{index}\n").into_bytes()).unwrap();
            }
            assert!(shell.pump());
            let inner = shell.inner.lock().unwrap();
            assert_eq!(inner.screen.lines.len(), PUMP_CHUNKS + 1);
            for index in PUMP_CHUNKS..OUTPUT_QUEUE_CHUNKS {
                assert_eq!(
                    inner.rx.try_recv().unwrap(),
                    format!("{index}\n").into_bytes()
                );
            }
            assert!(inner.rx.try_recv().is_err());
        }

        #[test]
        fn spawned_master_has_cloexec_and_pre_fork_term_env() {
            let root = tempfile::tempdir().unwrap();
            let mut shell = PtyShell::spawn(root.path().to_path_buf()).unwrap();
            let master = shell.inner.lock().unwrap().master;
            // SAFETY: `master` is open while `shell` is alive.
            let fd_flags = unsafe { libc::fcntl(master, libc::F_GETFD) };
            assert!(fd_flags >= 0, "F_GETFD failed");
            assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "master missing FD_CLOEXEC");

            let deadline = Instant::now() + Duration::from_secs(10);
            shell.write_input(b"echo TERM_VAL=$TERM\r");
            let mut text = String::new();
            while Instant::now() < deadline {
                shell.pump();
                text = shell.content(200);
                if text.contains("TERM_VAL=xterm-256color") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                text.contains("TERM_VAL=xterm-256color"),
                "missing TERM in shell output: {text:?}"
            );
        }

        #[test]
        fn drop_tears_down_process_group_after_grace_period() {
            let root = tempfile::tempdir().unwrap();
            let mut shell = PtyShell::spawn(root.path().to_path_buf()).unwrap();
            let leader_pid = shell.inner.lock().unwrap().child;
            shell.write_input(
                b"exec /bin/sh -c 'trap \"\" HUP TERM; sleep 60 & echo BG_PID=$!; wait'\r",
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut bg_pid = None;
            while Instant::now() < deadline {
                shell.pump();
                let text = shell.content(200);
                for after in text.split("BG_PID=").skip(1) {
                    let digits: String =
                        after.chars().take_while(|ch| ch.is_ascii_digit()).collect();
                    if let Ok(pid) = digits.parse::<libc::pid_t>()
                        && pid > 1
                    {
                        bg_pid = Some(pid);
                        break;
                    }
                }
                if bg_pid.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let bg_pid = bg_pid.expect("background descendant PID not observed");
            let started = Instant::now();
            drop(shell);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "teardown exceeded bound: {:?}",
                started.elapsed()
            );

            // Wait briefly for the kernel to reap the killed background process.
            let reap_deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // SAFETY: signal 0 only probes process existence.
                let leader_rc = unsafe { libc::kill(leader_pid, 0) };
                let leader_err = io::Error::last_os_error().raw_os_error();
                // SAFETY: signal 0 only probes process existence.
                let bg_rc = unsafe { libc::kill(bg_pid, 0) };
                let bg_err = io::Error::last_os_error().raw_os_error();
                let leader_gone = leader_rc != 0 && leader_err == Some(libc::ESRCH);
                let bg_gone = bg_rc != 0 && bg_err == Some(libc::ESRCH);
                if leader_gone && bg_gone {
                    break;
                }
                if Instant::now() >= reap_deadline {
                    panic!(
                        "process group leaked after Drop: leader_gone={leader_gone}, bg_gone={bg_gone}"
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        #[test]
        fn peer_uid_matches_current_euid_on_unix_stream_pair() {
            use std::os::{fd::AsRawFd, unix::net::UnixStream};
            let (left, _right) = UnixStream::pair().unwrap();
            let uid = peer_uid(left.as_raw_fd()).unwrap();
            assert_eq!(uid, current_euid());
        }
    }
}

#[cfg(not(unix))]
mod fallback {
    use std::io;
    use std::path::PathBuf;

    #[derive(Clone, Debug)]
    pub struct PtyShell;

    impl PtyShell {
        pub fn is_running(&self) -> bool {
            false
        }
        pub fn instance_id(&self) -> String {
            String::new()
        }
        pub fn size(&self) -> io::Result<(u16, u16)> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY unavailable",
            ))
        }
        pub fn try_write_input(&mut self, _bytes: &[u8]) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY unavailable",
            ))
        }
        pub fn try_resize(&mut self, _rows: u16, _cols: u16) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY unavailable",
            ))
        }
        pub fn spawn(_cwd: PathBuf) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "interactive shell requires a unix pseudo-terminal",
            ))
        }

        pub fn cwd(&self) -> PathBuf {
            PathBuf::new()
        }

        pub fn pump(&mut self) -> bool {
            false
        }

        pub fn write_input(&mut self, _bytes: &[u8]) {}

        pub fn resize(&mut self, _rows: u16, _cols: u16) {}

        pub fn content(&self, _rows: usize) -> String {
            String::new()
        }

        pub fn remote_content(&self, _rows: usize) -> String {
            String::new()
        }

        pub fn cursor(&self) -> (usize, usize) {
            (0, 0)
        }

        pub fn line_count(&self) -> usize {
            1
        }

        pub fn in_alt_screen(&self) -> bool {
            false
        }

        pub fn child_pid(&self) -> Option<u32> {
            None
        }

        pub fn foreground_pgid(&self) -> Option<u32> {
            None
        }
    }

    pub fn key_bytes(
        code: &crossterm::event::KeyCode,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        if modifiers.contains(KeyModifiers::ALT) {
            return None;
        }
        let bytes = match code {
            KeyCode::Char(c) => {
                if ctrl {
                    let lower = c.to_ascii_lowercase();
                    match lower {
                        'c' | 'd' | 'z' | 'a' | 'e' | 'l' => vec![(lower as u8) - b'a' + 1],
                        _ => return None,
                    }
                } else {
                    c.to_string().into_bytes()
                }
            }
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            KeyCode::Esc => vec![0x1b],
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::PageUp => b"\x1b[5~".to_vec(),
            KeyCode::PageDown => b"\x1b[6~".to_vec(),
            KeyCode::Insert => b"\x1b[2~".to_vec(),
            KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::F(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => return None,
        };
        Some(bytes)
    }
}

/// Resolve the shell working directory from an ordered candidate list.
pub fn resolve_cwd(candidates: impl IntoIterator<Item = PathBuf>) -> PathBuf {
    for candidate in candidates {
        if candidate.is_dir() {
            return candidate;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn render(bytes: &[u8]) -> String {
        let mut screen = imp::Screen::new();
        let mut pending = bytes.to_vec();
        imp::feed(&mut screen, &mut pending);
        screen.content(screen.lines.len())
    }

    #[cfg(unix)]
    #[test]
    fn backspace_moves_the_cursor_and_never_erases() {
        // Backspace only moves; the glyphs stay until overwritten.
        assert_eq!(render(b"abc\x08\x08"), "abc");
        // Writing after moving left overwrites in place.
        assert_eq!(render(b"ab\x08X"), "aX");
    }

    #[cfg(unix)]
    #[test]
    fn wide_characters_use_two_cells_and_cursor_tracks_them() {
        let mut screen = imp::Screen::new();
        let mut pending = "你好".to_string().into_bytes();
        pending.push(0x08);
        imp::feed(&mut screen, &mut pending);
        assert_eq!(screen.content(10), "你好");
        // Backspace moves exactly one cell (into the second glyph).
        assert_eq!(screen.col, 3);
    }

    #[cfg(unix)]
    #[test]
    fn zle_wide_erase_sequence_removes_one_glyph() {
        // zsh zle erases a wide glyph with two single-cell backspaces, two
        // spaces, then two more backspaces — exactly as observed on the wire.
        let mut bytes = "echo 你好世界".as_bytes().to_vec();
        bytes.extend_from_slice(b"\x08\x08  \x08\x08");
        assert_eq!(render(&bytes), "echo 你好世");
    }

    #[cfg(unix)]
    #[test]
    fn carriage_return_overwrites_and_csi_erase_line_clears() {
        assert_eq!(render(b"progress 10%\rprogress 100%"), "progress 100%");
        assert_eq!(render(b"stale\r\x1b[Kfresh"), "fresh");
        assert_eq!(render(b"keep\x1b[K"), "keep");
        assert_eq!(render(b"abc\x1b[2K\rxyz"), "xyz");
    }

    #[cfg(unix)]
    #[test]
    fn osc_title_is_ignored() {
        assert_eq!(render(b"\x1b]0;title\x07hello"), "hello");
    }

    #[cfg(all(unix, feature = "remote"))]
    #[test]
    fn remote_screen_reassembles_soft_wrap_before_secret_redaction() {
        let mut screen = imp::Screen::new();
        let mut pending =
            format!("{}api_key=WRAPPED_SECRET\nvisible", "x".repeat(509)).into_bytes();
        imp::feed(&mut screen, &mut pending);
        let local = screen.content(64);
        assert!(local.contains("api\n_key=WRAPPED_SECRET"));
        let remote = screen.remote_content(64);
        assert!(remote.contains("api_key=WRAPPED_SECRET"));
        let projected = crate::remote::terminal::screen("p", "s", "t", 0, &remote, &[]);
        assert!(
            !projected["text"]
                .as_str()
                .unwrap()
                .contains("WRAPPED_SECRET")
        );
        assert!(projected["text"].as_str().unwrap().contains("visible"));
        assert_eq!(screen.content(64), local);
        // A display window starting inside the logical line must include its prefix.
        assert!(screen.remote_content(2).contains("api_key="));
    }

    #[cfg(unix)]
    #[test]
    fn remote_screen_with_lost_wrap_prefix_withholds_until_hard_newline() {
        let mut screen = imp::Screen::new();
        let mut pending = format!("api_key={}\nvisible", "x".repeat(512 * 4001)).into_bytes();
        imp::feed(&mut screen, &mut pending);
        let remote = screen.remote_content(64);
        assert_eq!(remote, "<terminal line prefix unavailable>\nvisible");
        assert!(screen.content(64).contains('x'));
    }

    #[cfg(unix)]
    #[test]
    fn remote_wrap_metadata_survives_erase_and_cursor_rewrites() {
        let mut screen = imp::Screen::new();
        let mut pending = format!("{}wrapped", "x".repeat(512)).into_bytes();
        imp::feed(&mut screen, &mut pending);
        let mut pending = b"\x1b[2Jfresh\nnext".to_vec();
        imp::feed(&mut screen, &mut pending);
        assert_eq!(screen.remote_content(64), "fresh\nnext");
        let mut pending = b"\x1b[1;1Hreset\x1b[J".to_vec();
        imp::feed(&mut screen, &mut pending);
        assert_eq!(screen.remote_content(64), "reset");
    }

    #[test]
    fn resolve_cwd_prefers_the_first_existing_directory() {
        let dir = std::env::temp_dir();
        let missing = dir.join("zenpi-definitely-missing-dir");
        assert_eq!(resolve_cwd([missing.clone(), dir.clone()]), dir);
        assert_eq!(
            resolve_cwd([missing, PathBuf::from(".")]),
            PathBuf::from(".")
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_runs_a_real_command_in_the_requested_cwd() {
        let dir = std::env::temp_dir();
        let mut shell = PtyShell::spawn(dir.clone()).expect("spawn shell");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && shell.content(200).trim().is_empty() {
            shell.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        shell.write_input(b"pwd; echo ZENPI_PTY_OK\r");
        let mut text = String::new();
        while std::time::Instant::now() < deadline {
            shell.pump();
            text = shell.content(200);
            if text.contains("ZENPI_PTY_OK") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(text.contains("ZENPI_PTY_OK"), "no shell output: {text:?}");
        assert_eq!(shell.cwd(), dir);
    }

    #[cfg(unix)]
    #[test]
    fn alt_screen_modes_toggle_and_restore_primary_buffer() {
        for (enter, leave) in [
            (b"\x1b[?1049h".as_slice(), b"\x1b[?1049l".as_slice()),
            (b"\x1b[?1047h".as_slice(), b"\x1b[?1047l".as_slice()),
            (b"\x1b[?47h".as_slice(), b"\x1b[?47l".as_slice()),
            (b"\x1b[?1;1049h".as_slice(), b"\x1b[?1049;1l".as_slice()),
        ] {
            let mut screen = imp::Screen::new();
            assert!(!screen.in_alt_screen());
            let mut pending = b"primary line".to_vec();
            imp::feed(&mut screen, &mut pending);
            assert_eq!(screen.content(10), "primary line");
            assert_eq!(screen.col, 12);

            let mut pending = enter.to_vec();
            pending.extend_from_slice(b"vim buffer");
            imp::feed(&mut screen, &mut pending);
            assert!(screen.in_alt_screen());
            assert_eq!(screen.content(10), "vim buffer");

            let mut pending = leave.to_vec();
            imp::feed(&mut screen, &mut pending);
            assert!(!screen.in_alt_screen());
            assert_eq!(screen.content(10), "primary line");
            assert_eq!(screen.col, 12);
        }
    }

    #[cfg(unix)]
    #[test]
    fn combining_marks_attach_to_preceding_ascii_and_wide_cells() {
        let mut screen = imp::Screen::new();
        // `e` + U+0301 (combining acute) + `x` occupies 2 display cells, not 3.
        let mut pending = "cafe\u{0301}x".as_bytes().to_vec();
        imp::feed(&mut screen, &mut pending);
        assert_eq!(screen.content(10), "cafe\u{0301}x");
        assert_eq!(screen.col, 5);

        // Overwriting the accented cell clears stale combining marks.
        let mut pending = b"\x08\x08E".to_vec();
        imp::feed(&mut screen, &mut pending);
        assert_eq!(screen.content(10), "cafEx");

        // Combining mark after a 2-cell wide glyph attaches to its base cell.
        let mut wide = imp::Screen::new();
        let mut pending = "か\u{3099}!".as_bytes().to_vec();
        imp::feed(&mut wide, &mut pending);
        assert_eq!(wide.content(10), "か\u{3099}!");
        assert_eq!(wide.col, 3);
    }

    #[test]
    fn background_agent_tracker_lazy_probes_and_covers_all_four_states() {
        use std::collections::HashMap;

        struct MockProbe {
            live: HashMap<AgentProcess, u32>,
            calls: usize,
        }

        impl ProcessGroupProbe for MockProbe {
            fn live_group(&mut self, _shell_pid: u32, process: AgentProcess) -> Option<u32> {
                self.calls += 1;
                self.live.get(&process).copied()
            }
        }

        let shell_pid = 100;
        let agent_a = AgentProcess {
            pid: 200,
            start_token: 1111,
        };
        let agent_b = AgentProcess {
            pid: 300,
            start_token: 2222,
        };
        let reused_pid_a = AgentProcess {
            pid: 200,
            start_token: 9999,
        };

        let mut probe = MockProbe {
            live: HashMap::from([(agent_a, 200)]),
            calls: 0,
        };
        let mut tracker = BackgroundAgentTracker::new();

        // Foreground frames incur ZERO OS probes.
        assert_eq!(
            tracker.observe(shell_pid, Some(200), Some(agent_a), &mut probe),
            AgentJobStatus::Unknown
        );
        for _ in 0..20 {
            assert_eq!(
                tracker.observe(shell_pid, Some(200), Some(agent_a), &mut probe),
                AgentJobStatus::Unknown
            );
        }
        assert_eq!(probe.calls, 0);
        assert!(!tracker.in_background());

        // Ctrl-Z suspends agent_a: foreground returns to shell_pid (100), probe fires lazily.
        assert_eq!(
            tracker.observe(shell_pid, Some(shell_pid), None, &mut probe),
            AgentJobStatus::Background
        );
        assert_eq!(probe.calls, 1);
        assert!(tracker.in_background());
        assert_eq!(tracker.tracked(), Some(agent_a));

        // Another agent starts in foreground while agent_a stays suspended -> ReplacedInFront.
        assert_eq!(
            tracker.observe(shell_pid, Some(300), Some(agent_b), &mut probe),
            AgentJobStatus::ReplacedInFront
        );
        assert_eq!(tracker.tracked(), Some(agent_a));
        assert!(tracker.in_background());

        // Resuming agent_a to foreground returns to Unknown with zero extra probes.
        let calls_before_fg = probe.calls;
        assert_eq!(
            tracker.observe(shell_pid, Some(200), Some(agent_a), &mut probe),
            AgentJobStatus::Unknown
        );
        assert_eq!(probe.calls, calls_before_fg);
        assert!(!tracker.in_background());

        // Suspend again, then PID 200 dies and is reused with a different start_token!
        assert_eq!(
            tracker.observe(shell_pid, Some(shell_pid), None, &mut probe),
            AgentJobStatus::Background
        );
        probe.live.remove(&agent_a);
        probe.live.insert(reused_pid_a, 200);
        assert_eq!(
            tracker.observe(shell_pid, Some(shell_pid), None, &mut probe),
            AgentJobStatus::ExitedInBackground
        );
        assert!(!tracker.in_background());
        assert_eq!(tracker.tracked(), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn os_process_identity_resolves_current_process_and_guards_start_token() {
        let pid = std::process::id();
        let (identity, pgid) = os_process_identity(pid).expect("current process identity");
        assert_eq!(identity.pid, pid);
        assert!(identity.start_token > 0);
        assert!(pgid > 0);

        let mut probe = OsProcessGroupProbe;
        assert_eq!(probe.live_group(0, identity), Some(pgid));
        let wrong_token = AgentProcess {
            pid,
            start_token: identity.start_token.wrapping_add(1),
        };
        assert_eq!(probe.live_group(0, wrong_token), None);
    }
}
