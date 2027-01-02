//! Fast cached evaluators (`WayEvaluator`, `NodeEvaluator`) and `TagValueValidator` impl.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use brouter_codec::{AccessType, TagValueValidator};
use brouter_util::FastBuildHasher;
use hashbrown::HashTable;

use crate::parser::CompiledProfile;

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
    /// Derived from the elevation costs above.
    pub elevation_divs: ElevationDivs,
}

/// Integer divisors that turn buffered elevation (micrometers) into cost, derived once per way
/// result because the search needs them for every link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ElevationDivs {
    pub downhill_cost_div: i32,
    pub downhill_max_slope_div: i32,
    pub uphill_cost_div: i32,
    pub uphill_max_slope_div: i32,
}

impl ElevationDivs {
    fn new(wb: &WayBuiltins) -> Self {
        fn divisor(cost: f32) -> Option<i32> {
            let cost = cost as i32;
            (cost > 0).then(|| 1_000_000 / cost)
        }
        let downhill_cost_div = divisor(wb.downhill_cost).unwrap_or(wb.downhill_cost as i32);
        let uphill_cost_div = divisor(wb.uphill_cost).unwrap_or(wb.uphill_cost as i32);
        Self {
            downhill_cost_div,
            downhill_max_slope_div: divisor(wb.downhill_max_slope_cost)
                .unwrap_or(downhill_cost_div),
            uphill_cost_div,
            uphill_max_slope_div: divisor(wb.uphill_max_slope_cost).unwrap_or(uphill_cost_div),
        }
    }
}

impl WayBuiltins {
    fn with_derived(mut self) -> Self {
        self.elevation_divs = ElevationDivs::new(&self);
        self
    }

    #[inline]
    pub fn from_slice(v: &[f32]) -> Self {
        #[inline(always)]
        fn get(v: &[f32], pos: usize) -> f32 {
            v.get(pos).copied().unwrap_or(0.0)
        }
        Self {
            cost_factor: get(v, 0),
            turn_cost: get(v, 1),
            uphill_cost_factor: get(v, 2),
            downhill_cost_factor: get(v, 3),
            initial_cost: get(v, 4),
            node_access_granted: get(v, 5),
            initial_classifier: get(v, 6),
            traffic_source_density: get(v, 7),
            is_traffic_backbone: get(v, 8),
            priority_classifier: get(v, 9),
            classifier_mask: get(v, 10),
            max_speed: get(v, 11),
            uphill_cost: get(v, 12),
            downhill_cost: get(v, 13),
            uphill_cutoff: get(v, 14),
            downhill_cutoff: get(v, 15),
            uphill_max_slope: get(v, 16),
            downhill_max_slope: get(v, 17),
            uphill_max_slope_cost: get(v, 18),
            downhill_max_slope_cost: get(v, 19),
            min_speed: get(v, 20),
            max_speed_explicit: get(v, 21),
            elevation_divs: ElevationDivs::default(),
        }
        .with_derived()
    }

    #[inline]
    fn from_vars(vars: &[f32], indices: &[Option<usize>]) -> Self {
        #[inline(always)]
        fn get(vars: &[f32], indices: &[Option<usize>], pos: usize) -> f32 {
            indices
                .get(pos)
                .and_then(|&o| o)
                .map_or(0.0, |idx| vars[idx])
        }
        Self {
            cost_factor: get(vars, indices, 0),
            turn_cost: get(vars, indices, 1),
            uphill_cost_factor: get(vars, indices, 2),
            downhill_cost_factor: get(vars, indices, 3),
            initial_cost: get(vars, indices, 4),
            node_access_granted: get(vars, indices, 5),
            initial_classifier: get(vars, indices, 6),
            traffic_source_density: get(vars, indices, 7),
            is_traffic_backbone: get(vars, indices, 8),
            priority_classifier: get(vars, indices, 9),
            classifier_mask: get(vars, indices, 10),
            max_speed: get(vars, indices, 11),
            uphill_cost: get(vars, indices, 12),
            downhill_cost: get(vars, indices, 13),
            uphill_cutoff: get(vars, indices, 14),
            downhill_cutoff: get(vars, indices, 15),
            uphill_max_slope: get(vars, indices, 16),
            downhill_max_slope: get(vars, indices, 17),
            uphill_max_slope_cost: get(vars, indices, 18),
            downhill_max_slope_cost: get(vars, indices, 19),
            min_speed: get(vars, indices, 20),
            max_speed_explicit: get(vars, indices, 21),
            elevation_divs: ElevationDivs::default(),
        }
        .with_derived()
    }
}

/// Strongly-typed view of built-in variables emitted by `---context:node`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeBuiltins {
    pub initial_cost: f32,
    pub max_speed: f32,
}

/// Cached evaluation result holding canonical interned key plus forward/inverse built-in outputs.
#[derive(Debug, Clone)]
struct CachedEval {
    key: Arc<[u8]>,
    fwd: WayBuiltins,
    rev: WayBuiltins,
    evaluated: bool,
}

const UNSET_ENTRY: u32 = u32::MAX;
const MAX_CACHE_ENTRIES: usize = 131_072;
/// About 1 MiB per profile. Further ways are still cached for the length of one request.
const MAX_SHARED_CACHE_ENTRIES: usize = 4_096;
/// A profile decides how many way outputs its node context reads, so these are limited in bytes
/// as well. No bundled profile reaches either limit.
const MAX_OUTPUT_BYTES: usize = 32 << 20;
const MAX_SHARED_OUTPUT_BYTES: usize = 1 << 20;

#[derive(Debug, Clone)]
struct SharedWayEntry {
    key: Arc<[u8]>,
    fwd: WayBuiltins,
    rev: WayBuiltins,
    outputs: Option<Arc<[f32]>>,
}

#[derive(Debug, Default)]
pub(crate) struct SharedWayCache {
    entries: Vec<SharedWayEntry>,
    bytes_cache: HashTable<u32>,
}

impl SharedWayCache {
    fn find(&self, hash: u64, ab: &[u8]) -> Option<usize> {
        self.bytes_cache
            .find(hash, |&i| *self.entries[i as usize].key == *ab)
            .map(|&i| i as usize)
    }

    fn insert(&mut self, entry: SharedWayEntry) {
        let hash = FastBuildHasher.hash_one(entry.key.as_ref());
        if self.find(hash, &entry.key).is_some() {
            return;
        }
        let index = self.entries.len() as u32;
        self.bytes_cache.insert_unique(hash, index, |&i| {
            FastBuildHasher.hash_one(self.entries[i as usize].key.as_ref())
        });
        self.entries.push(entry);
    }
}

