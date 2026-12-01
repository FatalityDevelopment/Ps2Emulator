//! Text helpers CDS shares across its passes: registers, numbers, comments
//! and whole-word substitution, with Code Designer's forms and messages.

use regex::Regex;

/// GPR ABI names, by number.
pub(crate) const GPR_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// A GPR's number from any form CDS takes: `t0`, `$t0`, `8`, `$8`, `r8`,
/// `$r8` (any case).
pub(crate) fn gpr_index(token: &str) -> Option<usize> {
    let t = token.trim().to_ascii_lowercase();
    let t = t.strip_prefix('$').unwrap_or(&t);
    if let Some(k) = GPR_NAMES.iter().position(|&n| n == t) {
        return Some(k);
    }
    let digits = t.strip_prefix('r').unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 2 {
        return None;
    }
    let n: usize = digits.parse().ok()?;
    // "08" is not a register name.
    (n < 32 && digits == n.to_string()).then_some(n)
}

/// A GPR as `$name`, or `None` when the token is not one.
pub(crate) fn normalize_gpr(token: &str) -> Option<String> {
    gpr_index(token).map(|k| format!("${}", GPR_NAMES[k]))
}

/// `$s0`..`$s7` and `$fp`: what a function must save before writing.
pub(crate) fn is_callee_saved(index: usize) -> bool {
    (16..=23).contains(&index) || index == 30
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The GPRs named in a line, as Code Designer's register tokenizer finds
/// them: a name (with or without `$`), `rN`, or `$N`, standing alone.
pub(crate) fn gpr_tokens(text: &str) -> Vec<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let starts =
            (chars[i] == '$' || is_word_char(chars[i])) && (i == 0 || !is_word_char(chars[i - 1]));
        if !starts {
            i += 1;
            continue;
        }
        let dollar = chars[i] == '$';
        let mut end = i + usize::from(dollar);
        while end < chars.len() && is_word_char(chars[end]) {
            end += 1;
        }
        let word: String =
            chars[i + usize::from(dollar)..end].iter().collect::<String>().to_ascii_lowercase();
        let named = GPR_NAMES.contains(&word.as_str())
            || word
                .strip_prefix('r')
                .is_some_and(|d| gpr_index(d).is_some() && d.bytes().all(|b| b.is_ascii_digit()));
        let numbered =
            dollar && word.bytes().all(|b| b.is_ascii_digit()) && gpr_index(&word).is_some();
        if !word.is_empty() && (named || numbered) {
            if let Some(k) = gpr_index(&word) {
                found.push(k);
            }
        }
        i = end.max(i + 1);
    }
    found
}

/// A code line without its inline comment (`//`, `;`, `#`); markers inside
/// strings stay, and one at column 0 is the caller's (a whole-line comment).
pub(crate) fn strip_inline_comments(line: &str) -> String {
    if line.trim().is_empty() {
        return line.to_owned();
    }
    let chars: Vec<char> = line.chars().collect();
    let mut in_string = false;
    for i in 0..chars.len() {
        let c = chars[i];
        if c == '"' {
            in_string = !in_string;
            continue;
        }
        if in_string || i == 0 {
            continue;
        }
        if c == ';' || c == '#' || (c == '/' && chars.get(i + 1) == Some(&'/')) {
            return chars[..i].iter().collect::<String>().trim_end().to_owned();
        }
    }
    line.to_owned()
}

/// A hex address or value: `$XXXXXXXX`, `0xXXXXXXXX` or bare hex, at most 8
/// digits.
pub(crate) fn parse_hex32(token: &str) -> Result<u32, String> {
    let s = token.trim();
    let s = s
        .strip_prefix('$')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "'{token}' is not a hexadecimal value (expected $XXXXXXXX or 0xXXXXXXXX)"
        ));
    }
    if s.len() > 8 {
        return Err(format!(
            "'{token}' has {} hex digits; addresses and values must fit in 32 bits (at most 8 hex digits)",
            s.len()
        ));
    }
    u32::from_str_radix(s, 16).map_err(|e| e.to_string())
}

