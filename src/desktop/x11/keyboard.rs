use super::*;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use x11rb::{
    connection::RequestConnection,
    protocol::xkb::{self, ConnectionExt as _},
};

static REPEAT_GAP_MS: LazyLock<AtomicU64> = LazyLock::new(|| {
    AtomicU64::new(
        std::env::var("DESKDIVE_X11_REPEAT_KEY_GAP_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(18),
    )
});

impl X11Desktop {
    /// Process-wide XTest text pacing. Zero disables the repeat delay.
    pub fn set_repeat_key_gap_ms(ms: u64) {
        REPEAT_GAP_MS.store(ms, Ordering::Relaxed);
    }
}

fn repeat_gap_ms(previous: Option<u8>, code: u8) -> u64 {
    if previous == Some(code) {
        REPEAT_GAP_MS.load(Ordering::Relaxed)
    } else {
        0
    }
}

const SHIFT: u32 = 0xffe1;
pub(crate) const ESCAPE: u32 = 0xff1b;
pub(crate) const RETURN: u32 = 0xff0d;
pub(crate) const BACKSPACE: u32 = 0xff08;

fn symbol(key: &str) -> Option<u32> {
    let lower = key.to_ascii_lowercase();
    Some(match lower.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => SHIFT,
        "alt" => 0xffe9,
        "super" | "win" | "meta" | "cmd" => 0xffeb,
        "esc" | "escape" => ESCAPE,
        "enter" | "return" => RETURN,
        "backspace" => BACKSPACE,
        "delete" | "del" => 0xffff,
        "tab" => 0xff09,
        "space" => 0x20,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if s.chars().count() == 1 => char_symbol(s.chars().next()?),
        s if s.starts_with('f') => {
            0xffbd
                + s[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=24).contains(n))?
        }
        _ => return None,
    })
}

fn char_symbol(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => RETURN,
        '\t' => 0xff09,
        '\u{8}' => BACKSPACE,
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x01000000 | ch as u32,
    }
}

pub(crate) fn symbol_char(sym: u32) -> Option<char> {
    // X11's legacy Cyrillic block is in KOI order, not Unicode order.
    const CYRILLIC: &str = concat!(
        "ђѓёєѕіїјљњћќґўџ№ЂЃЁЄЅІЇЈЉЊЋЌҐЎЏ",
        "юабцдефгхийклмнопярстужвьызшэщчъ",
        "ЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ"
    );
    match sym {
        0x20..=0x7e | 0xa0..=0xff | 0x01000000..=0x0110ffff => char::from_u32(sym & 0x00ffffff),
        0x06a1..=0x06ff => CYRILLIC.chars().nth((sym - 0x06a1) as usize),
        _ => None,
    }
}

pub(crate) fn enable_xkb(conn: &RustConnection) -> bool {
    conn.xkb_use_extension(1, 0)
        .is_ok_and(|cookie| cookie.reply().is_ok_and(|reply| reply.supported))
}

fn keysyms(conn: &RustConnection, first: u8, count: u8) -> XResult<Vec<xkb::KeySymMap>> {
    let reply = conn
        .send_trait_request_with_reply(xkb::GetMapRequest {
            device_spec: xkb::ID::USE_CORE_KBD.into(),
            partial: xkb::MapPart::KEY_SYMS,
            first_key_sym: first,
            n_key_syms: count,
            ..Default::default()
        })?
        .reply()?;
    reply.map.syms_rtrn.ok_or_else(|| "XKB keysyms".into())
}

fn levels(key: &xkb::KeySymMap, group: u8) -> &[u32] {
    // One-group keys (including temporary bindings) are shared by all layouts.
    let width = usize::from(key.width);
    let start = if key.syms.len() <= width {
        0
    } else {
        usize::from(group) * width
    };
    key.syms
        .get(start..start + width.min(2))
        .unwrap_or_default()
}

fn lookup_group(
    keys: &[xkb::KeySymMap],
    first: u8,
    active: u8,
    ch: char,
) -> Option<(u8, bool, i16)> {
    let sym = char_symbol(ch);
    let find = |group| {
        keys.iter().enumerate().find_map(|(i, key)| {
            let level = levels(key, group)
                .iter()
                .position(|&s| s == sym || symbol_char(s) == Some(ch))?;
            Some((
                first + i as u8,
                level == 1,
                i16::from(group) - i16::from(active),
            ))
        })
    };
    find(active).or_else(|| (0..4).filter(|&g| g != active).find_map(find))
}

struct Map {
    first: u8,
    reply: xproto::GetKeyboardMappingReply,
}

impl Map {
    fn read(conn: &RustConnection) -> XResult<Self> {
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        Ok(Self {
            first,
            reply: conn.get_keyboard_mapping(first, count)?.reply()?,
        })
    }

