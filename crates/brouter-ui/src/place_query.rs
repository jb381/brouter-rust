//! Reads positions that people paste into a search or stop field.

use crate::api::{decode_uri_component, is_valid_lon_lat};

/// Reads `(lon, lat)` from a pasted position or from a map link that contains one.
pub(crate) fn parse_lat_lon_query(input: &str) -> Option<(f64, f64)> {
    position_from_text(input).or_else(|| position_from_link(input.trim()))
}

#[derive(PartialEq)]
enum CoordToken {
    Number(f64),
    /// 0 for degrees, 1 for minutes, 2 for seconds.
    Unit(usize),
    Compass(char),
    Separator,
}

/// Splits a written position into tokens and tells whether a number has decimals.
/// Anything that does not belong in a position, such as a word, gives `None`.
fn coord_tokens(text: &str) -> Option<(Vec<CoordToken>, bool)> {
    let chars: Vec<char> = text.chars().collect();
    // "50,1109" has a decimal comma, "12,14" may be two house numbers.
    let min_decimals = match text {
        _ if text.contains('.') => usize::MAX,
        _ if text.contains(['°', 'º', '˚']) => 1,
        _ => 4,
    };
    let decimal_comma = |i: usize| {
        let decimals = chars[i + 1..].iter().take_while(|c| c.is_ascii_digit());
        chars[i] == ',' && decimals.count() >= min_decimals
    };

    let mut tokens = Vec::new();
    let mut has_decimals = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        tokens.push(match c {
            '0'..='9' | '.' | '+' | '-' | '−' => {
                if !c.is_ascii_digit() && i > 1 && chars[i - 2].is_ascii_digit() {
                    return None; // A range such as "12-14".
                }
                let mut number = String::from(if c == '−' { '-' } else { c });
                while i < chars.len()
                    && (chars[i].is_ascii_digit()
                        || chars[i] == '.'
                        || (!number.contains('.') && decimal_comma(i)))
                {
                    number.push(if chars[i] == ',' { '.' } else { chars[i] });
                    i += 1;
                }
                has_decimals |= number.contains('.');
                CoordToken::Number(number.parse().ok()?)
            }
            '°' | 'º' | '˚' => CoordToken::Unit(0),
            '\'' | '′' | '’' | '‘' | '´' if chars.get(i) == Some(&c) => {
                i += 1;
                CoordToken::Unit(2)
            }
            '\'' | '′' | '’' | '‘' | '´' => CoordToken::Unit(1),
            '"' | '″' | '”' | '“' => CoordToken::Unit(2),
            ',' | ';' => CoordToken::Separator,
            _ if c.is_whitespace() => continue,
            _ => match c.to_ascii_uppercase() {
                'O' => CoordToken::Compass('E'), // German "Ost"
                c @ ('N' | 'S' | 'E' | 'W') => CoordToken::Compass(c),
                _ => return None,
            },
        });
    }
    Some((tokens, has_decimals))
}

/// Reads one half of a position: degrees, optional minutes and seconds, optional compass letter.
fn coord_degrees(tokens: &[CoordToken]) -> Option<(f64, Option<char>)> {
    use CoordToken::*;
    let (letter, mut rest) = match tokens {
        [Compass(c), rest @ ..] | [rest @ .., Compass(c)] => (Some(*c), rest),
        _ => (None, tokens),
    };
    let minus = matches!(rest.first(), Some(Number(n)) if n.is_sign_negative());
    let (mut size, mut last, mut count) = (0.0, 0.0_f64, 0);
    while let [Number(n), tail @ ..] = rest {
        let out_of_range = count > 0 && !(0.0..60.0).contains(n);
        if count > 2 || last.fract() != 0.0 || out_of_range {
            return None;
        }
        size += n.abs() / [1.0, 60.0, 3600.0][count];
        last = *n;
        rest = match tail {
            [Unit(unit), tail @ ..] if *unit == count => tail,
            _ => tail,
        };
        count += 1;
    }
    // "12 14" may be house numbers, and "-8.6 W" could mean either side.
    let marked = letter.is_some() || tokens.contains(&Unit(0));
    let unclear = count > 1 && !marked && last.fract() == 0.0;
    if count == 0 || !rest.is_empty() || unclear || (minus && letter.is_some()) {
        return None;
    }
    let negative = minus || matches!(letter, Some('S' | 'W'));
    Some((if negative { -size } else { size }, letter))
}

