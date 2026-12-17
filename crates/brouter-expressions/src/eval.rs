//! Fast cached evaluators (`WayEvaluator`, `NodeEvaluator`) and `TagValueValidator` impl.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

use brouter_codec::{AccessType, TagValueValidator};
use brouter_util::ByteArrayUnifier;

use crate::parser::CompiledProfile;

#[derive(Default, Clone, Copy, Debug)]
struct FastPtrBuildHasher;

#[derive(Default)]
struct FastPtrHasher(u64);

impl Hasher for FastPtrHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517cc1b727220a95);
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (i as u64).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

impl BuildHasher for FastPtrBuildHasher {
    type Hasher = FastPtrHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastPtrHasher(0)
    }
}

/// Strongly-typed view of the built-in variables emitted by `---context:way`.
#[derive(Debug, Clone, Copy, Default)]
pub struct WayBuiltins {
    pub cost_factor: f32,
    pub turn_cost: f32,
    pub uphill_cost_factor: f32,
    pub downhill_cost_factor: f32,
    pub initial_cost: f32,
    pub node_access_granted: f32,
    pub initial_classifier: f32,
    pub traffic_source_density: f32,
    pub is_traffic_backbone: f32,
    pub priority_classifier: f32,
    pub classifier_mask: f32,
    pub max_speed: f32,
    pub uphill_cost: f32,
    pub downhill_cost: f32,
    pub uphill_cutoff: f32,
    pub downhill_cutoff: f32,
    pub uphill_max_slope: f32,
    pub downhill_max_slope: f32,
    pub uphill_max_slope_cost: f32,
    pub downhill_max_slope_cost: f32,
    pub min_speed: f32,
    pub max_speed_explicit: f32,
}

impl WayBuiltins {
    #[inline]
    pub fn from_slice(v: &[f32]) -> Self {
        Self {
            cost_factor: v[0],
            turn_cost: v[1],
            uphill_cost_factor: v[2],
            downhill_cost_factor: v[3],
            initial_cost: v[4],
            node_access_granted: v[5],
            initial_classifier: v[6],
            traffic_source_density: v[7],
            is_traffic_backbone: v[8],
            priority_classifier: v[9],
            classifier_mask: v[10],
            max_speed: v[11],
            uphill_cost: v[12],
            downhill_cost: v[13],
            uphill_cutoff: v[14],
            downhill_cutoff: v[15],
            uphill_max_slope: v[16],
            downhill_max_slope: v[17],
            uphill_max_slope_cost: v[18],
            downhill_max_slope_cost: v[19],
            min_speed: v.get(20).copied().unwrap_or(0.0),
            max_speed_explicit: v.get(21).copied().unwrap_or(0.0),
        }
    }
}

/// Strongly-typed view of built-in variables emitted by `---context:node`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeBuiltins {
    pub initial_cost: f32,
    pub max_speed: f32,
}

/// Cached evaluation result holding both forward (`0..n`) and inverse (`n..2n`) outputs.
#[derive(Debug, Clone)]
struct CachedEval {
    key: Arc<[u8]>,
    fwd: WayBuiltins,
    rev: WayBuiltins,
    outputs: Box<[f32]>,
}

const UNSET_ENTRY: u32 = u32::MAX;

/// Per-query mutable scratch & cache for `---context:way`.
///
/// Implements `brouter_codec::TagValueValidator` directly so `.rd5` tiles can
/// drop forbidden ways and intern tag slices during decoding.
#[derive(Debug)]
pub struct WayEvaluator {
    profile: Arc<CompiledProfile>,
    vars: Vec<f32>,
    lookup_data: Vec<i32>,
    entries: Vec<CachedEval>,
    /// Fast pointer-keyed lookup (`(ab.as_ptr() as usize) -> entry index`).
    /// Safe because every `CachedEval.key` stays alive in `entries` while indexed here,
    /// so no other live allocation can share the same non-empty address.
    ptr_cache: HashMap<usize, usize, FastPtrBuildHasher>,
    bytes_cache: HashMap<Arc<[u8]>, usize>,
    /// O(1) direct array cache indexed by `GraphArena` dense interned `desc_id` for the active arena generation.
    id_cache_gen: usize,
    id_cache: Vec<u32>,
    unifier: ByteArrayUnifier,
    decode_forbidden: bool,
    last_entry: Option<usize>,
    raw_outputs: Box<[f32]>,
    last_offset: usize,
    n_outputs: usize,
}