/// Per-query mutable scratch & cache for `---context:way`.
///
/// Implements `brouter_codec::TagValueValidator` directly so `.rd5` tiles can
/// drop forbidden ways and intern tag slices during decoding with a single unified table.
#[derive(Debug)]
pub struct WayEvaluator {
    profile: Arc<CompiledProfile>,
    vars: Vec<f32>,
    lookup_data: Vec<i32>,
    vm_stack: Vec<f32>,
    entries: Vec<CachedEval>,
    /// Flat contiguous slab of `[fwd_outputs, rev_outputs]` per entry, populated ONLY
    /// when `profile.node_uses_way_outputs` is `true` (avoiding ~176 B/entry heap waste otherwise).
    outputs_slab: Vec<f32>,
    store_outputs: bool,
    /// Fast pointer-keyed lookup (`(ab.as_ptr() as usize) -> entry index`).
    /// Safe because every `CachedEval.key` stays alive in `entries` while indexed here,
    /// so no other live allocation can share the same non-empty address.
    ptr_cache: HashMap<usize, usize, FastBuildHasher>,
    /// Unified content-keyed cache and byte-slice interner (replaces separate `ByteArrayUnifier`).
    bytes_cache: HashTable<u32>,
    /// O(1) direct array cache indexed by `GraphArena` dense interned `desc_id` for the active arena generation.
    id_cache_gen: usize,
    id_cache: Vec<u32>,
    decode_forbidden: bool,
    last_entry: Option<usize>,
    last_offset: usize,
    n_outputs: usize,
    /// Most ways kept in this evaluator and in `shared`.
    max_entries: usize,
    max_shared_entries: usize,
    /// Results shared with other requests for the same compiled profile. `None` if a result can
    /// depend on the ways evaluated before it.
    shared: Option<Arc<RwLock<SharedWayCache>>>,
}

impl WayEvaluator {
    pub fn new(profile: Arc<CompiledProfile>) -> Self {
        let mut vars = vec![0.0f32; profile.way.total_vars];
        vars[..profile.way.initial_global_vars.len()]
            .copy_from_slice(&profile.way.initial_global_vars);
        let lookup_data = profile.lookups.way.new_lookup_data();
        let n_outputs = profile.way.output_var_indices.len();
        let store_outputs = profile.node_uses_way_outputs;
        let output_bytes = if store_outputs {
            2 * n_outputs * std::mem::size_of::<f32>()
        } else {
            0
        };
        let entries_within = |bytes: usize| bytes.checked_div(output_bytes).unwrap_or(usize::MAX);
        let vm_stack = vec![0.0f32; profile.way.program.max_stack];
        let shared = (!profile.way.reads_previous_vars)
            .then(|| Arc::clone(&profile.way_eval_cache));
        Self {
            profile,
            vars,
            lookup_data,
            vm_stack,
            entries: Vec::with_capacity(512),
            outputs_slab: Vec::new(),
            store_outputs,
            ptr_cache: HashMap::with_capacity_and_hasher(512, FastBuildHasher),
            bytes_cache: HashTable::with_capacity(512),
            id_cache_gen: 0,
            id_cache: Vec::new(),
            decode_forbidden: true,
            last_entry: None,
            last_offset: 0,
            n_outputs,
            max_entries: entries_within(MAX_OUTPUT_BYTES).clamp(1, MAX_CACHE_ENTRIES),
            max_shared_entries: entries_within(MAX_SHARED_OUTPUT_BYTES)
                .min(MAX_SHARED_CACHE_ENTRIES),
            shared,
        }
    }

    pub fn profile(&self) -> &Arc<CompiledProfile> {
        &self.profile
    }

    pub fn set_decode_forbidden(&mut self, decode_forbidden: bool) {
        self.decode_forbidden = decode_forbidden;
    }

    /// Returns `(entries_len, outputs_slab_bytes)` for memory footprint verification.
    pub fn cache_memory_stats(&self) -> (usize, usize) {
        (
            self.entries.len(),
            self.outputs_slab.capacity() * std::mem::size_of::<f32>(),
        )
    }

    /// Shared fast-path lookup checking `ptr_cache` -> `bytes_cache` -> `evaluate_slow`.
    #[inline]
    fn lookup_or_eval(&mut self, ab: &[u8]) -> usize {
        let ptr_key = ab.as_ptr() as usize;
        let index = if !ab.is_empty()
            && let Some(&i) = self.ptr_cache.get(&ptr_key)
            && self.entries[i].key.len() == ab.len()
        {
            i
        } else {
            self.intern(ab)
        };
        if !self.entries[index].evaluated {
            self.evaluate_slow(index);
        }
        index
    }

    /// Forgets all ways if there is no room for another one.
    fn make_room(&mut self) {
        if self.entries.len() < self.max_entries {
            return;
        }
        self.entries.clear();
        self.outputs_slab.clear();
        self.ptr_cache.clear();
        self.bytes_cache.clear();
        self.id_cache.clear();
        self.last_entry = None;
        self.last_offset = 0;
    }

    fn intern(&mut self, ab: &[u8]) -> usize {
        let hash = FastBuildHasher.hash_one(ab);
        if let Some(&i) = self
            .bytes_cache
            .find(hash, |&i| *self.entries[i as usize].key == *ab)
        {
            return i as usize;
        }
        if let Some(index) = self.import_shared(ab, hash) {
            return index;
        }
        self.make_room();
        let key: Arc<[u8]> = Arc::from(ab);
        let index = self.entries.len();
        if !key.is_empty() {
            self.ptr_cache.insert(key.as_ptr() as usize, index);
        }
        self.entries.push(CachedEval {
            key,
            fwd: WayBuiltins::default(),
            rev: WayBuiltins::default(),
            evaluated: false,
        });
        self.bytes_cache.insert_unique(hash, index as u32, |&i| {
            FastBuildHasher.hash_one(self.entries[i as usize].key.as_ref())
        });
        index
    }

    /// Cache-only direct lookup keyed by `desc_id` that never resolves description bytes.
    /// Returns `None` on an `id_cache` miss or when `desc_id` is absent.
    #[inline]
    pub fn try_evaluate_by_id_cached(
        &mut self,
        inverse_direction: bool,
        arena_gen: usize,
        desc_id: Option<u32>,
    ) -> Option<WayBuiltins> {
        let id = desc_id?;
        if self.id_cache_gen != arena_gen {
            self.id_cache.clear();
            self.id_cache_gen = arena_gen;
            return None;
        }
        let cached = *self.id_cache.get(id as usize)?;
        if cached == UNSET_ENTRY {
            return None;
        }
        let idx = cached as usize;
        self.last_entry = Some(idx);
        self.last_offset = if inverse_direction { self.n_outputs } else { 0 };
        let entry = &self.entries[idx];
        Some(if inverse_direction {
            entry.rev
        } else {
            entry.fwd
        })
    }

