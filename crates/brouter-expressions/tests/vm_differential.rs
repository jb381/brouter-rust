//! Comprehensive differential & edge-case test suite comparing reference tree-walk AST
//! (`Expr::evaluate`) against the flat linear bytecode VM, `u64` bitmask lookups (including
//! `>= 64` overflow fallback), unified `WayEvaluator` cache, and `LookupTable` optimizations.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use brouter_codec::{AccessType, TagValueValidator};
use brouter_expressions::ast::{BinOp, Expr};
use brouter_expressions::{
    BytecodeProgram, CompiledContext, CompiledProfile, LookupMetadata, LookupTable, NodeEvaluator,
    WayBuiltins, WayEvaluator,
};

fn assert_bits_eq(a: f32, b: f32, ctx: &str) {
    assert_eq!(
        a.to_bits(),
        b.to_bits(),
        "{ctx}: bit mismatch: ast={a:?} ({:#010x}) vs vm={b:?} ({:#010x})",
        a.to_bits(),
        b.to_bits()
    );
}

fn assert_way_builtins_bits_eq(a: WayBuiltins, b: WayBuiltins, ctx: &str) {
    let fa = [
        ("cost_factor", a.cost_factor, b.cost_factor),
        ("turn_cost", a.turn_cost, b.turn_cost),
        (
            "uphill_cost_factor",
            a.uphill_cost_factor,
            b.uphill_cost_factor,
        ),
        (
            "downhill_cost_factor",
            a.downhill_cost_factor,
            b.downhill_cost_factor,
        ),
        ("initial_cost", a.initial_cost, b.initial_cost),
        (
            "node_access_granted",
            a.node_access_granted,
            b.node_access_granted,
        ),
        (
            "initial_classifier",
            a.initial_classifier,
            b.initial_classifier,
        ),
        (
            "traffic_source_density",
            a.traffic_source_density,
            b.traffic_source_density,
        ),
        (
            "is_traffic_backbone",
            a.is_traffic_backbone,
            b.is_traffic_backbone,
        ),
        (
            "priority_classifier",
            a.priority_classifier,
            b.priority_classifier,
        ),
        ("classifier_mask", a.classifier_mask, b.classifier_mask),
        ("max_speed", a.max_speed, b.max_speed),
        ("uphill_cost", a.uphill_cost, b.uphill_cost),
        ("downhill_cost", a.downhill_cost, b.downhill_cost),
        ("uphill_cutoff", a.uphill_cutoff, b.uphill_cutoff),
        ("downhill_cutoff", a.downhill_cutoff, b.downhill_cutoff),
        ("uphill_max_slope", a.uphill_max_slope, b.uphill_max_slope),
        (
            "downhill_max_slope",
            a.downhill_max_slope,
            b.downhill_max_slope,
        ),
        (
            "uphill_max_slope_cost",
            a.uphill_max_slope_cost,
            b.uphill_max_slope_cost,
        ),
        (
            "downhill_max_slope_cost",
            a.downhill_max_slope_cost,
            b.downhill_max_slope_cost,
        ),
        ("min_speed", a.min_speed, b.min_speed),
        (
            "max_speed_explicit",
            a.max_speed_explicit,
            b.max_speed_explicit,
        ),
    ];
    for (name, va, vb) in fa {
        assert_bits_eq(va, vb, &format!("{ctx}.{name}"));
    }
}

fn eval_ast_reference(
    ctx: &CompiledContext,
    table: &LookupTable,
    ab: &[u8],
    inverse: bool,
    foreign_vars: Option<&[f32]>,
) -> Vec<f32> {
    let mut vars = vec![0.0f32; ctx.total_vars];
    vars[..ctx.initial_global_vars.len()].copy_from_slice(&ctx.initial_global_vars);
    let mut ld = table.new_lookup_data();
    table.decode(&mut ld, inverse, ab);
    for expr in &ctx.expressions {
        expr.evaluate(&mut vars, &ld, table, foreign_vars);
    }
    ctx.output_var_indices
        .iter()
        .map(|o| o.map_or(0.0, |idx| vars[idx]))
        .collect()
}

