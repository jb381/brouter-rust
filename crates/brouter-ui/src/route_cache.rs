//! Bounded, short-lived cache of completed server routes, keyed by the full request URL.
//!
//! A route is shared as `Arc<ComputedRoute>` with the reactive state, so a hit is cheap and
//! keeps the same geometry. Entries expire after [`TTL_MS`] because map data on the server can
//! change, and are bounded both by count and by total route points so long routes cannot grow
//! memory without limit.

use std::sync::Arc;

use crate::api::ComputedRoute;

/// Ten minutes covers undo/redo, alternative and profile switching while bounding staleness
/// after a server-side map or built-in profile update.
pub const TTL_MS: u64 = 10 * 60 * 1000;
pub const MAX_ENTRIES: usize = 32;
pub const MAX_TOTAL_POINTS: usize = 100_000;

struct Entry {
    url: String,
    route: Arc<ComputedRoute>,
    points: usize,
    stored_ms: u64,
    last_used: u64,
}

pub struct RouteCache {
    entries: Vec<Entry>,
    total_points: usize,
    use_seq: u64,
}

impl Default for RouteCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteCache {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_points: 0,
            use_seq: 0,
        }
    }

    fn remove_expired(&mut self, now_ms: u64) {
        let mut removed_points = 0;
        self.entries.retain(|entry| {
            let expired = now_ms.saturating_sub(entry.stored_ms) >= TTL_MS;
            if expired {
                removed_points += entry.points;
            }
            !expired
        });
        self.total_points = self.total_points.saturating_sub(removed_points);
    }

    pub fn get(&mut self, url: &str, now_ms: u64) -> Option<Arc<ComputedRoute>> {
        self.remove_expired(now_ms);
        let pos = self.entries.iter().position(|entry| entry.url == url)?;
        self.use_seq += 1;
        let entry = &mut self.entries[pos];
        entry.last_used = self.use_seq;
        Some(Arc::clone(&entry.route))
    }

    pub fn insert(&mut self, url: String, route: Arc<ComputedRoute>, now_ms: u64) {
        self.remove_expired(now_ms);
        let points = route.points.len();
        if let Some(pos) = self.entries.iter().position(|entry| entry.url == url) {
            let old = self.entries.remove(pos);
            self.total_points = self.total_points.saturating_sub(old.points);
        }
        if points > MAX_TOTAL_POINTS {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_ENTRIES
                || self.total_points + points > MAX_TOTAL_POINTS)
        {
            let Some((lru_pos, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
            else {
                break;
            };
            let old = self.entries.remove(lru_pos);
            self.total_points = self.total_points.saturating_sub(old.points);
        }
        self.use_seq += 1;
        self.entries.push(Entry {
            url,
            route,
            points,
            stored_ms: now_ms,
            last_used: self.use_seq,
        });
        self.total_points += points;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_points = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_points(&self) -> usize {
        self.total_points
    }
}

pub fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
}

/// Custom profiles can be replaced server-side under the same id (`POST /brouter/profile/{id}`),
/// so their URLs are never cached; a re-upload always routes with the current profile.
pub fn is_cacheable_profile(profile: &str) -> bool {
    !profile.starts_with("custom_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ComputedRoute, RoutePoint};

    fn route_with_points(count: usize, distance_m: i32) -> Arc<ComputedRoute> {
        let points = (0..count)
            .map(|i| RoutePoint {
                lon: 8.0 + i as f64 * 0.0001,
                lat: 50.0,
                ele: Some(100.0),
                cum_dist_m: i as f64,
                grade_pct: 0.0,
            })
            .collect();
        Arc::new(ComputedRoute {
            distance_m,
            filtered_ascend_m: 0,
            total_time_s: 60,
            bounds: None,
            slope_lat_lon: Vec::new(),
            slope_run_colors: Vec::new(),
            slope_run_counts: Vec::new(),
            points,
            message_rows: Vec::new(),
            highway_breakdown: Vec::new(),
            surface_breakdown: Vec::new(),
            attribute_spans: Vec::new(),
            surface_runs: crate::api::ColorRuns::default(),
            highway_runs: crate::api::ColorRuns::default(),
            climbs: Vec::new(),
        })
    }

    #[test]
    fn hit_returns_shared_route_and_unknown_url_misses() {
        let mut cache = RouteCache::new();
        let route = route_with_points(3, 100);
        cache.insert("u1".into(), Arc::clone(&route), 1_000);
        let hit = cache.get("u1", 1_001).expect("cached route");
        assert!(Arc::ptr_eq(&hit, &route));
        assert!(cache.get("u2", 1_001).is_none());
    }

    #[test]
    fn entries_are_evicted_lru_at_the_entry_bound() {
        let mut cache = RouteCache::new();
        let first = route_with_points(1, 1);
        cache.insert("u0".into(), Arc::clone(&first), 1_000);
        for i in 1..=MAX_ENTRIES {
            cache.insert(format!("u{i}"), route_with_points(1, i as i32), 1_000);
            // Touch the oldest entry so it survives this insertion.
            if i == MAX_ENTRIES - 1 {
                assert!(cache.get("u0", 1_000).is_some());
            }
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(cache.get("u0", 1_000).is_some());
        assert!(cache.get("u1", 1_000).is_none());
    }

    #[test]
    fn total_route_points_bound_evicts_oldest_and_rejects_oversized_routes() {
        let mut cache = RouteCache::new();
        let half = MAX_TOTAL_POINTS / 2;
        cache.insert("a".into(), route_with_points(half, 1), 1_000);
        cache.insert("b".into(), route_with_points(half, 2), 1_000);
        cache.insert("c".into(), route_with_points(1, 3), 1_000);
        assert_eq!(cache.total_points(), half + 1);
        assert!(cache.get("a", 1_000).is_none());
        assert!(cache.get("b", 1_000).is_some());
        assert!(cache.get("c", 1_000).is_some());

        let huge = route_with_points(MAX_TOTAL_POINTS + 1, 4);
        cache.insert("huge".into(), huge, 1_000);
        assert!(cache.get("huge", 1_000).is_none());
        assert!(cache.get("b", 1_000).is_some());
        assert!(cache.total_points() <= MAX_TOTAL_POINTS);
    }

    #[test]
    fn replacing_a_url_updates_point_accounting() {
        let mut cache = RouteCache::new();
        cache.insert("same".into(), route_with_points(10, 1), 1_000);
        cache.insert("same".into(), route_with_points(4, 2), 1_000);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_points(), 4);
        assert_eq!(cache.get("same", 1_000).unwrap().distance_m, 2);
    }

    #[test]
    fn entries_expire_after_ttl_and_clear_drops_everything() {
        let mut cache = RouteCache::new();
        cache.insert("u".into(), route_with_points(2, 1), 1_000);
        assert!(cache.get("u", 1_000 + TTL_MS - 1).is_some());
        assert!(cache.get("u", 1_000 + TTL_MS).is_none());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_points(), 0);

        cache.insert("u".into(), route_with_points(2, 1), 1_000);
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_points(), 0);
    }

    #[test]
    fn custom_profiles_are_not_cacheable() {
        assert!(is_cacheable_profile("tretvieh"));
        assert!(!is_cacheable_profile("custom_0123456789abcdef"));
    }
}