    fn import_shared(&mut self, ab: &[u8], hash: u64) -> Option<usize> {
        let found = {
            let shared = self.shared.as_ref()?.read().ok()?;
            shared.find(hash, ab).map(|i| {
                let e = &shared.entries[i];
                (
                    Arc::clone(&e.key),
                    e.fwd,
                    e.rev,
                    e.outputs.as_ref().map(Arc::clone),
                )
            })
        };
        let (key, fwd, rev, outputs) = found?;
        self.make_room();
        let index = self.entries.len();
        if !key.is_empty() {
            self.ptr_cache.insert(key.as_ptr() as usize, index);
        }
        self.entries.push(CachedEval {
            key,
            fwd,
            rev,
            evaluated: true,
        });
        if self.store_outputs {
            let base = index * self.n_outputs * 2;
            let len = self.n_outputs * 2;
            if self.outputs_slab.len() < base + len {
                self.outputs_slab.resize(base + len, 0.0);
            }
            if let Some(out) = outputs
                && out.len() == len
            {
                self.outputs_slab[base..base + len].copy_from_slice(&out);
            }
        }
        self.bytes_cache.insert_unique(hash, index as u32, |&i| {
            FastBuildHasher.hash_one(self.entries[i as usize].key.as_ref())
        });
        Some(index)
    }

    fn publish_shared(&self, index: usize) {
        let Some(shared_lock) = self.shared.as_ref() else {
            return;
        };
        if self.profile.shared_full.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut shared) = shared_lock.write() else {
            return;
        };
        if shared.entries.len() >= self.max_shared_entries {
            self.profile.shared_full.store(true, Ordering::Relaxed);
            return;
        }
        let entry = &self.entries[index];
        let len = self.n_outputs * 2;
        shared.insert(SharedWayEntry {
            key: Arc::clone(&entry.key),
            fwd: entry.fwd,
            rev: entry.rev,
            outputs: self
                .store_outputs
                .then(|| self.outputs_slab.get(index * len..(index + 1) * len))
                .flatten()
                .map(Arc::from),
        });
        if shared.entries.len() >= self.max_shared_entries {
            self.profile.shared_full.store(true, Ordering::Relaxed);
        }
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
        // Check `ptr_cache` before `bytes_cache` on `id_cache` miss.
        let idx = self.lookup_or_eval(ab);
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
        let idx = self.lookup_or_eval(ab);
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
    fn evaluate_slow(&mut self, index: usize) {
        let ctx = &self.profile.way;
        let lookups = &self.profile.lookups.way;

        // Forward pass
        lookups.decode(&mut self.lookup_data, false, &self.entries[index].key);
        ctx.program.execute(
            &mut self.vars,
            &self.lookup_data,
            lookups,
            None,
            &mut self.vm_stack,
        );

        let (fwd, rev) = if self.store_outputs {
            let n = self.n_outputs;
            let base = index * n * 2;
            if self.outputs_slab.len() < base + n * 2 {
                self.outputs_slab.resize(base + n * 2, 0.0);
            }
            for (slot, maybe_idx) in self.outputs_slab[base..base + n]
                .iter_mut()
                .zip(&ctx.output_var_indices)
            {
                *slot = match *maybe_idx {
                    Some(idx) => self.vars[idx],
                    None => 0.0,
                };
            }

            // Inverse pass (reusing decoded lookup_data, flipping slot 0)
            if matches!(ctx.program.rev_code.as_deref(), Some([])) {
                self.outputs_slab.copy_within(base..base + n, base + n);
                let fwd = WayBuiltins::from_slice(&self.outputs_slab[base..base + n]);
                (fwd, fwd)
            } else {
                self.lookup_data[0] = 2;
                ctx.program.execute_rev(
                    &mut self.vars,
                    &self.lookup_data,
                    lookups,
                    None,
                    &mut self.vm_stack,
                );
                for (slot, maybe_idx) in self.outputs_slab[base + n..base + n * 2]
                    .iter_mut()
                    .zip(&ctx.output_var_indices)
                {
                    *slot = match *maybe_idx {
                        Some(idx) => self.vars[idx],
                        None => 0.0,
                    };
                }

                (
                    WayBuiltins::from_slice(&self.outputs_slab[base..base + n]),
                    WayBuiltins::from_slice(&self.outputs_slab[base + n..base + n * 2]),
                )
            }
        } else {
            let fwd = WayBuiltins::from_vars(&self.vars, &ctx.output_var_indices);

            // Inverse pass (reusing decoded lookup_data, flipping slot 0)
            let rev = if matches!(ctx.program.rev_code.as_deref(), Some([])) {
                fwd
            } else {
                self.lookup_data[0] = 2;
                ctx.program.execute_rev(
                    &mut self.vars,
                    &self.lookup_data,
                    lookups,
                    None,
                    &mut self.vm_stack,
                );
                WayBuiltins::from_vars(&self.vars, &ctx.output_var_indices)
            };
            (fwd, rev)
        };

        let entry = &mut self.entries[index];
        entry.fwd = fwd;
        entry.rev = rev;
        entry.evaluated = true;
        self.publish_shared(index);
    }

    /// Returns the active output slice (for `NodeEvaluator` foreign variable lookups `way:<var>`).
    ///
    /// Returns `&[]` when the profile's `node` context does not reference any `way:*` variables.
    #[inline]
    pub fn current_outputs(&self) -> &[f32] {
        if !self.store_outputs {
            return &[];
        }
        match self.last_entry {
            Some(idx) => {
                let start = idx * (self.n_outputs * 2) + self.last_offset;
                &self.outputs_slab[start..start + self.n_outputs]
            }
            None => &[],
        }
    }

