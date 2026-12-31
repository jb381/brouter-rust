//! A made-up region of about 17 x 17 km, built in code and identical on every machine.
//!
//! It lies around 10 E / 50 N, where four `.rd5` files meet, and contains what real maps have
//! and tiny fixtures do not: thousands of junctions, hills, one-way streets, turn restrictions,
//! roundabouts, a river with few crossings, dead ends, parallel roads, and cut-off islands.
//!
//! The model ([`World`]) stays available next to the encoded map, so tests can check a route
//! against the roads it was built from instead of against the engine's own view of them.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use brouter_codec::MicroCacheBuilder;
use brouter_expressions::LookupMetadata;
use brouter_mapaccess::rd5_diff::write_rd5_container;
use brouter_mapaccess::{MemorySegmentSource, segment_base_name};
use brouter_util::RawCoord;

/// 10 E / 50 N in raw coordinates: the corner shared by E5_N45, E5_N50, E10_N45, and E10_N50.
pub const CENTER: RawCoord = RawCoord {
    ilon: 190_000_000,
    ilat: 140_000_000,
};
const SIZE: usize = 56;
const STEP_LON: i32 = 4_200;
const STEP_LAT: i32 = 2_700;
const DIVISOR: i32 = 32;
const CELL: i32 = 1_000_000 / DIVISOR;
/// The river runs between this row and the next one.
const RIVER_ROW: usize = 27;

/// Everything closer to the center belongs to the connected main network.
pub const MAIN_NETWORK: i32 = 116_000;
/// Marks unknown elevation (bridges and tunnels) in `.rd5` files.
pub const NO_ELEVATION: i16 = i16::MIN;

/// SplitMix64: tiny, and identical on every platform.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform value in `lo..hi`.
    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        lo + (self.next_u64() % (hi - lo) as u64) as i32
    }

    pub fn index(&mut self, len: usize) -> usize {
        (self.next_u64() % len as u64) as usize
    }

    pub fn percent(&mut self, chance: u64) -> bool {
        self.next_u64() % 100 < chance
    }
}

type Tags = Vec<(&'static str, &'static str)>;

#[derive(Debug, Clone)]
pub struct Node {
    pub coord: RawCoord,
    /// Elevation in quarter meters.
    pub selev: i16,
    pub tags: Tags,
}

/// A road from `from` to `to`. One-way roads are drawn in driving direction.
#[derive(Debug, Clone)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub tags: Tags,
    /// Shape points between the two ends.
    pub shape: Vec<(RawCoord, i16)>,
}

