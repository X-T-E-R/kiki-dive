//! The scripts the core and the text engines set apart: the CJK scripts,
//! whose glyphs and line breaking follow the language (CoreText's language
//! ranges), and the Chinese and Japanese characters a theme can give a font
//! and size of their own (`font-cjk`, `cjk-size-adjust`).

/// Characters of the scripts whose glyphs or line breaking follow the
/// language: Han, kana, Hangul and Bopomofo, with the CJK punctuation,
/// fullwidth forms, the ideographic variation selectors and the symbols
/// a CJK fallback font draws.
pub fn is_cjk(c: char) -> bool {
    is_chinese_or_japanese(c)
        || is_hangul(c)
        || matches!(c as u32,
            0x2150..=0x218F // number forms (Ⅳ, ⅓): from the CJK fallback font
            | 0x2460..=0x24FF // enclosed alphanumerics (①)
            | 0x2500..=0x259F // box drawing and blocks
            | 0x1F200..=0x1F2FF // enclosed ideographic supplement
        )
}

/// Characters of Chinese and Japanese text: Han, kana and Bopomofo with
/// their punctuation, fullwidth and compatibility forms and the ideographic
/// variation selectors. Not Hangul (the parenthesized and circled `㈀`, `㉠`
/// included), and not the symbols a CJK font has beside a Latin one
/// ([`is_cjk`]'s box drawing, `①`).
pub fn is_chinese_or_japanese(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FDF // CJK radicals, Kangxi radicals
        | 0x2FF0..=0x303F // ideographic description, CJK symbols and punctuation
        | 0x3040..=0x312F // kana, Bopomofo
        | 0x3190..=0x31FF // Kanbun, Bopomofo extended, strokes, katakana extension
        | 0x3220..=0x325F // parenthesized and circled ideographs and numbers
        | 0x3280..=0x33FF // circled ideographs and katakana, compatibility
        | 0x3400..=0x4DBF // Han extension A
        | 0x4E00..=0x9FFF // Han
        | 0xF900..=0xFAFF // Han compatibility
        | 0xFE10..=0xFE1F // vertical forms
        | 0xFE30..=0xFE4F // CJK compatibility forms
        | 0xFF00..=0xFF9F // fullwidth forms, halfwidth katakana
        | 0xFFE0..=0xFFEF // fullwidth symbols
        | 0x1AFF0..=0x1AFFF // kana extended B
        | 0x1B000..=0x1B16F // kana supplement and extended
        | 0x20000..=0x3FFFF // Han supplementary planes
        | 0xE0100..=0xE01EF // ideographic variation selectors
    )
}

/// Punctuation whose glyph a CJK font draws differently from a Latin one:
/// quotes, dashes, the ellipsis and the middle dot.
pub fn is_cjk_form_punctuation(c: char) -> bool {
    matches!(c as u32,
        0x00B7 | 0x2014..=0x2016 | 0x2018..=0x201F | 0x2025..=0x2027 | 0x2030 | 0x2032..=0x2033 | 0x203B
    )
}

pub(crate) fn is_hangul(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF // Hangul Jamo
        | 0x3130..=0x318F // Hangul compatibility Jamo
        | 0x3200..=0x321E // parenthesized Hangul
        | 0x3260..=0x327F // circled Hangul, the Korean standard symbol
        | 0xA960..=0xA97F // Hangul Jamo extended A
        | 0xAC00..=0xD7FF // Hangul syllables, Jamo extended B
        | 0xFFA0..=0xFFDF // halfwidth Hangul
    )
}
