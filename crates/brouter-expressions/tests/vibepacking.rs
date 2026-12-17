//! Exercise the same encoded OSM tags and overrides as the routing engine.
use std::collections::HashMap;
use std::sync::Arc;

use brouter_expressions::{
    CompiledProfile, LookupMetadata, LookupTable, NodeEvaluator, WayBuiltins, WayEvaluator,
};

fn profile(params: &[(&str, &str)]) -> WayEvaluator {
    let lookups = LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap();
    let overrides: HashMap<_, _> = params
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let profile = CompiledProfile::from_file(
        "../../fixtures/profiles2/vibepacking.brf",
        Arc::new(lookups),
        &overrides,
    )
    .unwrap();
    WayEvaluator::new(Arc::new(profile))
}

fn encode(table: &LookupTable, tags: &str) -> Vec<u8> {
    let mut data = table.new_lookup_data();
    for tag in tags.split_whitespace() {
        let (key, value) = tag.split_once('=').unwrap();
        let idx = table.name_idx(key).unwrap();
        assert!(table.value_idx(idx, value).is_some(), "unknown tag {tag}");
        table.add_tag_to_data(key, value, &mut data);
    }
    table.encode(&data).unwrap()
}

fn way(eval: &mut WayEvaluator, tags: &str) -> WayBuiltins {
    let bytes = encode(&eval.profile().lookups.way, tags);
    eval.evaluate(false, &bytes)
}

fn node_cost(eval: &WayEvaluator, tags: &str) -> f32 {
    let bytes = encode(&eval.profile().lookups.node, tags);
    let mut nodes = NodeEvaluator::new(Arc::clone(eval.profile()));
    nodes.evaluate(false, &bytes, None).initial_cost
}

#[test]
fn prioritizes_firm_gravel_and_uses_quiet_asphalt_before_rough_tracks() {
    let mut eval = profile(&[]);
    assert!(eval.profile().global_bool("validForBikes", false));
    let firm = way(&mut eval, "highway=track surface=compacted");
    let paved = way(&mut eval, "highway=track surface=asphalt");
    let quiet = way(&mut eval, "highway=unclassified surface=asphalt");
    let gravel = way(&mut eval, "highway=track surface=gravel");
    assert_eq!(firm.max_speed, 34.0);
    assert_eq!(
        firm.cost_factor,
        way(&mut eval, "highway=track surface=fine_gravel").cost_factor
    );
    assert!(firm.cost_factor < gravel.cost_factor);
    assert!(way(&mut eval, "highway=track tracktype=grade2").cost_factor < gravel.cost_factor);
    assert!(
        way(&mut eval, "highway=path surface=compacted bicycle=yes").cost_factor
            < paved.cost_factor
    );
    assert!(gravel.cost_factor < paved.cost_factor);
    assert!(paved.cost_factor < quiet.cost_factor);
    for tags in [
        "highway=track surface=asphalt tracktype=grade2",
        "highway=track surface=gravel tracktype=grade4",
        "highway=track surface=compacted smoothness=horrible",
        "highway=track tracktype=grade5",
        "highway=track surface=mud",
        "highway=track surface=sand",
        "highway=path mtb:scale=1",
    ] {
        assert!(
            way(&mut eval, tags).cost_factor >= paved.cost_factor,
            "{tags}"
        );
    }
    let easy = way(
        &mut eval,
        "highway=path surface=dirt smoothness=intermediate mtb:scale=0",
    );
    assert!(easy.cost_factor > firm.cost_factor && easy.cost_factor < 2.0);
    assert_eq!(easy.max_speed, 22.0);
}