impl WayEvaluator {
    pub fn new(profile: Arc<CompiledProfile>) -> Self {
        let mut vars = vec![0.0f32; profile.way.total_vars];
        vars[..profile.way.initial_global_vars.len()]
            .copy_from_slice(&profile.way.initial_global_vars);
        let lookup_data = profile.lookups.way.new_lookup_data();
        let n_outputs = profile.way.output_var_indices.len();
        Self {
            profile,
            vars,
            lookup_data,
            entries: Vec::with_capacity(512),
            ptr_cache: HashMap::with_capacity_and_hasher(512, FastPtrBuildHasher),
            bytes_cache: HashMap::with_capacity(512),
            id_cache_gen: 0,
            id_cache: Vec::new(),
            unifier: ByteArrayUnifier::new(),
            decode_forbidden: true,
            last_entry: None,
            raw_outputs: vec![0.0f32; n_outputs * 2].into_boxed_slice(),
            last_offset: 0,
            n_outputs,
        }
    }

    pub fn profile(&self) -> &Arc<CompiledProfile> {
        &self.profile
    }

    pub fn set_decode_forbidden(&mut self, decode_forbidden: bool) {
        self.decode_forbidden = decode_forbidden;
    }

    /// Evaluates the way expression using an O(1) direct array lookup keyed by `GraphArena`'s
    /// dense interned `desc_id` (falling back to `evaluate` when `desc_id` is `None`).
    #[inline]
    pub fn evaluate_by_id(
        &mut self,
        inverse_direction: bool,
        arena_gen: usize,
        desc_id: Option<u32>,
        ab: &[u8],
    ) -> WayBuiltins {
        let Some(id) = desc_id else {
            return self.evaluate(inverse_direction, ab);
        };
        if self.id_cache_gen != arena_gen {
            self.id_cache.clear();
            self.id_cache_gen = arena_gen;
        }
        let slot = id as usize;
        if let Some(&cached) = self.id_cache.get(slot)
            && cached != UNSET_ENTRY
        {
            let idx = cached as usize;
            self.last_entry = Some(idx);
            self.last_offset = if inverse_direction { self.n_outputs } else { 0 };
            let entry = &self.entries[idx];
            return if inverse_direction {
                entry.rev
            } else {
                entry.fwd
            };
        }
        let idx = if let Some(&i) = self.bytes_cache.get(ab) {
            i
        } else {
            self.evaluate_slow(ab)
        };
        if slot >= self.id_cache.len() {
            self.id_cache.resize(slot + 1, UNSET_ENTRY);
        }
        self.id_cache[slot] = idx as u32;
        self.last_entry = Some(idx);
        self.last_offset = if inverse_direction { self.n_outputs } else { 0 };
        let entry = &self.entries[idx];
        if inverse_direction {
            entry.rev
        } else {
            entry.fwd
        }
    }

    /// Evaluates the way expression for `ab` (using fast pointer + content cache) and returns built-ins.
    #[inline]
    pub fn evaluate(&mut self, inverse_direction: bool, ab: &[u8]) -> WayBuiltins {
        let ptr_key = ab.as_ptr() as usize;
        let idx = if !ab.is_empty()
            && let Some(&i) = self.ptr_cache.get(&ptr_key)
            && self.entries[i].key.len() == ab.len()
            && self.entries[i].key.as_ptr() == ab.as_ptr()
        {
            i
        } else if let Some(&i) = self.bytes_cache.get(ab) {
            i
        } else {
            self.evaluate_slow(ab)
        };

        self.last_entry = Some(idx);
        self.last_offset = if inverse_direction { self.n_outputs } else { 0 };
        let entry = &self.entries[idx];
        if inverse_direction {
            entry.rev
        } else {
            entry.fwd
        }
    }

