//! Route track representation, message aggregation, and elevation ascent filtering
//! matching `MessageData`, `OsmPathElement`, and `OsmTrack`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use brouter_mapaccess::MatchedWaypoint;
use brouter_util::{FastBuildHasher, RawCoord, distance};

use crate::config::Poi;
use crate::voice_hints::VoiceHintList;

pub const BROUTER_VERSION: &str = "1.7.7-rs";
pub const MESSAGES_HEADER: &str =
    "Longitude\tLatitude\tElevation\tDistance\tCostPerKm\tElevCost\tTurnCost\tNodeCost\tInitialCost\tWayTags\tNodeTags\tTime\tEnergy";

/// Writes `s` into `out`, replacing TSV-breaking control chars (`\t`, `\n`, `\r`) with spaces
/// using chunked slice copies without allocation.
pub(crate) fn write_sanitized_tsv(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'\t' | b'\n' | b'\r') {
            if last < i {
                out.push_str(&s[last..i]);
            }
            out.push(' ');
            last = i + 1;
        }
    }
    if last < bytes.len() {
        out.push_str(&s[last..]);
    }
}

#[inline]
pub(crate) fn push_u64(out: &mut String, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.push_str(std::str::from_utf8(&buf[pos..]).unwrap_or(""));
}

#[inline]
pub(crate) fn push_i64(out: &mut String, n: i64) {
    if n < 0 {
        out.push('-');
    }
    push_u64(out, n.unsigned_abs());
}

#[inline]
pub(crate) fn push_u32(out: &mut String, n: u32) {
    push_u64(out, u64::from(n));
}

#[inline]
pub(crate) fn push_i32(out: &mut String, n: i32) {
    if n < 0 {
        out.push('-');
    }
    push_u64(out, u64::from(n.unsigned_abs()));
}

fn find_incline_token(msg: &str) -> Option<&str> {
    msg.split_whitespace()
        .find_map(|tok| tok.strip_prefix("incline="))
}

/// Parses an OSM `incline=` tag into quarter-meters per 100 m (matching `selev` units).
fn parse_incline_qm_per_100m(msg: &str) -> Option<f64> {
    let rest = find_incline_token(msg)?;
    let revers = msg.contains("reversedirection=yes");
    let (val_str, is_deg) = if let Some(pos) = rest.find('°') {
        (&rest[..pos], true)
    } else {
        (rest.split('%').next().unwrap_or(rest), false)
    };
    let parsed = val_str.trim().parse::<f64>().ok()?;
    if !parsed.is_finite() {
        return None;
    }
    let signed = if revers { -parsed } else { parsed };
    let qm_per_100m = if is_deg {
        400.0 * signed.to_radians().tan()
    } else {
        4.0 * signed
    };
    qm_per_100m.is_finite().then_some(qm_per_100m)
}

#[inline]
fn set_node_selev(node: &mut PathElement, selev: i16) {
    node.selev = selev;
    if let Some(m) = node.message.as_mut() {
        m.ele = selev;
    }
}

/// Per-section routing cost & tag telemetry (port of `btools.router.MessageData`).
#[derive(Debug, Clone, Default)]
pub struct MessageData {
    pub linkdist: i32,
    pub linkelevationcost: i32,
    pub linkturncost: i32,
    pub linknodecost: i32,
    pub linkinitcost: i32,
    pub costfactor: f32,
    pub priorityclassifier: i32,
    pub classifiermask: i32,
    pub turnangle: f32,
    pub way_key_values: Option<Arc<str>>,
    pub node_key_values: Option<Arc<str>>,
    pub lon: i32,
    pub lat: i32,
    pub ele: i16,
    pub time: f32,
    pub energy: f32,
    pub vmax: i32,
    pub vmax_explicit: i32,
    pub vmin: i32,
    pub vnode0: i32,
    pub vnode1: i32,
    pub extra_time: i32,
}

impl MessageData {
    #[inline]
    pub fn prio(&self) -> i32 {
        self.priorityclassifier
    }

