//! The requests whose answers are kept in `fixtures/golden/routes.json`.
//!
//! Requests use the public query parameters, so parameter parsing is covered as well.
#![allow(dead_code)]

use std::collections::BTreeMap;

use brouter_util::RawCoord;

use crate::world::{CENTER, MAIN_NETWORK, Rng, World, offset};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Map {
    /// The made-up region from `world.rs`.
    Region,
    /// Real OpenStreetMap data, compiled from `fixtures/map-creator/dreieich.pbf`.
    Dreieich,
    /// The made-up region, marked as having finer heights.
    FineHeights,
    /// A piece of motorway with two exits.
    Motorway,
    /// A roundabout with four roads.
    Roundabout,
}

impl Map {
    pub const ALL: [(&'static str, Self); 5] = [
        ("region", Self::Region),
        ("dreieich", Self::Dreieich),
        ("fine_heights", Self::FineHeights),
        ("motorway", Self::Motorway),
        ("roundabout", Self::Roundabout),
    ];
}

#[derive(Debug, Clone)]
pub struct Case {
    pub id: String,
    pub map: Map,
    pub params: BTreeMap<String, String>,
}

impl Case {
    fn with(mut self, key: &str, value: impl Into<String>) -> Self {
        self.params.insert(key.to_owned(), value.into());
        self
    }

    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.get(key).map(String::as_str)
    }

    /// Plain A-to-B routing along roads, without free legs or point queries.
    pub fn follows_roads(&self) -> bool {
        self.param("straight").is_none()
            && self.param("lonlats").is_none_or(|stops| !stops.contains(",d"))
            && matches!(self.param("engineMode"), None | Some("4"))
    }
}

pub const PROFILES: [&str; 15] = [
    "trekking",
    "fastbike",
    "fastbike-verylowtraffic",
    "gravel",
    "mtb",
    "hiking-mountain",
    "car-vario",
    "car-vario-nocost",
    "moped",
    "shortest",
    "skating",
    "vm-forum-liegerad-schnell",
    "vm-forum-velomobil-schnell",
    "tretvieh",
    "vibepacking",
];

pub fn lonlat(c: RawCoord) -> String {
    let degrees = |v: i32| format!("{}.{:06}", v / 1_000_000, v % 1_000_000);
    format!("{},{}", degrees(c.ilon - 180_000_000), degrees(c.ilat - 90_000_000))
}

fn lonlats(points: &[RawCoord]) -> String {
    points.iter().map(|&c| lonlat(c)).collect::<Vec<_>>().join("|")
}

struct Builder<'a> {
    world: &'a World,
    rng: Rng,
    cases: Vec<Case>,
}