fn build_way_samples(table: &LookupTable) -> Vec<Vec<u8>> {
    let tag_sets: &[&[(&str, &str)]] = &[
        &[("highway", "cycleway"), ("surface", "asphalt")],
        &[
            ("highway", "residential"),
            ("oneway", "yes"),
            ("maxspeed", "30"),
        ],
        &[
            ("highway", "primary"),
            ("maxspeed", "100"),
            ("estimated_traffic_class", "6"),
        ],
        &[
            ("highway", "secondary"),
            ("cycleway", "lane"),
            ("lit", "yes"),
        ],
        &[("highway", "tertiary"), ("surface", "cobblestone")],
        &[
            ("highway", "track"),
            ("tracktype", "grade3"),
            ("surface", "gravel"),
        ],
        &[
            ("highway", "track"),
            ("surface", "dirt"),
            ("smoothness", "very_bad"),
        ],
        &[("highway", "path"), ("sac_scale", "mountain_hiking")],
        &[("highway", "footway"), ("bicycle", "yes")],
        &[("highway", "motorway"), ("oneway", "yes")],
        &[
            ("highway", "service"),
            ("access", "private"),
            ("bicycle", "permissive"),
        ],
        &[
            ("highway", "unclassified"),
            ("bridge", "yes"),
            ("incline", "10%"),
        ],
        &[("highway", "living_street"), ("junction", "roundabout")],
        &[("route", "ferry"), ("bicycle", "yes")],
        &[("highway", "steps"), ("ramp", "yes")],
        &[("highway", "trunk"), ("motorroad", "yes")],
    ];
    let mut out = vec![Vec::new()];
    let mut ld = table.new_lookup_data();
    for tags in tag_sets {
        ld.fill(0);
        for &(k, v) in *tags {
            table.add_tag_to_data(k, v, &mut ld);
        }
        if let Some(enc) = table.encode(&ld) {
            out.push(enc);
        }
    }
    out
}

fn build_node_samples(table: &LookupTable) -> Vec<Vec<u8>> {
    let tag_sets: &[&[(&str, &str)]] = &[
        &[("highway", "traffic_signals")],
        &[("highway", "crossing")],
        &[("highway", "stop")],
        &[("highway", "bus_stop")],
        &[("barrier", "gate")],
        &[("barrier", "cycle_barrier")],
        &[("barrier", "bollard"), ("bicycle", "yes")],
        &[("barrier", "gate"), ("bicycle", "no")],
        &[("railway", "level_crossing")],
        &[("ford", "yes")],
    ];
    let mut out = vec![Vec::new()];
    let mut ld = table.new_lookup_data();
    for tags in tag_sets {
        ld.fill(0);
        for &(k, v) in *tags {
            table.add_tag_to_data(k, v, &mut ld);
        }
        if let Some(enc) = table.encode(&ld) {
            out.push(enc);
        }
    }
    out
}

