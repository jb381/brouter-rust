//! XML 1.0 and JSON string escaping helpers matching `btools.util.StringUtils`.

use std::borrow::Cow;
use std::fmt;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn is_xml10_special_byte(b: u8) -> bool {
    b < 0x20 || matches!(b, b'&' | b'<' | b'>' | b'\'' | b'"')
}

#[inline]
fn is_xml10_nonchar_utf8(bytes: &[u8], i: usize) -> bool {
    bytes[i] == 0xEF
        && i + 2 < bytes.len()
        && bytes[i + 1] == 0xBF
        && matches!(bytes[i + 2], 0xBE | 0xBF)
}

#[inline]
fn xml10_escape_byte(b: u8) -> &'static str {
    match b {
        b'&' => "&amp;",
        b'<' => "&lt;",
        b'>' => "&gt;",
        b'\'' => "&apos;",
        b'"' => "&quot;",
        b'\t' => "&#x9;",
        b'\n' => "&#xA;",
        b'\r' => "&#xD;",
        // XML 1.0 forbids all other C0 control characters even as numeric references.
        _ => "",
    }
}

fn write_escape_xml10_from<W: fmt::Write + ?Sized>(
    out: &mut W,
    s: &str,
    start: usize,
) -> fmt::Result {
    let bytes = s.as_bytes();
    let mut last = start;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if is_xml10_special_byte(b) {
            if last < i {
                out.write_str(&s[last..i])?;
            }
            let esc = xml10_escape_byte(b);
            if !esc.is_empty() {
                out.write_str(esc)?;
            }
            i += 1;
            last = i;
        } else if is_xml10_nonchar_utf8(bytes, i) {
            if last < i {
                out.write_str(&s[last..i])?;
            }
            i += 3;
            last = i;
        } else {
            i += 1;
        }
    }
    if last < bytes.len() {
        out.write_str(&s[last..])?;
    }
    Ok(())
}

/// Writes XML 1.0 escaped `s` directly into `out` using chunked slice copies without allocation.
pub fn write_escape_xml10<W: fmt::Write + ?Sized>(out: &mut W, s: &str) -> fmt::Result {
    write_escape_xml10_from(out, s, 0)
}

pub fn escape_xml10(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if is_xml10_special_byte(b) || is_xml10_nonchar_utf8(bytes, i) {
            let mut out = String::with_capacity(s.len() + 8);
            out.push_str(&s[..i]);
            let _ = write_escape_xml10_from(&mut out, s, i);
            return Cow::Owned(out);
        }
        i += 1;
    }
    Cow::Borrowed(s)
}

#[inline]
fn is_json_special_byte(b: u8) -> bool {
    b < 0x20 || b == b'"' || b == b'\\'
}

fn write_escape_json_from<W: fmt::Write + ?Sized>(
    out: &mut W,
    s: &str,
    start: usize,
) -> fmt::Result {
    let bytes = s.as_bytes();
    let mut last = start;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if is_json_special_byte(b) {
            if last < i {
                out.write_str(&s[last..i])?;
            }
            match b {
                b'"' => out.write_str("\\\"")?,
                b'\\' => out.write_str("\\\\")?,
                0x08 => out.write_str("\\b")?,
                0x0C => out.write_str("\\f")?,
                b'\n' => out.write_str("\\n")?,
                b'\r' => out.write_str("\\r")?,
                b'\t' => out.write_str("\\t")?,
                _ => {
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX_LOWER[(b >> 4) as usize],
                        HEX_LOWER[(b & 0x0F) as usize],
                    ];
                    out.write_str(std::str::from_utf8(&esc).unwrap_or(""))?;
                }
            }
            i += 1;
            last = i;
        } else {
            i += 1;
        }
    }
    if last < bytes.len() {
        out.write_str(&s[last..])?;
    }
    Ok(())
}

/// Writes JSON-escaped `s` directly into `out` using chunked slice copies without allocation.
pub fn write_escape_json<W: fmt::Write + ?Sized>(out: &mut W, s: &str) -> fmt::Result {
    write_escape_json_from(out, s, 0)
}

pub fn escape_json(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if is_json_special_byte(b) {
            let mut out = String::with_capacity(s.len() + 8);
            out.push_str(&s[..i]);
            let _ = write_escape_json_from(&mut out, s, i);
            return Cow::Owned(out);
        }
    }
    Cow::Borrowed(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_and_json_escaping() {
        assert_eq!(escape_xml10("plain"), "plain");
        assert!(matches!(escape_xml10("plain"), Cow::Borrowed(_)));
        assert_eq!(escape_xml10("Café\0\x0b\u{fffe}\u{ffff}"), "Café");
        assert_eq!(
            escape_xml10("<a & \"b\">\n"),
            "&lt;a &amp; &quot;b&quot;&gt;&#xA;"
        );
        assert_eq!(escape_xml10("ef:\u{eff0}\u{fffd}\u{feff}"), "ef:\u{eff0}\u{fffd}\u{feff}");
        assert!(matches!(
            escape_xml10("ef:\u{eff0}\u{fffd}\u{feff}"),
            Cow::Borrowed(_)
        ));
        assert_eq!(escape_json("O'Brien"), "O'Brien");
        assert!(matches!(escape_json("O'Brien"), Cow::Borrowed(_)));
        assert_eq!(escape_json("a/b\"c\\d"), "a/b\\\"c\\\\d");
        assert_eq!(escape_json("line1\n\t\x07ü"), "line1\\n\\t\\u0007ü");
        assert_eq!(escape_json("\x08\x0c\r\x1f"), "\\b\\f\\r\\u001f");

        let mut buf = String::new();
        write_escape_xml10(&mut buf, "<a & \"b\">\u{fffe}\n").unwrap();
        assert_eq!(buf, "&lt;a &amp; &quot;b&quot;&gt;&#xA;");
        buf.clear();
        write_escape_json(&mut buf, "a\"b\\c\x00\x1f").unwrap();
        assert_eq!(buf, "a\\\"b\\\\c\\u0000\\u001f");
    }
}
