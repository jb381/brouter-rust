//! Property-based constant-optimizer equivalence oracle and parser robustness tests
//! for `brouter-expressions`.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_expressions::{CompiledProfile, LookupMetadata, WayEvaluator};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }

    fn range(&mut self, max_excl: usize) -> usize {
        (self.next_u64() as usize) % max_excl.max(1)
    }
}

fn gen_bool_expr(rng: &mut Rng, depth: usize) -> String {
    let atoms = [
        "highway=cycleway",
        "highway=residential",
        "highway=primary",
        "highway=track",
        "surface=asphalt",
        "surface=gravel",
        "oneway=yes",
        "reversedirection=yes",
        "equal flag_a 1",
        "greater const_w 2.0",
        "lesser const_w 5.0",
        "true",
        "false",
    ];
    if depth == 0 {
        return (*rng.pick(&atoms)).to_owned();
    }
    match rng.range(5) {
        0 => (*rng.pick(&atoms)).to_owned(),
        1 => format!("not {}", gen_bool_expr(rng, depth - 1)),
        2 => format!(
            "and {} {}",
            gen_bool_expr(rng, depth - 1),
            gen_bool_expr(rng, depth - 1)
        ),
        3 => format!(
            "or {} {}",
            gen_bool_expr(rng, depth - 1),
            gen_bool_expr(rng, depth - 1)
        ),
        _ => format!(
            "xor {} {}",
            gen_bool_expr(rng, depth - 1),
            gen_bool_expr(rng, depth - 1)
        ),
    }
}

fn gen_num_expr(rng: &mut Rng, depth: usize, allow_v1: bool) -> String {
    let leaves_no_v1 = ["0.5", "1.0", "1.5", "2.0", "3.5", "10.0", "const_w"];
    let leaves_with_v1 = ["0.5", "1.0", "1.5", "2.0", "3.5", "10.0", "const_w", "v1"];
    let leaves: &[&str] = if allow_v1 { &leaves_with_v1 } else { &leaves_no_v1 };
    if depth == 0 {
        return (*rng.pick(leaves)).to_owned();
    }
    match rng.range(7) {
        0 => (*rng.pick(leaves)).to_owned(),
        1 => format!(
            "add {} {}",
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
        2 => format!(
            "sub {} {}",
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
        3 => format!(
            "multiply {} {}",
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
        4 => format!(
            "min {} {}",
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
        5 => format!(
            "max {} {}",
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
        _ => format!(
            "if {} then {} else {}",
            gen_bool_expr(rng, depth - 1),
            gen_num_expr(rng, depth - 1, allow_v1),
            gen_num_expr(rng, depth - 1, allow_v1)
        ),
    }
}

#[test]
fn randomized_constant_optimizer_equivalence_oracle() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );

    // Pre-encode a diverse matrix of OSM way tag sets
    let mut encoded_ways: Vec<Vec<u8>> = Vec::new();
    for hw in ["cycleway", "residential", "primary", "track", "footway", "motorway"] {
        for surf in [None, Some("asphalt"), Some("gravel")] {
            for oneway in [false, true] {
                let mut ld = lookups.way.new_lookup_data();
                lookups.way.add_tag_to_data("highway", hw, &mut ld);
                if let Some(s) = surf {
                    lookups.way.add_tag_to_data("surface", s, &mut ld);
                }
                if oneway {
                    lookups.way.add_tag_to_data("oneway", "yes", &mut ld);
                }
                if let Some(enc) = lookups.way.encode(&ld) {
                    encoded_ways.push(enc);
                }
            }
        }
    }
    assert!(!encoded_ways.is_empty());

    let mut rng = Rng::new(0xE57_071C);

    for trial in 0..150 {
        let flag_a = rng.range(2);
        let const_w = *rng.pick(&["1.0", "2.5", "4.0", "6.0"]);
        let expr_v1 = gen_num_expr(&mut rng, 2, false);
        let expr_cf = gen_num_expr(&mut rng, 3, true);
        let expr_tc = gen_num_expr(&mut rng, 2, true);
        let expr_ic = gen_num_expr(&mut rng, 2, true);

        let src = format!(
            "\
---context:global
assign validForBikes = true
assign flag_a = {flag_a}
assign const_w = {const_w}

---context:way
assign v1 = max 0.1 {expr_v1}
assign costfactor = max 1.0 min 9999.0 {expr_cf}
assign turncost = max 0.0 min 500.0 {expr_tc}
assign initialcost = max 0.0 min 5000.0 {expr_ic}

---context:node
assign initialcost = if highway=traffic_signals then 20 else 0
"
        );

        let opt = Arc::new(
            CompiledProfile::compile("prop", &src, Arc::clone(&lookups), &HashMap::new(), false)
                .unwrap_or_else(|e| panic!("trial {trial} opt compile failed: {e}\n{src}")),
        );
        let unopt = Arc::new(
            CompiledProfile::compile("prop", &src, Arc::clone(&lookups), &HashMap::new(), true)
                .unwrap_or_else(|e| panic!("trial {trial} unopt compile failed: {e}\n{src}")),
        );

        assert!(
            opt.way.expression_node_count <= unopt.way.expression_node_count,
            "trial {trial}: optimizer grew AST"
        );

        let mut eval_opt = WayEvaluator::new(opt);
        let mut eval_unopt = WayEvaluator::new(unopt);

        for rev in [false, true] {
            for (wi, enc) in encoded_ways.iter().enumerate() {
                let a = eval_opt.evaluate(rev, enc);
                let b = eval_unopt.evaluate(rev, enc);
                assert!(
                    (a.cost_factor - b.cost_factor).abs() <= 1e-4,
                    "trial {trial} way {wi} rev={rev} cost_factor mismatch: opt={} unopt={}\n{src}",
                    a.cost_factor,
                    b.cost_factor
                );
                assert!(
                    (a.turn_cost - b.turn_cost).abs() <= 1e-4,
                    "trial {trial} way {wi} rev={rev} turn_cost mismatch: opt={} unopt={}",
                    a.turn_cost,
                    b.turn_cost
                );
                assert!(
                    (a.initial_cost - b.initial_cost).abs() <= 1e-4,
                    "trial {trial} way {wi} rev={rev} initial_cost mismatch: opt={} unopt={}",
                    a.initial_cost,
                    b.initial_cost
                );
            }
        }
    }
}

#[test]
fn malformed_profiles_fail_cleanly_without_panicking() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let bad_profiles = [
        "",
        "---context:way\nassign costfactor = (",
        "---context:way\nassign costfactor = if highway=cycleway then",
        "---context:way\nassign costfactor = divide 1 0",
        "---context:way\nassign costfactor = unknown_func 1 2 3",
        "---context:global\nassign x = if true then 1 else",
        "---context:bogus\nassign x = 1",
    ];
    for src in bad_profiles {
        // Must either compile safely or return Err — never panic
        let _ = CompiledProfile::compile("malformed", src, Arc::clone(&lookups), &HashMap::new(), false);
    }
}
