//! Byte-bounded LRU cache for finished routes and alternative reference node sets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use brouter_core::{
    AltRefCache, Detour, EngineMode, LegCacheKey, MessageData, OsmTrack, PathElement,
    RoutingCache, RoutingRequest, TurnInstructionMode,
};
use brouter_mapaccess::WaypointCandidate;

use crate::repository::ProfileSourceVersion;

pub const DEFAULT_ROUTE_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WaypointKey {
    name: String,
    coord: (i32, i32),
    is_direct: bool,
    is_meeting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PolygonKey {
    points: Vec<(i32, i32)>,
    closed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NogoKey {
    name: String,
    center: (i32, i32),
    radius_bits: u64,
    weight_bits: Option<u64>,
    polygon: Option<PolygonKey>,
}

/// Every request field that can affect the computed route/track. Serialization-only fields
/// (`format`, `skip_format`) and the deadline are excluded; `track_name`, export flags and POIs
/// are excluded but reapplied to the cached track when serving each hit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RequestKey {
    waypoints: Vec<WaypointKey>,
    nogos: Vec<NogoKey>,
    turn_instruction_mode: Option<u8>,
    heading: Option<i32>,
    engine_mode: u8,
    roundtrip_distance_bits: Option<u64>,
    roundtrip_direction_bits: Option<u64>,
    roundtrip_points: Option<usize>,
    allow_same_way_back: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RouteBaseKey {
    profile: String,
    overrides: Vec<(String, String)>,
    profile_version: ProfileSourceVersion,
    segment_revision: u64,
    request: RequestKey,
}

impl RouteBaseKey {
    pub(crate) fn route_key(&self, alternative_idx: u8) -> RouteKey {
        RouteKey {
            base: self.clone(),
            alternative_idx,
        }
    }

    pub(crate) fn overrides(&self) -> &[(String, String)] {
        &self.overrides
    }

    pub(crate) fn profile_version(&self) -> &ProfileSourceVersion {
        &self.profile_version
    }

    pub(crate) fn segment_revision(&self) -> u64 {
        self.segment_revision
    }

    fn heap_bytes(&self) -> usize {
        string_bytes(&self.profile)
            + self
                .overrides
                .iter()
                .map(|(k, v)| string_bytes(k) + string_bytes(v))
                .sum::<usize>()
            + self.overrides.capacity() * std::mem::size_of::<(String, String)>()
            + key_request_heap_bytes(&self.request)
            + 96
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RouteKey {
    base: RouteBaseKey,
    alternative_idx: u8,
}

impl RouteKey {
    fn heap_bytes(&self) -> usize {
        self.base.heap_bytes() + std::mem::size_of::<u8>()
    }
}

/// Store/profile identity prefixed to every engine-level (leg) cache key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct LegCacheNamespace {
    profile: String,
    overrides: Vec<(String, String)>,
    profile_version: ProfileSourceVersion,
    segment_revision: u64,
}

impl LegCacheNamespace {
    #[cfg(test)]
    pub(crate) fn new(
        profile: &str,
        overrides: &HashMap<String, String>,
        profile_version: ProfileSourceVersion,
        segment_revision: u64,
    ) -> Self {
        let mut override_pairs: Vec<(String, String)> = overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        override_pairs.sort();
        Self::from_canonical(profile, override_pairs, profile_version, segment_revision)
    }

    pub(crate) fn from_canonical(
        profile: &str,
        canonical_overrides: Vec<(String, String)>,
        profile_version: ProfileSourceVersion,
        segment_revision: u64,
    ) -> Self {
        Self {
            profile: profile.to_owned(),
            overrides: canonical_overrides,
            profile_version,
            segment_revision,
        }
    }

    fn heap_bytes(&self) -> usize {
        string_bytes(&self.profile)
            + self
                .overrides
                .iter()
                .map(|(k, v)| string_bytes(k) + string_bytes(v))
                .sum::<usize>()
            + self.overrides.capacity() * std::mem::size_of::<(String, String)>()
            + std::mem::size_of::<Self>()
            + 64
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct LegServiceKey {
    namespace: Arc<LegCacheNamespace>,
    leg: LegCacheKey,
}

impl LegServiceKey {
    fn heap_bytes(&self) -> usize {
        self.leg.heap_bytes()
            + self.namespace.heap_bytes()
            + std::mem::size_of::<Self>()
            + 32
    }
}

/// Per-request view of the shared cache that adds the profile/map namespace to engine keys.
pub(crate) struct ServiceRoutingCache {
    cache: Arc<RouteCache>,
    namespace: Arc<LegCacheNamespace>,
    pending: Mutex<Vec<(LegServiceKey, Arc<OsmTrack>)>>,
}

impl ServiceRoutingCache {
    pub(crate) fn new(cache: Arc<RouteCache>, namespace: LegCacheNamespace) -> Self {
        Self {
            cache,
            namespace: Arc::new(namespace),
            pending: Mutex::new(Vec::new()),
        }
    }

    /// Stores the legs of the finished route. Call it only after checking that the profile and
    /// the map files are still the ones named in the namespace.
    pub(crate) fn commit(&self) {
        let pending = std::mem::take(
            &mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner),
        );
        self.cache.insert_legs(pending);
    }
}

impl RoutingCache for ServiceRoutingCache {
    fn get_leg(&self, key: &LegCacheKey) -> Option<Arc<OsmTrack>> {
        let key = LegServiceKey {
            namespace: Arc::clone(&self.namespace),
            leg: key.clone(),
        };
        self.cache.get_leg(&key)
    }

    fn insert_leg(&self, key: LegCacheKey, track: Arc<OsmTrack>) {
        let key = LegServiceKey {
            namespace: Arc::clone(&self.namespace),
            leg: key,
        };
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((key, track));
    }

}

fn f64_canonical_bits(v: f64) -> u64 {
    if v == 0.0 { 0.0_f64.to_bits() } else { v.to_bits() }
}

/// Builds the exhaustive request portion of the cache key using already-canonicalized,
/// sorted override pairs.
pub(crate) fn build_route_base_key(
    profile: &str,
    canonical_overrides: Vec<(String, String)>,
    req: &RoutingRequest,
    profile_version: ProfileSourceVersion,
    segment_revision: u64,
) -> RouteBaseKey {
    let RoutingRequest {
        waypoints,
        nogos,
        pois,
        alternative_idx,
        format,
        skip_format,
        track_name,
        export_waypoints,
        export_corrected_waypoints,
        turn_instruction_mode,
        heading,
        engine_mode,
        roundtrip_distance_m,
        roundtrip_direction_deg,
        roundtrip_points,
        allow_same_way_back,
        timeout_ms,
    } = req;
    // Exhaustive destructuring above makes new request fields fail compilation here. These
    // fields are not part of the search key: `alternative_idx` is stored separately on
    // `RouteKey`, `format`/`skip_format` are serialization-only, `track_name`/export flags/POIs
    // are copied onto the finished track and reapplied on each hit, and `timeout_ms` is a
    // per-request deadline.
    let _not_in_request_key = (
        alternative_idx,
        pois,
        format,
        skip_format,
        track_name,
        export_waypoints,
        export_corrected_waypoints,
        timeout_ms,
    );
    let request = RequestKey {
        waypoints: waypoints
            .iter()
            .map(|w| WaypointKey {
                name: w.name.clone(),
                coord: (w.coord.ilon, w.coord.ilat),
                is_direct: w.is_direct,
                is_meeting: w.is_meeting,
            })
            .collect(),
        nogos: nogos
            .iter()
            .map(|n| NogoKey {
                name: n.name.clone(),
                center: (n.center.ilon, n.center.ilat),
                radius_bits: f64_canonical_bits(n.radius),
                weight_bits: n.weight.map(f64_canonical_bits),
                polygon: n.polygon.as_ref().map(|p| PolygonKey {
                    points: p.points.iter().map(|c| (c.ilon, c.ilat)).collect(),
                    closed: p.closed,
                }),
            })
            .collect(),
        turn_instruction_mode: turn_instruction_mode.as_ref().map(|m| m.code()),
        heading: *heading,
        engine_mode: *engine_mode as u8,
        roundtrip_distance_bits: roundtrip_distance_m.map(f64_canonical_bits),
        roundtrip_direction_bits: roundtrip_direction_deg.map(f64_canonical_bits),
        roundtrip_points: *roundtrip_points,
        allow_same_way_back: *allow_same_way_back,
    };
    RouteBaseKey {
        profile: profile.to_owned(),
        overrides: canonical_overrides,
        profile_version,
        segment_revision,
        request,
    }
}

pub(crate) fn request_uses_route_cache(req: &RoutingRequest) -> bool {
    matches!(
        req.engine_mode,
        EngineMode::Routing | EngineMode::Seed | EngineMode::Roundtrip
    )
}

fn string_bytes(s: &String) -> usize {
    s.capacity()
}

fn key_request_heap_bytes(req: &RequestKey) -> usize {
    let waypoints = req.waypoints.capacity() * std::mem::size_of::<WaypointKey>()
        + req
            .waypoints
            .iter()
            .map(|w| string_bytes(&w.name))
            .sum::<usize>();
    let nogos = req.nogos.capacity() * std::mem::size_of::<NogoKey>()
        + req
            .nogos
            .iter()
            .map(|n| {
                string_bytes(&n.name)
                    + n.polygon.as_ref().map_or(0, |p| {
                        p.points.capacity() * std::mem::size_of::<(i32, i32)>()
                    })
            })
            .sum::<usize>();
    waypoints + nogos + std::mem::size_of::<RequestKey>()
}

#[derive(Debug)]
pub(crate) struct CachedRoute {
    pub track: OsmTrack,
    pub profile_name: String,
    pub turn_instruction_mode: TurnInstructionMode,
    pub alt_target: u8,
}

impl CachedRoute {
    fn heap_bytes(&self) -> usize {
        osm_track_heap_bytes(&self.track)
            + string_bytes(&self.profile_name)
            + std::mem::size_of::<Self>()
            + 64
    }
}

fn alt_refs_heap_bytes(refs: &AltRefCache) -> usize {
    std::mem::size_of::<AltRefCache>()
        + refs.alternatives.capacity() * std::mem::size_of::<Vec<Vec<u64>>>()
        + refs
            .alternatives
            .iter()
            .map(|alt| {
                alt.capacity() * std::mem::size_of::<Vec<u64>>()
                    + alt
                        .iter()
                        .map(|leg| leg.capacity() * std::mem::size_of::<u64>())
                        .sum::<usize>()
            })
            .sum::<usize>()
        + 64
}

fn arc_str_heap_bytes(value: Option<&Arc<str>>, seen: &mut HashSet<usize>, total: &mut usize) {
    if let Some(text) = value {
        let address = text.as_ptr() as usize;
        if seen.insert(address) {
            *total += std::mem::size_of::<usize>() * 2 + text.len();
        }
    }
}

fn message_heap_bytes(msg: &MessageData, seen: &mut HashSet<usize>, total: &mut usize) {
    arc_str_heap_bytes(msg.way_key_values.as_ref(), seen, total);
    arc_str_heap_bytes(msg.node_key_values.as_ref(), seen, total);
}

fn osm_track_heap_bytes(track: &OsmTrack) -> usize {
    let mut total = std::mem::size_of::<OsmTrack>() + string_bytes(&track.name);
    total += track.nodes.capacity() * std::mem::size_of::<PathElement>();
    let mut seen = HashSet::new();
    for node in &track.nodes {
        if let Some(msg) = &node.message {
            message_heap_bytes(msg, &mut seen, &mut total);
        }
    }
    total += track.matched_waypoints.capacity()
        * std::mem::size_of::<brouter_mapaccess::MatchedWaypoint>();
    for wp in &track.matched_waypoints {
        total += string_bytes(&wp.name);
        total += wp.way_nearest.capacity() * std::mem::size_of::<WaypointCandidate>();
        for cand in &wp.way_nearest {
            total += string_bytes(&cand.name);
        }
    }
    total += track.pois.capacity() * std::mem::size_of::<brouter_core::Poi>();
    for poi in &track.pois {
        total += string_bytes(&poi.name);
    }
    if let Some(vhl) = &track.voice_hints {
        total += std::mem::size_of::<brouter_core::VoiceHintList>();
        total += vhl.list.capacity() * std::mem::size_of::<brouter_core::VoiceHint>();
        for hint in &vhl.list {
            if let Some(old) = &hint.old_way {
                message_heap_bytes(old, &mut seen, &mut total);
            }
            message_heap_bytes(&hint.good_way, &mut seen, &mut total);
            total += hint.bad_ways.capacity() * std::mem::size_of::<MessageData>();
            for bad in &hint.bad_ways {
                message_heap_bytes(bad, &mut seen, &mut total);
            }
        }
    }
    total += track.detours.capacity() * std::mem::size_of::<Detour>();
    for detour in &track.detours {
        message_heap_bytes(&detour.way, &mut seen, &mut total);
    }
    total += track.node_set.capacity() * (std::mem::size_of::<u64>() + 1);
    total
}

#[derive(Debug)]
enum EntryData {
    Route(Arc<CachedRoute>),
    Refs(Arc<AltRefCache>),
    Leg(Arc<OsmTrack>),
}

#[derive(Debug)]
struct CacheEntry {
    data: EntryData,
    bytes: usize,
    generation: u64,
}

#[derive(Debug)]
enum OrderKey {
    Route(Arc<RouteKey>),
    Refs(Arc<RouteBaseKey>),
    Leg(Arc<LegServiceKey>),
}

#[derive(Debug)]
struct CacheInner {
    routes: HashMap<Arc<RouteKey>, CacheEntry>,
    refs: HashMap<Arc<RouteBaseKey>, CacheEntry>,
    legs: HashMap<Arc<LegServiceKey>, CacheEntry>,
    order: VecDeque<(OrderKey, u64)>,
    next_generation: u64,
    used_bytes: usize,
    max_bytes: usize,
}

impl CacheInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            routes: HashMap::new(),
            refs: HashMap::new(),
            legs: HashMap::new(),
            order: VecDeque::new(),
            next_generation: 1,
            used_bytes: 0,
            max_bytes,
        }
    }

    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        generation
    }

    /// Drops outdated order entries once they outnumber the live ones, so a lookup does not walk
    /// the whole cache. Eviction skips outdated entries by itself. Returns `true` when compaction
    /// actually ran.
    fn compact_order(&mut self) -> bool {
        let live = self.routes.len() + self.refs.len() + self.legs.len();
        if self.order.len() <= live.saturating_mul(4) + 64 {
            return false;
        }
        let routes = &self.routes;
        let refs = &self.refs;
        let legs = &self.legs;
        self.order.retain(|(key, generation)| match key {
            OrderKey::Route(key) => routes
                .get(key)
                .is_some_and(|entry| entry.generation == *generation),
            OrderKey::Refs(key) => refs
                .get(key)
                .is_some_and(|entry| entry.generation == *generation),
            OrderKey::Leg(key) => legs
                .get(key)
                .is_some_and(|entry| entry.generation == *generation),
        });
        true
    }

    fn evict_one(&mut self) -> bool {
        while let Some((key, generation)) = self.order.pop_front() {
            let removed = match key {
                OrderKey::Route(key) => self
                    .routes
                    .get(&key)
                    .is_some_and(|entry| entry.generation == generation)
                    .then(|| self.routes.remove(&key))
                    .flatten(),
                OrderKey::Refs(key) => self
                    .refs
                    .get(&key)
                    .is_some_and(|entry| entry.generation == generation)
                    .then(|| self.refs.remove(&key))
                    .flatten(),
                OrderKey::Leg(key) => self
                    .legs
                    .get(&key)
                    .is_some_and(|entry| entry.generation == generation)
                    .then(|| self.legs.remove(&key))
                    .flatten(),
            };
            if let Some(entry) = removed {
                self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
                return true;
            }
        }
        false
    }

    fn insert_route(
        &mut self,
        key: Arc<RouteKey>,
        value: Arc<CachedRoute>,
        bytes: usize,
    ) -> (u64, bool) {
        if let Some(old) = self.routes.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        let mut evicted = 0u64;
        while self.used_bytes.saturating_add(bytes) > self.max_bytes && self.evict_one() {
            evicted += 1;
        }
        if self.used_bytes.saturating_add(bytes) > self.max_bytes {
            return (evicted, false);
        }
        let generation = self.next_generation();
        self.used_bytes += bytes;
        self.order
            .push_back((OrderKey::Route(Arc::clone(&key)), generation));
        self.routes.insert(
            key,
            CacheEntry {
                data: EntryData::Route(value),
                bytes,
                generation,
            },
        );
        (evicted, self.compact_order())
    }

    fn insert_refs(
        &mut self,
        key: Arc<RouteBaseKey>,
        value: Arc<AltRefCache>,
        bytes: usize,
    ) -> (u64, bool) {
        if let Some(old) = self.refs.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        let mut evicted = 0u64;
        while self.used_bytes.saturating_add(bytes) > self.max_bytes && self.evict_one() {
            evicted += 1;
        }
        if self.used_bytes.saturating_add(bytes) > self.max_bytes {
            return (evicted, false);
        }
        let generation = self.next_generation();
        self.used_bytes += bytes;
        self.order
            .push_back((OrderKey::Refs(Arc::clone(&key)), generation));
        self.refs.insert(
            key,
            CacheEntry {
                data: EntryData::Refs(value),
                bytes,
                generation,
            },
        );
        (evicted, self.compact_order())
    }

    fn insert_leg(
        &mut self,
        key: Arc<LegServiceKey>,
        value: Arc<OsmTrack>,
        bytes: usize,
    ) -> (u64, bool) {
        if let Some(old) = self.legs.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        let mut evicted = 0u64;
        while self.used_bytes.saturating_add(bytes) > self.max_bytes && self.evict_one() {
            evicted += 1;
        }
        if self.used_bytes.saturating_add(bytes) > self.max_bytes {
            return (evicted, false);
        }
        let generation = self.next_generation();
        self.used_bytes += bytes;
        self.order
            .push_back((OrderKey::Leg(Arc::clone(&key)), generation));
        self.legs.insert(
            key,
            CacheEntry {
                data: EntryData::Leg(value),
                bytes,
                generation,
            },
        );
        (evicted, self.compact_order())
    }

}