    fn entries(&self) -> impl DoubleEndedIterator<Item = (u8, &[u32])> {
        self.reply
            .keysyms
            .chunks_exact(usize::from(self.reply.keysyms_per_keycode))
            .enumerate()
            .map(|(i, row)| (self.first + i as u8, row))
    }

    fn lookup(&self, symbol: u32) -> Option<(u8, bool)> {
        self.entries().find_map(|(code, row)| {
            if row[0] == symbol {
                Some((code, false))
            } else if row.get(1) == Some(&symbol) {
                Some((code, true))
            } else {
                None
            }
        })
    }
}

pub(super) fn escape(conn: &RustConnection) -> XResult<u8> {
    Map::read(conn)?
        .lookup(ESCAPE)
        .map(|v| v.0)
        .ok_or_else(|| "XK_Escape".into())
}

fn send(conn: &RustConnection, code: u8, pressed: bool) -> XResult<()> {
    let event = if pressed {
        xproto::KEY_PRESS_EVENT
    } else {
        xproto::KEY_RELEASE_EVENT
    };
    conn.xtest_fake_input(event, code, 0, x11rb::NONE, 0, 0, 0)?
        .check()?;
    Ok(())
}

pub(super) fn key(conn: &RustConnection, key: &str, pressed: bool) -> Result<(), DesktopError> {
    let map = Map::read(conn).map_err(backend)?;
    let (code, _) = symbol(key)
        .and_then(|sym| map.lookup(sym))
        .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
    send(conn, code, pressed).map_err(backend)
}

fn latch(conn: &RustConnection, delta: i16) -> XResult<()> {
    conn.send_trait_request_without_reply(xkb::LatchLockStateRequest {
        device_spec: xkb::ID::USE_CORE_KBD.into(),
        latch_group: true,
        group_latch: delta as u16,
        ..Default::default()
    })?
    .check()?;
    Ok(())
}

fn tap(conn: &RustConnection, code: u8, delta: i16) -> XResult<()> {
    // A relative latch is consumed by the next key press without changing
    // the user's group lock. Never yield between the latch and that press.
    if delta != 0 {
        latch(conn, delta)?;
    }
    if let Err(e) = send(conn, code, true) {
        if delta != 0 {
            let _ = latch(conn, -delta);
        }
        return Err(e);
    }
    send(conn, code, false)
}

// X11 sends a keycode, not the keysym. Clients may decode several queued
// KeyPress events together. Keep each distinct temporary symbol on a separate
// vacant keycode until the batch has been consumed.
struct TemporaryKeys<'a> {
    conn: &'a RustConnection,
    available: Vec<u8>,
    active: Vec<(u32, u8)>,
    width: u8,
}

impl TemporaryKeys<'_> {
    async fn bind(&mut self, sym: u32) -> XResult<u8> {
        if let Some((_, code)) = self.active.iter().find(|(s, _)| *s == sym) {
            return Ok(*code);
        }
        if self.active.len() == self.available.len() {
            self.finish_batch().await?;
        }
        let code = *self
            .available
            .get(self.active.len())
            .ok_or("X11 NoSymbol")?;
        let mut row = vec![0; usize::from(self.width)];
        row[0] = sym;
        self.conn
            .change_keyboard_mapping(1, code, self.width, &row)?
            .check()?;
        self.active.push((sym, code));
        Ok(code)
    }

    async fn finish_batch(&mut self) -> XResult<()> {
        if !self.active.is_empty() {
            // XTest acknowledges server delivery before the receiving client
            // handles MappingNotify and repaints CJK/emoji text. Allow enough
            // time for busy X11 clients once per batch. No blocking sleep on
            // the Tokio worker.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            self.restore()?;
        }
        Ok(())
    }

    fn restore(&mut self) -> XResult<()> {
        if self.active.is_empty() {
            return Ok(());
        }
        let current = Map::read(self.conn)?;
        let blank = vec![0; usize::from(self.width)];
        let mut error = None;
        for (sym, code) in self.active.drain(..) {
            // Do not overwrite a concurrent keyboard layout change.
            if current.entries().any(|(c, row)| c == code && row[0] == sym)
                && let Err(e) = self
                    .conn
                    .change_keyboard_mapping(1, code, self.width, &blank)?
                    .check()
            {
                error = Some(e);
            }
        }
        if let Some(e) = error {
            return Err(e.into());
        }
        Ok(())
    }
}