    #[cold]
    fn evaluate_slow(&mut self, ab: &[u8]) -> usize {
        let mut both = vec![0.0f32; self.n_outputs * 2];

        // Forward pass
        self.profile.lookups.way.decode(&mut self.lookup_data, false, ab);
        self.eval_into(&mut both[..self.n_outputs]);

        // Inverse pass (reusing decoded lookup_data, flipping slot 0)
        self.lookup_data[0] = 2;
        self.eval_into(&mut both[self.n_outputs..]);

        let fwd = WayBuiltins::from_slice(&both[..self.n_outputs]);
        let rev = WayBuiltins::from_slice(&both[self.n_outputs..]);
        if self.entries.len() >= 131_072 {
            self.entries.clear();
            self.ptr_cache.clear();
            self.bytes_cache.clear();
            self.id_cache.clear();
            self.last_entry = None;
        }
        let key = self.unifier.unify(ab);
        let idx = self.entries.len();
        if !key.is_empty() {
            self.ptr_cache.insert(key.as_ptr() as usize, idx);
        }
        self.bytes_cache.insert(Arc::clone(&key), idx);
        self.entries.push(CachedEval {
            key,
            fwd,
            rev,
            outputs: both.into_boxed_slice(),
        });
        idx
    }

    /// Evaluates directly on a pre-populated `lookup_data` slice (used by `brouter-map-creator`).
    pub fn evaluate_raw(&mut self, ld: &[i32]) -> WayBuiltins {
        let mut out = vec![0.0f32; self.n_outputs];
        self.lookup_data.fill(0);
        let n = ld.len().min(self.lookup_data.len());
        self.lookup_data[..n].copy_from_slice(&ld[..n]);
        self.eval_into(&mut out);
        let builtins = WayBuiltins::from_slice(&out);
        self.raw_outputs[..self.n_outputs].copy_from_slice(&out);
        self.last_entry = None;
        self.last_offset = 0;
        builtins
    }

    /// Returns the active output slice (for `NodeEvaluator` foreign variable lookups `way:<var>`).
    #[inline]
    pub fn current_outputs(&self) -> &[f32] {
        let slice = match self.last_entry {
            Some(idx) => &self.entries[idx].outputs[..],
            None => &self.raw_outputs[..],
        };
        &slice[self.last_offset..self.last_offset + self.n_outputs]
    }

    /// Switches active view to inverse outputs from the last `evaluate()` call.
    #[inline]
    pub fn inverse_builtins(&self) -> WayBuiltins {
        match self.last_entry {
            Some(idx) => self.entries[idx].rev,
            None => WayBuiltins::from_slice(&self.raw_outputs[self.n_outputs..self.n_outputs * 2]),
        }
    }

    fn eval_into(&mut self, out: &mut [f32]) {
        // Reset writable variables before evaluating? No, BRouter relies on assignments
        // overwriting vars in order (globals 0..min_write_idx stay intact).
        let ctx = &self.profile.way;
        let lookups = &self.profile.lookups.way;
        for expr in &ctx.expressions {
            expr.evaluate(&mut self.vars, &self.lookup_data, lookups, None);
        }
        for (slot, maybe_idx) in out.iter_mut().zip(&ctx.output_var_indices) {
            *slot = match *maybe_idx {
                Some(idx) => self.vars[idx],
                None => 0.0,
            };
        }
    }
}

impl TagValueValidator for WayEvaluator {
    fn access_type(&mut self, tag_value_set: &[u8]) -> AccessType {
        let fwd = self.evaluate(false, tag_value_set);
        let mut min_cf = fwd.cost_factor;
        if min_cf >= 9999.0 {
            self.last_offset = self.n_outputs; // matches Java setInverseVars()
            let rev = self.inverse_builtins();
            if rev.cost_factor < min_cf {
                min_cf = rev.cost_factor;
            }
        }
        if min_cf < 9999.0 {
            AccessType::Normal
        } else if self.decode_forbidden && min_cf < 10_000.0 {
            AccessType::NoMatching
        } else {
            AccessType::Forbidden
        }
    }