/// Snapshot of finished-route, alternative-reference, and leg cache usage and counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouteCacheStats {
    /// Number of finished-route lookups satisfied from the cache.
    pub route_hits: u64,
    /// Number of finished-route cache lookups that missed.
    ///
    /// Counts individual lookups rather than unique requests: one uncached request normally
    /// increments this twice (pre-check in `lookup_route_cache` or `prepare_lookup`, plus
    /// post-admission re-check in `route_with_lookup`).
    pub route_misses: u64,
    /// Number of intermediate leg lookups satisfied from the cache.
    pub leg_hits: u64,
    /// Number of intermediate leg lookups that missed the cache.
    pub leg_misses: u64,
    /// Total entries evicted to stay within `max_bytes`.
    pub evictions: u64,
    /// Number of times the LRU order queue was compacted to drop stale generations.
    pub compactions: u64,
    /// Current number of cached finished routes.
    pub route_entries: usize,
    /// Current number of cached alternative reference node sets.
    pub ref_entries: usize,
    /// Current number of cached intermediate legs.
    pub leg_entries: usize,
    /// Estimated bytes currently occupied by all cached entries.
    pub used_bytes: usize,
    /// Configured byte budget for the cache (`0` disables caching).
    pub max_bytes: usize,
}

/// Locking wrapper around the unified route/reference cache bytes budget.
#[derive(Debug)]
pub(crate) struct RouteCache {
    inner: Mutex<CacheInner>,
    max_bytes: usize,
    route_hits: AtomicU64,
    route_misses: AtomicU64,
    leg_hits: AtomicU64,
    leg_misses: AtomicU64,
    evictions: AtomicU64,
    compactions: AtomicU64,
}