fn position_from_text(input: &str) -> Option<(f64, f64)> {
    use CoordToken::*;
    let text = input.trim().trim_matches(['(', ')', '[', ']']);
    if text.chars().count() > 100 {
        return None;
    }
    let (tokens, has_decimals) = coord_tokens(text)?;
    let letters: Vec<usize> = (0..tokens.len())
        .filter(|&i| matches!(tokens[i], Compass(_)))
        .collect();
    let separator = tokens.iter().position(|t| *t == Separator);
    // "50 8" may be house numbers, "N7, E5" roads.
    let plain_list = separator.is_some() && letters.is_empty();
    if !has_decimals && !tokens.contains(&Unit(0)) && !plain_list {
        return None;
    }
    let (first, second) = if let Some(i) = separator {
        (&tokens[..i], &tokens[i + 1..])
    } else if let [a, b] = letters[..] {
        tokens.split_at(if a == 0 { b } else { a + 1 })
    } else if let Some(i) = tokens
        .windows(2)
        .rposition(|t| matches!(t, [Number(_), Unit(0)]))
    {
        tokens.split_at(i)
    } else if letters.is_empty() {
        tokens.split_at(1)
    } else {
        return None; // "50.1 S 8.6" does not say which number is south.
    };
    let (first, second) = (coord_degrees(first)?, coord_degrees(second)?);
    let (lat, lon) = match (first.1, second.1) {
        (None | Some('N' | 'S'), None | Some('E' | 'W')) => (first.0, second.0),
        (None | Some('E' | 'W'), None | Some('N' | 'S')) => (second.0, first.0),
        _ => return None,
    };
    is_valid_lon_lat(lon, lat).then_some((lon, lat))
}

