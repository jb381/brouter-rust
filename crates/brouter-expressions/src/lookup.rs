//! `lookups.dat` metadata parser and compact tag-vector encoder/decoder
//! matching `BExpressionMetaData`, `BExpressionLookupValue`, and `BExpressionContext`.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::Path;

use brouter_util::{BitReader, BitWriter, FastBuildHasher};

use crate::error::{ExprError, Result};

const CONTEXT_TAG: &str = "---context:";
const VERSION_TAG: &str = "---lookupversion:";
const MINOR_VERSION_TAG: &str = "---minorversion:";
const MIN_APP_VERSION_TAG: &str = "---minappversion:";
const VARLENGTH_TAG: &str = "---readvarlength";

/// A single lookup value with optional aliases (matching `BExpressionLookupValue`).
#[derive(Debug, Clone)]
pub struct LookupValue {
    pub primary: String,
    pub aliases: Vec<String>,
    pub numeric_value: f32,
}

impl PartialEq for LookupValue {
    fn eq(&self, other: &Self) -> bool {
        self.primary == other.primary && self.aliases == other.aliases
    }
}

impl Eq for LookupValue {}

impl LookupValue {
    pub fn new(primary: impl Into<String>) -> Self {
        let primary = primary.into();
        let numeric_value = primary.parse::<f32>().unwrap_or(0.0);
        Self {
            primary,
            aliases: Vec::new(),
            numeric_value,
        }
    }

    pub fn add_alias(&mut self, alias: impl Into<String>) {
        self.aliases.push(alias.into());
    }

    /// Matches primary value OR any alias (used when encoding OSM tags).
    #[inline]
    pub fn matches(&self, s: &str) -> bool {
        self.primary == s || self.aliases.iter().any(|a| a == s)
    }

    /// Matches ONLY primary value (used when compiling `.brf` expressions).
    #[inline]
    pub fn equals_primary(&self, s: &str) -> bool {
        self.primary == s
    }
}

/// Tag-value lookup table for a single context (`way`, `node`, or `global`).
#[derive(Debug, Clone)]
pub struct LookupTable {
    pub context: String,
    name_to_idx: HashMap<String, usize, FastBuildHasher>,
    names: Vec<String>,
    values: Vec<Vec<LookupValue>>,
    /// Per-key O(1) map from primary/alias string to first matching value index.
    value_maps: Vec<HashMap<String, i32, FastBuildHasher>>,
    /// Per-key precomputed flag indicating whether primary value `"*"` is present.
    has_asterisk: Vec<bool>,
    fixed_tags_written: bool,
    parsed_lines: usize,
}