/// A 32-bit value: `$`/`0x` hex, or decimal, optionally negative.
pub(crate) fn parse_signed32(token: &str) -> Result<i64, String> {
    let mut s = token.trim();
    let mut negative = false;
    if let Some(rest) = s.strip_prefix('-') {
        negative = true;
        s = rest;
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
    }
    let value = if s.starts_with('$') || s.to_ascii_lowercase().starts_with("0x") {
        let hex = i64::from(parse_hex32(s)?);
        if negative { -hex } else { hex }
    } else {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("'{token}' is not a number (expected decimal, 0x-hex or $-hex)"));
        }
        let v: i64 = s.parse().map_err(|_| format!("'{token}' does not fit in 32 bits"))?;
        if v > i64::from(u32::MAX) {
            return Err(format!("'{token}' does not fit in 32 bits"));
        }
        if negative { -v } else { v }
    };
    if value < i64::from(i32::MIN) {
        return Err(format!("'{token}' does not fit in 32 bits"));
    }
    Ok(value)
}

/// [`parse_signed32`] as a 32-bit word.
pub(crate) fn parse_value32(token: &str) -> Result<u32, String> {
    parse_signed32(token).map(|v| v as u32)
}

/// A 16-bit offset (`mem[]`, `load`, `store`): -32768 to 65535.
pub(crate) fn parse_offset16(token: &str) -> Result<u32, String> {
    let v = parse_signed32(token)?;
    if !(-0x8000..=0xffff).contains(&v) {
        return Err(format!("'{token}' does not fit in a 16-bit offset (expected -32768..65535)"));
    }
    Ok((v & 0xffff) as u32)
}

/// `source` with `word` replaced where it stands as a whole word.
pub(crate) fn replace_whole_word(source: &str, word: &str, replacement: &str) -> String {
    match Regex::new(&format!(r"\b{}\b", regex::escape(word))) {
        Ok(re) => re.replace_all(source, regex::NoExpand(replacement)).into_owned(),
        Err(_) => source.to_owned(),
    }
}

/// Comma-separated arguments, trimmed; none for blank text.
pub(crate) fn split_args(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    text.split(',').map(|a| a.trim().to_owned()).collect()
}

/// The leading identifier of a line (letters, digits, `_`).
pub(crate) fn first_word(line: &str) -> &str {
    let end = line.find(|c: char| !is_word_char(c)).unwrap_or(line.len());
    &line[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_in_every_form() {
        for form in ["t0", "$t0", "8", "$8", "r8", "$r8", "T0"] {
            assert_eq!(gpr_index(form), Some(8), "{form}");
        }
        assert_eq!(gpr_index("t10"), None);
        assert_eq!(gpr_index("$32"), None);
        assert_eq!(normalize_gpr("29").as_deref(), Some("$sp"));
        assert_eq!(gpr_tokens("sw $s0, 4($sp) ; s7 r16 x0 t01 $3"), [16, 29, 23, 16, 3]);
    }

    #[test]
    fn numbers_and_comments_as_code_designer_reads_them() {
        assert_eq!(parse_hex32("$20123456"), Ok(0x2012_3456));
        assert_eq!(parse_hex32("FF"), Ok(0xff));
        assert!(parse_hex32("$020123456").unwrap_err().contains("9 hex digits"));
        assert_eq!(parse_signed32("-16"), Ok(-16));
        assert_eq!(parse_signed32("$FFFF"), Ok(0xffff));
        assert_eq!(parse_value32("-1"), Ok(0xffff_ffff));
        assert!(parse_offset16("70000").is_err());
        assert_eq!(strip_inline_comments("addiu t0, t0, 1 // one"), "addiu t0, t0, 1");
        assert_eq!(strip_inline_comments("string \"a;b\" ; c"), "string \"a;b\"");
        assert_eq!(replace_whole_word("MAX MAXX $MAX", "MAX", "$0C"), "$0C MAXX $$0C");
    }
}
