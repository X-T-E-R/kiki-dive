//! Key-name alias table and chord normalizer.
//!
//! Ported from `upstream The-Best-Codes/computer-use-rs (src/keys.rs:192-311)` (modifier aliases,
//! named keys, F1-F24, keypad keys and the X11 keysym character table).
//! Canonical output names match `src/desktop/win32/input.rs:208-242`:
//! `ctrl`, `alt`, `shift`, `super`, `enter`, `tab`, `backspace`, `space`,
//! `escape`, `home`, `end`, `insert`, `delete`, `left`, `right`, `up`, `down`,
//! `pageup`, `pagedown`, `capslock`, `f1`..`f24`, or a single character.
//!
//! Deliberately does NOT port `upstream The-Best-Codes/computer-use-rs (src/keys.rs:183-188)`
//! (auto-Shift for uppercase single ASCII letters): `Ctrl+C` normalizes to
//! `["ctrl", "c"]`, never `["ctrl", "shift", "c"]`.

use std::fmt;

/// Failure to normalize one key name or chord.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyError(pub String);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyError {}

fn parse_modifier(token: &str) -> Option<&'static str> {
    Some(match token.to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
        "shift" | "shift_l" | "shift_r" => "shift",
        "ctrl" | "control" | "control_l" | "control_r" | "ctrl_l" | "ctrl_r" => "ctrl",
        "alt" | "option" | "opt" | "alt_l" | "alt_r" | "mod1" => "alt",
        "super" | "cmd" | "command" | "meta" | "win" | "windows" | "super_l" | "super_r" | "meta_l" | "meta_r"
        | "mod4" => "super",
        _ => return None,
    })
}

fn parse_keypad(rest: &str) -> Option<String> {
    if let Ok(d) = rest.parse::<u8>()
        && d <= 9
    {
        return Some(d.to_string());
    }
    Some(match rest {
        "enter" => "enter",
        "equal" => "=",
        "multiply" => "*",
        "add" => "+",
        "subtract" => "-",
        "decimal" | "delete" => ".",
        "divide" => "/",
        "home" => "home",
        "end" => "end",
        "left" => "left",
        "right" => "right",
        "up" => "up",
        "down" => "down",
        "prior" | "page_up" => "pageup",
        "next" | "page_down" => "pagedown",
        "insert" => "insert",
        _ => return None,
    }
    .to_owned())
}

fn keysym_char(name: &str) -> Option<char> {
    Some(match name {
        "minus" => '-',
        "equal" => '=',
        "plus" => '+',
        "bracketleft" => '[',
        "bracketright" => ']',
        "braceleft" => '{',
        "braceright" => '}',
        "backslash" => '\\',
        "bar" => '|',
        "semicolon" => ';',
        "colon" => ':',
        "apostrophe" | "quoteright" => '\'',
        "quotedbl" => '"',
        "grave" | "quoteleft" => '`',
        "asciitilde" => '~',
        "comma" => ',',
        "period" => '.',
        "slash" => '/',
        "question" => '?',
        "less" => '<',
        "greater" => '>',
        "exclam" => '!',
        "at" => '@',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "asciicircum" => '^',
        "ampersand" => '&',
        "asterisk" => '*',
        "parenleft" => '(',
        "parenright" => ')',
        "underscore" => '_',
        _ => return None,
    })
}

/// Normalizes a single key token into the canonical Win32 input name.
pub fn normalize_key(token: &str) -> Result<String, KeyError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(KeyError("empty key name".into()));
    }
    let mut chars = trimmed.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Ok(match c {
            ' ' => "space".into(),
            '\n' | '\r' => "enter".into(),
            '\t' => "tab".into(),
            '\x08' => "backspace".into(),
            // Uppercase single ASCII letters lower-case without adding Shift.
            c => c.to_lowercase().next().unwrap_or(c).to_string(),
        });
    }
    if let Some(modifier) = parse_modifier(trimmed) {
        return Ok(modifier.to_owned());
    }
    let lower = trimmed.to_ascii_lowercase().replace([' ', '-'], "_");
    if let Some(number) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=24).contains(&number)
    {
        return Ok(format!("f{number}"));
    }
    if let Some(rest) = lower.strip_prefix("kp_") {
        return parse_keypad(rest).ok_or_else(|| KeyError(format!("unsupported keypad key '{trimmed}'")));
    }
    let named = match lower.as_str() {
        "return" | "enter" => Some("enter"),
        "tab" | "iso_left_tab" => Some("tab"),
        "space" | "spacebar" => Some("space"),
        "escape" | "esc" => Some("escape"),
        "backspace" => Some("backspace"),
        "delete" | "del" | "forwarddelete" | "forward_delete" => Some("delete"),
        "insert" | "ins" | "help" => Some("insert"),
        "up" | "arrowup" | "arrow_up" | "uparrow" => Some("up"),
        "down" | "arrowdown" | "arrow_down" | "downarrow" => Some("down"),
        "left" | "arrowleft" | "arrow_left" | "leftarrow" => Some("left"),
        "right" | "arrowright" | "arrow_right" | "rightarrow" => Some("right"),
        "home" => Some("home"),
        "end" => Some("end"),
        "page_up" | "pageup" | "prior" => Some("pageup"),
        "page_down" | "pagedown" | "next" => Some("pagedown"),
        "caps_lock" | "capslock" => Some("capslock"),
        "menu" | "apps" | "contextmenu" => Some("menu"),
        _ => None,
    };
    if let Some(name) = named {
        return Ok(name.to_owned());
    }
    keysym_char(&lower)
        .map(|c| c.to_string())
        .ok_or_else(|| KeyError(format!("unsupported key '{trimmed}'")))
}

