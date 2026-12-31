//! Compares answers with `fixtures/golden/routes.json` and explains differences.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use brouter_core::RouteOutput;
use brouter_server::bench_stats::sha256_hex;
use serde::{Deserialize, Serialize};

use crate::common;

/// What is stored per request: readable numbers to judge a change, hashes to notice any change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub distance: i32,
    pub cost: i32,
    pub ascend: i32,
    pub seconds: i32,
    pub energy: i32,
    pub points: usize,
    pub turns: usize,
    /// Hash of the coordinates.
    pub path: String,
    /// Hash of the complete response text.
    pub output: String,
}

pub fn hash(bytes: &[u8]) -> String {
    sha256_hex(bytes)[..16].to_owned()
}

impl Answer {
    pub fn new(result: &Result<RouteOutput, String>) -> Self {
        let out = match result {
            Ok(out) => out,
            Err(e) => {
                return Self {
                    error: Some(e.clone()),
                    ..Self::default()
                };
            }
        };
        let mut answer = Self {
            output: hash(out.formatted.as_bytes()),
            ..Self::default()
        };
        if let Some(track) = &out.track {
            let coords: Vec<u8> = track
                .nodes
                .iter()
                .flat_map(|n| n.coord.pack_id().to_be_bytes())
                .collect();
            answer.path = hash(&coords);
            answer.distance = track.distance;
            answer.cost = track.cost;
            answer.ascend = track.ascend;
            answer.seconds = track.total_seconds();
            answer.energy = track.energy;
            answer.points = track.nodes.len();
            answer.turns = track.voice_hints.as_ref().map_or(0, |v| v.list.len());
        }
        answer
    }

    /// The most important thing that changed, and the details.
    fn difference(&self, now: &Self) -> (&'static str, String) {
        if self.error != now.error {
            let text = |a: &Self| a.error.clone().unwrap_or_else(|| "a route".to_owned());
            return ("success or error changed", format!("{} -> {}", text(self), text(now)));
        }
        let mut details = String::new();
        for (name, old, new) in [
            ("distance", i64::from(self.distance), i64::from(now.distance)),
            ("cost", i64::from(self.cost), i64::from(now.cost)),
            ("ascend", i64::from(self.ascend), i64::from(now.ascend)),
            ("seconds", i64::from(self.seconds), i64::from(now.seconds)),
            ("energy", i64::from(self.energy), i64::from(now.energy)),
            ("points", self.points as i64, now.points as i64),
            ("turns", self.turns as i64, now.turns as i64),
        ] {
            if old != new {
                let _ = write!(details, "{name} {old} -> {new}, ");
            }
        }
        let kind = if self.path != now.path {
            "takes a different path"
        } else if !details.is_empty() {
            "same path, different numbers"
        } else {
            details.push_str("only the response text differs");
            "same path and numbers, different text"
        };
        (kind, details.trim_end_matches(", ").to_owned())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Expected {
    /// Hashes of the maps, to tell "the map changed" from "the routing changed".
    pub maps: BTreeMap<String, String>,
    pub routes: BTreeMap<String, Answer>,
}

fn path() -> PathBuf {
    common::workspace_root().join("fixtures/golden/routes.json")
}

pub const HOW_TO_ACCEPT: &str = "If this is intended, run\n  \
    cargo test -p brouter-server --test routing_harness -- --ignored accept_current_routes\n\
    and commit fixtures/golden/routes.json, so the review shows which routes change.";

impl Expected {
    pub fn load() -> Self {
        let text = std::fs::read_to_string(path()).expect("read fixtures/golden/routes.json");
        serde_json::from_str(&text).expect("parse fixtures/golden/routes.json")
    }

    /// Writes one line per route, so a diff lists exactly the routes that changed.
    pub fn save(&self) {
        let lines = |out: &mut String, entries: Vec<String>| {
            out.push_str(&entries.join(",\n"));
            out.push('\n');
        };
        let entry = |key: &String, value: String| {
            format!("    {}: {value}", serde_json::to_string(key).unwrap())
        };
        let mut out = String::from("{\n  \"maps\": {\n");
        let maps = self.maps.iter();
        lines(&mut out, maps.map(|(k, v)| entry(k, serde_json::to_string(v).unwrap())).collect());
        out.push_str("  },\n  \"routes\": {\n");
        let routes = self.routes.iter();
        lines(&mut out, routes.map(|(k, v)| entry(k, serde_json::to_string(v).unwrap())).collect());
        out.push_str("  }\n}\n");
        std::fs::write(path(), out).expect("write fixtures/golden/routes.json");
    }

    /// Fails with a grouped summary if any answer differs from the stored one.
    pub fn check(&self, how: &str, answers: &[(String, Answer)]) {
        let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (id, now) in answers {
            match self.routes.get(id) {
                Some(old) if old == now => {}
                Some(old) => {
                    let (kind, details) = old.difference(now);
                    groups.entry(kind).or_default().push(format!("{id}: {details}"));
                }
                None => groups.entry("not in the file yet").or_default().push(id.clone()),
            }
        }
        if groups.is_empty() {
            return;
        }
        let changed: usize = groups.values().map(Vec::len).sum();
        let mut report = format!("{changed} of {} routes changed ({how}).\n", answers.len());
        for (kind, routes) in &groups {
            let _ = writeln!(report, "\n{} x {kind}:", routes.len());
            for route in routes.iter().take(12) {
                let _ = writeln!(report, "  {route}");
            }
            if routes.len() > 12 {
                let _ = writeln!(report, "  ... and {} more", routes.len() - 12);
            }
        }
        panic!("{report}\n{HOW_TO_ACCEPT}");
    }
}
