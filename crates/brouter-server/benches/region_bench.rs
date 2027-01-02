//! Criterion benchmarks on the made-up region of the routing harness: routes and tours of 5 to 110 km
//! over thousands of junctions, without downloading map files.

#[path = "../tests/routing_harness/cases.rs"]
mod cases;
#[path = "../tests/routing_harness/world.rs"]
mod world;

use std::collections::HashMap;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;

use brouter_core::RoutingEngine;
use brouter_expressions::LookupMetadata;
use brouter_mapaccess::SegmentSource;
use brouter_server::ProfileStore;
use brouter_server::params::parse_route_params;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

fn bench_region(c: &mut Criterion) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
    let lookups = LookupMetadata::from_file(dir.join("lookups.dat")).expect("lookups");
    let region = world::World::build(7);
    let cases = cases::all(&region);
    let source: Arc<dyn SegmentSource> =
        Arc::new(world::memory_source(&region.encode(&lookups)));
    let profiles = ProfileStore::new(&dir.join("lookups.dat"), dir, None, None).expect("profiles");

    let prepared: Vec<_> = [
        ("short_trekking", "profile/trekking/0"),
        ("long_trekking", "profile/trekking/5"),
        ("long_car", "profile/car-vario/5"),
        ("third_alternative", "alternative/gravel/0/3"),
        ("forty_avoided_areas", "avoid/many/trekking/0"),
        ("twelve_stops", "tour/12/trekking"),
        ("round_trip", "round_trip/45/many"),
    ]
    .into_iter()
    .map(|(name, id)| {
        let case = cases.iter().find(|c| c.id == id).expect(id);
        let params: HashMap<_, _> = case.params.clone().into_iter().collect();
        let request = parse_route_params(&params).expect(id);
        let profile =
            profiles.get_compiled(&request.profile, &request.profile_overrides).expect(id);
        let engine = RoutingEngine::new(Arc::clone(&source), profile);
        let mut unformatted = request.request.clone();
        unformatted.skip_format = true;
        (name, id, engine, request.request, unformatted)
    })
    .collect();

    let mut group = c.benchmark_group("region");
    group.throughput(Throughput::Elements(1));
    for (name, id, engine, request, _) in &prepared {
        group.bench_function(*name, |b| {
            b.iter(|| black_box(engine.route(black_box(request)).expect(id)))
        });
    }
    group.finish();

    let mut group = c.benchmark_group("region_unformatted");
    group.throughput(Throughput::Elements(1));
    for (name, id, engine, _, request) in &prepared {
        group.bench_function(*name, |b| {
            b.iter(|| black_box(engine.route(black_box(request)).expect(id)))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_region);
criterion_main!(benches);