    /// Switches active view to inverse outputs from the last `evaluate()` call.
    #[inline]
    pub fn inverse_builtins(&self) -> WayBuiltins {
        match self.last_entry {
            Some(idx) => self.entries[idx].rev,
            None => WayBuiltins::default(),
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
        let index = self.intern(tag_value_set);
        Arc::clone(&self.entries[index].key)
    }

    fn is_lookup_idx_used(&self, idx: usize) -> bool {
        self.profile.way.is_lookup_idx_used(idx)
    }

    fn check_start_way(&mut self, tag_value_set: &[u8]) -> bool {
        if self.profile.way.no_start_ways.is_empty() {
            return true;
        }
        let limit = (self.profile.way.max_no_start_key + 1).min(self.lookup_data.len());
        self.profile
            .lookups
            .way
            .decode(&mut self.lookup_data[..limit], false, tag_value_set);
        for &(key, val) in &self.profile.way.no_start_ways {
            if self.lookup_data[key] == val as i32 {
                return false;
            }
        }
        true
    }
}

const NODE_CACHE_MAX_ENTRIES: usize = 16_384;
const NODE_ID_CACHE_MAX_SLOTS: usize = 131_072;
const NODE_CACHE_MAX_DESCRIPTION_BYTES: usize = 256;
const MAX_CACHED_FOREIGN_VARS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ForeignNodeKey {
    /// `(u64::from(content_id) << 1) | u64::from(effective_node_access_granted)`
    content_and_nag: u64,
    /// Packed `f32::to_bits()` for foreign vars `[0, 1]` (`b0 | (b1 << 32)`).
    foreign_lo: u64,
    /// Packed `f32::to_bits()` for foreign vars `[2, 3]` (`b2 | (b3 << 32)`).
    foreign_hi: u64,
}

/// Per-query mutable scratch & bounded cache for `---context:node`.
///
/// Supports O(1) arena-generation-scoped ID lookup via [`Self::evaluate_by_id`] and
/// content-addressed lookup via [`Self::evaluate`], covering both pure node contexts
/// (18 of 20 standard profiles) and node contexts reading up to 4 foreign `way:*`
/// variables (such as `car-vario` reading `way:priorityclassifier`).
#[derive(Debug)]
pub struct NodeEvaluator {
    profile: Arc<CompiledProfile>,
    vars: Vec<f32>,
    lookup_data: Vec<i32>,
    vm_stack: Vec<f32>,
    n_outputs: usize,
    uses_node_access_granted: bool,
    cacheable_context: bool,
    /// Number of foreign `way:*` variables referenced by `---context:node` (clamped at `u8::MAX`).
    /// `0` enables the pure `[nag=false, nag=true]` direct-entry cache; `1..=MAX_CACHED_FOREIGN_VARS`
    /// uses `foreign_cache`; `> MAX_CACHED_FOREIGN_VARS` bypasses caching.
    foreign_var_count: u8,
    /// Inline copy of up to `MAX_CACHED_FOREIGN_VARS` foreign output indices (avoids `Arc` chase on hits).
    foreign_var_indices: [usize; MAX_CACHED_FOREIGN_VARS],
    /// Content-addressed map from node tag bytes -> dense local `content_id`.
    /// Never keyed on unowned raw pointers, avoiding ABA hazards across arena reallocs/resets.
    bytes_cache: HashMap<Box<[u8]>, u32, FastBuildHasher>,
    /// Cached `[nag=false, nag=true]` outputs indexed by `content_id` when `foreign_var_count == 0`.
    entries: Vec<[NodeBuiltins; 2]>,
    /// Active `GraphArena` generation for `id_cache`.
    id_cache_gen: usize,
    /// O(1) direct array mapping `GraphArena` dense `desc_id` -> local `content_id` (or `UNSET_ENTRY`).
    id_cache: Vec<u32>,
    /// Bounded cache for profiles referencing 1..=`MAX_CACHED_FOREIGN_VARS` `way:*` variables.
    foreign_cache: HashMap<ForeignNodeKey, NodeBuiltins, FastBuildHasher>,
}

impl NodeEvaluator {
    pub fn new(profile: Arc<CompiledProfile>) -> Self {
        let mut vars = vec![0.0f32; profile.node.total_vars];
        vars[..profile.node.initial_global_vars.len()]
            .copy_from_slice(&profile.node.initial_global_vars);
        let lookup_data = profile.lookups.node.new_lookup_data();
        let n_outputs = profile.node.output_var_indices.len();
        let uses_node_access_granted = profile.node.is_lookup_idx_used(0);
        let foreign_var_count = profile.node.foreign_var_indices.len().min(u8::MAX as usize) as u8;
        let cacheable_context = !profile.node.reads_previous_vars
            && usize::from(foreign_var_count) <= MAX_CACHED_FOREIGN_VARS;
        let mut foreign_var_indices = [0usize; MAX_CACHED_FOREIGN_VARS];
        for (dst, &src) in foreign_var_indices
            .iter_mut()
            .zip(&profile.node.foreign_var_indices)
        {
            *dst = src;
        }
        let vm_stack = vec![0.0f32; profile.node.program.max_stack];
        Self {
            profile,
            vars,
            lookup_data,
            vm_stack,
            n_outputs,
            uses_node_access_granted,
            cacheable_context,
            foreign_var_count,
            foreign_var_indices,
            bytes_cache: HashMap::with_hasher(FastBuildHasher),
            entries: Vec::new(),
            id_cache_gen: 0,
            id_cache: Vec::new(),
            foreign_cache: HashMap::with_hasher(FastBuildHasher),
        }
    }

    /// Cache-only direct lookup keyed by `desc_id` that never resolves description bytes.
    /// Returns `None` on an `id_cache` or `foreign_cache` miss or when `desc_id` is absent.
    #[inline]
    pub fn try_evaluate_by_id_cached(
        &mut self,
        node_access_granted: bool,
        arena_gen: usize,
        desc_id: Option<u32>,
        way_outputs: Option<&[f32]>,
    ) -> Option<NodeBuiltins> {
        let id = desc_id?;
        if !self.cacheable_context {
            return None;
        }
        if self.id_cache_gen != arena_gen {
            self.id_cache.clear();
            self.id_cache_gen = arena_gen;
            return None;
        }
        let cached = *self.id_cache.get(id as usize)?;
        if cached == UNSET_ENTRY {
            return None;
        }
        if self.foreign_var_count == 0 {
            return Some(self.entries[cached as usize][usize::from(node_access_granted)]);
        }
        let key = self.extract_foreign_key(cached, node_access_granted, way_outputs);
        self.foreign_cache.get(&key).copied()
    }

    /// Evaluates node tags using an O(1) direct array lookup keyed by `GraphArena`'s dense
    /// interned `desc_id` for the active `arena_gen`, falling back to [`Self::evaluate`] when
    /// `desc_id` is `None`.
    ///
    /// # Precondition
    /// Within a fixed `arena_gen`, each `Some(desc_id)` must map to the exact same immutable byte
    /// slice `ab` (guaranteed by `GraphArena`'s append-only interning table, which increments
    /// `generation()` on every `new()` / `clear()`).
    #[inline]
    pub fn evaluate_by_id(
        &mut self,
        node_access_granted: bool,
        arena_gen: usize,
        desc_id: Option<u32>,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        let Some(id) = desc_id else {
            return self.evaluate(node_access_granted, ab, way_outputs);
        };
        if !self.cacheable_context || ab.len() > NODE_CACHE_MAX_DESCRIPTION_BYTES {
            return self.evaluate_uncached(node_access_granted, ab, way_outputs);
        }
        if self.id_cache_gen != arena_gen {
            self.id_cache.clear();
            self.id_cache_gen = arena_gen;
        }
        let slot = id as usize;
        if self.foreign_var_count == 0 {
            if let Some(&cid) = self.id_cache.get(slot)
                && cid != UNSET_ENTRY
            {
                return self.entries[cid as usize][usize::from(node_access_granted)];
            }
            let cid = self.get_or_eval_pure(ab);
            self.record_id_slot(slot, cid);
            return self.entries[cid as usize][usize::from(node_access_granted)];
        }
        let cid = if let Some(&cached) = self.id_cache.get(slot)
            && cached != UNSET_ENTRY
        {
            cached
        } else {
            let cid = self.intern_content_id(ab);
            self.record_id_slot(slot, cid);
            cid
        };
        self.get_or_eval_foreign(cid, node_access_granted, ab, way_outputs)
    }

