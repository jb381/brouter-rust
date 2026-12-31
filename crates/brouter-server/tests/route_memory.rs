//! Memory and map-reading budgets per kind of route.
//!
//! Unlike run times, these numbers are the same on every machine, so a normal test can check
//! them. They live in `fixtures/golden/route-memory.json`; see `docs/benchmarking.md`.
//!
//! This is a separate test program because its allocator counts everything in the process.

#[path = "routing_harness/cases.rs"]
mod cases;
mod common;
#[path = "routing_harness/world.rs"]
mod world;

use std::alloc::System;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use brouter_core::RoutingEngine;
use brouter_expressions::LookupMetadata;
use brouter_mapaccess::source::SegmentBounds;
use brouter_mapaccess::{
    DecodedTile, MemorySegmentSource, OsmFile, Result as MapResult, SegmentReader, SegmentSource,
};
use brouter_server::params::parse_route_params;
use peakmem_alloc::{PeakMemAlloc, PeakMemAllocTrait};
use serde::{Deserialize, Serialize};
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};

#[global_allocator]
static PEAK: PeakMemAlloc<&StatsAlloc<System>> = PeakMemAlloc::new(&INSTRUMENTED_SYSTEM);

/// Growth that passes without updating the file. The numbers repeat exactly, but a new Rust
/// version may change how collections grow.
const TOLERANCE_PERCENT: u64 = 3;

const ROUTES: [&str; 10] = [
    "profile/trekking/5",
    "profile/car-vario/5",
    "profile/shortest/5",
    "alternative/gravel/0/3",
    "alternative/tour/0/3",
    "avoid/many/trekking/0",
    "tour/12/trekking",
    "round_trip/45/many",
    "output/geojson/3",
    "place/info/3/geojson",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Usage {
    /// Largest amount of memory in use at once.
    peak_bytes: u64,
    /// Everything ever requested, including memory that was given back.
    allocated_bytes: u64,
    allocations: u64,
    tiles_read: u64,
    /// Size of these tiles in the map files, which is what a cold start reads from disk.
    bytes_read: u64,
}

impl Usage {
    fn numbers(self) -> [(&'static str, u64); 5] {
        [
            ("peak_bytes", self.peak_bytes),
            ("allocated_bytes", self.allocated_bytes),
            ("allocations", self.allocations),
            ("tiles_read", self.tiles_read),
            ("bytes_read", self.bytes_read),
        ]
    }
}

/// Counts the map tiles the engine asks for.
#[derive(Debug)]
struct CountingSource {
    inner: MemorySegmentSource,
    tiles: AtomicU64,
    bytes: AtomicU64,
}

impl SegmentSource for CountingSource {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn read_tile(&self, file: &Arc<OsmFile>, sub_idx: usize) -> MapResult<Option<Arc<DecodedTile>>> {
        if let Some((_, size)) = file.sub_tile_range(sub_idx)? {
            self.tiles.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(size as u64, Ordering::Relaxed);
        }
        self.inner.read_tile(file, sub_idx)
    }
}

fn measure() -> BTreeMap<String, Usage> {
    let lookups = LookupMetadata::from_file(common::profiles_dir().join("lookups.dat")).unwrap();
    let region = world::World::build(7);
    let cases = cases::all(&region);
    let source = Arc::new(CountingSource {
        inner: world::memory_source(&region.encode(&lookups)),
        tiles: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
    });
    let profiles = common::new_profile_store(None);
    ROUTES
        .iter()
        .map(|&id| {
            let case = cases.iter().find(|c| c.id == id).expect(id);
            let params: HashMap<_, _> = case.params.clone().into_iter().collect();
            let request = parse_route_params(&params).expect(id);
            let profile = profiles
                .get_compiled(&request.profile, &request.profile_overrides)
                .expect(id);
            let engine = RoutingEngine::new(Arc::clone(&source) as Arc<dyn SegmentSource>, profile);
            // The first run fills lazily created tables that stay for the whole process.
            engine.route(&request.request).expect(id);

            source.tiles.store(0, Ordering::Relaxed);
            source.bytes.store(0, Ordering::Relaxed);
            PEAK.reset_peak_memory();
            let before = INSTRUMENTED_SYSTEM.stats();
            let route = engine.route(&request.request).expect(id);
            let after = INSTRUMENTED_SYSTEM.stats();
            let usage = Usage {
                peak_bytes: PEAK.get_peak_memory() as u64,
                allocated_bytes: (after.bytes_allocated - before.bytes_allocated) as u64,
                allocations: (after.allocations + after.reallocations
                    - before.allocations
                    - before.reallocations) as u64,
                tiles_read: source.tiles.load(Ordering::Relaxed),
                bytes_read: source.bytes.load(Ordering::Relaxed),
            };
            drop(route);
            (id.to_owned(), usage)
        })
        .collect()
}

fn path() -> std::path::PathBuf {
    common::workspace_root().join("fixtures/golden/route-memory.json")
}

const HOW_TO_ACCEPT: &str = "If this is intended, run\n  \
    cargo test -p brouter-server --test route_memory -- --ignored accept_current_memory\n\
    and commit fixtures/golden/route-memory.json.";

#[test]
#[ignore = "rewrites fixtures/golden/route-memory.json; run it only to accept intended changes"]
fn accept_current_memory() {
    let mut out = String::from("{\n");
    let entries: Vec<String> = measure()
        .iter()
        .map(|(id, usage)| format!("  \"{id}\": {}", serde_json::to_string(usage).unwrap()))
        .collect();
    let _ = write!(out, "{}\n}}\n", entries.join(",\n"));
    std::fs::write(path(), out).expect("write budgets");
}

#[test]
fn routes_stay_within_their_memory_budget() {
    let text = std::fs::read_to_string(path()).expect("read budgets");
    let budgets: BTreeMap<String, Usage> = serde_json::from_str(&text).expect("parse budgets");
    let measured = measure();
    assert_eq!(
        budgets.keys().collect::<Vec<_>>(),
        measured.keys().collect::<Vec<_>>(),
        "the measured routes changed\n{HOW_TO_ACCEPT}"
    );
    let (mut worse, mut better) = (String::new(), String::new());
    for (id, now) in &measured {
        for ((name, budget), (_, now)) in budgets[id].numbers().into_iter().zip(now.numbers()) {
            let change = (now as f64 / budget.max(1) as f64 - 1.0) * 100.0;
            let line = format!("  {id}: {name} {budget} -> {now} ({change:+.1} %)\n");
            if now * 100 > budget * (100 + TOLERANCE_PERCENT) {
                worse.push_str(&line);
            } else if now * (100 + TOLERANCE_PERCENT) < budget * 100 {
                better.push_str(&line);
            }
        }
    }
    if !better.is_empty() {
        println!("Better than the budget. Accept the new numbers to keep the gain:\n{better}");
    }
    assert!(worse.is_empty(), "Routes need more than before:\n{worse}\n{HOW_TO_ACCEPT}");
}
