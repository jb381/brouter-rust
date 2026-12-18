//! XML 1.0 and JSON string escaping helpers matching `btools.util.StringUtils`.

use std::borrow::Cow;

pub fn escape_xml10(s: &str) -> Cow<'_, str> {
    let needs_escape = s.chars().any(|ch| {
        matches!(
            ch,
            '&' | '<' | '>' | '\'' | '"' | '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}'
        )
    });
    if !needs_escape {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            // XML 1.0 forbids these characters even as numeric references.
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {}
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

pub fn escape_json(s: &str) -> Cow<'_, str> {
    let needs_escape = s
        .bytes()
        .any(|b| matches!(b, b'"' | b'\\' | 0x00..=0x1f));
    if !needs_escape {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_and_json_escaping() {
        assert_eq!(escape_xml10("plain"), "plain");
        assert_eq!(escape_xml10("Café\0\x0b\u{fffe}\u{ffff}"), "Café");
        assert_eq!(
            escape_xml10("<a & \"b\">\n"),
            "&lt;a &amp; &quot;b&quot;&gt;&#xA;"
        );
        assert_eq!(escape_json("O'Brien"), "O'Brien");
        assert_eq!(escape_json("a/b\"c\\d"), "a/b\\\"c\\\\d");
        assert_eq!(escape_json("line1\n\t\x07ü"), "line1\\n\\t\\u0007ü");
    }
}