    /// Evaluates node tags (`ab`) with `node_access_granted` (slot 0) and foreign `way` outputs,
    /// using bounded content-addressed caching.
    #[inline]
    pub fn evaluate(
        &mut self,
        node_access_granted: bool,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        if !self.cacheable_context || ab.len() > NODE_CACHE_MAX_DESCRIPTION_BYTES {
            return self.evaluate_uncached(node_access_granted, ab, way_outputs);
        }
        if self.foreign_var_count == 0 {
            let cid = self.get_or_eval_pure(ab);
            return self.entries[cid as usize][usize::from(node_access_granted)];
        }
        let cid = self.intern_content_id(ab);
        self.get_or_eval_foreign(cid, node_access_granted, ab, way_outputs)
    }

    #[inline]
    fn record_id_slot(&mut self, slot: usize, cid: u32) {
        if slot < NODE_ID_CACHE_MAX_SLOTS {
            if slot >= self.id_cache.len() {
                self.id_cache.resize(slot + 1, UNSET_ENTRY);
            }
            self.id_cache[slot] = cid;
        }
    }

    #[inline]
    fn get_or_eval_pure(&mut self, ab: &[u8]) -> u32 {
        if let Some(&cid) = self.bytes_cache.get(ab) {
            return cid;
        }
        self.eval_and_cache_pure(ab)
    }

    #[cold]
    fn eval_and_cache_pure(&mut self, ab: &[u8]) -> u32 {
        self.profile
            .lookups
            .node
            .decode(&mut self.lookup_data, false, ab);
        let nag_false = self.eval_current(None);
        let nag_true = if self.uses_node_access_granted {
            if !self.lookup_data.is_empty() {
                self.lookup_data[0] = 2;
            }
            self.eval_current(None)
        } else {
            nag_false
        };

        if self.entries.len() >= NODE_CACHE_MAX_ENTRIES {
            self.entries.clear();
            self.bytes_cache.clear();
            self.id_cache.clear();
        }
        let cid = self.entries.len() as u32;
        self.bytes_cache.insert(Box::from(ab), cid);
        self.entries.push([nag_false, nag_true]);
        cid
    }

    #[inline]
    fn intern_content_id(&mut self, ab: &[u8]) -> u32 {
        if let Some(&cid) = self.bytes_cache.get(ab) {
            return cid;
        }
        self.intern_content_id_slow(ab)
    }

    #[cold]
    fn intern_content_id_slow(&mut self, ab: &[u8]) -> u32 {
        if self.bytes_cache.len() >= NODE_CACHE_MAX_ENTRIES {
            self.bytes_cache.clear();
            self.id_cache.clear();
            self.foreign_cache.clear();
        }
        let cid = self.bytes_cache.len() as u32;
        self.bytes_cache.insert(Box::from(ab), cid);
        cid
    }

    #[inline]
    fn extract_foreign_key(
        &self,
        cid: u32,
        node_access_granted: bool,
        way_outputs: Option<&[f32]>,
    ) -> ForeignNodeKey {
        let nag_bit = u64::from(self.uses_node_access_granted && node_access_granted);
        let content_and_nag = (u64::from(cid) << 1) | nag_bit;
        let Some(outputs) = way_outputs else {
            return ForeignNodeKey {
                content_and_nag,
                foreign_lo: 0,
                foreign_hi: 0,
            };
        };
        let get_bits =
            |idx: usize| -> u64 { u64::from(outputs.get(idx).copied().unwrap_or(0.0).to_bits()) };
        let (foreign_lo, foreign_hi) = match self.foreign_var_count {
            1 => (get_bits(self.foreign_var_indices[0]), 0),
            2 => (
                get_bits(self.foreign_var_indices[0])
                    | (get_bits(self.foreign_var_indices[1]) << 32),
                0,
            ),
            3 => (
                get_bits(self.foreign_var_indices[0])
                    | (get_bits(self.foreign_var_indices[1]) << 32),
                get_bits(self.foreign_var_indices[2]),
            ),
            _ => (
                get_bits(self.foreign_var_indices[0])
                    | (get_bits(self.foreign_var_indices[1]) << 32),
                get_bits(self.foreign_var_indices[2])
                    | (get_bits(self.foreign_var_indices[3]) << 32),
            ),
        };
        ForeignNodeKey {
            content_and_nag,
            foreign_lo,
            foreign_hi,
        }
    }

    #[inline]
    fn get_or_eval_foreign(
        &mut self,
        cid: u32,
        node_access_granted: bool,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        let key = self.extract_foreign_key(cid, node_access_granted, way_outputs);
        if let Some(&cached) = self.foreign_cache.get(&key) {
            return cached;
        }
        self.eval_and_cache_foreign(key, node_access_granted, ab, way_outputs)
    }

    #[cold]
    fn eval_and_cache_foreign(
        &mut self,
        key: ForeignNodeKey,
        node_access_granted: bool,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        let res = self.evaluate_uncached(node_access_granted, ab, way_outputs);
        if self.foreign_cache.len() >= NODE_CACHE_MAX_ENTRIES {
            self.foreign_cache.clear();
        }
        self.foreign_cache.insert(key, res);
        res
    }

    /// Evaluates node tags directly without consulting or updating the cache.
    pub fn evaluate_uncached(
        &mut self,
        node_access_granted: bool,
        ab: &[u8],
        way_outputs: Option<&[f32]>,
    ) -> NodeBuiltins {
        self.profile
            .lookups
            .node
            .decode(&mut self.lookup_data, node_access_granted, ab);
        self.eval_current(way_outputs)
    }

    #[inline]
    fn eval_current(&mut self, way_outputs: Option<&[f32]>) -> NodeBuiltins {
        let ctx = &self.profile.node;
        let lookups = &self.profile.lookups.node;
        ctx.program.execute(
            &mut self.vars,
            &self.lookup_data,
            lookups,
            way_outputs,
            &mut self.vm_stack,
        );
        let initial_cost = if self.n_outputs > 0 {
            ctx.output_var_indices[0].map_or(0.0, |idx| self.vars[idx])
        } else {
            0.0
        };
        let max_speed = if self.n_outputs > 1 {
            ctx.output_var_indices[1].map_or(999.0, |idx| self.vars[idx])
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

    fn encoded_ways(lookups: &LookupMetadata) -> Vec<Vec<u8>> {
        ["cycleway", "residential", "primary", "track"]
            .iter()
            .map(|highway| {
                let mut ld = lookups.way.new_lookup_data();
                lookups.way.add_tag_to_data("highway", highway, &mut ld);
                lookups.way.encode(&ld).unwrap()
            })
            .collect()
    }

    #[test]
    fn requests_share_way_results_without_changing_them() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let compile = |overrides: &HashMap<String, String>| {
            CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                Arc::clone(&lookups),
                overrides,
            )
            .unwrap()
        };
        let ways = encoded_ways(&lookups);
        let evaluate_all = |profile: &Arc<CompiledProfile>| {
            let mut eval = WayEvaluator::new(Arc::clone(profile));
            ways.iter()
                .map(|ab| format!("{:?}", (eval.evaluate(false, ab), eval.evaluate(true, ab))))
                .collect::<Vec<_>>()
        };
        let shared_len = |p: &CompiledProfile| p.way_eval_cache.read().unwrap().entries.len();

        let profile = Arc::new(compile(&HashMap::new()));
        let first = evaluate_all(&profile);
        assert_eq!(shared_len(&profile), ways.len());
        assert_eq!(evaluate_all(&profile), first);
        assert_eq!(shared_len(&profile), ways.len());
        // A changed or cloned profile starts with its own empty cache.
        let overrides = HashMap::from([("avoid_unsafe".to_owned(), "1".to_owned())]);
        assert_eq!(shared_len(&compile(&overrides)), 0);
        assert_eq!(shared_len(&(*profile).clone()), 0);
    }