    #[inline]
    pub fn is_bad_oneway(&self) -> bool {
        (self.classifiermask & 1) != 0
    }

    #[inline]
    pub fn is_roundabout(&self) -> bool {
        (self.classifiermask & 4) != 0
    }

    #[inline]
    pub fn is_link_type(&self) -> bool {
        (self.classifiermask & 8) != 0
    }

    #[inline]
    pub fn is_good_for_cars(&self) -> bool {
        (self.classifiermask & 16) != 0
    }

    pub fn add_from(&mut self, other: &Self) {
        self.linkdist += other.linkdist;
        self.linkelevationcost += other.linkelevationcost;
        self.linkturncost += other.linkturncost;
        self.linknodecost += other.linknodecost;
        self.linkinitcost += other.linkinitcost;
    }

    pub fn write_tsv_row(&self, out: &mut String) {
        let row = AggregatedMessage {
            lon: self.lon,
            lat: self.lat,
            ele: self.ele,
            linkdist: self.linkdist,
            costfactor: self.costfactor,
            linkelevationcost: self.linkelevationcost,
            linkturncost: self.linkturncost,
            linknodecost: self.linknodecost,
            linkinitcost: self.linkinitcost,
            way_key_values: self.way_key_values.as_deref().unwrap_or(""),
            node_key_values: self.node_key_values.as_deref(),
            time: self.time,
            energy: self.energy,
        };
        row.write_tsv_row(out);
    }

    pub fn to_tsv_row(&self) -> String {
        let mut out = String::with_capacity(
            64 + self.way_key_values.as_deref().map_or(0, str::len)
                + self.node_key_values.as_deref().map_or(0, str::len),
        );
        self.write_tsv_row(&mut out);
        out
    }
}

/// Borrowed view of an aggregated message row emitted by [`OsmTrack::for_each_aggregated_message`].
#[derive(Debug, Clone, Copy)]
pub struct AggregatedMessage<'a> {
    pub lon: i32,
    pub lat: i32,
    pub ele: i16,
    pub linkdist: i32,
    pub costfactor: f32,
    pub linkelevationcost: i32,
    pub linkturncost: i32,
    pub linknodecost: i32,
    pub linkinitcost: i32,
    pub way_key_values: &'a str,
    pub node_key_values: Option<&'a str>,
    pub time: f32,
    pub energy: f32,
}

impl AggregatedMessage<'_> {
    #[inline]
    pub fn cost_per_km(&self) -> i32 {
        ((self.costfactor * 1000.0) + 0.5) as i32
    }

    #[inline]
    pub fn elevation_meters_int(&self) -> i32 {
        if self.ele == i16::MIN {
            0
        } else {
            i32::from(self.ele) / 4
        }
    }

    pub fn write_tsv_row(&self, out: &mut String) {
        push_i64(out, i64::from(self.lon) - i64::from(RawCoord::LON_OFFSET));
        out.push('\t');
        push_i64(out, i64::from(self.lat) - i64::from(RawCoord::LAT_OFFSET));
        out.push('\t');
        push_i32(out, self.elevation_meters_int());
        out.push('\t');
        push_i32(out, self.linkdist);
        out.push('\t');
        push_i32(out, self.cost_per_km());
        out.push('\t');
        push_i32(out, self.linkelevationcost);
        out.push('\t');
        push_i32(out, self.linkturncost);
        out.push('\t');
        push_i32(out, self.linknodecost);
        out.push('\t');
        push_i32(out, self.linkinitcost);
        out.push('\t');
        write_sanitized_tsv(out, self.way_key_values);
        out.push('\t');
        if let Some(node_kv) = self.node_key_values {
            write_sanitized_tsv(out, node_kv);
        }
        out.push('\t');
        push_i32(out, self.time as i32);
        out.push('\t');
        push_i32(out, self.energy as i32);
    }
}

/// A single point along a computed route (port of `btools.router.OsmPathElement`).
#[derive(Debug, Clone)]
pub struct PathElement {
    pub coord: RawCoord,
    pub selev: i16,
    pub cost: i32,
    pub message: Option<MessageData>,
}