#[test]
fn avoids_busy_roads_and_only_credits_cycle_tracks_in_the_riding_direction() {
    let mut eval = profile(&[]);
    let quiet = way(&mut eval, "highway=unclassified surface=asphalt");
    let tertiary = way(&mut eval, "highway=tertiary maxspeed=50");
    let secondary = way(&mut eval, "highway=secondary maxspeed=100");
    let primary = way(
        &mut eval,
        "highway=primary maxspeed=100 estimated_traffic_class=6",
    );
    assert!(quiet.cost_factor < tertiary.cost_factor);
    assert!(tertiary.cost_factor < secondary.cost_factor);
    assert!(secondary.cost_factor < primary.cost_factor);
    assert!(secondary.initial_cost > quiet.initial_cost);
    let shared = way(
        &mut eval,
        "highway=secondary maxspeed=100 cycleway=shared_lane",
    );
    let lane = way(&mut eval, "highway=secondary maxspeed=100 cycleway=lane");
    let track = way(
        &mut eval,
        "highway=secondary maxspeed=100 cycleway:right=track",
    );
    assert_eq!(eval.inverse_builtins().cost_factor, secondary.cost_factor);
    assert_eq!(shared.cost_factor, secondary.cost_factor);
    assert!(track.cost_factor < lane.cost_factor && lane.cost_factor < shared.cost_factor);
    let both = way(
        &mut eval,
        "highway=secondary maxspeed=100 cycleway:left=track cycleway:left:oneway=no",
    );
    assert_eq!(both.cost_factor, track.cost_factor);
    assert_eq!(eval.inverse_builtins().cost_factor, track.cost_factor);
}

#[test]
fn excludes_technical_trails_and_respects_access_even_on_signed_routes() {
    let mut eval = profile(&[]);
    for tags in [
        "highway=motorway",
        "highway=path mtb:scale=2",
        "highway=path sac_scale=mountain_hiking",
        "highway=track smoothness=impassable",
        "highway=track access=private route_bicycle_lcn=yes",
        "highway=path bicycle=no foot=no route_bicycle_rcn=yes",
    ] {
        assert!(way(&mut eval, tags).cost_factor >= 10000.0, "{tags}");
    }
    assert!(
        way(
            &mut eval,
            "highway=track access=no bicycle=yes surface=compacted"
        )
        .cost_factor
            < 2.0
    );
    assert!(node_cost(&eval, "barrier=gate access=private") >= 1_000_000.0);
    way(&mut eval, "highway=residential oneway=yes foot=no");
    assert!(eval.inverse_builtins().cost_factor >= 10000.0);
    way(
        &mut eval,
        "highway=residential oneway=yes oneway:bicycle=no foot=no",
    );
    assert!(eval.inverse_builtins().cost_factor < 2.0);
}

#[test]
fn gravel_intensity_changes_the_tradeoff_without_discounting_mud() {
    let mut previous = 0.0;
    for intensity in ["0", "1", "2"] {
        let mut eval = profile(&[("gravel_intensity", intensity)]);
        let paved = way(&mut eval, "highway=track surface=asphalt").cost_factor;
        let firm = way(&mut eval, "highway=track surface=compacted").cost_factor;
        assert!(paved - firm > previous);
        assert!(way(&mut eval, "highway=track surface=mud").cost_factor > paved);
        previous = paved - firm;
    }
}

#[test]
fn wet_and_loaded_modes_have_independent_effects() {
    let mut dry = profile(&[]);
    let mut wet = profile(&[("assume_wet_conditions", "1")]);
    let mut loaded = profile(&[("bikepacking_loaded", "1")]);
    let dirt = "highway=track surface=dirt smoothness=good";
    let firm = "highway=track surface=compacted";
    assert!(way(&mut wet, dirt).cost_factor > way(&mut dry, dirt).cost_factor + 1.0);
    assert!(way(&mut wet, firm).cost_factor < 1.3);
    assert_eq!(wet.profile().global_var("totalMass", 0.0), 118.0);
    assert_eq!(loaded.profile().global_var("totalMass", 0.0), 125.0);
    let unloaded = way(&mut dry, firm);
    let packed = way(&mut loaded, firm);
    assert!(packed.uphill_cost > unloaded.uphill_cost);
    assert!(packed.uphill_max_slope < unloaded.uphill_max_slope);
    assert!(way(&mut loaded, dirt).downhill_cost > packed.downhill_cost);
    assert!(node_cost(&loaded, "barrier=cycle_barrier") > node_cost(&dry, "barrier=cycle_barrier"));
    assert_eq!(node_cost(&loaded, "barrier=cattle_grid"), 0.0);
}