impl Builder<'_> {
    /// A point close to a random junction of the main network.
    fn point(&mut self) -> RawCoord {
        loop {
            let c = self.world.nodes[self.rng.index(self.world.nodes.len())].coord;
            if (c.ilon - CENTER.ilon).abs() < MAIN_NETWORK {
                return offset(c, self.rng.range(-400, 400), self.rng.range(-300, 300));
            }
        }
    }

    fn points(&mut self, count: usize) -> Vec<RawCoord> {
        (0..count).map(|_| self.point()).collect()
    }

    fn region(&self, id: String, profile: &str, points: &[RawCoord]) -> Case {
        Case {
            id,
            map: Map::Region,
            params: BTreeMap::new(),
        }
        .with("lonlats", lonlats(points))
        .with("profile", profile)
        .with("format", "geojson")
    }

    fn profiles(&mut self) {
        for trip in 0..8 {
            let ends = self.points(2);
            for profile in PROFILES {
                let case = self.region(format!("profile/{profile}/{trip}"), profile, &ends);
                self.cases.push(case);
            }
        }
    }

    fn alternatives(&mut self) {
        for trip in 0..3 {
            let ends = self.points(2);
            let tour = self.points(4);
            for profile in ["trekking", "gravel", "car-vario", "shortest"] {
                for alt in 1..=3 {
                    let id = format!("alternative/{profile}/{trip}/{alt}");
                    let case = self
                        .region(id, profile, &ends)
                        .with("alternativeidx", alt.to_string());
                    self.cases.push(case);
                }
            }
            for alt in 1..=3 {
                let case = self
                    .region(format!("alternative/tour/{trip}/{alt}"), "fastbike", &tour)
                    .with("alternativeidx", alt.to_string());
                self.cases.push(case);
            }
        }
    }

    fn avoided_areas(&mut self) {
        let mid = |a: RawCoord, b: RawCoord| {
            RawCoord::new(a.ilon / 2 + b.ilon / 2, a.ilat / 2 + b.ilat / 2)
        };
        for trip in 0..4 {
            let ends = self.points(2);
            let m = mid(ends[0], ends[1]);
            let shape = |offsets: &[(i32, i32)]| {
                let points: Vec<_> = offsets.iter().map(|&(x, y)| lonlat(offset(m, x, y))).collect();
                points.join(",")
            };
            let ring = [(-9_000, -5_000), (8_000, -6_000), (11_000, 5_500), (0, 1_000), (-8_500, 6_000)];
            // More than eight areas switch the engine to its grid index.
            let dense: Vec<String> = (0..40)
                .map(|i| {
                    let c = offset(m, self.rng.range(-30_000, 30_000), self.rng.range(-20_000, 20_000));
                    let weight = if i % 3 == 0 { ",4" } else { "" };
                    format!("{},{}{weight}", lonlat(c), self.rng.range(60, 500))
                })
                .collect();
            let around_start = format!("{},400", lonlat(ends[0]));
            let kinds: [(&str, &str, String); 7] = [
                ("circle", "nogos", format!("{},1800", lonlat(m))),
                ("costly_circle", "nogos", format!("{},2500,3", lonlat(m))),
                ("polygon", "polygons", shape(&ring)),
                ("costly_polygon", "polygons", format!("{},2.5", shape(&ring))),
                ("line", "polylines", shape(&[(-14_000, -7_000), (2_000, 500), (13_000, 8_000)])),
                ("many", "nogos", dense.join("|")),
                ("around_start", "nogos", around_start),
            ];
            for (kind, key, value) in kinds {
                for profile in ["trekking", "car-vario"] {
                    let case = self
                        .region(format!("avoid/{kind}/{profile}/{trip}"), profile, &ends)
                        .with(key, value.clone());
                    self.cases.push(case);
                }
            }
        }
        // Tours search several legs with the same areas, and ignore an area only on the legs that
        // start or end in it. The large areas are far bigger than the cells of the grid index.
        for trip in 0..4 {
            let stops = self.points(5);
            let mut areas = vec![format!("{},700", lonlat(stops[2]))];
            areas.extend((0..30).map(|_| {
                let c = self.point();
                format!("{},{}", lonlat(c), self.rng.range(60, 350))
            }));
            let costly = stops[..3].iter().map(|&s| format!("{},4000,2.5", lonlat(offset(s, 9_000, 4_000))));
            for (kind, areas) in [
                ("tour", areas.clone()),
                ("tour_large_and_small", areas.iter().cloned().chain(costly).collect()),
            ] {
                for profile in ["trekking", "car-vario"] {
                    let case = self
                        .region(format!("avoid/{kind}/{profile}/{trip}"), profile, &stops)
                        .with("nogos", areas.join("|"));
                    self.cases.push(case);
                }
            }
        }
    }

    fn outputs(&mut self) {
        let ends = self.points(3);
        for format in ["geojson", "gpx", "kml", "csv"] {
            for timode in 0..=9 {
                let profile = if timode % 2 == 0 { "trekking" } else { "car-vario" };
                let case = self
                    .region(format!("output/{format}/{timode}"), profile, &ends)
                    .with("format", format)
                    .with("timode", timode.to_string());
                self.cases.push(case);
            }
            let poi = format!("{},Café <\"&'>", lonlat(offset(ends[1], 700, 300)));
            let case = self
                .region(format!("output/{format}/extras"), "trekking", &ends)
                .with("format", format)
                .with("trackname", "Grüße & <more>")
                .with("exportWaypoints", "1")
                .with("exportCorrectedWaypoints", "1")
                .with("pois", poi);
            self.cases.push(case);
        }
    }

    fn tours(&mut self) {
        for (i, count) in [3, 4, 5, 7, 9, 12].into_iter().enumerate() {
            let stops = self.points(count);
            for profile in ["trekking", "fastbike", "hiking-mountain", "car-vario"] {
                let case = self.region(format!("tour/{count}/{profile}"), profile, &stops);
                self.cases.push(case);
            }
            let straight = format!("{}", i % (count - 1));
            let case = self
                .region(format!("tour/{count}/free_leg"), "trekking", &stops)
                .with("straight", straight);
            self.cases.push(case);
            // The same stops with a new last one, as when someone drags the destination.
            let mut moved = stops.clone();
            *moved.last_mut().unwrap() = self.point();
            let case = self.region(format!("tour/{count}/moved_end"), "trekking", &moved);
            self.cases.push(case);
        }
    }

    fn round_trips(&mut self) {
        for (i, direction) in [0, 45, 135, 200, 290].into_iter().enumerate() {
            let start = [offset(CENTER, self.rng.range(-20_000, 20_000), self.rng.range(-9_000, 9_000))];
            for (kind, points, back) in [("few", 3, "0"), ("many", 9, "0"), ("there_and_back", 5, "1")] {
                let profile = ["trekking", "gravel", "hiking-mountain"][i % 3];
                let case = self
                    .region(format!("round_trip/{direction}/{kind}"), profile, &start)
                    .with("engineMode", "4")
                    .with("roundtripDistance", (1_000 + 700 * i).to_string())
                    .with("roundtripDirection", direction.to_string())
                    .with("roundtripPoints", points.to_string())
                    .with("allowSameway", back);
                self.cases.push(case);
            }
        }
    }

    fn settings(&mut self) {
        let settings: &[(&str, &[(&str, &str)])] = &[
            ("trekking", &[("avoid_unsafe", "1")]),
            ("trekking", &[("stick_to_cycleroutes", "1")]),
            ("trekking", &[("ignore_cycleroutes", "1")]),
            ("trekking", &[("allow_ferries", "0")]),
            ("trekking", &[("consider_elevation", "0")]),
            ("trekking", &[("considerTurnRestrictions", "0")]),
            ("trekking", &[("uphillcost", "80"), ("uphillcutoff", "0.5")]),
            ("trekking", &[("totalMass", "115"), ("bikerPower", "150")]),
            ("trekking", &[("pass1coefficient", "-1")]),
            ("trekking", &[("pass1coefficient", "4"), ("pass2coefficient", "1")]),
            ("trekking", &[("inverseRouting", "1")]),
            (
                "trekking",
                &[
                    ("consider_crossing", "1"),
                    ("crossing_Prio_H", "20"),
                    ("crossing_Prio_L", "15"),
                    ("cost_ToLeft_from_H_class4", "300"),
                    ("cost_ToRight_from_H_class4", "100"),
                ],
            ),
            ("trekking", &[("processUnusedTags", "1"), ("showSpeedProfile", "1"), ("showtime", "1")]),
            ("car-vario", &[("avoid_motorways", "1")]),
            ("car-vario", &[("avoid_unpaved", "1")]),
            ("car-vario", &[("vmax", "80")]),
            ("mtb", &[("correctMisplacedViaPoints", "1"), ("correctMisplacedViaPointsDistance", "600")]),
            ("gravel", &[("turnInstructionRoundabouts", "0")]),
            ("skating", &[("traffic_sensitivity", "4")]),
            ("vm-forum-velomobil-schnell", &[("avoid_elevation", "10")]),
            ("vibepacking", &[("gravel_intensity", "0")]),
        ];
        for (i, &(profile, overrides)) in settings.iter().enumerate() {
            for trip in 0..2 {
                let stops = self.points(2 + trip);
                let id = format!("setting/{profile}/{}/{trip}", overrides[0].0);
                let mut case = self.region(format!("{id}#{i}"), profile, &stops);
                for (key, value) in overrides {
                    case = case.with(&format!("profile:{key}"), *value);
                }
                self.cases.push(case);
            }
        }
        // Without turn restrictions, the search closes roads in both directions at once.
        for trip in 0..8 {
            let ends = self.points(2);
            for profile in ["trekking", "car-vario"] {
                let case = self
                    .region(format!("setting/no_restrictions/{profile}/{trip}"), profile, &ends)
                    .with("profile:considerTurnRestrictions", "0");
                self.cases.push(case);
            }
        }
        for heading in [-90, 0, 90, 180, 315] {
            let ends = self.points(2);
            let case = self
                .region(format!("heading/{heading}"), "car-vario", &ends)
                .with("heading", heading.to_string());
            self.cases.push(case);
        }
    }

    fn special_places(&mut self) {
        let [island, outside, village, large_village] = [0, 1, 2, 3].map(|i| self.world.islands[i]);
        let far = self.point();
        let on_road = {
            let e = &self.world.edges[40];
            let (a, b) = (self.world.nodes[e.from].coord, self.world.nodes[e.to].coord);
            (a, offset(a, (b.ilon - a.ilon) / 3, (b.ilat - a.ilat) / 3), b)
        };
        let places = [
            ("cut_off_start", vec![offset(island, 60, 5), far]),
            ("cut_off_end", vec![far, offset(island, 60, 5)]),
            ("cut_off_stop", vec![far, offset(island, 60, 5), self.point()]),
            ("unreachable", vec![far, outside]),
            ("cut_off_village_start", vec![offset(village, -200, 3_400), far]),
            ("cut_off_village_end", vec![far, offset(village, -200, 3_400)]),
            ("large_village_start", vec![offset(large_village, -200, 3_400), far]),
            ("large_village_end", vec![far, offset(large_village, -200, 3_400)]),
            ("inside_village", vec![offset(village, 200, 100), offset(village, 8_000, 6_000)]),
            ("no_road_nearby", vec![far, offset(CENTER, 150_000, -40_000)]),
            ("no_map", vec![far, offset(CENTER, 9_000_000, 0)]),
            ("same_road", vec![on_road.0, on_road.1]),
            ("same_road_backwards", vec![on_road.2, on_road.1]),
            ("same_point", vec![on_road.1, on_road.1]),
            ("same_stop_twice", vec![far, on_road.1, on_road.1, self.point()]),
        ];
        for (name, stops) in places {
            for profile in ["trekking", "car-vario", "hiking-mountain"] {
                let case = self.region(format!("place/{name}/{profile}"), profile, &stops);
                self.cases.push(case);
            }
        }
        for mode in ["2", "3"] {
            let spots = self.points(6);
            for format in ["geojson", "gpx"] {
                let case = self
                    .region(format!("place/info/{mode}/{format}"), "trekking", &spots)
                    .with("engineMode", mode)
                    .with("format", format);
                self.cases.push(case);
            }
        }
    }

    /// A closed fence around one end. The engine moves a cut-off stop to the next road up to
    /// five times. If that is not enough, it must say so instead of searching the whole map.
    fn behind_a_fence(&mut self) {
        let inside = self.world.nodes[self.world.nodes.len() / 4].coord;
        let far = self.world.nodes[self.world.nodes.len() / 2].coord;
        let fence = [(-1, -1), (1, -1), (1, 1), (-1, 1), (-1, -1)]
            .map(|(x, y)| lonlat(offset(inside, x * 5_000, y * 5_000)))
            .join(",");
        for (end, stops) in [("start", [inside, far]), ("end", [far, inside])] {
            for profile in ["trekking", "car-vario", "hiking-mountain"] {
                let id = format!("place/behind_a_fence/{end}/{profile}");
                let case = self.region(id, profile, &stops).with("polylines", fence.as_str());
                self.cases.push(case);
            }
        }
    }

    /// Nothing but straight lines, so only the profile decides time and energy.
    fn only_straight(&mut self) {
        let ends = [offset(CENTER, -30_000, 5_000), offset(CENTER, 40_000, -8_000)];
        for profile in ["trekking", "car-vario", "hiking-mountain", "shortest"] {
            let case = self
                .region(format!("place/only_straight/{profile}"), profile, &ends)
                .with("straight", "0");
            self.cases.push(case);
        }
    }

    fn motorway_exits(&mut self) {
        let start = offset(CENTER, 2_000, 0);
        let ends = [("stay", 28_000, 0), ("right", 9_000, -4_000), ("left", 21_000, 4_000)];
        for (name, x, y) in ends {
            for timode in ["2", "3"] {
                let id = format!("motorway/{name}/{timode}");
                let mut case = self
                    .region(id, "car-vario", &[start, offset(CENTER, x, y)])
                    .with("timode", timode);
                case.map = Map::Motorway;
                self.cases.push(case);
            }
        }
    }

    /// Settings that only matter together.
    fn combinations(&mut self) {
        for trip in 0..3 {
            let stops = self.points(3);
            for profile in ["car-vario", "trekking", "hiking-mountain"] {
                let case = self
                    .region(format!("speed_profile/{profile}/{trip}"), profile, &stops)
                    .with("profile:showSpeedProfile", "1");
                self.cases.push(case);
                let heading = (60 + 100 * trip).to_string();
                let case = self
                    .region(format!("heading/backwards/{profile}/{trip}"), profile, &stops)
                    .with("heading", heading)
                    .with("profile:inverseRouting", "1");
                self.cases.push(case.clone());
                let mut alternative = case.with("alternativeidx", "1");
                alternative.id.push_str("/alternative");
                self.cases.push(alternative);
                let [a, b, c] = [stops[0], stops[1], stops[2]].map(lonlat);
                for flag in ["m", "d"] {
                    let case = self
                        .region(format!("stop_type/{flag}/{profile}/{trip}"), profile, &stops)
                        .with("lonlats", format!("{a}|{b},{flag}|{c}"));
                    self.cases.push(case);
                }
            }
        }
    }

    /// Stops next to the region, further and further away from the last road.
    fn far_from_roads(&mut self) {
        for (i, far) in [122_000, 128_000, 150_000, 250_000].into_iter().enumerate() {
            let y = 20_000 * i as i32 - 50_000;
            let (west, east) = (offset(CENTER, -far, y), offset(CENTER, far, -y));
            for (name, stops) in
                [("one", vec![west, self.point()]), ("all", vec![west, self.point(), east])]
            {
                for range in ["0", "1"] {
                    let case = self
                        .region(format!("far_away/{name}/{far}/{range}"), "trekking", &stops)
                        .with("profile:use_dynamic_range", range);
                    self.cases.push(case);
                }
                let case = self
                    .region(format!("far_away/{name}/{far}/within_4_km"), "trekking", &stops)
                    .with("profile:use_dynamic_range", "0")
                    .with("profile:waypointCatchingRange", "4000");
                self.cases.push(case);
            }
        }
    }

    fn fine_heights(&mut self) {
        for (name, count) in [("trip", 2), ("tour", 5)] {
            let stops = self.points(count);
            for profile in ["trekking", "mtb", "hiking-mountain", "car-vario"] {
                let mut case =
                    self.region(format!("fine_heights/{name}/{profile}"), profile, &stops);
                case.map = Map::FineHeights;
                self.cases.push(case);
            }
        }
        // The middle leg leads through a square degree without a stop in or near it, so only the
        // thread that searches this leg knows how fine the heights are there.
        let stops = [(-100_000, 68_000), (-70_000, 66_000), (70_000, -66_000), (100_000, -68_000)]
            .map(|(x, y)| offset(CENTER, x, y));
        for profile in ["trekking", "mtb"] {
            let mut case = self
                .region(format!("fine_heights/corner/{profile}"), profile, &stops)
                .with("nogos", format!("{},700", lonlat(CENTER)));
            case.map = Map::FineHeights;
            self.cases.push(case);
        }
    }

    fn dreieich(&mut self) {
        let ends = "8.720897,50.002515|8.723658,49.997510";
        let real = |id: String, profile: &str, lonlats: &str| Case {
            id,
            map: Map::Dreieich,
            params: BTreeMap::new(),
        }
        .with("lonlats", lonlats)
        .with("profile", profile);
        for profile in PROFILES {
            self.cases.push(real(format!("dreieich/{profile}"), profile, ends).with("format", "gpx"));
            self.cases.push(
                real(format!("dreieich/{profile}/alternative"), profile, ends)
                    .with("format", "geojson")
                    .with("alternativeidx", "1"),
            );
        }
        self.cases.push(
            real("dreieich/info".into(), "trekking", ends)
                .with("format", "geojson")
                .with("engineMode", "3"),
        );
    }

    /// Stops a little beside the route, with the setting that leaves out the way there and back.
    fn misplaced_stops(&mut self) {
        let mut cases = Vec::new();
        for trip in 0..10 {
            let start = self.point();
            let mut near = || offset(start, self.rng.range(-12_000, 12_000), self.rng.range(-8_000, 8_000));
            let stops = [start, near(), near(), near()];
            for profile in ["trekking", "car-vario", "hiking-mountain"] {
                cases.push(self.region(format!("{profile}/{trip}"), profile, &stops));
            }
            cases.push(
                self.region(format!("any_distance/{trip}"), "gravel", &stops)
                    .with("profile:correctMisplacedViaPointsDistance", "0"),
            );
            cases.push(
                self.region(format!("inverse/{trip}"), "trekking", &stops)
                    .with("profile:inverseRouting", "1"),
            );
        }
        // The first two are from the tests of the original BRouter.
        for (name, profile, lonlats) in [
            ("side_road", "trekking", "8.708678,49.999188|8.71145,49.999761|8.715801,50.00065"),
            ("roundabout", "trekking", "8.699487,50.001257|8.701569,50.000092|8.704873,49.998898"),
            ("two_roundabouts", "car-vario", "8.717782,50.006730|8.717419,50.002785|8.722601,50.002156"),
            ("back_past_the_start", "trekking", "8.729005,50.013012|8.731561,50.016848|8.727215,50.019061"),
            ("behind_the_end", "car-vario", "8.724896,49.998389|8.729467,50.001709|8.727222,50.001898"),
        ] {
            let mut case = self.region(format!("dreieich/{name}"), profile, &[]).with("lonlats", lonlats);
            case.map = Map::Dreieich;
            cases.push(case.clone());
            if name == "side_road" {
                let mut wanted = case.clone().with("pois", "8.71145,49.999761,Shop");
                wanted.id.push_str("/with_poi");
                cases.push(wanted);
                let mut far = case.clone().with("profile:correctMisplacedViaPointsDistance", "15");
                far.id.push_str("/too_far");
                cases.push(far);
                let mut export = case.with("exportCorrectedWaypoints", "1");
                export.id.push_str("/exported");
                cases.push(export);
            }
        }
        let [west, stop] = [(-3_000, 0), (0, -1_400)].map(|(x, y)| offset(CENTER, x, y));
        for (name, x, y) in [("east", 4_000, 0), ("north", 0, 2_500), ("west", -5_000, 0), ("south", 0, -3_000)] {
            for profile in ["trekking", "car-vario"] {
                let stops = [west, stop, offset(CENTER, x, y)];
                let mut case = self.region(format!("lanes/{name}/{profile}"), profile, &stops);
                case.map = Map::Roundabout;
                cases.push(case);
            }
        }
        self.cases.extend(cases.into_iter().map(|mut case| {
            case.id.insert_str(0, "misplaced/");
            case.with("profile:correctMisplacedViaPoints", "1")
        }));
    }
}

pub fn all(world: &World) -> Vec<Case> {
    let mut b = Builder {
        world,
        rng: Rng::new(0x0b20_07e5),
        cases: Vec::new(),
    };
    b.profiles();
    b.alternatives();
    b.avoided_areas();
    b.outputs();
    b.tours();
    b.round_trips();
    b.settings();
    b.special_places();
    b.dreieich();
    b.behind_a_fence();
    b.only_straight();
    b.motorway_exits();
    b.combinations();
    b.far_from_roads();
    b.fine_heights();
    b.misplaced_stops();
    b.cases
}