    fn unify(&mut self, tag_value_set: &[u8]) -> Arc<[u8]> {
        self.unifier.unify(tag_value_set)
    }

    fn is_lookup_idx_used(&self, idx: usize) -> bool {
        self.profile.way.is_lookup_idx_used(idx)
    }

    fn check_start_way(&mut self, tag_value_set: &[u8]) -> bool {
        if self.profile.way.no_start_ways.is_empty() {
            return true;
        }
        self.profile
            .lookups
            .way
            .decode(&mut self.lookup_data, false, tag_value_set);
        for &(key, val) in &self.profile.way.no_start_ways {
            if self.lookup_data[key] == val as i32 {
                return false;
            }
        }
        true
    }
}

/// Per-query mutable scratch for `---context:node`.
#[derive(Debug)]
pub struct NodeEvaluator {
    profile: Arc<CompiledProfile>,
    vars: Vec<f32>,
    lookup_data: Vec<i32>,
    n_outputs: usize,
}

impl NodeEvaluator {
    pub fn new(profile: Arc<CompiledProfile>) -> Self {
        let mut vars = vec![0.0f32; profile.node.total_vars];
        vars[..profile.node.initial_global_vars.len()]
            .copy_from_slice(&profile.node.initial_global_vars);
        let lookup_data = profile.lookups.node.new_lookup_data();
        let n_outputs = profile.node.output_var_indices.len();
        Self {
            profile,
            vars,
            lookup_data,
            n_outputs,
        }
    }

    /// Evaluates node tags (`ab`) with `node_access_granted` (slot 0) and foreign `way` outputs.
    pub fn evaluate(
        &mut self,
        node_access_granted: bool,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        self.profile
            .lookups
            .node
            .decode(&mut self.lookup_data, node_access_granted, ab);
        let ctx = &self.profile.node;
        let lookups = &self.profile.lookups.node;
        for expr in &ctx.expressions {
            expr.evaluate(&mut self.vars, &self.lookup_data, lookups, way_outputs);
        }
        let initial_cost = if self.n_outputs > 0 {
            ctx.output_var_indices[0]
                .map_or(0.0, |idx| self.vars[idx])
        } else {
            0.0
        };
        let max_speed = if self.n_outputs > 1 {
            ctx.output_var_indices[1]
                .map_or(999.0, |idx| self.vars[idx])
        } else {
            999.0
        };
        NodeBuiltins {
            initial_cost,
            max_speed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup::LookupMetadata;
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn compile_all_upstream_profiles() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let dir = fs::read_dir("../../fixtures/profiles2").unwrap();
        let mut count = 0;
        for entry in dir {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) == Some("brf") {
                let profile =
                    CompiledProfile::from_file(&path, Arc::clone(&lookups), &HashMap::new())
                        .unwrap_or_else(|e| panic!("failed to compile {}: {e}", path.display()));
                assert!(profile.way.total_vars > 0);
                count += 1;
            }
        }
        assert!(count >= 15, "expected >=15 profiles, got {count}");
    }