impl Edge {
    pub fn tag(&self, key: &str) -> Option<&'static str> {
        self.tags.iter().find(|(k, _)| *k == key).map(|&(_, v)| v)
    }

    pub fn is_oneway(&self) -> bool {
        self.tag("oneway") == Some("yes") || self.tag("junction") == Some("roundabout")
    }

    /// All points in the given direction, including both ends.
    pub fn points(&self, nodes: &[Node], reverse: bool) -> Vec<RawCoord> {
        let mut points = vec![nodes[self.from].coord];
        points.extend(self.shape.iter().map(|&(c, _)| c));
        points.push(nodes[self.to].coord);
        if reverse {
            points.reverse();
        }
        points
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Restriction {
    pub via: usize,
    /// `true` for "only this turn", `false` for "not this turn".
    pub only: bool,
    /// Bit 0: bicycles are exempt, bit 1: motorcars are exempt.
    pub exceptions: i16,
    pub from: RawCoord,
    pub to: RawCoord,
}

#[derive(Debug, Default)]
pub struct World {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub restrictions: Vec<Restriction>,
    /// Centers of road networks without a connection to the rest.
    pub islands: Vec<RawCoord>,
}

pub fn offset(c: RawCoord, dx: i32, dy: i32) -> RawCoord {
    RawCoord::new(c.ilon + dx, c.ilat + dy)
}

/// Elevation in quarter meters: hills made of integer triangle waves, so no floats are involved.
fn terrain(c: RawCoord) -> i16 {
    let wave = |v: i32, period: i32, height: i32| {
        let p = v.rem_euclid(period);
        p.min(period - p) * height / (period / 2)
    };
    let (x, y) = (c.ilon - CENTER.ilon, c.ilat - CENTER.ilat);
    (800 + wave(x + y, 61_000, 480) + wave(x - 2 * y, 37_000, 260) + wave(y, 9_000, 45)) as i16
}

fn between(a: RawCoord, b: RawCoord, num: i32, den: i32) -> RawCoord {
    RawCoord::new(
        a.ilon + (b.ilon - a.ilon) * num / den,
        a.ilat + (b.ilat - a.ilat) * num / den,
    )
}

/// Road tags for the grid line `line` (every 8th line is a main road, and so on).
fn road_tags(line: usize, vertical: bool, rng: &mut Rng) -> Tags {
    let mut tags: Tags = match line % 8 {
        0 if line == 24 && !vertical => vec![("highway", "motorway"), ("oneway", "yes")],
        0 => vec![("highway", "primary"), ("surface", "asphalt"), ("maxspeed", "100")],
        4 => vec![("highway", "secondary"), ("surface", "asphalt"), ("maxspeed", "70")],
        2 if vertical => vec![
            ("highway", "cycleway"),
            ("surface", "asphalt"),
            ("route_bicycle_lcn", "yes"),
        ],
        6 => vec![("highway", "tertiary"), ("surface", "asphalt")],
        _ => match rng.index(12) {
            0 => vec![("highway", "track"), ("tracktype", "grade2"), ("surface", "gravel")],
            1 => vec![("highway", "track"), ("tracktype", "grade4"), ("surface", "ground")],
            2 => vec![("highway", "path"), ("bicycle", "yes"), ("surface", "compacted")],
            3 => vec![("highway", "footway"), ("surface", "paving_stones")],
            4 => vec![("highway", "service"), ("access", "destination")],
            5 => vec![("highway", "living_street")],
            6 | 7 => vec![("highway", "unclassified"), ("surface", "asphalt")],
            _ => vec![("highway", "residential"), ("surface", "asphalt")],
        },
    };
    if !line.is_multiple_of(8) && rng.percent(9) {
        tags.push(("oneway", "yes"));
    }
    if line % 8 == 4 && rng.percent(20) {
        tags.push(("bicycle", "no"));
    }
    tags
}

impl World {
    /// A map of its own: a motorway heading east from the center, with an exit on the right and
    /// one on the left.
    pub fn motorway() -> Self {
        let mut world = Self::default();
        let mut taken = HashSet::new();
        let oneway = |highway| vec![("highway", highway), ("oneway", "yes")];
        let main: Vec<usize> =
            (0..6).map(|i| world.add_node(offset(CENTER, i * 6_000, 0), &mut taken)).collect();
        for pair in main.windows(2) {
            world.add_edge(pair[0], pair[1], oneway("motorway"));
        }
        for (exit, side) in [(1, -1), (3, 1)] {
            let from = world.nodes[main[exit]].coord;
            // The ramp splits after 20 m, so two instructions follow each other closely.
            let mut node = |x, y| world.add_node(offset(from, x, side * y), &mut taken);
            let [fork, other, end] = [node(250, 90), node(4_000, 700), node(3_000, 4_000)];
            world.add_edge(main[exit], fork, oneway("motorway_link"));
            world.add_edge(fork, other, oneway("motorway_link"));
            world.add_edge(fork, end, oneway("motorway_link"));
        }
        world
    }

    /// A map of its own: a roundabout at the center with a road in each direction. The one to the
    /// south has separate lanes in and out.
    pub fn roundabout() -> Self {
        let mut world = Self::default();
        let mut taken = HashSet::new();
        let mut node = |x, y| world.add_node(offset(CENTER, x, y), &mut taken);
        // Counterclockwise from the east.
        let ring = [(330, 0), (233, 148), (0, 210), (-233, 148), (-330, 0), (-233, -148), (0, -210), (233, -148)]
            .map(|(x, y)| node(x, y));
        let [east, north, west] = [node(6_000, 300), node(-200, 4_000), node(-6_000, -300)];
        let [fork, south] = [node(20, -600), node(0, -5_000)];
        let road = || vec![("highway", "secondary")];
        let lane = || vec![("highway", "secondary"), ("oneway", "yes")];
        for i in 0..8 {
            let tags = vec![("highway", "secondary"), ("junction", "roundabout")];
            world.add_edge(ring[i], ring[(i + 1) % 8], tags);
        }
        for (i, end) in [(0, east), (2, north), (4, west)] {
            world.add_edge(ring[i], end, road());
        }
        world.add_edge(ring[5], fork, lane());
        world.add_edge(fork, ring[7], lane());
        world.add_edge(fork, south, road());
        world
    }

    pub fn build(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let mut world = Self::default();
        let mut taken = HashSet::new();
        world.add_grid(&mut rng, &mut taken);
        world.add_dead_ends(&mut rng, &mut taken);
        world.add_islands(&mut taken);
        world.add_shapes(&mut rng);
        world.add_node_tags(&mut rng);
        world.add_restrictions(&mut rng);
        world
    }

    fn add_node(&mut self, coord: RawCoord, taken: &mut HashSet<u64>) -> usize {
        assert!(taken.insert(coord.pack_id()), "two nodes share {coord:?}");
        self.nodes.push(Node {
            coord,
            selev: terrain(coord),
            tags: Vec::new(),
        });
        self.nodes.len() - 1
    }

    fn add_edge(&mut self, from: usize, to: usize, tags: Tags) {
        self.edges.push(Edge {
            from,
            to,
            tags,
            shape: Vec::new(),
        });
    }

    fn add_grid(&mut self, rng: &mut Rng, taken: &mut HashSet<u64>) {
        // `ports[y][x]` are the nodes facing east, north, west, and south. They are all the same
        // node except at roundabouts.
        let mut ports = vec![vec![[0usize; 4]; SIZE]; SIZE];
        for (y, row) in ports.iter_mut().enumerate() {
            for (x, port) in row.iter_mut().enumerate() {
                let c = RawCoord::new(
                    CENTER.ilon + (x as i32 - SIZE as i32 / 2) * STEP_LON + rng.range(-900, 900),
                    CENTER.ilat + (y as i32 - SIZE as i32 / 2) * STEP_LAT + rng.range(-600, 600),
                );
                if x % 16 == 8 && y % 16 == 4 {
                    let ring = [(330, 0), (0, 210), (-330, 0), (0, -210)]
                        .map(|(dx, dy)| RawCoord::new(c.ilon + dx, c.ilat + dy));
                    *port = ring.map(|c| self.add_node(c, taken));
                    for i in 0..4 {
                        self.add_edge(
                            port[i],
                            port[(i + 1) % 4],
                            vec![("highway", "secondary"), ("junction", "roundabout")],
                        );
                    }
                } else {
                    *port = [self.add_node(c, taken); 4];
                }
            }
        }
        let mut crossings = 0;
        for y in 0..SIZE {
            for x in 0..SIZE {
                if x + 1 < SIZE && (y % 8 == 0 || rng.percent(88)) {
                    let (a, b) = (ports[y][x][0], ports[y][x + 1][2]);
                    self.add_edge(a, b, road_tags(y, false, rng));
                    if rng.percent(2) {
                        // A second road between the same two junctions.
                        self.add_edge(a, b, vec![("highway", "path"), ("surface", "gravel")]);
                    }
                }
                if y + 1 < SIZE {
                    let (a, b) = (ports[y][x][1], ports[y + 1][x][3]);
                    if y == RIVER_ROW {
                        if x == 9 || x == 40 {
                            crossings += 1;
                            self.add_edge(
                                a,
                                b,
                                vec![("highway", "secondary"), ("bridge", "yes")],
                            );
                        } else if x == 27 {
                            self.add_edge(a, b, vec![("route", "ferry")]);
                        }
                    } else if x % 8 == 0 || rng.percent(88) {
                        self.add_edge(a, b, road_tags(x, true, rng));
                    }
                }
                if x + 1 < SIZE && y + 1 < SIZE && y != RIVER_ROW && rng.percent(5) {
                    self.add_edge(
                        ports[y][x][0],
                        ports[y + 1][x + 1][2],
                        vec![("highway", "path"), ("bicycle", "yes"), ("surface", "ground")],
                    );
                }
            }
        }
        assert_eq!(crossings, 2);
    }

    fn add_dead_ends(&mut self, rng: &mut Rng, taken: &mut HashSet<u64>) {
        for n in 0..self.nodes.len() {
            if rng.percent(12) {
                let c = self.nodes[n].coord;
                let end = self.add_node(
                    RawCoord::new(c.ilon + rng.range(950, 1_500), c.ilat + rng.range(650, 900)),
                    taken,
                );
                self.add_edge(n, end, vec![("highway", "residential")]);
            }
        }
    }

    /// Networks nobody can reach: a tiny one in the middle of the region (the engine snaps to it
    /// first and has to recover), and a tiny one and two villages outside.
    fn add_islands(&mut self, taken: &mut HashSet<u64>) {
        let middle = RawCoord::new(CENTER.ilon + 44_350, CENTER.ilat + 31_050);
        let outside = RawCoord::new(CENTER.ilon + 180_000, CENTER.ilat + 20_000);
        for (center, step) in [(middle, 120), (outside, 2_000)] {
            let ring = [(0, 0), (step, 0), (step, step), (0, step)]
                .map(|(dx, dy)| RawCoord::new(center.ilon + dx, center.ilat + dy))
                .map(|c| self.add_node(c, taken));
            for i in 0..4 {
                self.add_edge(ring[i], ring[(i + 1) % 4], vec![("highway", "residential")]);
            }
            self.islands.push(center);
        }
        // The engine takes a network for an island if a search ends after fewer than 500 roads,
        // counted per direction. The first village has 224, the second 360 and 200 dead ends.
        // Both lie next to the region, so there are other roads to use instead.
        self.add_village(offset(CENTER, 116_400, 30_000), 8, taken);
        let large = self.add_village(offset(CENTER, 116_400, -40_000), 10, taken);
        for n in large {
            let c = self.nodes[n].coord;
            for (dx, dy) in [(400, 300), (400, -300)] {
                let end = self.add_node(offset(c, dx, dy), taken);
                self.add_edge(n, end, vec![("highway", "residential")]);
            }
        }
    }

    fn add_village(
        &mut self,
        corner: RawCoord,
        size: usize,
        taken: &mut HashSet<u64>,
    ) -> Vec<usize> {
        let street = || vec![("highway", "residential")];
        let mut nodes: Vec<usize> = Vec::new();
        for i in 0..size * size {
            let (x, y) = (i % size, i / size);
            nodes.push(self.add_node(offset(corner, x as i32 * 1_500, y as i32 * 1_000), taken));
            if x > 0 {
                self.add_edge(nodes[i - 1], nodes[i], street());
            }
            if y > 0 {
                self.add_edge(nodes[i - size], nodes[i], street());
            }
        }
        self.islands.push(corner);
        nodes
    }

    fn add_shapes(&mut self, rng: &mut Rng) {
        for i in 0..self.edges.len() {
            let (a, b) = (
                self.nodes[self.edges[i].from].coord,
                self.nodes[self.edges[i].to].coord,
            );
            let parallel = i > 0
                && self.edges[i - 1].from == self.edges[i].from
                && self.edges[i - 1].to == self.edges[i].to;
            let long = (a.ilon - b.ilon).abs() + (a.ilat - b.ilat).abs() > 1_500;
            if long && (parallel || rng.percent(40)) {
                let count = rng.range(1, 4);
                for k in 1..=count {
                    let c = between(a, b, k, count + 1);
                    let c = RawCoord::new(
                        c.ilon + rng.range(-250, 250),
                        c.ilat + rng.range(-250, 250),
                    );
                    let selev = terrain(c) + rng.range(-12, 13) as i16;
                    self.edges[i].shape.push((c, selev));
                }
            }
            if self.edges[i].tag("bridge").is_some() {
                self.edges[i].shape = vec![(between(a, b, 1, 2), NO_ELEVATION)];
            }
        }
    }

    fn add_node_tags(&mut self, rng: &mut Rng) {
        for n in 0..self.nodes.len() {
            self.nodes[n].tags = match rng.index(100) {
                0..=5 => vec![("highway", "traffic_signals")],
                6..=9 => vec![("highway", "crossing"), ("estimated_crossing_class", "4")],
                10..=12 => vec![("barrier", "bollard")],
                13..=14 => vec![("barrier", "gate")],
                _ => Vec::new(),
            };
        }
    }

    fn add_restrictions(&mut self, rng: &mut Rng) {
        let ends = self.edge_ends();
        for (via, ends) in ends.iter().enumerate() {
            if ends.len() < 3 || !rng.percent(7) {
                continue;
            }
            let from = rng.index(ends.len());
            let to = (from + 1 + rng.index(ends.len() - 1)) % ends.len();
            // Restrictions name the neighboring shape point, not the next junction.
            let neighbor = |(edge, reverse): (usize, bool)| {
                self.edges[edge].points(&self.nodes, reverse)[1]
            };
            self.restrictions.push(Restriction {
                via,
                only: rng.percent(25),
                exceptions: [0, 0, 1, 2][rng.index(4)],
                from: neighbor(ends[from]),
                to: neighbor(ends[to]),
            });
        }
    }

    /// For every node, its edges as `(edge, reverse)` where `reverse` means "leaves the node
    /// against the direction the edge was drawn in".
    pub fn edge_ends(&self) -> Vec<Vec<(usize, bool)>> {
        let mut ends = vec![Vec::new(); self.nodes.len()];
        for (i, e) in self.edges.iter().enumerate() {
            ends[e.from].push((i, false));
            ends[e.to].push((i, true));
        }
        ends
    }

    /// Encodes the region as `.rd5` files, sorted by name.
    pub fn encode(&self, lookups: &LookupMetadata) -> Vec<(String, Vec<u8>)> {
        self.encode_with_heights(lookups, 3)
    }

    /// `arc_seconds` tells how fine the heights are. Climbs are filtered differently for 1.
    pub fn encode_with_heights(
        &self,
        lookups: &LookupMetadata,
        arc_seconds: u8,
    ) -> Vec<(String, Vec<u8>)> {
        let cell_of = |c: RawCoord| (c.ilon / CELL, c.ilat / CELL);
        let ends = self.edge_ends();
        let mut cells: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
        for (n, node) in self.nodes.iter().enumerate() {
            cells.entry(cell_of(node.coord)).or_default().push(n);
        }
        let way_tags: Vec<Vec<u8>> = self
            .edges
            .iter()
            .map(|e| encode_tags(&lookups.way, &e.tags).expect("road tags"))
            .collect();

        type Squares = [Option<Vec<Option<Vec<u8>>>>; 25];
        let mut files: BTreeMap<String, Squares> = BTreeMap::new();
        for ((lon_idx, lat_idx), mut members) in cells {
            let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, DIVISOR);
            members.sort_by_key(|&n| builder.shrink_id(self.nodes[n].coord.pack_id()));
            for n in members {
                let node = &self.nodes[n];
                let c = node.coord;
                let node_tags = encode_tags(&lookups.node, &node.tags);
                let w = builder.writer_mut();
                for r in self.restrictions.iter().filter(|r| r.via == n) {
                    w.write_bool(true);
                    w.write_i16(r.exceptions);
                    w.write_bool(r.only);
                    for v in [r.from.ilon, r.from.ilat, r.to.ilon, r.to.ilat] {
                        w.write_i32(v);
                    }
                }
                w.write_bool(false);
                w.write_i16(node.selev);
                w.write_var_bytes(node_tags.as_deref());
                for &(edge, reverse) in &ends[n] {
                    let e = &self.edges[edge];
                    let target = self.nodes[if reverse { e.from } else { e.to }].coord;
                    let size = w.write_size_placeholder();
                    w.write_var_i32(target.ilon - c.ilon);
                    w.write_var_i32(target.ilat - c.ilat);
                    // Inside one cell the forward side carries the tags for both directions.
                    let same_cell = cell_of(target) == (lon_idx, lat_idx);
                    let tags = (!(reverse && same_cell)).then_some(way_tags[edge].as_slice());
                    w.write_mode_and_desc(reverse, tags);
                    if !reverse {
                        let (mut prev, mut prev_ele) = (c, node.selev);
                        for &(p, ele) in &e.shape {
                            w.write_var_i32(p.ilon - prev.ilon);
                            w.write_var_i32(p.ilat - prev.ilat);
                            w.write_var_i32(i32::from(ele) - i32::from(prev_ele));
                            (prev, prev_ele) = (p, ele);
                        }
                    }
                    w.inject_size(size);
                }
                builder.finish_node(c.pack_id());
            }
            let encoded = builder.finish().encode().expect("encode cell");
            let (lon_deg, lat_deg) = (lon_idx / DIVISOR, lat_idx / DIVISOR);
            let squares = files
                .entry(segment_base_name(lon_deg, lat_deg))
                .or_insert_with(|| std::array::from_fn(|_| None));
            let square = squares[((lon_deg % 5) * 5 + lat_deg % 5) as usize]
                .get_or_insert_with(|| vec![None; (DIVISOR * DIVISOR) as usize]);
            square[((lat_idx % DIVISOR) * DIVISOR + lon_idx % DIVISOR) as usize] = Some(encoded);
        }
        files
            .into_iter()
            .map(|(name, squares)| {
                let name = format!("{}.rd5", name.trim_end_matches(".rd5"));
                let data = write_rd5_container(
                    lookups.lookup_version,
                    1_700_000_000,
                    arc_seconds,
                    &squares,
                );
                (name, data)
            })
            .collect()
    }
}

fn encode_tags(
    table: &brouter_expressions::LookupTable,
    tags: &[(&'static str, &'static str)],
) -> Option<Vec<u8>> {
    let mut data = table.new_lookup_data();
    for &(k, v) in tags {
        table.add_tag_to_data(k, v, &mut data);
    }
    table.encode(&data)
}

pub fn memory_source(files: &[(String, Vec<u8>)]) -> MemorySegmentSource {
    let mut source = MemorySegmentSource::new();
    for (name, data) in files {
        source.insert(name, data.clone());
    }
    source
}

pub fn write_files(files: &[(String, Vec<u8>)], dir: &Path) {
    std::fs::create_dir_all(dir).expect("create segment directory");
    for (name, data) in files {
        std::fs::write(dir.join(name), data).expect("write segment");
    }
}