    #[test]
    fn shared_full_flag_set_when_shared_cache_hits_cap() {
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
        let mut eval = WayEvaluator::new(Arc::clone(&profile));
        eval.max_shared_entries = 2;
        let ways = encoded_ways(&lookups);
        for ab in &ways {
            let _ = eval.evaluate(false, ab);
        }
        assert!(profile.shared_full.load(Ordering::Relaxed));
        assert_eq!(profile.way_eval_cache.read().unwrap().entries.len(), 2);
        assert!(!(*profile).clone().shared_full.load(Ordering::Relaxed));
    }

    #[test]
    fn way_results_that_depend_on_earlier_ways_are_not_shared() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let profile = Arc::new(
            CompiledProfile::compile(
                "counter",
                "---context:global\nassign validForBikes = 1\n\
                 ---context:way\nassign seen = add seen 1\nassign costfactor = add 1 seen\n\
                 assign turncost = 0\n\
                 ---context:node\nassign initialcost = 0\n",
                Arc::clone(&lookups),
                &HashMap::new(),
                false,
            )
            .unwrap(),
        );
        assert!(profile.way.reads_previous_vars);
        let ways = encoded_ways(&lookups);
        let last_way_after = |earlier: &[Vec<u8>]| {
            let mut eval = WayEvaluator::new(Arc::clone(&profile));
            for ab in earlier {
                eval.evaluate(false, ab);
            }
            eval.evaluate(false, &ways[3]).cost_factor
        };
        let alone = last_way_after(&[]);
        assert_ne!(last_way_after(&ways[..3]), alone);
        assert_eq!(last_way_after(&[]), alone);
    }