impl LookupTable {
    pub fn new(context: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            name_to_idx: HashMap::with_hasher(FastBuildHasher),
            names: Vec::new(),
            values: Vec::new(),
            value_maps: Vec::new(),
            has_asterisk: Vec::new(),
            fixed_tags_written: false,
            parsed_lines: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.names.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    #[inline]
    pub fn name_idx(&self, name: &str) -> Option<usize> {
        self.name_to_idx.get(name).copied()
    }

    #[inline]
    pub fn name(&self, idx: usize) -> &str {
        &self.names[idx]
    }

    #[inline]
    pub fn values(&self, name_idx: usize) -> &[LookupValue] {
        &self.values[name_idx]
    }

    /// Finds the exact primary value index for `.brf` compilation (`getLookupValueIdx`).
    #[inline]
    pub fn value_idx(&self, name_idx: usize, value: &str) -> Option<usize> {
        let &idx = self.value_maps[name_idx].get(value)?;
        let u = idx as usize;
        self.values[name_idx][u].equals_primary(value).then_some(u)
    }

    /// Creates a zero-initialized lookup-data vector sized for this table.
    pub fn new_lookup_data(&self) -> Vec<i32> {
        vec![0; self.values.len()]
    }

    fn parse_meta_line(&mut self, line: &str) -> Result<()> {
        self.parsed_lines += 1;
        let mut parts = line.split_ascii_whitespace();
        let raw_name = parts
            .next()
            .ok_or_else(|| ExprError::InvalidLookups(format!("empty line: {line}")))?;
        let value = parts
            .next()
            .ok_or_else(|| ExprError::InvalidLookups(format!("missing value on line: {line}")))?;
        let name = raw_name.split(';').next().unwrap_or(raw_name);

        if !self.fixed_tags_written {
            self.fixed_tags_written = true;
            if self.context == "way" {
                self.add_meta_value("reversedirection", "yes");
            } else if self.context == "node" {
                self.add_meta_value("nodeaccessgranted", "yes");
            }
        }
        if name == "reversedirection" || name == "nodeaccessgranted" {
            return Ok(());
        }

        if let Some((n_idx, v_idx)) = self.add_meta_value(name, value) {
            for alias in parts {
                self.values[n_idx][v_idx].add_alias(alias);
                self.value_maps[n_idx]
                    .entry(alias.to_owned())
                    .or_insert(v_idx as i32);
            }
        }
        Ok(())
    }

    fn add_meta_value(&mut self, name: &str, value: &str) -> Option<(usize, usize)> {
        let num = match self.name_to_idx.get(name).copied() {
            Some(n) => n,
            None => {
                let n = self.values.len();
                self.name_to_idx.insert(name.to_owned(), n);
                self.names.push(name.to_owned());
                self.values.push(vec![
                    LookupValue::new(""),
                    LookupValue::new("unknown"),
                ]);
                let mut vm = HashMap::with_capacity_and_hasher(8, FastBuildHasher);
                vm.insert(String::new(), 0);
                vm.insert("unknown".to_owned(), 1);
                self.value_maps.push(vm);
                self.has_asterisk.push(false);
                n
            }
        };

        if self.value_maps[num].contains_key(value) {
            return None;
        }
        let vals = &mut self.values[num];
        if vals.len() >= 500 {
            return None;
        }
        let v_idx = vals.len();
        if value == "*" {
            self.has_asterisk[num] = true;
        }
        self.value_maps[num]
            .entry(value.to_owned())
            .or_insert(v_idx as i32);
        vals.push(LookupValue::new(value));
        Some((num, v_idx))
    }

    /// Populates `ld` for an OSM `(name, value)` tag pair (matching `addLookupValue(name, value, ld)`).
    #[inline]
    pub fn add_tag_to_data(&self, name: &str, value: &str, ld: &mut [i32]) {
        let Some(&num) = self.name_to_idx.get(name) else {
            return;
        };
        if let Some(&idx) = self.value_maps[num].get(value) {
            ld[num] = idx;
            return;
        }

        // Not directly matched -> mark as unknown (1), or parse numeric value if wildcard "*" present.
        ld[num] = if self.has_asterisk[num] {
            parse_numeric_wildcard(value).unwrap_or(0)
        } else {
            1
        };
    }

    /// Sets a lookup slot directly by numeric index (used for pseudo-tags / relations).
    pub fn set_value_index(&self, name: &str, value_index: i32, ld: &mut [i32]) {
        if let Some(&num) = self.name_to_idx.get(name) {
            self.set_value_index_by_idx(num, value_index, ld);
        }
    }

    /// Sets a lookup slot directly by pre-resolved name index and value index.
    #[inline]
    pub fn set_value_index_by_idx(&self, num: usize, value_index: i32, ld: &mut [i32]) {
        if num < self.values.len()
            && num < ld.len()
            && value_index >= 0
            && (value_index as usize) < self.values[num].len()
        {
            ld[num] = value_index;
        }
    }

    /// Special relation helper matching `BExpressionContext.addSmallestLookupValue`.
    pub fn add_smallest_value_index(&self, name: &str, value_index: i32, ld: &mut [i32]) {
        if let Some(&num) = self.name_to_idx.get(name) {
            self.add_smallest_value_index_by_idx(num, value_index, ld);
        }
    }

    /// Special relation helper by pre-resolved name index matching `addSmallestLookupValue`.
    #[inline]
    pub fn add_smallest_value_index_by_idx(
        &self,
        num: usize,
        mut value_index: i32,
        ld: &mut [i32],
    ) {
        if num >= self.values.len() || num >= ld.len() {
            return;
        }
        let nvalues = self.values[num].len() as i32;
        let old = ld[num];
        if old > 1 && old < value_index {
            return;
        }
        if value_index >= nvalues {
            value_index = nvalues - 1;
        }
        if value_index >= 0 {
            ld[num] = value_index;
        }
    }

    /// Encodes a lookup-data array into BRouter's compact bit-packed tag byte vector
    /// (exact port of `BExpressionContext.encode(int[] ld)`).
    pub fn encode(&self, ld: &[i32]) -> Option<Vec<u8>> {
        let mut w = BitWriter::with_capacity(64);
        let mut skipped_tags = 0u32;
        let mut non_null_tags = 0u32;

        // Skip index 0 ("reversedirection" / "nodeaccessgranted")
        for &d in ld.iter().skip(1).take(self.values.len().saturating_sub(1)) {
            if d == 0 {
                skipped_tags += 1;
                continue;
            }
            w.encode_var_bits(skipped_tags + 1);
            non_null_tags += 1;
            skipped_tags = 0;

            // Rotate 1 (unknown) to 7 so 2..=8 map to 0..=6
            let dd = if d < 2 {
                7
            } else if d < 9 {
                (d - 2) as u32
            } else {
                (d - 1) as u32
            };
            w.encode_var_bits(dd);
        }
        w.encode_var_bits(0);

        if non_null_tags == 0 {
            return None;
        }
        Some(w.finish())
    }

    /// Decodes a bit-packed `.rd5` tag byte vector into `ld`
    /// (exact port of `BExpressionContext.decode(int[] ld, boolean inverseDirection, byte[] ab)`).
    #[inline]
    pub fn decode(&self, ld: &mut [i32], inverse_direction: bool, ab: &[u8]) {
        if ld.is_empty() {
            return;
        }
        ld[0] = if inverse_direction { 2 } else { 0 };

        let mut r = BitReader::new(ab);
        let mut inum = 1usize;
        let ld_len = ld.len();
        loop {
            let delta = r.decode_var_bits() as usize;
            if delta == 0 {
                break;
            }
            if delta > ld_len.saturating_sub(inum) {
                break; // higher minor version is allowed (or caller requested prefix decode)
            }
            let skip = delta - 1;
            if skip > 0 {
                ld[inum..inum + skip].fill(0);
                inum += skip;
            }
            let dd = r.decode_var_bits();
            let mut d = if dd == 7 || dd >= i32::MAX as u32 {
                1i32
            } else if dd < 7 {
                (dd + 2) as i32
            } else {
                (dd + 1) as i32
            };
            if inum < self.values.len() && d >= self.values[inum].len() as i32 && d < 1000 {
                d = 1; // map out-of-range to unknown
            }
            ld[inum] = d;
            inum += 1;
        }
        if inum < ld_len {
            ld[inum..].fill(0);
        }
    }

    /// Decodes a single lookup key index (`>= 1`) directly from bit-packed tag bytes `ab`
    /// with zero heap allocation, exiting early as soon as the varbits stream reaches or
    /// passes `key_idx`.
    ///
    /// Returns `0` when the key is unset, out of range, or `key_idx == 0`.
    #[inline]
    pub fn decode_single_value(&self, key_idx: usize, ab: &[u8]) -> i32 {
        let table_len = self.values.len();
        if key_idx == 0 || key_idx >= table_len {
            return 0;
        }
        let mut r = BitReader::new(ab);
        let mut inum = 1usize;
        loop {
            let delta = r.decode_var_bits() as usize;
            if delta == 0 || delta > table_len.saturating_sub(inum) {
                return 0;
            }
            let tag_idx = inum + delta - 1;
            if tag_idx > key_idx {
                return 0;
            }
            let dd = r.decode_var_bits();
            if tag_idx == key_idx {
                let mut d = if dd == 7 || dd >= i32::MAX as u32 {
                    1i32
                } else if dd < 7 {
                    (dd + 2) as i32
                } else {
                    (dd + 1) as i32
                };
                if d >= self.values[key_idx].len() as i32 && d < 1000 {
                    d = 1;
                }
                return d;
            }
            inum = tag_idx + 1;
        }
    }

    /// Pre-resolves `"estimated_crossing_class"` key index and value-to-class table (`"1"`..`"6"` -> `0..6`)
    /// for zero-allocation bike crossing checks during A* search.
    pub fn resolve_crossing_class_lookup(&self) -> Option<CrossingClassLookup> {
        let key_idx = self
            .name_idx("estimated_crossing_class")
            .filter(|&idx| idx > 0)?;
        let value_to_class = self.values[key_idx]
            .iter()
            .map(|v| {
                v.primary
                    .chars()
                    .next()
                    .and_then(|ch| ch.to_digit(10))
                    .and_then(|d| d.checked_sub(1))
                    .filter(|&ci| ci < 6)
                    .map(|ci| ci as u8)
            })
            .collect();
        Some(CrossingClassLookup {
            key_idx,
            value_to_class,
        })
    }

    /// Evaluates numeric lookup value for `v:<name>` expressions (`getLookupValue`).
    #[inline]
    pub fn lookup_numeric_value(&self, ld: &[i32], key: usize) -> f32 {
        let val = ld[key];
        if val == 0 {
            return f32::NAN;
        }
        if val < 1000 {
            self.values[key]
                .get(val as usize)
                .map_or(0.0, |v| v.numeric_value)
        } else {
            (val - 1000) as f32 / 100.0
        }
    }

    /// Formats a space-separated `k=v` description string matching `getKeyValueDescription`.
    pub fn key_value_description(&self, inverse_direction: bool, ab: &[u8]) -> String {
        let mut stack_ld = [0i32; 256];
        let mut heap_ld;
        let ld: &mut [i32] = if self.values.len() <= stack_ld.len() {
            &mut stack_ld[..self.values.len()]
        } else {
            heap_ld = self.new_lookup_data();
            heap_ld.as_mut_slice()
        };
        self.decode(ld, inverse_direction, ab);

        let mut out = String::with_capacity(128);
        for (inum, &val) in ld.iter().enumerate() {
            if val >= 1000 {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&self.names[inum]);
                out.push('=');
                write_java_float(&mut out, (val - 1000) as f32 / 100.0);
            } else if let Some(s) = self.values[inum]
                .get(val as usize)
                .map(|v| v.primary.as_str())
                .filter(|s| !s.is_empty())
            {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&self.names[inum]);
                out.push('=');
                out.push_str(s);
            }
        }
        out
    }
}