impl PathElement {
    pub fn new(coord: RawCoord, selev: i16, cost: i32, message: Option<MessageData>) -> Self {
        Self {
            coord,
            selev,
            cost,
            message,
        }
    }

    #[inline]
    pub fn elev_meters(&self) -> f64 {
        f64::from(self.selev) / 4.0
    }

    #[inline]
    pub fn time(&self) -> f32 {
        self.message.as_ref().map_or(0.0, |m| m.time)
    }

    #[inline]
    pub fn energy(&self) -> f32 {
        self.message.as_ref().map_or(0.0, |m| m.energy)
    }

    #[inline]
    pub fn calc_distance(&self, other: &Self) -> i32 {
        distance(
            self.coord.ilon,
            self.coord.ilat,
            other.coord.ilon,
            other.coord.ilat,
        )
        .round()
        .max(1.0) as i32
    }
}

/// Complete computed route track with statistics, messages, voice hints, and detours.
#[derive(Debug, Clone, Default)]
pub struct OsmTrack {
    pub name: String,
    pub nodes: Vec<PathElement>,
    pub distance: i32,
    pub ascend: i32,
    pub plain_ascend: i32,
    pub cost: i32,
    pub energy: i32,
    pub show_speed_profile: bool,
    pub show_time: bool,
    pub export_waypoints: bool,
    pub export_corrected_waypoints: bool,
    pub matched_waypoints: Vec<MatchedWaypoint>,
    pub pois: Vec<Poi>,
    pub voice_hints: Option<VoiceHintList>,
    /// Detour branches indexed by junction packed node ID (for voice hint generation).
    pub detour_map: HashMap<u64, Vec<MessageData>, FastBuildHasher>,
    /// Fast lookup of node IDs present in this track (for alternative-route penalization).
    pub node_set: HashSet<u64, FastBuildHasher>,
}

impl OsmTrack {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn build_indices(&mut self) {
        self.node_set.clear();
        self.node_set.reserve(self.nodes.len());
        for n in &self.nodes {
            self.node_set.insert(n.coord.pack_id());
        }
    }

    pub fn contains_node(&self, id64: u64) -> bool {
        self.node_set.contains(&id64)
    }

    pub fn add_nodes_from(&mut self, other: &Self) {
        self.node_set.reserve(other.nodes.len());
        for n in &other.nodes {
            self.node_set.insert(n.coord.pack_id());
        }
    }

    /// Appends a subsequent leg `seg` onto this multi-waypoint track, adjusting cumulative time/energy
    /// and backfilling missing junction elevations (matching `OsmTrack.appendTrack`).
    pub fn append_track(&mut self, mut seg: Self) {
        if seg.nodes.is_empty() {
            return;
        }
        if self.nodes.is_empty() {
            self.nodes = seg.nodes;
            if self.detour_map.is_empty() {
                self.detour_map = seg.detour_map;
            } else if !seg.detour_map.is_empty() {
                self.detour_map.reserve(seg.detour_map.len());
                for (k, v) in seg.detour_map {
                    self.detour_map.entry(k).or_default().extend(v);
                }
            }
            self.cost += seg.cost;
            return;
        }
        let our_size = self.nodes.len();
        let time_offset = self.nodes.last().map_or(0.0, PathElement::time);
        let energy_offset = self.nodes.last().map_or(0.0, PathElement::energy);
        let cost_offset = self.nodes.last().map_or(0, |n| n.cost);

        // Merge the junction vertex only when it represents the same snapped point (<= 1.5 m snap radius)
        let merge_junction = self.nodes.last().is_some_and(|last| {
            let first = &seg.nodes[0];
            last.coord == first.coord
                || distance(
                    last.coord.ilon,
                    last.coord.ilat,
                    first.coord.ilon,
                    first.coord.ilat,
                ) <= 1.5
        });

        let add_len = if merge_junction {
            seg.nodes.len() - 1
        } else {
            seg.nodes.len()
        };
        self.nodes.reserve(add_len);

        for (i, mut elem) in seg.nodes.drain(..).enumerate() {
            if i == 0 && our_size > 0 && merge_junction {
                if let Some(last) = self.nodes.last_mut()
                    && last.selev == i16::MIN
                {
                    set_node_selev(last, elem.selev);
                }
                continue;
            }
            elem.cost += cost_offset;
            if let Some(m) = elem.message.as_mut() {
                m.time += time_offset;
                m.energy += energy_offset;
            }
            self.nodes.push(elem);
        }
        if !seg.detour_map.is_empty() {
            if self.detour_map.is_empty() {
                self.detour_map = seg.detour_map;
            } else {
                self.detour_map.reserve(seg.detour_map.len());
                for (k, v) in seg.detour_map {
                    self.detour_map.entry(k).or_default().extend(v);
                }
            }
        }
        self.cost += seg.cost;
    }