    #[test]
    fn a_profile_with_many_way_outputs_keeps_to_the_memory_limit() {
        const OUTPUTS: usize = 11_000;
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let mut way = "assign costfactor = switch highway=primary 2 1\n".to_owned();
        let mut node = String::new();
        for i in 0..OUTPUTS {
            way += &format!("assign v{i} = switch highway=primary {i} 1\n");
            node += &format!("assign w{i} = way:v{i}\n");
        }
        let source = format!(
            "---context:global\n---context:way\n{way}---context:node\n{node}\
             assign initialcost = way:v77\n"
        );
        let compile = |source: &str| {
            let overrides = HashMap::new();
            CompiledProfile::compile("many", source, Arc::clone(&lookups), &overrides, false)
        };
        let profile = Arc::new(compile(&source).unwrap());
        let ways = encoded_ways(&lookups);
        let mut eval = WayEvaluator::new(Arc::clone(&profile));
        assert!(eval.max_entries * eval.n_outputs * 8 <= MAX_OUTPUT_BYTES);
        assert!(eval.max_shared_entries * eval.n_outputs * 8 <= MAX_SHARED_OUTPUT_BYTES);

        // Different tags for each way, so that every one needs an entry.
        let names = lookups.way.new_lookup_data().len();
        let mut distinct = std::collections::HashSet::new();
        for round in 0..2 {
            for i in 1..names {
                for value in [2, 3] {
                    let mut data = lookups.way.new_lookup_data();
                    data[i] = value;
                    let Some(tags) = lookups.way.encode(&data) else { continue };
                    let first = eval.evaluate(false, &tags);
                    assert_eq!(format!("{first:?}"), format!("{:?}", eval.evaluate(false, &tags)));
                    distinct.insert(tags);
                }
            }
            assert_eq!(eval.evaluate(false, &ways[2]).cost_factor, 2.0, "round {round}");
            assert!(eval.current_outputs().contains(&77.0));
        }
        assert!(distinct.len() > 2 * eval.max_entries / 3, "only {} ways", distinct.len());
        let (_, slab) = eval.cache_memory_stats();
        assert!(slab <= 2 * MAX_OUTPUT_BYTES, "{slab} bytes of outputs");

        // The bundled profiles never reach the limits.
        for entry in fs::read_dir("../../fixtures/profiles2").unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "brf") {
                let eval = WayEvaluator::new(Arc::new(
                    compile(&fs::read_to_string(&path).unwrap()).unwrap(),
                ));
                assert_eq!(
                    (eval.max_entries, eval.max_shared_entries),
                    (MAX_CACHE_ENTRIES, MAX_SHARED_CACHE_ENTRIES),
                    "{}",
                    path.display()
                );
            }
        }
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
            profile
                .declared_params
                .iter()
                .any(|p| p.name == "avoid_unsafe"),
            "should extract %avoid_unsafe% param metadata"
        );
        assert!(
            !profile.node_uses_way_outputs,
            "trekking node context does not reference way:* outputs"
        );

        let mut ld = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
        lookups.way.add_tag_to_data("surface", "asphalt", &mut ld);
        let ab = lookups.way.encode(&ld).unwrap();

        let mut way_eval = WayEvaluator::new(Arc::clone(&profile));
        let res = way_eval.evaluate(false, &ab);
        assert!(
            res.cost_factor > 0.0 && res.cost_factor < 2.0,
            "cf={}",
            res.cost_factor
        );
        assert_eq!(way_eval.access_type(&ab), AccessType::Normal);
        assert_eq!(way_eval.cache_memory_stats(), (1, 0));

        // Motorway should be forbidden for bikes
        let mut ld_mw = lookups.way.new_lookup_data();
        lookups
            .way
            .add_tag_to_data("highway", "motorway", &mut ld_mw);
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

        for hw in [
            "cycleway",
            "residential",
            "primary",
            "track",
            "footway",
            "motorway",
        ] {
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
        let dirt = eval_way(&mut road_eval, &[("highway", "track"), ("surface", "dirt")]);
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
        assert!(
            (eval_node(&mut node_eval, &[("highway", "bus_stop")]).initial_cost - 0.0).abs() < 1e-4
        );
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

    fn encode_node_tags(lookups: &LookupMetadata, tags: &[(&str, &str)]) -> Vec<u8> {
        let mut ld = lookups.node.new_lookup_data();
        for &(k, v) in tags {
            lookups.node.add_tag_to_data(k, v, &mut ld);
        }
        lookups.node.encode(&ld).unwrap_or_default()
    }

    fn assert_node_builtins_exact(actual: NodeBuiltins, expected: NodeBuiltins, label: &str) {
        assert_eq!(
            actual.initial_cost.to_bits(),
            expected.initial_cost.to_bits(),
            "initial_cost mismatch for {label}: actual={} expected={}",
            actual.initial_cost,
            expected.initial_cost
        );
        assert_eq!(
            actual.max_speed.to_bits(),
            expected.max_speed.to_bits(),
            "max_speed mismatch for {label}: actual={} expected={}",
            actual.max_speed,
            expected.max_speed
        );
    }

    #[test]
    fn foreign_var_tracking_across_all_upstream_profiles() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let dir = fs::read_dir("../../fixtures/profiles2").unwrap();
        let mut foreign_profiles = Vec::new();
        let mut pure_count = 0usize;

        for entry in dir {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("brf") {
                continue;
            }
            let profile =
                CompiledProfile::from_file(&path, Arc::clone(&lookups), &HashMap::new()).unwrap();
            assert!(!profile.way.program.uses_foreign_vars);
            assert!(profile.way.foreign_var_indices.is_empty());
            if profile.node.program.uses_foreign_vars {
                assert_eq!(
                    profile.node.foreign_var_indices,
                    vec![9],
                    "expected only priorityclassifier (idx 9) for {}",
                    profile.name
                );
                foreign_profiles.push(profile.name);
            } else {
                assert!(profile.node.foreign_var_indices.is_empty());
                pure_count += 1;
            }
        }
        foreign_profiles.sort();
        assert_eq!(foreign_profiles, vec!["car-vario", "car-vario-nocost"]);
        assert!(
            pure_count >= 18,
            "expected >=18 pure node profiles, got {pure_count}"
        );

        // Constant-folded dead branch referencing way:priorityclassifier must not mark uses_foreign_vars
        let dead_src = "\
---context:global
assign use_foreign = 0
---context:way
assign costfactor = 1
assign priorityclassifier = 25
---context:node
assign initialcost = if use_foreign then way:priorityclassifier else 42
";
        let dead_prof =
            CompiledProfile::compile("dead_foreign", dead_src, lookups, &HashMap::new(), false)
                .unwrap();
        assert!(!dead_prof.node.program.uses_foreign_vars);
        assert!(dead_prof.node.foreign_var_indices.is_empty());
    }

    #[test]
    fn node_evaluator_cache_parity_all_upstream_profiles() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let tag_samples: Vec<Vec<u8>> = vec![
            Vec::new(),
            encode_node_tags(&lookups, &[("highway", "traffic_signals")]),
            encode_node_tags(&lookups, &[("highway", "crossing")]),
            encode_node_tags(&lookups, &[("highway", "stop")]),
            encode_node_tags(&lookups, &[("highway", "bus_stop")]),
            encode_node_tags(&lookups, &[("barrier", "gate")]),
            encode_node_tags(&lookups, &[("barrier", "bollard")]),
            encode_node_tags(&lookups, &[("barrier", "cycle_barrier")]),
            encode_node_tags(&lookups, &[("barrier", "toll_booth")]),
            encode_node_tags(&lookups, &[("barrier", "gate"), ("bicycle", "yes")]),
            encode_node_tags(&lookups, &[("barrier", "gate"), ("access", "no")]),
            encode_node_tags(&lookups, &[("railway", "level_crossing")]),
            encode_node_tags(
                &lookups,
                &[("highway", "crossing"), ("estimated_crossing_class", "4")],
            ),
        ];

        // Realistic way output vectors varying priorityclassifier (slot 9) across car-vario thresholds
        let prio_values = [0.0f32, 15.0, 20.0, 21.0, 22.0, 23.0, 24.0, 25.0, 28.0, 30.0];
        let mut way_vecs: Vec<Option<Vec<f32>>> = vec![None, Some(Vec::new())];
        for p in prio_values {
            let mut v = vec![0.0f32; 22];
            v[9] = p;
            way_vecs.push(Some(v));
        }

        let dir = fs::read_dir("../../fixtures/profiles2").unwrap();
        for entry in dir {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("brf") {
                continue;
            }
            let profile = Arc::new(
                CompiledProfile::from_file(&path, Arc::clone(&lookups), &HashMap::new()).unwrap(),
            );
            let mut cached = NodeEvaluator::new(Arc::clone(&profile));
            let mut ref_eval = NodeEvaluator::new(Arc::clone(&profile));

            // Two passes: cold misses then warm cache hits via both evaluate() and evaluate_by_id()
            for pass in 0..2 {
                for (id, ab) in tag_samples.iter().enumerate() {
                    for nag in [false, true] {
                        for wv in &way_vecs {
                            let wo = wv.as_deref();
                            let expected = ref_eval.evaluate_uncached(nag, ab, wo);
                            let got_bytes = cached.evaluate(nag, ab, wo);
                            let got_id = cached.evaluate_by_id(nag, 1, Some(id as u32), ab, wo);
                            let label = format!("{} pass={pass} id={id} nag={nag}", profile.name);
                            assert_node_builtins_exact(got_bytes, expected, &label);
                            assert_node_builtins_exact(got_id, expected, &label);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn node_evaluator_keeps_state_for_a_self_referencing_profile() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let source = "\
---context:way
assign costfactor = 1
---context:node
assign counter = add counter 1
assign initialcost = counter
";
        let profile =
            CompiledProfile::compile("stateful", source, lookups, &HashMap::new(), false).unwrap();
        let mut evaluator = NodeEvaluator::new(Arc::new(profile));
        assert_eq!(evaluator.evaluate(false, &[], None).initial_cost, 1.0);
        assert_eq!(
            evaluator
                .evaluate_by_id(true, 1, Some(0), &[], None)
                .initial_cost,
            2.0
        );
        assert_eq!(
            evaluator
                .evaluate_by_id(true, 1, Some(0), &[], None)
                .initial_cost,
            3.0
        );
    }

    #[test]
    fn node_evaluator_multi_foreign_vars_and_overflow_fallback() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let ab = encode_node_tags(&lookups, &[("highway", "traffic_signals")]);

        // 2 foreign vars (cached)
        let src_2 = "\
---context:way
assign costfactor = 1
assign priorityclassifier = 20
assign turncost = 10
---context:node
assign initialcost = if highway=traffic_signals then add way:priorityclassifier way:turncost else 0
assign maxspeed = way:turncost
";
        let prof_2 = Arc::new(
            CompiledProfile::compile("f2", src_2, Arc::clone(&lookups), &HashMap::new(), false)
                .unwrap(),
        );
        assert!(prof_2.node.program.uses_foreign_vars);
        assert_eq!(prof_2.node.foreign_var_indices.len(), 2);

        let mut eval_2 = NodeEvaluator::new(Arc::clone(&prof_2));
        let mut ref_2 = NodeEvaluator::new(Arc::clone(&prof_2));
        for tc in [0.0f32, -0.0, 5.0, 25.0] {
            for prio in [10.0f32, 24.0, 30.0] {
                let mut w = vec![0.0f32; 22];
                w[1] = tc;
                w[9] = prio;
                for pass in 0..2 {
                    let expected = ref_2.evaluate_uncached(false, &ab, Some(&w));
                    let got = eval_2.evaluate_by_id(false, 1, Some(0), &ab, Some(&w));
                    assert_node_builtins_exact(
                        got,
                        expected,
                        &format!("f2 pass={pass} tc={tc} prio={prio}"),
                    );
                }
            }
        }
        assert!(!eval_2.foreign_cache.is_empty());

        // 3 and 4 foreign vars (cached across foreign_lo and foreign_hi lanes)
        let src_4 = "\
---context:way
assign costfactor = 1
assign turncost = 2
assign initialcost = 3
assign priorityclassifier = 4
---context:node
assign initialcost = add add add way:costfactor way:turncost way:initialcost way:priorityclassifier
";
        let prof_4 = Arc::new(
            CompiledProfile::compile("f4", src_4, Arc::clone(&lookups), &HashMap::new(), false)
                .unwrap(),
        );
        assert_eq!(prof_4.node.foreign_var_indices.len(), 4);
        let mut eval_4 = NodeEvaluator::new(Arc::clone(&prof_4));
        let mut ref_4 = NodeEvaluator::new(Arc::clone(&prof_4));
        for &(a, b, c, d) in &[
            (1.0, 2.0, 3.0, 4.0),
            (1.0, 2.0, 3.0, 9.0),
            (1.0, 2.0, 7.0, 4.0),
        ] {
            let mut w = vec![0.0f32; 22];
            w[0] = a;
            w[1] = b;
            w[4] = c;
            w[9] = d;
            for pass in 0..2 {
                let expected = ref_4.evaluate_uncached(false, &ab, Some(&w));
                let got = eval_4.evaluate_by_id(false, 1, Some(0), &ab, Some(&w));
                assert_node_builtins_exact(got, expected, &format!("f4 pass={pass}"));
            }
        }
        assert_eq!(eval_4.foreign_cache.len(), 3);

        // 5 foreign vars (> MAX_CACHED_FOREIGN_VARS -> uncached fallback)
        let src_5 = "\
---context:way
assign costfactor = 1
assign turncost = 2
assign initialcost = 3
assign priorityclassifier = 4
assign maxspeed = 5
---context:node
assign initialcost = add add add add way:costfactor way:turncost way:initialcost way:priorityclassifier way:maxspeed
";
        let prof_5 = Arc::new(
            CompiledProfile::compile("f5", src_5, Arc::clone(&lookups), &HashMap::new(), false)
                .unwrap(),
        );
        assert!(prof_5.node.program.uses_foreign_vars);
        assert_eq!(prof_5.node.foreign_var_indices.len(), 5);

        let mut eval_5 = NodeEvaluator::new(Arc::clone(&prof_5));
        let mut w = vec![0.0f32; 22];
        w[0] = 1.0;
        w[1] = 2.0;
        w[4] = 3.0;
        w[9] = 4.0;
        w[11] = 5.0;
        let res = eval_5.evaluate_by_id(false, 1, Some(0), &ab, Some(&w));
        assert_eq!(res.initial_cost, 15.0);
        assert!(eval_5.foreign_cache.is_empty());
        assert!(eval_5.bytes_cache.is_empty());
    }

    #[test]
    fn node_evaluator_aba_and_arena_generation_invalidation() {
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
        let gate = encode_node_tags(&lookups, &[("barrier", "gate"), ("access", "no")]);
        let signal = encode_node_tags(&lookups, &[("highway", "traffic_signals")]);
        let mut eval = NodeEvaluator::new(Arc::clone(&profile));
        let mut ref_eval = NodeEvaluator::new(Arc::clone(&profile));

        // 1. ABA buffer-reuse check: mutate the exact same heap allocation in place.
        let mut reusable = Vec::with_capacity(64);
        let base_ptr = reusable.as_ptr();
        reusable.extend_from_slice(&gate);
        assert_eq!(reusable.as_ptr(), base_ptr);
        let r_gate = eval.evaluate(false, &reusable, None);
        assert_node_builtins_exact(
            r_gate,
            ref_eval.evaluate_uncached(false, &gate, None),
            "gate",
        );

        reusable.clear();
        reusable.extend_from_slice(&signal);
        assert_eq!(reusable.as_ptr(), base_ptr, "must reuse identical pointer");
        let r_sig = eval.evaluate(false, &reusable, None);
        assert_node_builtins_exact(
            r_sig,
            ref_eval.evaluate_uncached(false, &signal, None),
            "signal at same ptr",
        );
        assert_ne!(r_gate.initial_cost, r_sig.initial_cost);

        // 2. Arena generation invalidation: same desc_id=0 with different bytes under new arena_gen.
        let g1 = eval.evaluate_by_id(false, 10, Some(0), &gate, None);
        assert_node_builtins_exact(g1, r_gate, "gen 10 id 0");
        let g2 = eval.evaluate_by_id(false, 11, Some(0), &signal, None);
        assert_node_builtins_exact(g2, r_sig, "gen 11 id 0");

        // 3. Adversarial huge desc_id must not over-allocate id_cache.
        let huge = eval.evaluate_by_id(false, 11, Some(u32::MAX - 1), &gate, None);
        assert_node_builtins_exact(huge, r_gate, "huge desc_id");
        assert!(eval.id_cache.len() <= NODE_ID_CACHE_MAX_SLOTS);
    }

    #[test]
    fn node_evaluator_cache_bounds_eviction() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let pure_prof = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap(),
        );
        let mut pure_eval = NodeEvaluator::new(pure_prof);
        for i in 0..(NODE_CACHE_MAX_ENTRIES + 32) {
            let synthetic = (i as u32).to_le_bytes();
            let _ = pure_eval.evaluate_by_id(false, 1, Some(i as u32), &synthetic, None);
        }
        assert!(pure_eval.entries.len() <= NODE_CACHE_MAX_ENTRIES);
        assert!(pure_eval.bytes_cache.len() <= NODE_CACHE_MAX_ENTRIES);

        let car_prof = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/car-vario.brf",
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap(),
        );
        let mut car_eval = NodeEvaluator::new(car_prof);
        let ab = encode_node_tags(&lookups, &[("highway", "traffic_signals")]);
        let mut w = vec![0.0f32; 22];
        for i in 0..(NODE_CACHE_MAX_ENTRIES + 32) {
            w[9] = i as f32;
            let _ = car_eval.evaluate_by_id(false, 1, Some(0), &ab, Some(&w));
        }
        assert!(car_eval.foreign_cache.len() <= NODE_CACHE_MAX_ENTRIES);
        assert!(car_eval.bytes_cache.len() <= NODE_CACHE_MAX_ENTRIES);
    }
}