impl Drop for TemporaryKeys<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub(super) async fn type_text(conn: &RustConnection, root: Window, text: &str) -> XResult<()> {
    let map = Map::read(conn)?;
    let mut temporary = TemporaryKeys {
        conn,
        available: map
            .entries()
            .rev()
            .filter(|(_, row)| row.iter().all(|&v| v == 0))
            .map(|(code, _)| code)
            .collect(),
        active: Vec::new(),
        width: map.reply.keysyms_per_keycode,
    };
    let (keys, active, caps) = if enable_xkb(conn) {
        let state = conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?.reply()?;
        let keys = keysyms(conn, map.first, conn.setup().max_keycode - map.first + 1)?;
        (
            Some(keys),
            u8::from(state.group),
            state.mods.contains(xproto::ModMask::LOCK),
        )
    } else {
        let caps = conn
            .query_pointer(root)?
            .reply()?
            .mask
            .contains(KeyButMask::LOCK);
        (None, 0, caps)
    };
    let mut previous = None;
    for ch in text.chars() {
        let stroke = match &keys {
            Some(keys) => lookup_group(keys, map.first, active, ch),
            None => map
                .lookup(char_symbol(ch))
                .map(|(code, shift)| (code, shift, 0)),
        };
        let (code, shift, delta) = match stroke {
            Some((code, shift, delta)) => (code, shift ^ (ch.is_alphabetic() && caps), delta),
            None => (temporary.bind(char_symbol(ch)).await?, false, 0),
        };
        // X clients can coalesce adjacent release/press pairs as autorepeat.
        // Wait before pressing Shift so cancellation cannot strand a modifier.
        let gap = repeat_gap_ms(previous, code);
        if gap != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
        }
        previous = Some(code);
        if shift {
            let (modifier, _) = map.lookup(SHIFT).ok_or("XK_Shift_L")?;
            send(conn, modifier, true)?;
            let result = tap(conn, code, delta);
            send(conn, modifier, false)?;
            result?;
        } else {
            tap(conn, code, delta)?;
        }
        tokio::task::yield_now().await;
    }
    temporary.finish_batch().await
}

/// Resolve the key right when the editor receives it, including remapped
/// Unicode keysyms. Only used while the Pill owns keyboard focus.
pub(crate) fn editor_symbol(
    conn: &RustConnection,
    code: u8,
    state: KeyButMask,
    xkb: bool,
) -> XResult<u32> {
    if !xkb {
        let mapping = conn.get_keyboard_mapping(code, 1)?.reply()?;
        return Ok(editor_level(&mapping.keysyms, state));
    }
    // XkbGroupForCoreState: use the group at key-down, even after a latch expires.
    let group = ((u16::from(state) >> 13) & 3) as u8;
    let keys = keysyms(conn, code, 1)?;
    let key = keys.first().ok_or("XKB keysyms")?;
    Ok(editor_level(levels(key, group), state))
}

fn editor_level(row: &[u32], state: KeyButMask) -> u32 {
    let base = row.first().copied().unwrap_or_default();
    let shifted = state.contains(KeyButMask::SHIFT)
        ^ (state.contains(KeyButMask::LOCK) && symbol_char(base).is_some_and(char::is_alphabetic));
    if shifted {
        row.get(1).copied().filter(|&v| v != 0).unwrap_or(base)
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pacing_only_applies_to_adjacent_equal_keycodes() {
        assert_eq!(repeat_gap_ms(None, 38), 0);
        assert_eq!(repeat_gap_ms(Some(37), 38), 0);
        assert_eq!(
            repeat_gap_ms(Some(38), 38),
            REPEAT_GAP_MS.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn unicode_uses_x11_keysym_encoding() {
        assert_eq!(symbol("CTRL"), Some(0xffe3));
        assert_eq!(symbol("F12"), Some(0xffc9));
        assert_eq!(symbol("F25"), None);
        assert_eq!(char_symbol('é'), 0xe9);
        assert_eq!(char_symbol('界'), 0x0100754c);
    }

    #[test]
    fn xkb_group_stride_skips_altgr_levels_and_prefers_the_active_layout() {
        let keys = [xkb::KeySymMap {
            width: 4,
            group_info: 3,
            syms: vec![
                0x60, 0x7e, 0x06a3, 0x06b3, 0x06a3, 0x06b3, 0, 0, 0x60, 0x7e, 0, 0,
            ],
            ..Default::default()
        }];
        assert_eq!(lookup_group(&keys, 49, 0, 'ё'), Some((49, false, 1)));
        assert_eq!(lookup_group(&keys, 49, 2, 'Ё'), Some((49, true, -1)));
        assert_eq!(lookup_group(&keys, 49, 2, '~'), Some((49, true, 0)));
        assert_eq!(lookup_group(&keys, 49, 2, '界'), None);
        let ru = levels(&keys[0], 1);
        for (state, expected) in [
            (KeyButMask::default(), 'ё'),
            (KeyButMask::SHIFT, 'Ё'),
            (KeyButMask::LOCK, 'Ё'),
            (KeyButMask::LOCK | KeyButMask::SHIFT, 'ё'),
        ] {
            assert_eq!(symbol_char(editor_level(ru, state)), Some(expected));
        }
    }
}