    /// Interpolates missing (`i16::MIN`) elevations across bridges, tunnels, and start/end
    /// beeline segments (port of `RoutingEngine.postElevationCheck`).
    pub fn post_elevation_check(&mut self) {
        let len = self.nodes.len();
        let Some(first_valid) = self.nodes.iter().position(|n| n.selev != i16::MIN) else {
            return;
        };
        let last_valid = self
            .nodes
            .iter()
            .rposition(|n| n.selev != i16::MIN)
            .unwrap_or(first_valid);

        // Fill leading and trailing missing elevations (e.g. beeline legs)
        let first_elev = self.nodes[first_valid].selev;
        for node in &mut self.nodes[..first_valid] {
            set_node_selev(node, first_elev);
        }
        let last_elev = self.nodes[last_valid].selev;
        for node in &mut self.nodes[last_valid + 1..len] {
            set_node_selev(node, last_elev);
        }

        // Interpolate each interior gap `[gap_start..gap_end)` between valid anchors
        // `start_anchor = gap_start - 1` and `end_anchor = gap_end`, preserving valid anchors.
        let mut idx = first_valid + 1;
        while idx < last_valid {
            if self.nodes[idx].selev != i16::MIN {
                idx += 1;
                continue;
            }
            let gap_start = idx;
            while idx < last_valid && self.nodes[idx].selev == i16::MIN {
                idx += 1;
            }
            let gap_end = idx;
            let start_anchor = gap_start - 1;
            let start_elev = f64::from(self.nodes[start_anchor].selev);
            let end_elev = f64::from(self.nodes[gap_end].selev);

            let total_dist: i32 = (gap_start..=gap_end)
                .map(|k| self.nodes[k].calc_distance(&self.nodes[k - 1]))
                .sum();
            let mut dist_rest = total_dist;
            let mut incline = if total_dist > 0 {
                (end_elev - start_elev) / (f64::from(total_dist) / 100.0)
            } else {
                0.0
            };

            let mut last_msg: Option<Arc<str>> = None;
            let mut tmp_incline = 0.0f64;
            let mut start_incline = 0.0f64;
            let mut has_incline_tags = false;
            let mut selev = start_elev;
            let mut prev_coord = self.nodes[start_anchor].coord;

            for node in &mut self.nodes[gap_start..gap_end] {
                if let Some(msg) = node
                    .message
                    .as_ref()
                    .and_then(|m| m.way_key_values.as_ref())
                    && last_msg.as_deref() != Some(msg.as_ref())
                {
                    if let Some(parsed_qm) = parse_incline_qm_per_100m(msg) {
                        has_incline_tags = true;
                        tmp_incline = parsed_qm;
                    } else {
                        tmp_incline = 0.0;
                    }
                    if start_incline == 0.0 {
                        start_incline = tmp_incline;
                    } else if start_incline < 0.0 && tmp_incline > 0.0 && dist_rest > 0 {
                        tmp_incline = (end_elev - selev) / (f64::from(dist_rest) / 100.0);
                    }
                    last_msg = Some(Arc::clone(msg));
                }
                let cur_coord = node.coord;
                let tmp_dist = distance(
                    cur_coord.ilon,
                    cur_coord.ilat,
                    prev_coord.ilon,
                    prev_coord.ilat,
                )
                .round()
                .max(1.0) as i32;
                dist_rest -= tmp_dist;
                if has_incline_tags {
                    incline = tmp_incline;
                }
                selev += f64::from(tmp_dist) / 100.0 * incline;
                let rounded = selev
                    .round()
                    .clamp(f64::from(i16::MIN + 1), f64::from(i16::MAX)) as i16;
                set_node_selev(node, rounded);
                prev_coord = cur_coord;
            }
        }
    }