fn position_from_link(link: &str) -> Option<(f64, f64)> {
    // A shared route is not a place.
    if link.contains("lonlats=") {
        return None;
    }
    // Decoded after the split: an address may contain an encoded "/" or "&".
    let parts: Vec<String> = link
        .split(['?', '&', '#', '/'])
        .map(|part| decode_uri_component(&part.replace('+', " ")))
        .collect();
    let value = |key: &str| parts.iter().find_map(|part| part.strip_prefix(key));
    let position = |lat: &str, lon: &str| {
        let (lat, lon) = (lat.trim().parse().ok()?, lon.trim().parse().ok()?);
        is_valid_lon_lat(lon, lat).then_some((lon, lat))
    };
    let start_of_list = |list: &str| {
        let mut fields = list.split([',', ';']);
        position(fields.next()?, fields.next()?)
    };
    let named = |key| position_from_text(value(key)?.trim_start_matches("loc:").split('(').next()?);
    // Directions show several places. Only a named destination is clear.
    if link.contains("/dir/") || link.contains("/directions") {
        return named("destination=");
    }

    // Google Maps writes the place as "!3d50.1109!4d8.6821".
    parts
        .iter()
        .find_map(|part| {
            let (lat, rest) = part.split_once("!3d")?.1.split_once("!4d")?;
            position(lat, rest.split('!').next()?)
        })
        .or_else(|| position(value("mlat=")?, value("mlon=")?))
        .or_else(|| {
            ["q=", "query=", "destination=", "ll=", "coordinate="]
                .into_iter()
                .find_map(named)
        })
        .or_else(|| position_from_text(parts.iter().skip_while(|p| *p != "search").nth(1)?))
        .or_else(|| start_of_list(value("geo:")?))
        // Without a place, take the middle of the visible map.
        .or_else(|| start_of_list(value("@").filter(|_| link.contains("/maps/"))?))
        .or_else(|| {
            let mut map = parts.iter().skip_while(|part| !part.starts_with("map="));
            position(map.nth(1)?, map.next()?)
        })
        // "geo:0,0?q=Name" means that the position is not known.
        .filter(|position| *position != (0.0, 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lat_lon_query_handles_valid_and_invalid_inputs() {
        assert_eq!(
            parse_lat_lon_query("50.1109, 8.6821"),
            Some((8.6821, 50.1109))
        );
        assert_eq!(
            parse_lat_lon_query("  -33.8688  151.2093 "),
            Some((151.2093, -33.8688))
        );
        assert_eq!(parse_lat_lon_query("90, -180"), Some((-180.0, 90.0)));
        assert_eq!(parse_lat_lon_query("91.0, 8.0"), None);
        assert_eq!(parse_lat_lon_query("50.0, 181.0"), None);
        assert_eq!(parse_lat_lon_query("Frankfurt"), None);
        assert_eq!(parse_lat_lon_query("50.1, 8.6, 100"), None);
        assert_eq!(parse_lat_lon_query("NaN, 8.6"), None);
    }

    #[track_caller]
    fn assert_position(input: &str, lat: f64, lon: f64) {
        let found = parse_lat_lon_query(input);
        assert!(
            found.is_some_and(|(x, y)| (x - lon).abs() < 1e-5 && (y - lat).abs() < 1e-5),
            "{input}: {found:?}"
        );
    }

    #[test]
    fn parse_lat_lon_query_reads_common_notations() {
        for input in [
            "(50.1109, 8.6821)",
            "[50.1109, 8.6821]",
            "50.1109,8.6821",
            "50.1109; 8.6821",
            "50.1109° N, 8.6821° E",
            "50.1109°N 8.6821°E",
            "50.1109° 8.6821°",
            "50.1109° N 8.6821°",
            "N 50.1109 E 8.6821",
            "n50.1109, e8.6821",
            "8.6821 E 50.1109 N",
            "E 8.6821, N 50.1109",
            "50.1109 N, 8.6821 O",
            "50,1109 8,6821",
            "50,1109; 8,6821",
            "50,1109, 8,6821",
            "50,1109° N, 8,6821° O",
            "N 50° 06.654 E 008° 40.926",
            "N 50° 06,654' E 008° 40,926'",
            "50° 06,654,8° 40,926",
            "N50 06.654 E008 40.926",
            "50° 06.654', 8° 40.926'",
            "50 06.654, 8 40.926",
            "50°06'39.24\"N 8°40'55.56\"E",
            "50° 06′ 39.24″ N, 8° 40′ 55.56″ E",
            "50°06’39,24” N 8°40’55,56” O",
            "50°06'39.24'' 8°40'55.56''",
        ] {
            assert_position(input, 50.1109, 8.6821);
        }
        assert_position("33.8688° S, 151.2093° E", -33.8688, 151.2093);
        assert_position("22°54'30\"S 43°11'47\"W", -22.908333, -43.196389);
        assert_position("\u{2212}0° 30', \u{2212}78° 30'", -0.5, -78.5);
        assert_position("50.0 8.0", 50.0, 8.0);
        assert_position("50,123", 50.0, 123.0);
    }

    #[test]
    fn parse_lat_lon_query_reads_map_links() {
        for input in [
            "geo:50.1109,8.6821",
            "geo:50.1109,8.6821?z=15",
            "geo:50.1109,8.6821,110;u=35",
            "geo:0,0?q=50.1109,8.6821(Name)",
            "geo:0,0?q=50.1109%2C8.6821%28Name%29",
            "https://www.google.com/maps/@50.1109,8.6821,15z",
            "https://www.google.de/maps/place/R%C3%B6mer/@50.2,8.7,17z/data=!3m1!4b1!4m6!3m5!1s0x47bd0:0x1!8m2!3d50.1109!4d8.6821!16s%2Fm%2F0?entry=ttu",
            "https://www.google.com/maps?q=50.1109,8.6821&z=15",
            "https://maps.google.com/?q=loc:50.1109+8.6821",
            "https://maps.google.com/?q=50%C2%B006'39.24%22N+8%C2%B040'55.56%22E",
            "https://maps.google.com/?q=Roemer&ll=50.1109,8.6821",
            "https://www.google.com/maps/search/?api=1&query=50.1109%2C8.6821",
            "https://www.google.com/maps/search/50.1109,+8.6821?entry=tts",
            "https://www.google.com/maps/dir/?api=1&origin=50.2,8.7&destination=50.1109,8.6821",
            "https://www.openstreetmap.org/?mlat=50.1109&mlon=8.6821#map=15/50.2/8.7",
            "https://www.openstreetmap.org/#map=15/50.1109/8.6821&layers=C",
            "https://maps.apple.com/?ll=50.1109,8.6821&q=Roemer",
            "https://maps.apple.com/?q=50.1109,8.6821",
            "https://maps.apple.com/place?coordinate=50.1109,8.6821&name=Roemer",
        ] {
            assert_position(input, 50.1109, 8.6821);
        }
        for input in [
            "geo:0,0?q=Hauptstra%C3%9Fe+5",
            "https://maps.app.goo.gl/AbC123",
            "https://www.google.com/maps/dir/Mainz/Frankfurt/@50.1,8.5,11z/data=!3m1!4b1",
            "https://www.google.com/maps/dir/A/B/@50.1,8.5,11z/data=!4m2!3d50.1109!4d8.6821",
            "https://www.openstreetmap.org/directions?route=50.1,8.6;50.2,8.7#map=12/50.1/8.6",
            "https://www.openstreetmap.org/#map=15/95.1/8.6",
            "https://brouter.courses/#map=13/50.1130/8.6670&lonlats=8.6821,50.1109;8.6512,50.1155",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
    }

    #[test]
    fn parse_lat_lon_query_leaves_addresses_to_the_search() {
        for input in [
            "",
            "Hauptstraße 5, 60311 Frankfurt",
            "12, 14 Rue X",
            "A5",
            "E 5",
            "N7, E5",
            "50 N 100 W",
            "50 8",
            "50",
            "50.1109",
            "50,1109",
            "12-14",
            "12.5-14.5",
            "12,14 16,18",
            "12,14,16,18",
            "12 14, 16 18",
            "12, 14, 16",
            "60311 10115",
            "60311, 10115",
            "24.12.2026 8.5",
            "5'10\" 6'2\"",
            "95.1° N, 8.6° E",
            "50.1° N, 8.6° N",
            "50°61' N, 8°40' E",
            "50.5°30' N, 8° E",
            "-50.1 S, 8.6 E",
            "50.1°, 8.6° x",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
    }

    #[test]
    fn parse_lat_lon_query_needs_a_clear_side_for_a_single_compass_letter() {
        for input in [
            "50.1109 S 8.6821",
            "50.1109 N 8.6821",
            "8.6821 W 50.1109",
            "50.5 S 12",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
        assert_position("50.1109 S, 8.6821", -50.1109, 8.6821);
        assert_position("50.1109° S 8.6821°", -50.1109, 8.6821);
    }

    #[test]
    fn parse_lat_lon_query_keeps_encoded_addresses_in_links_whole() {
        for input in [
            "https://www.google.com/maps/search/12,+14%2F16+Main+St/",
            "geo:0,0?q=12%2C+14%2F16+Main+St",
            "https://maps.apple.com/?q=12%2C+14+%26+Sons",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
        // The address is not a position, so the visible map is used.
        assert_position(
            "https://www.google.com/maps/search/12,+14%2F16+Main+St/@50.1109,8.6821,17z",
            50.1109,
            8.6821,
        );
        // Some apps also encode the "!" of the place.
        assert_position(
            "https://www.google.com/maps/place/A/@50.2,8.7,17z/data=%213m1%214b1%218m2%213d50.1109%214d8.6821",
            50.1109,
            8.6821,
        );
    }

    #[test]
    fn parse_lat_lon_query_refuses_very_long_text() {
        let spaces = " ".repeat(100);
        assert_eq!(
            parse_lat_lon_query(&format!("50.1109,{spaces}8.6821")),
            None
        );
        assert_eq!(parse_lat_lon_query(&"1,1".repeat(34_000)), None);
    }
}