/// Normalizes an ordered key chord (modifiers first, then the primary key).
pub fn normalize_chord(keys: &[String]) -> Result<Vec<String>, KeyError> {
    if keys.is_empty() {
        return Err(KeyError("key chord must not be empty".into()));
    }
    keys.iter().map(|key| normalize_key(key)).collect()
}

/// Parses a `+`-separated chord string such as `Ctrl+C` or `ctrl+plus`.
///
/// `+` separates tokens; the literal plus key is spelled `plus` (which maps to
/// the single character `+`). An empty token from `a++b` or a trailing `+` is
/// rejected instead of silently reinterpreted.
pub fn parse_chord_str(spec: &str) -> Result<Vec<String>, KeyError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(KeyError("key chord must not be empty".into()));
    }
    if trimmed == "+" {
        return Ok(vec!["+".into()]);
    }
    let mut tokens = Vec::new();
    for part in trimmed.split('+') {
        if part.trim().is_empty() {
            return Err(KeyError(
                "empty chord token; use 'plus' for the literal '+' key".into(),
            ));
        }
        tokens.push(normalize_key(part)?);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_and_keysym_aliases_match_canonical_names() {
        assert_eq!(normalize_key("Control_L").unwrap(), "ctrl");
        assert_eq!(normalize_key("ctrl_r").unwrap(), "ctrl");
        assert_eq!(normalize_key("Alt_L").unwrap(), "alt");
        assert_eq!(normalize_key("Option").unwrap(), "alt");
        assert_eq!(normalize_key("Shift_R").unwrap(), "shift");
        assert_eq!(normalize_key("Cmd").unwrap(), "super");
        assert_eq!(normalize_key("Meta_L").unwrap(), "super");
        assert_eq!(normalize_key("Prior").unwrap(), "pageup");
        assert_eq!(normalize_key("Next").unwrap(), "pagedown");
        assert_eq!(normalize_key("ISO_Left_Tab").unwrap(), "tab");
        assert_eq!(normalize_key("Return").unwrap(), "enter");
        assert_eq!(normalize_key("F12").unwrap(), "f12");
        assert_eq!(normalize_key("kp_7").unwrap(), "7");
        assert_eq!(normalize_key("kp_enter").unwrap(), "enter");
        assert_eq!(normalize_key("kp_add").unwrap(), "+");
        assert_eq!(normalize_key("bracketleft").unwrap(), "[");
        assert_eq!(normalize_key("Ampersand").unwrap(), "&");
        assert_eq!(normalize_key("plus").unwrap(), "+");
    }

    #[test]
    fn uppercase_letter_never_adds_shift_and_plus_is_handled() {
        assert_eq!(parse_chord_str("Ctrl+C").unwrap(), vec!["ctrl", "c"]);
        assert_eq!(parse_chord_str("control_l+shift+t").unwrap(), vec!["ctrl", "shift", "t"]);
        assert_eq!(parse_chord_str("ctrl+plus").unwrap(), vec!["ctrl", "+"]);
        assert_eq!(parse_chord_str("plus").unwrap(), vec!["+"]);
        assert_eq!(parse_chord_str("+").unwrap(), vec!["+"]);
        assert!(parse_chord_str("ctrl++").is_err());
        assert!(normalize_key("fn").is_err());
        assert!(normalize_chord(&[]).is_err());
    }
}