    /// Recomputes total distance, filtered ascent, plain ascent, and energy
    /// (exact port of `RoutingEngine.recalcTrack` with per-point elevation filter).
    pub fn recalc_stats_with_filter<F>(&mut self, filter_for_point: F)
    where
        F: Fn(RawCoord) -> f64,
    {
        if self.nodes.is_empty() {
            self.distance = 0;
            self.ascend = 0;
            self.plain_ascend = 0;
            self.energy = 0;
            return;
        }

        let mut total_dist = 0i32;
        let mut ehb = 0.0f64;
        let mut ascend = 0.0f64;
        let mut ele_start: Option<i16> = None;
        let mut ele_end: Option<i16> = None;

        for i in 0..self.nodes.len() {
            let selev = self.nodes[i].selev;
            if selev != i16::MIN {
                if ele_start.is_none() {
                    ele_start = Some(selev);
                }
                ele_end = Some(selev);
            }
            if i > 0 {
                total_dist += self.nodes[i].calc_distance(&self.nodes[i - 1]);
                let ele_last = self.nodes[i - 1].selev;
                if ele_last != i16::MIN && selev != i16::MIN {
                    // Java: ehb += (ele_last - ele) * (-0.25) == (ele - ele_last) * 0.25
                    ehb += f64::from(i32::from(selev) - i32::from(ele_last)) * 0.25;
                }
                let filter = -filter_for_point(self.nodes[i].coord).abs();
                if ehb > 0.0 {
                    ascend += ehb;
                    ehb = 0.0;
                } else if ehb < filter {
                    ehb = filter;
                }
            }
        }

        self.distance = total_dist;
        self.ascend = ascend as i32;
        self.plain_ascend = match (ele_start, ele_end) {
            (Some(s), Some(e)) => (f64::from(i32::from(e) - i32::from(s)) * 0.25 + 0.5).floor() as i32,
            _ => 0,
        };
        self.energy = self.nodes.last().map_or(0, |n| n.energy() as i32);
    }

    /// Visits speed-profile rows (`[index, vmaxExplicit, vmax, vmin, vnode, extraTime]`)
    /// matching `OsmTrack.aggregateSpeedProfile` without allocating a `Vec`.
    pub fn for_each_speed_profile(&self, mut f: impl FnMut([i32; 6])) {
        let mut vmax = -1;
        let mut vmaxe = -1;
        let mut vmin = -1;
        let mut extra_time = 0;
        for i in (1..self.nodes.len()).rev() {
            let Some(m) = &self.nodes[i].message else {
                continue;
            };
            let vnode = m.vnode0.min(m.vnode1);
            if vmax != m.vmax
                || vmin != m.vmin
                || vmaxe != m.vmax_explicit
                || (vnode > 0 && vnode < m.vmax)
                || extra_time != m.extra_time
            {
                vmax = m.vmax;
                vmin = m.vmin;
                vmaxe = m.vmax_explicit;
                extra_time = m.extra_time;
                f([i as i32, vmaxe, vmax, vmin, vnode, extra_time]);
            }
        }
    }

    /// Returns whether `aggregate_speed_profile` would emit at least one row.
    pub(crate) fn has_speed_profile(&self) -> bool {
        for i in (1..self.nodes.len()).rev() {
            let Some(m) = &self.nodes[i].message else {
                continue;
            };
            let vnode = m.vnode0.min(m.vnode1);
            if m.vmax != -1
                || m.vmin != -1
                || m.vmax_explicit != -1
                || (vnode > 0 && vnode < m.vmax)
                || m.extra_time != 0
            {
                return true;
            }
        }
        false
    }