#[test]
fn differential_ast_vs_bytecode_vm_across_all_profiles() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let way_samples = build_way_samples(&lookups.way);
    let node_samples = build_node_samples(&lookups.node);

    let mut paths: Vec<_> = fs::read_dir("../../fixtures/profiles2")
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("brf")).then_some(p)
        })
        .collect();
    paths.sort();
    assert!(
        paths.len() >= 20,
        "expected >=20 profiles, found {}",
        paths.len()
    );

    let empty = HashMap::new();
    for path in &paths {
        let name = path.file_stem().unwrap().to_str().unwrap();
        let src = fs::read_to_string(path).unwrap();

        for skip_opt in [false, true] {
            let profile = Arc::new(
                CompiledProfile::compile(name, &src, Arc::clone(&lookups), &empty, skip_opt)
                    .unwrap_or_else(|e| panic!("compile {name} (skip_opt={skip_opt}) failed: {e}")),
            );
            let mut way_ev = WayEvaluator::new(Arc::clone(&profile));
            let mut node_ev = NodeEvaluator::new(Arc::clone(&profile));

            for (wi, way_ab) in way_samples.iter().enumerate() {
                for inv in [false, true] {
                    let ast_out = eval_ast_reference(&profile.way, &lookups.way, way_ab, inv, None);
                    let ast_wb = WayBuiltins::from_slice(&ast_out);
                    let vm_wb = way_ev.evaluate(inv, way_ab);
                    let tag = format!("{name}[skip_opt={skip_opt}] way#{wi} inv={inv}");
                    assert_way_builtins_bits_eq(ast_wb, vm_wb, &tag);

                    if profile.node_uses_way_outputs {
                        let cur = way_ev.current_outputs();
                        assert_eq!(cur.len(), ast_out.len(), "{tag}: outputs len");
                        for (i, (&a, &v)) in ast_out.iter().zip(cur.iter()).enumerate() {
                            assert_bits_eq(a, v, &format!("{tag}.output[{i}]"));
                        }
                    } else {
                        assert!(
                            way_ev.current_outputs().is_empty(),
                            "{tag}: expected empty current_outputs when node doesn't use way:*"
                        );
                    }

                    // Test node context with active way outputs
                    if wi < 4 {
                        let foreign = way_ev.current_outputs();
                        for (ni, node_ab) in node_samples.iter().enumerate() {
                            for granted in [false, true] {
                                let ast_node = eval_ast_reference(
                                    &profile.node,
                                    &lookups.node,
                                    node_ab,
                                    granted,
                                    Some(&ast_out),
                                );
                                let ast_ic = ast_node.first().copied().unwrap_or(0.0);
                                let ast_ms = if profile.node.output_var_indices.len() > 1 {
                                    profile.node.output_var_indices[1]
                                        .map_or(999.0, |_| ast_node[1])
                                } else {
                                    999.0
                                };
                                let vm_node = node_ev.evaluate(granted, node_ab, Some(foreign));
                                let ntag = format!("{tag} node#{ni} granted={granted}");
                                assert_bits_eq(
                                    ast_ic,
                                    vm_node.initial_cost,
                                    &format!("{ntag}.initial_cost"),
                                );
                                assert_bits_eq(
                                    ast_ms,
                                    vm_node.max_speed,
                                    &format!("{ntag}.max_speed"),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Also test expressions fixture profile_test.brf against lookups_test.dat
    let test_lookups = Arc::new(
        LookupMetadata::from_file(Path::new("../../fixtures/expressions/lookups_test.dat"))
            .unwrap(),
    );
    let test_src = fs::read_to_string("../../fixtures/expressions/profile_test.brf").unwrap();
    for skip_opt in [false, true] {
        let prof = Arc::new(
            CompiledProfile::compile(
                "profile_test",
                &test_src,
                Arc::clone(&test_lookups),
                &empty,
                skip_opt,
            )
            .unwrap(),
        );
        let mut we = WayEvaluator::new(Arc::clone(&prof));
        for hw in [
            "cycleway",
            "residential",
            "primary",
            "track",
            "footway",
            "motorway",
        ] {
            let mut ld = test_lookups.way.new_lookup_data();
            test_lookups.way.add_tag_to_data("highway", hw, &mut ld);
            let ab = test_lookups.way.encode(&ld).unwrap();
            for inv in [false, true] {
                let ast_wb = WayBuiltins::from_slice(&eval_ast_reference(
                    &prof.way,
                    &test_lookups.way,
                    &ab,
                    inv,
                    None,
                ));
                let vm_wb = we.evaluate(inv, &ab);
                assert_way_builtins_bits_eq(
                    ast_wb,
                    vm_wb,
                    &format!("profile_test[skip_opt={skip_opt}] {hw} inv={inv}"),
                );
            }
        }
    }
}

#[test]
fn lookup_bitmask_and_overflow_above_64() {
    // Build a synthetic lookups.dat with 75 values for key `wide` (indices 2..=76, plus 0="" and 1="unknown").
    let mut lookups_src = String::from("---lookupversion: 11\n---context:way\n");
    for i in 0..75 {
        lookups_src.push_str(&format!("wide v{i}\n"));
    }
    lookups_src.push_str("numtag *\n---context:node\nbarrier gate\n");
    let lookups = Arc::new(LookupMetadata::parse(&lookups_src).expect("parse wide lookups"));
    let wide_idx = lookups.way.name_idx("wide").unwrap();
    assert_eq!(lookups.way.values(wide_idx).len(), 77);
    assert_eq!(lookups.way.value_idx(wide_idx, "v61"), Some(63));
    assert_eq!(lookups.way.value_idx(wide_idx, "v62"), Some(64));
    assert_eq!(lookups.way.value_idx(wide_idx, "v74"), Some(76));

    // Profile testing <64, boundary 63, boundary 64, >64, empty (0), unknown (1), and mixed bitmask+overflow
    let prof_src = "\
---context:global
assign validForBikes = true
---context:way
assign hit_low = wide=v0|v61
assign hit_high = wide=v62|v74
assign hit_mixed = wide=|unknown|v61|v62|v70
assign hit_switch_high = switch wide=v62|v74 10 20
assign hit_num = numtag=unknown
assign costfactor = add hit_low add ( multiply hit_high 10 ) add ( multiply hit_mixed 100 ) add ( multiply hit_switch_high 1000 ) hit_num
---context:node
assign initialcost = 0
";
    let profile = Arc::new(
        CompiledProfile::compile(
            "wide_test",
            prof_src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .expect("compile wide profile"),
    );

    let mut way_ev = WayEvaluator::new(Arc::clone(&profile));
    for test_val in [
        None,
        Some("v0"),
        Some("v1"),
        Some("v61"),                // index 63
        Some("v62"),                // index 64
        Some("v70"),                // index 72
        Some("v74"),                // index 76
        Some("unlisted_tag_value"), // unknown -> index 1
    ] {
        let mut ld = lookups.way.new_lookup_data();
        if let Some(v) = test_val {
            lookups.way.add_tag_to_data("wide", v, &mut ld);
        }
        lookups.way.add_tag_to_data("numtag", "12.5", &mut ld); // >= 1000 must NOT match lookup!
        let ab = lookups.way.encode(&ld).unwrap_or_default();
        let ast_wb = WayBuiltins::from_slice(&eval_ast_reference(
            &profile.way,
            &lookups.way,
            &ab,
            false,
            None,
        ));
        let vm_wb = way_ev.evaluate(false, &ab);
        assert_way_builtins_bits_eq(ast_wb, vm_wb, &format!("wide={test_val:?}"));
    }

    // Directly test negative and >=1000 lookup_data values against AST and VM
    let mut vars_ast = vec![0.0f32; profile.way.total_vars];
    let mut vars_vm = vec![0.0f32; profile.way.total_vars];
    let mut scratch = Vec::new();
    for raw_i32 in [
        -100,
        -1,
        0,
        1,
        2,
        63,
        64,
        72,
        76,
        77,
        999,
        1000,
        1350,
        i32::MAX,
    ] {
        let mut ld = lookups.way.new_lookup_data();
        ld[wide_idx] = raw_i32;
        for expr in &profile.way.expressions {
            expr.evaluate(&mut vars_ast, &ld, &lookups.way, None);
        }
        profile
            .way
            .program
            .execute(&mut vars_vm, &ld, &lookups.way, None, &mut scratch);
        for (vi, (&a, &v)) in vars_ast.iter().zip(vars_vm.iter()).enumerate() {
            assert_bits_eq(a, v, &format!("raw_i32={raw_i32} var[{vi}]"));
        }
    }
}

#[test]
fn vm_nan_signed_zero_div_zero_deep_switch_and_deep_stack() {
    let lookups =
        Arc::new(LookupMetadata::from_file("../../fixtures/expressions/lookups_test.dat").unwrap());

    // Build an 80-deep switch chain and a 72-deep right-nested add chain (exceeds 64-slot stack fast path!)
    let mut deep_switch = String::from("999");
    for i in (0..80).rev() {
        deep_switch = format!("switch ( equal step {i} ) {i} ( {deep_switch} )");
    }
    // Use a non-constant left operand so AddConst folding cannot collapse stack depth below 64.
    let mut deep_add = String::from("1");
    for _ in 0..72 {
        deep_add = format!("add ( max 1.0 dyn_pos_zero ) ( {deep_add} )");
    }

    let src = format!(
        "\
---context:global
assign neg_zero = -0.0
assign pos_zero = 0.0
assign step = 75
---context:way
assign dyn_pos_zero = switch highway=motorway 1.0 0.0
assign dyn_neg_zero = switch highway=motorway 1.0 -0.0
assign nan_val = v:missing_tag_for_nan
assign mh = v:maxheight
assign r_and_nan_0 = and nan_val 0
assign r_and_nan_2 = and nan_val 2
assign r_and_nz_1 = and dyn_neg_zero 1
assign r_and_1_nz = and 1 dyn_neg_zero
assign r_or_0_nan = or 0 nan_val
assign r_or_nz_0 = or dyn_neg_zero 0
assign r_or_0_nz = or 0 dyn_neg_zero
assign r_or_2_3 = or 2 3
assign r_xor_nan_nan = xor nan_val nan_val
assign r_xor_nan_0 = xor nan_val 0
assign r_not_nan = not nan_val
assign r_not_nz = not dyn_neg_zero
assign r_sw_nan = switch nan_val 11 22
assign r_sw_nz = switch dyn_neg_zero 11 22
assign r_sw_not_lkp = switch ( not highway=cycleway ) 33 44
assign r_eq_nan = equal nan_val nan_val
assign r_gt_nan = greater nan_val 0
assign r_lt_nan = lesser nan_val 0
assign r_min_nan_l = min nan_val 5
assign r_min_nan_r = min 5 nan_val
assign r_max_nan_l = max nan_val 5
assign r_max_nan_r = max 5 nan_val
assign r_min_sz1 = min dyn_neg_zero dyn_pos_zero
assign r_min_sz2 = min dyn_pos_zero dyn_neg_zero
assign r_div_zero = divide 5 dyn_pos_zero
assign r_div_nzero = divide -5 dyn_neg_zero
assign r_div_nan_zero = divide nan_val dyn_pos_zero
assign r_deep_sw = {deep_switch}
assign r_deep_add = {deep_add}
assign costfactor = add r_deep_sw r_deep_add
assign turncost = r_and_nz_1
assign initialcost = r_or_0_nz
assign maxspeed = mh
---context:node
assign initialcost = 0
"
    );

    for skip_opt in [true, false] {
        let profile = Arc::new(
            CompiledProfile::compile(
                "edge",
                &src,
                Arc::clone(&lookups),
                &HashMap::new(),
                skip_opt,
            )
            .unwrap_or_else(|e| panic!("compile edge (skip_opt={skip_opt}) failed: {e}")),
        );
        if skip_opt {
            assert!(
                profile.way.program.max_stack > 64,
                "expected deep add to exceed 64-slot stack fast path, got {}",
                profile.way.program.max_stack
            );
        }

        for (hw, mh) in [("cycleway", Some("3.5 m")), ("primary", None)] {
            let mut ld = lookups.way.new_lookup_data();
            lookups.way.add_tag_to_data("highway", hw, &mut ld);
            if let Some(m) = mh {
                lookups.way.add_tag_to_data("maxheight", m, &mut ld);
            }
            let ab = lookups.way.encode(&ld).unwrap();

            let mut vars_ast = vec![0.0f32; profile.way.total_vars];
            vars_ast[..profile.way.initial_global_vars.len()]
                .copy_from_slice(&profile.way.initial_global_vars);
            let mut vars_vm = vars_ast.clone();
            let mut dec_ld = lookups.way.new_lookup_data();
            lookups.way.decode(&mut dec_ld, false, &ab);
            for expr in &profile.way.expressions {
                expr.evaluate(&mut vars_ast, &dec_ld, &lookups.way, None);
            }
            let mut scratch = Vec::new();
            profile
                .way
                .program
                .execute(&mut vars_vm, &dec_ld, &lookups.way, None, &mut scratch);

            for (name, &idx) in &profile.way.var_names {
                assert_bits_eq(
                    vars_ast[idx],
                    vars_vm[idx],
                    &format!("edge[skip_opt={skip_opt}] hw={hw} var={name}"),
                );
            }

            let mut we = WayEvaluator::new(Arc::clone(&profile));
            let wb = we.evaluate(false, &ab);
            assert_eq!(wb.cost_factor, 75.0 + 73.0);
            if mh.is_some() {
                assert_eq!(wb.max_speed, 3.5);
            } else {
                assert!(wb.max_speed.is_nan());
            }
        }
    }

    // Verify manual nested Assign AST also matches AST reference
    let nested_assign = Expr::Binary(
        BinOp::Add,
        Box::new(Expr::Assign {
            var_idx: 0,
            value: Box::new(Expr::Number(7.5)),
        }),
        Box::new(Expr::Variable(0)),
    );
    let prog = BytecodeProgram::compile("manual", std::slice::from_ref(&nested_assign)).unwrap();
    let mut v_ast = [0.0f32; 1];
    let mut v_vm = [0.0f32; 1];
    let ld = lookups.way.new_lookup_data();
    nested_assign.evaluate(&mut v_ast, &ld, &lookups.way, None);
    prog.execute(&mut v_vm, &ld, &lookups.way, None, &mut Vec::new());
    assert_bits_eq(v_ast[0], v_vm[0], "manual nested assign");
    assert_eq!(v_vm[0], 7.5);
}

#[test]
fn unified_way_evaluator_cache_foreign_vars_and_check_start_way() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );

    // Custom profile using BOTH a custom non-builtin way:* foreign var AND check_start_way/noStartWay
    let src = "\
---context:global
assign check_start_way = true
# %noStartWay% | avoid motorways & tunnels | string | tag=highway,motorway;tunnel,yes
---context:way
assign custom_flag = switch highway=primary 42.0 7.0
assign costfactor = switch highway=motorway 10000 switch highway=steps 9999.5 1.5
---context:node
assign initialcost = add ( switch highway=traffic_signals 10 0 ) way:custom_flag
";
    let profile = Arc::new(
        CompiledProfile::compile(
            "custom_foreign",
            src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .expect("compile custom_foreign"),
    );
    assert!(profile.node_uses_way_outputs);
    assert_eq!(profile.way.no_start_ways.len(), 2);
    assert!(profile.way.max_no_start_key > 0);

    let mut way_ev = WayEvaluator::new(Arc::clone(&profile));
    let mut node_ev = NodeEvaluator::new(Arc::clone(&profile));

    let encode_way = |tags: &[(&str, &str)]| {
        let mut ld = lookups.way.new_lookup_data();
        for &(k, v) in tags {
            lookups.way.add_tag_to_data(k, v, &mut ld);
        }
        lookups.way.encode(&ld).unwrap()
    };

    let ab_primary = encode_way(&[("highway", "primary")]);
    let ab_cycleway = encode_way(&[("highway", "cycleway")]);
    let ab_steps = encode_way(&[("highway", "steps")]);
    let ab_motorway = encode_way(&[("highway", "motorway")]);
    let ab_tunnel = encode_way(&[("highway", "tertiary"), ("tunnel", "yes")]);

    // 1. unify deduplicates to pointer-identical Arc<[u8]>
    let u1 = way_ev.unify(&ab_primary);
    let u2 = way_ev.unify(&ab_primary.clone());
    assert!(
        Arc::ptr_eq(&u1, &u2),
        "unify must return pointer-identical Arc"
    );

    // 2. access_type paths
    assert_eq!(way_ev.access_type(&u1), AccessType::Normal);
    assert_eq!(way_ev.access_type(&ab_steps), AccessType::NoMatching);
    assert_eq!(way_ev.access_type(&ab_motorway), AccessType::Forbidden);
    way_ev.set_decode_forbidden(false);
    assert_eq!(way_ev.access_type(&ab_steps), AccessType::Forbidden);
    way_ev.set_decode_forbidden(true);

    // 3. evaluate_by_id across arena_gen bumps + ptr_cache hit + bytes_cache hit + None fallback
    let wb1 = way_ev.evaluate_by_id(false, 1, Some(5), &u1);
    let wb2 = way_ev.evaluate_by_id(false, 1, Some(5), &u1); // id_cache hit
    let wb3 = way_ev.evaluate_by_id(false, 2, Some(5), &u1); // id_cache miss -> ptr_cache hit
    let wb4 = way_ev.evaluate_by_id(false, 3, Some(5), &ab_primary.clone()); // id_cache miss -> bytes_cache hit
    let wb5 = way_ev.evaluate_by_id(false, 3, None, &ab_primary);
    assert_way_builtins_bits_eq(wb1, wb2, "id hit");
    assert_way_builtins_bits_eq(wb1, wb3, "gen bump ptr hit");
    assert_way_builtins_bits_eq(wb1, wb4, "gen bump bytes hit");
    assert_way_builtins_bits_eq(wb1, wb5, "desc_id None");

    // 4. Custom foreign variable propagation from WayEvaluator -> NodeEvaluator
    let _ = way_ev.evaluate(false, &ab_primary);
    let mut nld = lookups.node.new_lookup_data();
    lookups
        .node
        .add_tag_to_data("highway", "traffic_signals", &mut nld);
    let node_sig = lookups.node.encode(&nld).unwrap();
    let nb_primary = node_ev.evaluate(false, &node_sig, Some(way_ev.current_outputs()));
    assert_eq!(nb_primary.initial_cost, 52.0);

    let _ = way_ev.evaluate(false, &ab_cycleway);
    let nb_cycleway = node_ev.evaluate(false, &node_sig, Some(way_ev.current_outputs()));
    assert_eq!(nb_cycleway.initial_cost, 17.0);

    // 5. check_start_way early-stop decode
    assert!(!way_ev.check_start_way(&ab_motorway));
    assert!(!way_ev.check_start_way(&ab_tunnel));
    assert!(way_ev.check_start_way(&ab_primary));
    assert!(way_ev.check_start_way(&ab_cycleway));
}

#[test]
fn global_lookups_are_resolved_in_each_context() {
    let lookups = Arc::new(
        LookupMetadata::parse(
            "---lookupversion: 11\n---context:way\nexample first\n---context:node\nexample second\n",
        )
        .unwrap(),
    );
    let source = "\
---context:global
assign global_flag = example=first
---context:way
assign costfactor = global_flag
---context:node
assign initialcost = global_flag
";

    // The global expression must also be valid against the node lookup table.
    let error = CompiledProfile::compile("global_tags", source, lookups, &HashMap::new(), false)
        .unwrap_err();
    assert!(error.to_string().contains("unknown lookup value 'first'"));
}

#[test]
fn interning_way_tags_does_not_evaluate_the_profile() {
    let lookups = Arc::new(
        LookupMetadata::parse(
            "---lookupversion: 11\n---context:way\nexample first\n---context:node\nexample first\n",
        )
        .unwrap(),
    );
    let source = "\
---context:way
assign costfactor = add costfactor 1
---context:node
assign initialcost = way:costfactor
";
    let profile = Arc::new(
        CompiledProfile::compile(
            "stateful",
            source,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .unwrap(),
    );
    let mut evaluator = WayEvaluator::new(profile);
    let mut data = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("example", "first", &mut data);
    let encoded = lookups.way.encode(&data).unwrap();
    let shared = evaluator.unify(&encoded);
    assert!(evaluator.current_outputs().is_empty());
    assert_eq!(evaluator.evaluate(false, &[]).cost_factor, 1.0);
    assert_eq!(evaluator.evaluate(false, &shared).cost_factor, 3.0);
    assert_eq!(evaluator.current_outputs()[0], 3.0);
    assert_eq!(evaluator.evaluate(true, &encoded).cost_factor, 4.0);
}

#[test]
fn lookup_table_optimizations_and_key_value_description() {
    let src = "\
---lookupversion: 11
---context:way
a alpha alpha_alias
b beta beta_alias
w *
---context:node
barrier gate
";
    let meta = LookupMetadata::parse(src).unwrap();
    let mut ld = meta.way.new_lookup_data();

    // Alias resolves to primary slot; key_value_description emits primary name
    meta.way.add_tag_to_data("a", "alpha_alias", &mut ld);
    meta.way.add_tag_to_data("b", "beta_alias", &mut ld);
    meta.way.add_tag_to_data("w", "3.5", &mut ld); // fast path plain numeric
    let enc = meta.way.encode(&ld).unwrap();

    assert_eq!(
        meta.way.key_value_description(false, &enc),
        "a=alpha b=beta w=3.5"
    );
    assert_eq!(
        meta.way.key_value_description(true, &enc),
        "reversedirection=yes a=alpha b=beta w=3.5"
    );

    // Verify decode `.fill(0)` clears stale sentinels in skipped and trailing slots
    let mut dirty = vec![0x5a5a; meta.way.len()];
    meta.way.decode(&mut dirty, false, &[]);
    assert!(dirty.iter().all(|&v| v == 0));

    let mut dirty2 = vec![0x5a5a; meta.way.len()];
    meta.way.decode(&mut dirty2, true, &enc);
    assert_eq!(dirty2[0], 2);
    assert_eq!(dirty2[1..], ld[1..]);

    // Verify wildcard numeric fast path & unit conversions & invalid -> 0
    for (raw, expected) in [
        ("0", 1000),
        ("3.5", 1350),
        ("-3.5", 1350),
        ("3.5 m", 1350),
        ("30 mph", 5830),
        ("150 cm", 1150),
        ("3500 kg", 1350),
        ("12in", 1030),
        ("5ft6.5in", 1170),
        ("5'6.5\"", 1170),
        ("banana", 0),
        ("5min", 0),
        ("3.5.1", 0),
    ] {
        let mut wld = meta.way.new_lookup_data();
        meta.way.add_tag_to_data("w", raw, &mut wld);
        let w_idx = meta.way.name_idx("w").unwrap();
        assert_eq!(wld[w_idx], expected, "wildcard parse mismatch for {raw:?}");
    }

    // Verify Java float formatting for integer-valued floats (`0.0`, `1.0`) and fractional (`3.5`)
    let w_idx = meta.way.name_idx("w").unwrap();
    for (raw_ld, expected_str) in [
        (1000, "w=0.0"),
        (1100, "w=1.0"),
        (1250, "w=2.5"),
        (1350, "w=3.5"),
    ] {
        let mut fld = meta.way.new_lookup_data();
        fld[w_idx] = raw_ld;
        let fenc = meta.way.encode(&fld).unwrap();
        assert_eq!(meta.way.key_value_description(false, &fenc), expected_str);
    }

    // Verify heap-allocated >256-key path in key_value_description
    let mut big_src = String::from("---lookupversion: 11\n---context:way\n");
    for i in 0..270 {
        big_src.push_str(&format!("k{i} v{i}\n"));
    }
    big_src.push_str("---context:node\nbarrier gate\n");
    let big_meta = LookupMetadata::parse(&big_src).unwrap();
    assert!(big_meta.way.len() > 256);
    let mut bld = big_meta.way.new_lookup_data();
    big_meta.way.add_tag_to_data("k0", "v0", &mut bld);
    big_meta.way.add_tag_to_data("k265", "v265", &mut bld);
    let benc = big_meta.way.encode(&bld).unwrap();
    assert_eq!(
        big_meta.way.key_value_description(false, &benc),
        "k0=v0 k265=v265"
    );
}

#[test]
fn tokenizer_vertical_tab_and_bare_cr_no_start_way() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let src = "---context:global\rassign check_start_way\x0B=\x0Btrue\r# %noStartWay% | avoid | string | tag=highway,motorway\r---context:way\rassign costfactor\x0B=\x0B1.5\r---context:node\rassign initialcost = 0\r";
    let profile = Arc::new(
        CompiledProfile::compile("cr_vtab", src, Arc::clone(&lookups), &HashMap::new(), false)
            .expect("CR-only and vertical-tab profile should compile"),
    );
    assert_eq!(profile.way.no_start_ways.len(), 1);
    let mut we = WayEvaluator::new(profile);
    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "motorway", &mut ld);
    let ab = lookups.way.encode(&ld).unwrap();
    assert!(!we.check_start_way(&ab));
}