    #[test]
    fn trekking_profile_eval_and_params() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let profile = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap(),
        );
        assert!(profile.global_bool("validForBikes", false));
        assert!(
            profile.declared_params.iter().any(|p| p.name == "avoid_unsafe"),
            "should extract %avoid_unsafe% param metadata"
        );

        let mut ld = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
        lookups.way.add_tag_to_data("surface", "asphalt", &mut ld);
        let ab = lookups.way.encode(&ld).unwrap();

        let mut way_eval = WayEvaluator::new(Arc::clone(&profile));
        let res = way_eval.evaluate(false, &ab);
        assert!(res.cost_factor > 0.0 && res.cost_factor < 2.0, "cf={}", res.cost_factor);
        assert_eq!(way_eval.access_type(&ab), AccessType::Normal);

        // Motorway should be forbidden for bikes
        let mut ld_mw = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "motorway", &mut ld_mw);
        let ab_mw = lookups.way.encode(&ld_mw).unwrap();
        assert_eq!(way_eval.access_type(&ab_mw), AccessType::Forbidden);
    }

    #[test]
    fn constant_optimizer_preserves_semantics() {
        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/expressions/lookups_test.dat").unwrap(),
        );
        let src = fs::read_to_string("../../fixtures/expressions/profile_test.brf").unwrap();
        let opt = Arc::new(
            CompiledProfile::compile("test", &src, Arc::clone(&lookups), &HashMap::new(), false)
                .unwrap(),
        );
        let unopt = Arc::new(
            CompiledProfile::compile("test", &src, Arc::clone(&lookups), &HashMap::new(), true)
                .unwrap(),
        );
        assert!(opt.way.expression_node_count <= unopt.way.expression_node_count);

        let mut eval_opt = WayEvaluator::new(opt);
        let mut eval_unopt = WayEvaluator::new(unopt);

        for hw in ["cycleway", "residential", "primary", "track", "footway", "motorway"] {
            let mut ld = lookups.way.new_lookup_data();
            lookups.way.add_tag_to_data("highway", hw, &mut ld);
            let ab = lookups.way.encode(&ld).unwrap();
            let a = eval_opt.evaluate(false, &ab);
            let b = eval_unopt.evaluate(false, &ab);
            assert_eq!(a.cost_factor, b.cost_factor, "mismatch for {hw}");
            assert_eq!(a.initial_cost, b.initial_cost, "mismatch for {hw}");
        }
    }

    #[test]
    fn tretvieh_profile_three_peaks_calibration() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let profile = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/tretvieh.brf",
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap(),
        );

        // Global Three Peaks defaults from empirical intervals.icu + BRouter back-test
        assert!(profile.global_bool("validForBikes", false));
        assert!((profile.global_var("uphillcost", 0.0) - 64.0).abs() < 1e-4);
        assert!((profile.global_var("uphillcutoff", 0.0) - 0.8).abs() < 1e-4);
        assert!((profile.global_var("downhillcost", -1.0) - 0.0).abs() < 1e-4);
        assert!((profile.global_var("totalMass", 0.0) - 124.0).abs() < 1e-4);
        assert!((profile.global_var("S_C_x", 0.0) - 0.20).abs() < 1e-4);
        assert!((profile.global_var("C_r", 0.0) - 0.0055).abs() < 1e-5);
        assert!((profile.global_var("bikerPower", 0.0) - 185.0).abs() < 1e-4);
        assert!((profile.global_var("maxSpeed", 0.0) - 50.0).abs() < 1e-4);

        let eval_way = |way_eval: &mut WayEvaluator, tags: &[(&str, &str)]| {
            let mut ld = lookups.way.new_lookup_data();
            for &(k, v) in tags {
                lookups.way.add_tag_to_data(k, v, &mut ld);
            }
            let ab = lookups.way.encode(&ld).unwrap();
            way_eval.evaluate(false, &ab)
        };

        let mut road_eval = WayEvaluator::new(Arc::clone(&profile));
        let tertiary = eval_way(&mut road_eval, &[("highway", "tertiary")]);
        let secondary = eval_way(&mut road_eval, &[("highway", "secondary")]);
        let fast_busy_primary = eval_way(
            &mut road_eval,
            &[
                ("highway", "primary"),
                ("maxspeed", "100"),
                ("estimated_traffic_class", "6"),
            ],
        );
        let busy_secondary = eval_way(
            &mut road_eval,
            &[("highway", "secondary"), ("estimated_traffic_class", "6")],
        );
        let residential = eval_way(&mut road_eval, &[("highway", "residential")]);
        let cycleway = eval_way(
            &mut road_eval,
            &[("highway", "cycleway"), ("surface", "asphalt")],
        );
        let compacted = eval_way(
            &mut road_eval,
            &[("highway", "track"), ("surface", "compacted")],
        );
        let dirt = eval_way(
            &mut road_eval,
            &[("highway", "track"), ("surface", "dirt")],
        );
        let service_grade3 = eval_way(
            &mut road_eval,
            &[("highway", "service"), ("tracktype", "grade3")],
        );
        let alpine_trail = eval_way(
            &mut road_eval,
            &[("highway", "path"), ("sac_scale", "mountain_hiking")],
        );

        // Quiet country road is 1.00 baseline; steep >10% knee protection is ON by default
        assert!((tertiary.cost_factor - 1.0).abs() < 1e-4);
        assert!((secondary.cost_factor - 1.04).abs() < 1e-4);
        assert!((tertiary.uphill_cost - 64.0).abs() < 1e-4);
        assert!((tertiary.uphill_cutoff - 0.8).abs() < 1e-4);
        assert!((tertiary.uphill_max_slope - 9.2).abs() < 1e-4);
        assert!(tertiary.uphill_max_slope_cost > 88.0);
        assert!((tertiary.downhill_cost - 0.0).abs() < 1e-4);
        // Fast/busy primary is penalised much harder than secondary
        assert!(fast_busy_primary.cost_factor > 2.4);
        assert!(busy_secondary.cost_factor < fast_busy_primary.cost_factor - 0.8);
        assert!(residential.cost_factor > tertiary.cost_factor + 0.04);
        assert!(cycleway.cost_factor > tertiary.cost_factor + 0.04);
        // Strict 32 mm road slicks: strongly avoid compacted gravel & dirt unless detour is huge
        assert!(compacted.cost_factor > 2.4);
        assert!((compacted.max_speed - 36.0).abs() < 1e-4);
        assert!(dirt.cost_factor > 8.0);
        assert!((dirt.max_speed - 22.0).abs() < 1e-4);
        assert!(service_grade3.cost_factor > 6.0);
        assert!(alpine_trail.cost_factor >= 9999.0);

        // Node evaluation: benign node = 0 cost, traffic signal = 50, cycle_barrier = 100
        let mut node_eval = NodeEvaluator::new(Arc::clone(&profile));
        let eval_node = |ne: &mut NodeEvaluator, tags: &[(&str, &str)]| {
            let mut ld = lookups.node.new_lookup_data();
            for &(k, v) in tags {
                lookups.node.add_tag_to_data(k, v, &mut ld);
            }
            let ab = lookups.node.encode(&ld).unwrap();
            ne.evaluate(false, &ab, None)
        };
        assert!((eval_node(&mut node_eval, &[("highway", "bus_stop")]).initial_cost - 0.0).abs() < 1e-4);
        assert!(
            (eval_node(&mut node_eval, &[("highway", "traffic_signals")]).initial_cost - 50.0)
                .abs()
                < 1e-4
        );
        assert!(
            (eval_node(&mut node_eval, &[("barrier", "cycle_barrier")]).initial_cost - 100.0).abs()
                < 1e-4
        );

        // Gravel bike toggle relaxes surface multipliers toward empirical floors & caps speed at 40/36
        let mut gravel_ov = HashMap::new();
        gravel_ov.insert("gravel_bike".into(), "1".into());
        gravel_ov.insert("avoid_steep_climbs".into(), "0".into());
        let gravel_prof = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/tretvieh.brf",
                Arc::clone(&lookups),
                &gravel_ov,
            )
            .unwrap(),
        );
        let mut gravel_eval = WayEvaluator::new(gravel_prof);
        let g_tertiary = eval_way(&mut gravel_eval, &[("highway", "tertiary")]);
        let g_compacted = eval_way(
            &mut gravel_eval,
            &[("highway", "track"), ("surface", "compacted")],
        );
        let g_dirt = eval_way(
            &mut gravel_eval,
            &[("highway", "track"), ("surface", "dirt")],
        );
        assert!((g_tertiary.max_speed - 40.0).abs() < 1e-4);
        assert!((g_compacted.max_speed - 36.0).abs() < 1e-4);
        assert!((g_tertiary.uphill_max_slope - 0.0).abs() < 1e-4);
        assert!(g_compacted.cost_factor < 1.20);
        assert!(g_dirt.cost_factor > 1.25 && g_dirt.cost_factor < 1.50);
    }
}