/// Pre-resolved `"estimated_crossing_class"` lookup metadata for zero-allocation A* queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossingClassLookup {
    /// Lookup key index (`>= 1`) for `"estimated_crossing_class"` in the node `LookupTable`.
    key_idx: usize,
    /// Maps decoded lookup value index `d` (`0..values.len()`) directly to crossing class `0..6`
    /// (`"1"`..`"6"`).
    value_to_class: Vec<Option<u8>>,
}

impl CrossingClassLookup {
    /// Extracts the crossing class index (`0..6` for `"1"`..`"6"`) directly from bit-packed
    /// node tag bytes `ndesc` without allocating.
    #[inline]
    pub fn class_index(&self, node_lookups: &LookupTable, ndesc: &[u8]) -> Option<usize> {
        let d = node_lookups.decode_single_value(self.key_idx, ndesc);
        if d <= 0 {
            return None;
        }
        if d >= 1000 {
            return numeric_crossing_class(d);
        }
        self.value_to_class
            .get(d as usize)
            .and_then(|&c| c)
            .map(usize::from)
    }
}

#[cold]
fn numeric_crossing_class(value: i32) -> Option<usize> {
    // Keep the first digit of the same float representation as the legacy description.
    struct FirstByte(Option<u8>);

    impl fmt::Write for FirstByte {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 = self.0.or_else(|| s.as_bytes().first().copied());
            Ok(())
        }
    }

    let mut first = FirstByte(None);
    write!(first, "{}", (value - 1000) as f32 / 100.0).ok()?;
    let digit = first.0?.checked_sub(b'1')?;
    (digit < 6).then_some(usize::from(digit))
}