    /// Computes speed-profile rows (`[index, vmaxExplicit, vmax, vmin, vnode, extraTime]`)
    /// matching `OsmTrack.aggregateSpeedProfile`.
    pub fn aggregate_speed_profile(&self) -> Vec<[i32; 6]> {
        let mut res = Vec::new();
        self.for_each_speed_profile(|row| res.push(row));
        res
    }

    pub fn total_seconds(&self) -> i32 {
        if self.nodes.len() < 2 {
            return 0;
        }
        let dt = self.nodes.last().unwrap().time() - self.nodes[0].time();
        (dt + 0.5) as i32
    }

    /// Visits each aggregated message row in order without cloning `MessageData` or formatting TSV strings.
    pub fn for_each_aggregated_message(&self, mut f: impl FnMut(&AggregatedMessage<'_>)) {
        let mut current: Option<AggregatedMessage<'_>> = None;

        for n in &self.nodes {
            let Some(m) = &n.message else {
                continue;
            };
            let Some(way_kv) = m.way_key_values.as_deref() else {
                continue;
            };
            let mut row = AggregatedMessage {
                lon: m.lon,
                lat: m.lat,
                ele: m.ele,
                linkdist: m.linkdist,
                costfactor: m.costfactor,
                linkelevationcost: m.linkelevationcost,
                linkturncost: m.linkturncost,
                linknodecost: m.linknodecost,
                linkinitcost: m.linkinitcost,
                way_key_values: way_kv,
                node_key_values: m.node_key_values.as_deref(),
                time: m.time,
                energy: m.energy,
            };
            if let Some(prev) = current.take() {
                let same_way = std::ptr::eq(prev.way_key_values, row.way_key_values)
                    || prev.way_key_values == row.way_key_values;
                if prev.node_key_values.is_some() || !same_way {
                    f(&prev);
                } else {
                    row.linkdist += prev.linkdist;
                    row.linkelevationcost += prev.linkelevationcost;
                    row.linkturncost += prev.linkturncost;
                    row.linknodecost += prev.linknodecost;
                    row.linkinitcost += prev.linkinitcost;
                }
            }
            current = Some(row);
        }
        if let Some(last) = current {
            f(&last);
        }
    }

    /// Aggregates consecutive identical way-tag messages into summary TSV rows.
    pub fn aggregate_messages(&self) -> Vec<String> {
        let mut res = Vec::new();
        self.for_each_aggregated_message(|row| {
            let mut line = String::with_capacity(
                64 + row.way_key_values.len() + row.node_key_values.map_or(0, str::len),
            );
            row.write_tsv_row(&mut line);
            res.push(line);
        });
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_elevation_check_ignores_max_incline_and_non_numeric_incline() {
        let make_node = |ilat: i32, selev: i16, tags: &str| {
            let msg = MessageData {
                way_key_values: Some(tags.into()),
                ele: selev,
                ..Default::default()
            };
            PathElement::new(RawCoord::new(188_000_000, ilat), selev, 0, Some(msg))
        };

        let mut track = OsmTrack::new("incline_test");
        track.nodes = vec![
            make_node(140_000_000, i16::MIN, "leading"),
            make_node(140_001_000, 400, "highway=road"),
            make_node(140_002_000, i16::MIN, "max_incline=50% incline=up"),
            make_node(140_003_000, 800, "highway=road"),
            make_node(140_004_000, i16::MIN, "trailing"),
        ];
        track.post_elevation_check();

        // Leading and trailing gaps update both selev and message.ele
        assert_eq!(track.nodes[0].selev, 400);
        assert_eq!(track.nodes[0].message.as_ref().unwrap().ele, 400);
        assert_eq!(track.nodes[4].selev, 800);
        assert_eq!(track.nodes[4].message.as_ref().unwrap().ele, 800);

        // Middle gap must linearly interpolate (~600), not treat max_incline=50% or incline=up as 50%/0%
        let mid = track.nodes[2].selev;
        assert!(mid > 500 && mid < 700, "expected linear interpolation ~600, got {mid}");
        assert_eq!(track.nodes[2].message.as_ref().unwrap().ele, mid);
    }

    #[test]
    fn post_elevation_check_clamps_away_from_i16_min() {
        let make_node = |ilat: i32, selev: i16, tags: &str| {
            let msg = MessageData {
                way_key_values: Some(tags.into()),
                ele: selev,
                ..Default::default()
            };
            PathElement::new(RawCoord::new(188_000_000, ilat), selev, 0, Some(msg))
        };
        let mut track = OsmTrack::new("clamp_test");
        track.nodes = vec![
            make_node(140_000_000, 0, "highway=road"),
            make_node(140_010_000, i16::MIN, "incline=-99999%"),
            make_node(140_020_000, 0, "highway=road"),
        ];
        track.post_elevation_check();
        assert_ne!(track.nodes[1].selev, i16::MIN);
        assert_eq!(track.nodes[1].selev, i16::MIN + 1);
    }

    #[test]
    fn post_elevation_check_resets_incline_on_non_numeric_token() {
        let make_node = |ilat: i32, selev: i16, tags: &str| {
            let msg = MessageData {
                way_key_values: Some(tags.into()),
                ele: selev,
                ..Default::default()
            };
            PathElement::new(RawCoord::new(188_000_000, ilat), selev, 0, Some(msg))
        };
        let mut track = OsmTrack::new("incline_reset_test");
        track.nodes = vec![
            make_node(140_000_000, 400, "highway=road"),
            make_node(140_001_000, i16::MIN, "incline=5%"),
            make_node(140_002_000, i16::MIN, "incline=up"),
            make_node(140_003_000, 420, "highway=road"),
        ];
        track.post_elevation_check();
        assert!(
            track.nodes[1].selev > 400,
            "expected incline=5% to increase elevation, got {}",
            track.nodes[1].selev
        );
        assert_eq!(
            track.nodes[2].selev, track.nodes[1].selev,
            "expected incline=up after incline=5% to reset tmp_incline to 0.0"
        );
    }

    #[test]
    fn post_elevation_check_uses_quarter_meter_incline_units_and_preserves_anchors() {
        let make_node = |ilat: i32, selev: i16, tags: &str| {
            let msg = MessageData {
                way_key_values: Some(tags.into()),
                ele: selev,
                ..Default::default()
            };
            PathElement::new(RawCoord::new(188_000_000, ilat), selev, 0, Some(msg))
        };
        // ~111 m per 1_000 microdegrees latitude: 5% grade over 111 m = +5.55 m = +22.2 quarter-meters
        let mut track = OsmTrack::new("qm_units");
        track.nodes = vec![
            make_node(140_000_000, 400, "highway=road"),
            make_node(140_001_000, i16::MIN, "incline=5%"),
            make_node(140_002_000, 500, "highway=road"),
            make_node(140_003_000, 900, "highway=road"),
        ];
        track.post_elevation_check();
        assert_eq!(track.nodes[0].selev, 400, "start anchor must not be modified");
        assert_eq!(track.nodes[2].selev, 500, "end anchor must not be overwritten by node[3]");
        assert_eq!(track.nodes[3].selev, 900);
        assert!(
            (420..=425).contains(&track.nodes[1].selev),
            "5% over ~111m should add ~22 quarter-meters (got {})",
            track.nodes[1].selev
        );

        // Degree incline: 5° -> tan(5°) ≈ 0.0875 -> ~38.8 quarter-meters over 111 m
        let mut deg_track = OsmTrack::new("deg_units");
        deg_track.nodes = vec![
            make_node(140_000_000, 400, "highway=road"),
            make_node(140_001_000, i16::MIN, "incline=5°"),
            make_node(140_002_000, 500, "highway=road"),
        ];
        deg_track.post_elevation_check();
        assert!(
            (435..=442).contains(&deg_track.nodes[1].selev),
            "5° over ~111m should add ~39 quarter-meters (got {})",
            deg_track.nodes[1].selev
        );
    }
}