impl RouteCache {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner::new(max_bytes)),
            max_bytes,
            route_hits: AtomicU64::new(0),
            route_misses: AtomicU64::new(0),
            leg_hits: AtomicU64::new(0),
            leg_misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
        }
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn record_mutation(&self, evicted: u64, compacted: bool) {
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
        if compacted {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn get_route(&self, key: &RouteKey) -> Option<Arc<CachedRoute>> {
        if self.max_bytes == 0 {
            self.route_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let (result, compacted) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((stored_key, _)) = inner.routes.get_key_value(key) else {
                drop(inner);
                self.route_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let stored_key = Arc::clone(stored_key);
            let access_generation = inner.next_generation();
            if let Some(entry) = inner.routes.get_mut(key) {
                entry.generation = access_generation;
            }
            inner
                .order
                .push_back((OrderKey::Route(stored_key), access_generation));
            let compacted = inner.compact_order();
            let result = match inner.routes.get(key).map(|entry| &entry.data) {
                Some(EntryData::Route(route)) => Some(Arc::clone(route)),
                _ => None,
            };
            (result, compacted)
        };
        if compacted {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
        if result.is_some() {
            self.route_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.route_misses.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub(crate) fn insert_route(&self, key: RouteKey, value: Arc<CachedRoute>) {
        if self.max_bytes == 0 {
            return;
        }
        let key = Arc::new(key);
        let bytes = value.heap_bytes() + key.heap_bytes() + std::mem::size_of::<CacheEntry>();
        if bytes > self.max_bytes / 4 {
            return;
        }
        let (evicted, compacted) = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert_route(key, value, bytes);
        self.record_mutation(evicted, compacted);
    }

    pub(crate) fn get_refs(&self, key: &RouteBaseKey) -> Option<Arc<AltRefCache>> {
        if self.max_bytes == 0 {
            return None;
        }
        let (result, compacted) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let stored_key = Arc::clone(inner.refs.get_key_value(key)?.0);
            let access_generation = inner.next_generation();
            if let Some(entry) = inner.refs.get_mut(key) {
                entry.generation = access_generation;
            }
            inner
                .order
                .push_back((OrderKey::Refs(stored_key), access_generation));
            let compacted = inner.compact_order();
            let result = match inner.refs.get(key).map(|entry| &entry.data) {
                Some(EntryData::Refs(refs)) => Some(Arc::clone(refs)),
                _ => None,
            };
            (result, compacted)
        };
        if compacted {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub(crate) fn insert_refs(&self, key: RouteBaseKey, value: AltRefCache) {
        if self.max_bytes == 0 {
            return;
        }
        let key = Arc::new(key);
        let bytes =
            alt_refs_heap_bytes(&value) + key.heap_bytes() + std::mem::size_of::<CacheEntry>();
        if bytes > self.max_bytes / 4 {
            return;
        }
        let value = Arc::new(value);
        let (evicted, compacted) = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert_refs(key, value, bytes);
        self.record_mutation(evicted, compacted);
    }

    pub(crate) fn get_leg(&self, key: &LegServiceKey) -> Option<Arc<OsmTrack>> {
        if self.max_bytes == 0 {
            self.leg_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let (result, compacted) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((stored_key, _)) = inner.legs.get_key_value(key) else {
                drop(inner);
                self.leg_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let stored_key = Arc::clone(stored_key);
            let access_generation = inner.next_generation();
            if let Some(entry) = inner.legs.get_mut(key) {
                entry.generation = access_generation;
            }
            inner
                .order
                .push_back((OrderKey::Leg(stored_key), access_generation));
            let compacted = inner.compact_order();
            let result = match inner.legs.get(key).map(|entry| &entry.data) {
                Some(EntryData::Leg(track)) => Some(Arc::clone(track)),
                _ => None,
            };
            (result, compacted)
        };
        if compacted {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
        if result.is_some() {
            self.leg_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.leg_misses.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn insert_leg(&self, key: LegServiceKey, value: Arc<OsmTrack>) {
        self.insert_legs(vec![(key, value)]);
    }

    pub(crate) fn insert_legs(&self, entries: Vec<(LegServiceKey, Arc<OsmTrack>)>) {
        if self.max_bytes == 0 || entries.is_empty() {
            return;
        }
        let max_entry = self.max_bytes / 4;
        let prepared: Vec<(Arc<LegServiceKey>, Arc<OsmTrack>, usize)> = entries
            .into_iter()
            .filter_map(|(key, value)| {
                let key = Arc::new(key);
                let bytes = osm_track_heap_bytes(&value)
                    + key.heap_bytes()
                    + std::mem::size_of::<CacheEntry>()
                    + 32;
                (bytes <= max_entry).then_some((key, value, bytes))
            })
            .collect();
        if prepared.is_empty() {
            return;
        }
        let (total_evicted, total_compacted) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let mut total_evicted = 0u64;
            let mut total_compacted = 0u64;
            for (key, value, bytes) in prepared {
                let (evicted, compacted) = inner.insert_leg(key, value, bytes);
                total_evicted += evicted;
                if compacted {
                    total_compacted += 1;
                }
            }
            (total_evicted, total_compacted)
        };
        if total_evicted > 0 {
            self.evictions.fetch_add(total_evicted, Ordering::Relaxed);
        }
        if total_compacted > 0 {
            self.compactions.fetch_add(total_compacted, Ordering::Relaxed);
        }
    }

    /// Returns a snapshot of current cache occupancy and lifetime counters.
    pub fn stats(&self) -> RouteCacheStats {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        RouteCacheStats {
            route_hits: self.route_hits.load(Ordering::Relaxed),
            route_misses: self.route_misses.load(Ordering::Relaxed),
            leg_hits: self.leg_hits.load(Ordering::Relaxed),
            leg_misses: self.leg_misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            compactions: self.compactions.load(Ordering::Relaxed),
            route_entries: inner.routes.len(),
            ref_entries: inner.refs.len(),
            leg_entries: inner.legs.len(),
            used_bytes: inner.used_bytes,
            max_bytes: inner.max_bytes,
        }
    }
}

#[cfg(test)]
fn sorted_overrides(overrides: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = overrides
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    pairs.sort();
    pairs
}

#[cfg(test)]
pub(crate) fn test_route_key(profile: &str, alternative_idx: u8) -> RouteKey {
    let req = RoutingRequest::new(Vec::new());
    build_route_base_key(
        profile,
        Vec::new(),
        &req,
        ProfileSourceVersion::Memory(1),
        1,
    )
    .route_key(alternative_idx)
}

#[cfg(test)]
pub(crate) fn test_base_key(profile: &str) -> RouteBaseKey {
    let req = RoutingRequest::new(Vec::new());
    build_route_base_key(
        profile,
        Vec::new(),
        &req,
        ProfileSourceVersion::Memory(1),
        1,
    )
}

#[cfg(test)]
pub(crate) fn test_route(track: OsmTrack) -> Arc<CachedRoute> {
    Arc::new(CachedRoute {
        track,
        profile_name: "test".to_owned(),
        turn_instruction_mode: TurnInstructionMode::None,
        alt_target: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use brouter_core::{
        EngineMode, LegCacheKey, NogoArea, OutputFormat, Poi, RoutingRequest,
        TurnInstructionMode, WaypointInput,
    };
    use brouter_mapaccess::MatchedWaypoint;
    use brouter_util::RawCoord;

    fn base_req() -> RoutingRequest {
        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.68, 50.11),
            WaypointInput::from_lon_lat("to", 8.70, 50.10),
        ]);
        req.nogos.push(NogoArea::polygon(
            "nogo0",
            vec![
                RawCoord::from_lon_lat(8.69, 50.11),
                RawCoord::from_lon_lat(8.695, 50.11),
                RawCoord::from_lon_lat(8.69, 50.105),
            ],
            true,
            Some(2.0),
        ));
        req.pois.push(Poi {
            name: "poi".into(),
            coord: RawCoord::from_lon_lat(8.69, 50.105),
            selev: i16::MIN,
        });
        req
    }

    fn key_of(req: &RoutingRequest) -> RouteBaseKey {
        build_route_base_key(
            "trekking",
            Vec::new(),
            req,
            ProfileSourceVersion::Memory(1),
            7,
        )
    }

    #[test]
    fn key_includes_every_search_field_and_ignores_formatting_metadata() {
        let base = key_of(&base_req());
        let mut same = base_req();
        same.pois[0].name = "different".into();
        same.format = OutputFormat::GeoJson;
        same.skip_format = true;
        same.track_name = Some("renamed".into());
        same.export_waypoints = true;
        same.export_corrected_waypoints = true;
        same.timeout_ms = Some(123);
        assert_eq!(base, key_of(&same));

        type Mutation = Box<dyn Fn(&mut RoutingRequest)>;
        let mut mutations: Vec<Mutation> = vec![
            Box::new(|r| r.waypoints[0].name = "x".into()),
            Box::new(|r| r.waypoints[0].coord = RawCoord::from_lon_lat(8.681, 50.11)),
            Box::new(|r| r.waypoints[0].is_direct = true),
            Box::new(|r| r.waypoints[0].is_meeting = true),
            Box::new(|r| r.nogos[0].name = "renamed".into()),
            Box::new(|r| r.nogos[0].center = RawCoord::from_lon_lat(8.69, 50.10)),
            Box::new(|r| r.nogos[0].radius += 1.0),
            Box::new(|r| r.nogos[0].weight = Some(3.0)),
            Box::new(|r| r.nogos[0].weight = None),
            Box::new(|r| {
                if let Some(poly) = r.nogos[0].polygon.as_mut() {
                    poly.closed = false;
                }
            }),
            Box::new(|r| {
                if let Some(poly) = r.nogos[0].polygon.as_mut() {
                    poly.points[0] = RawCoord::from_lon_lat(8.691, 50.11);
                }
            }),
            Box::new(|r| r.turn_instruction_mode = Some(TurnInstructionMode::OsmAndStyle)),
            Box::new(|r| r.heading = Some(90)),
            Box::new(|r| r.engine_mode = EngineMode::Seed),
            Box::new(|r| r.engine_mode = EngineMode::Roundtrip),
            Box::new(|r| r.roundtrip_distance_m = Some(1500.0)),
            Box::new(|r| r.roundtrip_direction_deg = Some(45.0)),
            Box::new(|r| r.roundtrip_points = Some(5)),
            Box::new(|r| r.allow_same_way_back = true),
        ];
        for (idx, mutate) in mutations.iter_mut().enumerate() {
            let mut req = base_req();
            mutate(&mut req);
            assert_ne!(base, key_of(&req), "mutation {idx} must change the key");
        }

        // Full RouteKey distinguishes the alternative index while the base key does not.
        let alt0 = base.route_key(0);
        let alt1 = base.route_key(1);
        assert_ne!(alt0, alt1);
        assert_eq!(base, key_of(&base_req()));

        // Profile identity, overrides, profile source version and segment revision all key.
        let req = base_req();
        let mut overrides = HashMap::new();
        overrides.insert("avoid_unsafe".to_owned(), "1".to_owned());
        let mut ov2 = overrides.clone();
        ov2.insert("avoid_unsafe".to_owned(), "2".to_owned());
        assert_ne!(
            key_of(&req),
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            )
        );
        assert_ne!(
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            ),
            build_route_base_key(
                "trekking",
                sorted_overrides(&ov2),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            )
        );
        assert_ne!(
            build_route_base_key(
                "mtb",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            ),
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            )
        );
        assert_ne!(
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(2),
                7
            ),
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            )
        );
        assert_ne!(
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                8
            ),
            build_route_base_key(
                "trekking",
                sorted_overrides(&overrides),
                &req,
                ProfileSourceVersion::Memory(1),
                7
            )
        );
        let disk_a = ProfileSourceVersion::Disk {
            len: 10,
            modified: Some(std::time::UNIX_EPOCH),
            #[cfg(unix)]
            dev: 1,
            #[cfg(unix)]
            ino: 2,
        };
        let disk_b = ProfileSourceVersion::Disk {
            len: 11,
            modified: Some(std::time::UNIX_EPOCH),
            #[cfg(unix)]
            dev: 1,
            #[cfg(unix)]
            ino: 2,
        };
        assert_ne!(
            build_route_base_key("trekking", sorted_overrides(&overrides), &req, disk_a, 7),
            build_route_base_key("trekking", sorted_overrides(&overrides), &req, disk_b, 7)
        );
    }

    #[test]
    fn negative_zero_floats_normalize_to_positive_zero_in_cache_key() {
        let mut pos = base_req();
        pos.nogos[0].radius = 0.0;
        pos.nogos[0].weight = Some(0.0);
        pos.roundtrip_distance_m = Some(0.0);
        pos.roundtrip_direction_deg = Some(0.0);

        let mut neg = base_req();
        neg.nogos[0].radius = -0.0;
        neg.nogos[0].weight = Some(-0.0);
        neg.roundtrip_distance_m = Some(-0.0);
        neg.roundtrip_direction_deg = Some(-0.0);

        assert_eq!(key_of(&pos), key_of(&neg));
    }

    fn track_with_nodes(count: usize) -> OsmTrack {
        let mut track = OsmTrack::new("t");
        for i in 0..count {
            track.nodes.push(PathElement::new(
                RawCoord::new(188_000_000 + i as i32, 140_000_000),
                400,
                i as i32,
                None,
            ));
        }
        track.distance = count as i32;
        track
    }

    fn entry_bytes_probe() -> usize {
        let cache = RouteCache::new(1 << 30);
        cache.insert_route(test_route_key("probe", 0), test_route(track_with_nodes(4)));
        cache.stats().used_bytes
    }

    #[test]
    fn budget_is_enforced_in_bytes_lru_and_rejects_entries_over_a_quarter() {
        let unit = entry_bytes_probe();
        assert!(unit > 0);
        let k = |n: &str| test_route_key(n, 0);
        // All keys have the same length as "probe", so each entry is exactly `unit` bytes.
        // Budget = 4 entries; the 5th evicts the least recently used one.
        let cache = RouteCache::new(unit * 4);
        for name in ["key00", "key01", "key02", "key03"] {
            cache.insert_route(k(name), test_route(track_with_nodes(4)));
        }
        assert_eq!(cache.stats().route_entries, 4);
        assert_eq!(cache.stats().used_bytes, cache.stats().max_bytes);
        // Touch key00 so key01 becomes least recently used.
        assert!(cache.get_route(&k("key00")).is_some());
        cache.insert_route(k("key04"), test_route(track_with_nodes(4)));
        let stats = cache.stats();
        assert_eq!(stats.route_entries, 4);
        assert!(stats.used_bytes <= stats.max_bytes);
        assert!(cache.get_route(&k("key00")).is_some());
        assert!(cache.get_route(&k("key01")).is_none());
        assert!(cache.get_route(&k("key02")).is_some());
        assert!(cache.get_route(&k("key03")).is_some());
        assert!(cache.get_route(&k("key04")).is_some());

        // Budget/4 cap: a single entry larger than a quarter is never stored.
        let tight = RouteCache::new(unit * 4 - 1);
        tight.insert_route(k("probe"), test_route(track_with_nodes(4)));
        assert_eq!(tight.stats().route_entries, 0);
        assert_eq!(tight.stats().used_bytes, 0);
        // A larger entry is rejected in a budget where the smaller one still stores.
        let mixed = RouteCache::new(unit * 6);
        mixed.insert_route(k("probe"), test_route(track_with_nodes(4)));
        mixed.insert_route(k("large"), test_route(track_with_nodes(20)));
        assert_eq!(mixed.stats().route_entries, 1);
        assert!(mixed.get_route(&k("probe")).is_some());
        assert!(mixed.get_route(&k("large")).is_none());
        let disabled = RouteCache::new(0);
        disabled.insert_route(k("off00"), test_route(track_with_nodes(4)));
        assert_eq!(disabled.stats().route_entries, 0);
        assert!(disabled.get_route(&k("off00")).is_none());
    }

    #[test]
    fn refs_share_the_same_byte_budget_and_are_lru_evicted() {
        let unit = entry_bytes_probe();
        let cache = RouteCache::new(unit * 6);
        let base = test_base_key("refs");
        let refs = AltRefCache {
            alternatives: vec![vec![vec![1, 2, 3, 4, 5, 6, 7, 8]]],
        };
        cache.insert_refs(base.clone(), refs.clone());
        assert_eq!(cache.stats().ref_entries, 1);
        assert_eq!(cache.get_refs(&base), Some(Arc::new(refs)));
        cache.insert_route(test_route_key("x", 0), test_route(track_with_nodes(4)));
        let stats = cache.stats();
        assert!(stats.route_entries == 1 && stats.ref_entries == 1);
        assert!(stats.used_bytes <= stats.max_bytes);
        // Adding many route entries must eventually evict the refs entry too.
        for i in 0..20 {
            cache.insert_route(
                test_route_key(&format!("r{i}"), 0),
                test_route(track_with_nodes(4)),
            );
        }
        let stats = cache.stats();
        assert!(stats.used_bytes <= stats.max_bytes);
        assert!(cache.get_refs(&base).is_none() || stats.route_entries < 6);
    }

    fn test_leg_key() -> LegCacheKey {
        let lookups = Arc::new(
            brouter_expressions::LookupMetadata::from_file(
                "../../fixtures/profiles2/lookups.dat",
            )
            .unwrap(),
        );
        let profile = Arc::new(
            brouter_expressions::CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                lookups,
                &HashMap::new(),
            )
            .unwrap(),
        );
        let req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.68, 50.11),
            WaypointInput::from_lon_lat("to", 8.70, 50.10),
        ]);
        let cfg = brouter_core::RoutingConfig::from_profile(&profile, &req);
        let mut start = MatchedWaypoint::new("from", RawCoord::from_lon_lat(8.68, 50.11));
        start.crosspoint = Some(RawCoord::from_lon_lat(8.68, 50.11));
        start.node1 = Some(RawCoord::from_lon_lat(8.6801, 50.11));
        start.node2 = Some(RawCoord::from_lon_lat(8.6799, 50.11));
        let mut end = MatchedWaypoint::new("to", RawCoord::from_lon_lat(8.70, 50.10));
        end.crosspoint = Some(RawCoord::from_lon_lat(8.70, 50.10));
        end.node1 = Some(RawCoord::from_lon_lat(8.7001, 50.10));
        end.node2 = Some(RawCoord::from_lon_lat(8.6999, 50.10));
        LegCacheKey::from_request(&cfg, &[], &start, &end, false, None, None)
    }

    #[test]
    fn leg_entries_share_the_budget_and_require_an_identical_namespace() {
        let leg_key = test_leg_key();
        let unit = entry_bytes_probe();
        let cache = RouteCache::new(unit * 12);
        let ns = LegCacheNamespace::new(
            "trekking",
            &HashMap::new(),
            ProfileSourceVersion::Memory(1),
            7,
        );
        let leg_service_key = LegServiceKey {
            namespace: Arc::new(ns.clone()),
            leg: leg_key.clone(),
        };
        cache.insert_leg(leg_service_key.clone(), Arc::new(track_with_nodes(4)));
        assert_eq!(cache.stats().leg_entries, 1);
        assert!(cache.get_leg(&leg_service_key).is_some());
        assert_eq!(cache.stats().route_entries, 0);

        // Profile name, overrides, profile version and segment revision all split the key.
        let variants = [
            LegCacheNamespace::new(
                "mtb",
                &HashMap::new(),
                ProfileSourceVersion::Memory(1),
                7,
            ),
            LegCacheNamespace::new(
                "trekking",
                &HashMap::from([("avoid_unsafe".to_owned(), "1".to_owned())]),
                ProfileSourceVersion::Memory(1),
                7,
            ),
            LegCacheNamespace::new(
                "trekking",
                &HashMap::new(),
                ProfileSourceVersion::Memory(2),
                7,
            ),
            LegCacheNamespace::new(
                "trekking",
                &HashMap::new(),
                ProfileSourceVersion::Memory(1),
                8,
            ),
        ];
        for variant in variants {
            assert!(
                cache
                    .get_leg(&LegServiceKey {
                        namespace: Arc::new(variant),
                        leg: leg_key.clone(),
                    })
                    .is_none()
            );
        }

        // Legs of a request stay private until the service confirms the versions.
        let request_cache = ServiceRoutingCache::new(Arc::new(RouteCache::new(unit * 12)), ns);
        request_cache.insert_leg(leg_key.clone(), Arc::new(track_with_nodes(4)));
        assert!(request_cache.get_leg(&leg_key).is_none());
        request_cache.commit();
        assert!(request_cache.get_leg(&leg_key).is_some());

        // All entry kinds share the one byte budget: route + refs + legs.
        cache.insert_refs(
            test_base_key("shared"),
            AltRefCache {
                alternatives: vec![vec![vec![1, 2, 3]]],
            },
        );
        cache.insert_route(test_route_key("shared", 0), test_route(track_with_nodes(4)));
        let stats = cache.stats();
        assert_eq!(stats.leg_entries, 1);
        assert!(stats.route_entries == 1 && stats.ref_entries == 1);
        assert!(stats.used_bytes <= stats.max_bytes);
        // Pushing many larger entries evicts older legs too.
        for i in 0..30 {
            cache.insert_leg(
                LegServiceKey {
                    namespace: Arc::new(LegCacheNamespace::new(
                        &format!("p{i}"),
                        &HashMap::new(),
                        ProfileSourceVersion::Memory(1),
                        7,
                    )),
                    leg: leg_key.clone(),
                },
                Arc::new(track_with_nodes(4)),
            );
        }
        let stats = cache.stats();
        assert!(stats.used_bytes <= stats.max_bytes);
        assert!(stats.leg_entries <= 12);
        assert!(cache.get_leg(&leg_service_key).is_none());
    }

    #[test]
    fn concurrent_cache_readers_and_writers_stay_bounded() {
        let unit = entry_bytes_probe();
        let cache = Arc::new(RouteCache::new(unit * 8));
        let mut handles = Vec::new();
        for thread in 0..8 {
            let cache = Arc::clone(&cache);
            handles.push(std::thread::spawn(move || {
                for i in 0..200 {
                    let key = test_route_key(&format!("p{}-{}", thread % 3, i % 5), 0);
                    if cache.get_route(&key).is_none() {
                        cache.insert_route(key.clone(), test_route(track_with_nodes(4)));
                    }
                    let _ = cache.get_route(&key);
                    let base = test_base_key(&format!("refs{}", i % 3));
                    if cache.get_refs(&base).is_none() {
                        cache.insert_refs(
                            base,
                            AltRefCache {
                                alternatives: vec![vec![vec![thread as u64, i as u64]]],
                            },
                        );
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let stats = cache.stats();
        assert!(stats.used_bytes <= stats.max_bytes);
        assert!(stats.route_entries > 0);
    }

    #[test]
    fn insert_legs_batches_entries_and_respects_budget() {
        let leg_key = test_leg_key();
        let unit = entry_bytes_probe();
        let cache = RouteCache::new(unit * 12);
        let entries: Vec<(LegServiceKey, Arc<OsmTrack>)> = (0..3)
            .map(|i| {
                let ns = LegCacheNamespace::new(
                    &format!("batch{i}"),
                    &HashMap::new(),
                    ProfileSourceVersion::Memory(1),
                    7,
                );
                (
                    LegServiceKey {
                        namespace: Arc::new(ns),
                        leg: leg_key.clone(),
                    },
                    Arc::new(track_with_nodes(4)),
                )
            })
            .collect();
        let keys: Vec<LegServiceKey> = entries.iter().map(|(k, _)| k.clone()).collect();
        cache.insert_legs(entries);
        assert_eq!(cache.stats().leg_entries, 3);
        assert!(cache.stats().used_bytes <= cache.stats().max_bytes);
        for key in keys {
            assert!(cache.get_leg(&key).is_some());
        }
    }

    #[test]
    fn stats_counters_track_hits_misses_evictions_and_compactions() {
        let unit = entry_bytes_probe();
        let k = |n: &str| test_route_key(n, 0);

        // Disabled cache still counts route and leg misses.
        let disabled = RouteCache::new(0);
        let leg_key = test_leg_key();
        let leg_service_key = LegServiceKey {
            namespace: Arc::new(LegCacheNamespace::new(
                "trekking",
                &HashMap::new(),
                ProfileSourceVersion::Memory(1),
                7,
            )),
            leg: leg_key.clone(),
        };
        assert!(disabled.get_route(&k("miss0")).is_none());
        assert!(disabled.get_leg(&leg_service_key).is_none());
        let ds = disabled.stats();
        assert_eq!(ds.route_misses, 1);
        assert_eq!(ds.route_hits, 0);
        assert_eq!(ds.leg_misses, 1);
        assert_eq!(ds.leg_hits, 0);
        assert_eq!(ds.evictions, 0);
        assert_eq!(ds.compactions, 0);

        // Budget of 4 entries: insert 4, overwrite 1 (not an eviction), hit/miss, then evict 2.
        let cache = RouteCache::new(unit * 4);
        for name in ["key00", "key01", "key02", "key03"] {
            cache.insert_route(k(name), Arc::new(test_route(track_with_nodes(4))));
        }
        cache.insert_route(k("key00"), Arc::new(test_route(track_with_nodes(4))));
        assert_eq!(cache.stats().evictions, 0);

        assert!(cache.get_route(&k("key00")).is_some());
        assert!(cache.get_route(&k("nope0")).is_none());
        assert_eq!(cache.stats().route_hits, 1);
        assert_eq!(cache.stats().route_misses, 1);

        // Inserting key04 and key05 forces one eviction each.
        cache.insert_route(k("key04"), Arc::new(test_route(track_with_nodes(4))));
        cache.insert_route(k("key05"), Arc::new(test_route(track_with_nodes(4))));
        assert_eq!(cache.stats().evictions, 2);

        // Repeatedly reading a single live entry grows stale generations past 4 * live + 64 and
        // triggers order compaction.
        for _ in 0..90 {
            assert!(cache.get_route(&k("key05")).is_some());
        }
        let s = cache.stats();
        assert_eq!(s.route_hits, 91);
        assert_eq!(s.route_misses, 1);
        assert!(s.compactions >= 1, "expected compaction, got {s:?}");

        // Leg hit/miss counters on an enabled cache.
        let leg_cache = RouteCache::new(unit * 12);
        assert!(leg_cache.get_leg(&leg_service_key).is_none());
        leg_cache.insert_leg(leg_service_key.clone(), Arc::new(track_with_nodes(4)));
        assert!(leg_cache.get_leg(&leg_service_key).is_some());
        assert!(leg_cache.get_leg(&leg_service_key).is_some());
        let ls = leg_cache.stats();
        assert_eq!(ls.leg_misses, 1);
        assert_eq!(ls.leg_hits, 2);
        assert_eq!(ls.leg_entries, 1);
    }
}