#[inline]
fn write_java_float(out: &mut String, v: f32) {
    let start = out.len();
    let _ = write!(out, "{v}");
    if !out[start..].contains(['.', 'e', 'E']) {
        out.push_str(".0");
    }
}

/// Rounds a float to 1 decimal place using Java's HALF_UP rounding (matching `String.format("%3.1f", v)`).
#[inline]
fn round_half_up_1(v: f32) -> f32 {
    ((f64::from(v) * 10.0).round() / 10.0) as f32
}

#[inline]
fn scale_numeric(parsed: f32) -> Option<i32> {
    if !parsed.is_finite() {
        return None;
    }
    let scaled_f32 = parsed.abs() * 100.0f32;
    if f64::from(scaled_f32) >= (i32::MAX - 1000) as f64 {
        return None;
    }
    Some(1000 + scaled_f32 as i32)
}

/// Port of BRouter's unit-converting wildcard numeric tag parser (`addLookupValue` lines 576-692).
fn parse_numeric_wildcard(raw: &str) -> Option<i32> {
    // Fast path: plain ASCII numeric string (optional leading `-`, digits and `.` only) — zero allocations.
    let bytes = raw.as_bytes();
    if !bytes.is_empty() {
        let num_bytes = bytes.strip_prefix(b"-").unwrap_or(bytes);
        if !num_bytes.is_empty()
            && num_bytes.iter().all(|&b| b.is_ascii_digit() || b == b'.')
        {
            let s = raw.strip_prefix('-').unwrap_or(raw);
            let parsed: f32 = s.parse().ok()?;
            return scale_numeric(parsed);
        }
    }

    // Single-pass normalization replacing `,`->`.`, stripping `> _   ~`, normalizing curly quotes, and lowercasing ASCII.
    let mut value = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            ',' => value.push('.'),
            '>' | '_' | ' ' | '~' => {}
            '\u{2019}' => value.push('\''),
            '\u{201d}' => value.push('"'),
            _ => value.push(c.to_ascii_lowercase()),
        }
    }

    let mut slice: &str = value.strip_prefix('-').unwrap_or(&value);
    let owned_range: String;
    if let Some(dash) = slice.find('-') {
        let prefix = &slice[..dash];
        let is_plain_num = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_digit()
            && prefix.as_bytes()[prefix.len() - 1].is_ascii_digit()
            && prefix.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && prefix.bytes().filter(|&b| b == b'.').count() <= 1;
        if is_plain_num {
            let mut combined = String::with_capacity(slice.len());
            combined.push_str(prefix);
            for c in slice[dash + 1..].chars() {
                if !matches!(c, '0'..='9' | '.' | ',' | '-') {
                    combined.push(c);
                }
            }
            owned_range = combined;
            slice = &owned_range;
        } else {
            slice = prefix;
        }
    }

    let parsed: f32 = if let Some((ft_s, rest)) = slice.split_once("ft") {
        let mut feet: f32 = ft_s.parse().ok()?;
        if !rest.is_empty() {
            let in_s = rest.split("in").next().unwrap_or(rest);
            let inch: f32 = in_s.parse().ok()?;
            feet += inch / 12.0;
        }
        round_half_up_1(feet * 0.3048)
    } else if let Some((ft_s, rest)) = slice.split_once('\'') {
        let mut feet: f32 = ft_s.parse().ok()?;
        if !rest.is_empty() {
            let in_s = rest
                .split("''")
                .next()
                .unwrap_or(rest)
                .split('"')
                .next()
                .unwrap_or(rest);
            let inch: f32 = in_s.parse().ok()?;
            feet += inch / 12.0;
        }
        round_half_up_1(feet * 0.3048)
    } else if let Some((s, _)) = slice
        .split_once("in")
        .filter(|(p, rest)| {
            !p.ends_with(|c: char| c.is_ascii_alphabetic())
                && (matches!(*rest, "" | "ch" | "ches" | ".")
                    || !rest.starts_with(|c: char| c.is_ascii_alphabetic()))
        })
        .or_else(|| slice.split_once('"'))
    {
        let inch: f32 = s.split('"').next().unwrap_or(s).parse().ok()?;
        round_half_up_1(inch * 0.0254)
    } else if slice.contains("feet") || slice.contains("foot") {
        let idx = slice.find('f')?;
        let feet: f32 = slice[..idx].parse().ok()?;
        round_half_up_1(feet * 0.3048)
    } else if slice.contains("fathom") || slice.contains("fm") {
        let idx = slice.find('f')?;
        let fathom: f32 = slice[..idx].parse().ok()?;
        round_half_up_1(fathom * 1.8288)
    } else if let Some((cm_s, _)) = slice.split_once("cm") {
        let cm: f32 = cm_s.parse().ok()?;
        round_half_up_1(cm / 100.0)
    } else if slice.contains("metre") || slice.contains("meter") {
        let idx = slice.find('m')?;
        slice[..idx].trim().parse().ok()?
    } else if let Some((mph_s, _)) = slice.split_once("mph") {
        let mph: f32 = mph_s.parse().ok()?;
        round_half_up_1(mph * 1.609_344)
    } else if let Some((kn_s, _)) = slice.split_once("knot") {
        let nm: f32 = kn_s.parse().ok()?;
        round_half_up_1(nm * 1.852)
    } else if slice.contains("kmh") || slice.contains("km/h") || slice.contains("kph") {
        let idx = slice.find('k')?;
        slice[..idx].trim().parse().ok()?
    } else if let Some((num, rest)) = slice.split_once('m')
        && !rest.starts_with(|c: char| c.is_ascii_alphabetic())
    {
        num.trim().parse().ok()?
    } else if let Some(idx) = slice.find('(') {
        slice[..idx].trim().parse().ok()?
    } else if let Some((st_s, _)) = slice.split_once("st") {
        let st: f32 = st_s.parse().ok()?;
        round_half_up_1(st * 0.907)
    } else if let Some((kg_s, _)) = slice.split_once("kg") {
        let kg: f32 = kg_s.parse().ok()?;
        round_half_up_1(kg / 1000.0)
    } else if let Some((lbs_s, _)) = slice.split_once("lbs") {
        let lbs: f32 = lbs_s.parse().ok()?;
        round_half_up_1(lbs / 2204.0)
    } else if let Some((t_s, _)) = slice.split_once('t') {
        t_s.trim().parse().ok()?
    } else {
        slice.trim().parse().ok()?
    };

    scale_numeric(parsed)
}

/// Complete parsed `lookups.dat` metadata (versions + `way` and `node` lookup tables).
#[derive(Debug, Clone)]
pub struct LookupMetadata {
    pub lookup_version: i16,
    pub lookup_minor_version: i16,
    pub min_app_version: i16,
    pub way: LookupTable,
    pub node: LookupTable,
}

impl LookupMetadata {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Self::parse(&content)
    }

    pub fn parse(content: &str) -> Result<Self> {
        let mut lookup_version = -1i16;
        let mut lookup_minor_version = -1i16;
        let mut min_app_version = -1i16;
        let mut way = LookupTable::new("way");
        let mut node = LookupTable::new("node");

        enum ActiveCtx {
            None,
            Way,
            Node,
        }
        let mut active = ActiveCtx::None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(ctx) = line.strip_prefix(CONTEXT_TAG) {
                active = match ctx.trim() {
                    "way" => ActiveCtx::Way,
                    "node" => ActiveCtx::Node,
                    _ => ActiveCtx::None,
                };
                continue;
            }
            if let Some(v) = line.strip_prefix(VERSION_TAG) {
                lookup_version = v.trim().parse().map_err(|_| {
                    ExprError::InvalidLookups(format!("invalid lookupversion: {v}"))
                })?;
                continue;
            }
            if let Some(v) = line.strip_prefix(MINOR_VERSION_TAG) {
                lookup_minor_version = v.trim().parse().map_err(|_| {
                    ExprError::InvalidLookups(format!("invalid minorversion: {v}"))
                })?;
                continue;
            }
            if let Some(v) = line.strip_prefix(MIN_APP_VERSION_TAG) {
                min_app_version = v.trim().parse().map_err(|_| {
                    ExprError::InvalidLookups(format!("invalid minappversion: {v}"))
                })?;
                continue;
            }
            if line.starts_with(VARLENGTH_TAG) {
                continue;
            }
            match active {
                ActiveCtx::Way => way.parse_meta_line(line)?,
                ActiveCtx::Node => node.parse_meta_line(line)?,
                ActiveCtx::None => {}
            }
        }

        if way.parsed_lines == 0 {
            return Err(ExprError::InvalidLookups(
                "lookup table does not contain data for context way".into(),
            ));
        }
        if node.parsed_lines == 0 {
            return Err(ExprError::InvalidLookups(
                "lookup table does not contain data for context node".into(),
            ));
        }

        Ok(Self {
            lookup_version,
            lookup_minor_version,
            min_app_version,
            way,
            node,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_upstream_lookups_and_encode_decode() {
        let meta = LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap();
        assert_eq!(meta.lookup_version, 11);
        assert!(meta.way.len() > 20);
        assert!(meta.node.len() > 5);
        assert_eq!(meta.way.name(0), "reversedirection");
        assert_eq!(meta.node.name(0), "nodeaccessgranted");

        let mut ld = meta.way.new_lookup_data();
        meta.way.add_tag_to_data("highway", "cycleway", &mut ld);
        meta.way.add_tag_to_data("surface", "asphalt", &mut ld);
        meta.way.add_tag_to_data("oneway", "yes", &mut ld);
        meta.way.add_tag_to_data("maxspeed", "30", &mut ld);

        let encoded = meta.way.encode(&ld).expect("non-empty encoding");
        let mut decoded = meta.way.new_lookup_data();
        meta.way.decode(&mut decoded, false, &encoded);
        assert_eq!(decoded, ld);

        let desc = meta.way.key_value_description(true, &encoded);
        assert!(desc.contains("reversedirection=yes"));
        assert!(desc.contains("highway=cycleway"));
        assert!(desc.contains("surface=asphalt"));
    }

    #[test]
    fn wildcard_unit_conversions() {
        assert_eq!(parse_numeric_wildcard("3.5 m"), Some(1350));
        assert_eq!(parse_numeric_wildcard("30 mph"), Some(1000 + (48.3f32 * 100.0) as i32));
        assert_eq!(parse_numeric_wildcard("150 cm"), Some(1150));
        assert_eq!(parse_numeric_wildcard("3500 kg"), Some(1350));
        // Edge cases: non-matching units and fractional inches
        assert_eq!(parse_numeric_wildcard("5min"), None);
        assert_eq!(parse_numeric_wildcard("3.5mm"), None);
        assert_eq!(parse_numeric_wildcard("3.5miles"), None);
        assert_eq!(parse_numeric_wildcard("3.5max"), None);
        assert_eq!(parse_numeric_wildcard("12in"), Some(1030));
        assert_eq!(parse_numeric_wildcard("12inch"), Some(1030));
        assert_eq!(parse_numeric_wildcard("5ft6.5in"), Some(1170));
        assert_eq!(parse_numeric_wildcard("5'6.5\""), Some(1170));
        assert_eq!(parse_numeric_wildcard("3.5m(approx)"), Some(1350));
    }

    #[test]
    fn decode_handles_huge_delta_and_dd_without_overflow() {
        let meta = LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap();
        let mut w = BitWriter::with_capacity(16);
        w.encode_var_bits(0x7fff_fffe);
        let bytes = w.finish();
        let mut ld = meta.way.new_lookup_data();
        meta.way.decode(&mut ld, false, &bytes);
        assert!(ld[1..].iter().all(|&v| v == 0));

        // Large dd values must never wrap negative
        for dd in [i32::MAX as u32 - 1, i32::MAX as u32, u32::MAX] {
            let mut w2 = BitWriter::with_capacity(16);
            w2.encode_var_bits(1); // delta = 1 -> slot 1
            w2.encode_var_bits(dd);
            w2.encode_var_bits(0);
            let bytes2 = w2.finish();
            let mut ld2 = meta.way.new_lookup_data();
            meta.way.decode(&mut ld2, false, &bytes2);
            assert!(ld2[1] >= 0, "dd={dd} wrapped negative: {}", ld2[1]);
        }
    }

    #[test]
    fn parse_tab_separated_lookups_and_numeric_threshold() {
        let src = "\
---lookupversion: 1
---context:way
highway\tcycleway\tbikeway
maxspeed\t*
---context:node
barrier\tgate
";
        let meta = LookupMetadata::parse(src).expect("tab-separated lookups should parse");
        let hw_idx = meta.way.name_idx("highway").unwrap();
        let mut ld = meta.way.new_lookup_data();
        meta.way.add_tag_to_data("highway", "bikeway", &mut ld);
        assert_eq!(ld[hw_idx], meta.way.value_idx(hw_idx, "cycleway").unwrap() as i32);

        // Values in 900..1000 are NOT decoded as negative offset numbers
        ld[hw_idx] = 950;
        assert_eq!(meta.way.lookup_numeric_value(&ld, hw_idx), 0.0);
        ld[hw_idx] = 1250;
        assert_eq!(meta.way.lookup_numeric_value(&ld, hw_idx), 2.5);
    }

    #[test]
    fn decode_single_value_and_crossing_class_parity() {
        let meta = LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap();
        let crossing_lookup = meta
            .node
            .resolve_crossing_class_lookup()
            .expect("lookups.dat must contain estimated_crossing_class");

        // Helper reproducing legacy key_value_description string parsing from model.rs
        let legacy_class = |nag: bool, ab: &[u8]| -> Option<usize> {
            let node_tags = meta.node.key_value_description(nag, ab);
            let pos = node_tags.find("estimated_crossing_class=")?;
            let ch = node_tags[pos + 25..].chars().next()?;
            let ci = ch.to_digit(10)?.checked_sub(1)? as usize;
            (ci < 6).then_some(ci)
        };

        let cases: Vec<Vec<(&str, &str)>> = vec![
            vec![],
            vec![("highway", "traffic_signals")],
            vec![("barrier", "gate")],
            vec![("estimated_crossing_class", "0")],
            vec![("estimated_crossing_class", "1")],
            vec![("estimated_crossing_class", "2")],
            vec![("estimated_crossing_class", "3")],
            vec![("estimated_crossing_class", "4")],
            vec![("estimated_crossing_class", "5")],
            vec![("estimated_crossing_class", "6")],
            vec![("estimated_crossing_class", "unknown_val")],
            vec![
                ("highway", "crossing"),
                ("estimated_crossing_class", "3"),
                ("barrier", "bollard"),
            ],
            vec![
                ("highway", "traffic_signals"),
                ("estimated_crossing_class", "6"),
                ("bicycle", "yes"),
            ],
            vec![
                ("highway", "crossing"),
                ("estimated_crossing_class", "0"),
                ("barrier", "cycle_barrier"),
            ],
        ];

        for tags in &cases {
            let mut ld = meta.node.new_lookup_data();
            for &(k, v) in tags {
                meta.node.add_tag_to_data(k, v, &mut ld);
            }
            let ab = meta.node.encode(&ld).unwrap_or_default();

            // Check decode_single_value matches full decode() for every key index >= 1
            let mut full = meta.node.new_lookup_data();
            meta.node.decode(&mut full, false, &ab);
            assert_eq!(meta.node.decode_single_value(0, &ab), 0);
            assert_eq!(meta.node.decode_single_value(meta.node.len(), &ab), 0);
            for (k, &expected) in full.iter().enumerate().take(meta.node.len()).skip(1) {
                assert_eq!(
                    meta.node.decode_single_value(k, &ab),
                    expected,
                    "single-value mismatch at key {k} ({}) for tags {tags:?}",
                    meta.node.name(k)
                );
            }

            // Check CrossingClassLookup matches legacy string parsing for both nag=false and nag=true
            for nag in [false, true] {
                assert_eq!(
                    crossing_lookup.class_index(&meta.node, &ab),
                    legacy_class(nag, &ab),
                    "crossing class mismatch (nag={nag}) for tags {tags:?}"
                );
            }
        }

        for value in [1000, 1099, 1100, 1650, 1700, 2000, 11_000, i32::MAX] {
            let mut writer = BitWriter::new();
            writer.encode_var_bits(crossing_lookup.key_idx as u32);
            writer.encode_var_bits(value as u32 - 1);
            writer.encode_var_bits(0);
            let ab = writer.finish();
            assert_eq!(
                meta.node.decode_single_value(crossing_lookup.key_idx, &ab),
                value
            );
            assert_eq!(
                crossing_lookup.class_index(&meta.node, &ab),
                legacy_class(false, &ab)
            );
        }

        // Degenerate / corrupted varbits must match full decode() and never panic
        for raw in [
            vec![],
            vec![0x00],
            vec![0xff, 0xff, 0xff, 0xff],
            vec![0x7f, 0x80, 0x01],
        ] {
            let mut full = meta.node.new_lookup_data();
            meta.node.decode(&mut full, false, &raw);
            assert_eq!(
                meta.node.decode_single_value(crossing_lookup.key_idx, &raw),
                full[crossing_lookup.key_idx]
            );
            let _ = crossing_lookup.class_index(&meta.node, &raw);
        }
    }
}
