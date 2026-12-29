//! Shared benchmark statistics, parity helpers, and deterministic sampling utilities.
//!
//! This module intentionally has zero external dependencies beyond `serde` so it can be
//! reused by both the native `route_suite` benchmark runner and integration tests.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Computes the standard FIPS 180-4 SHA-256 digest of `bytes` and returns lowercase hex.
///
/// Implemented directly with zero `unsafe` code and no external hashing dependency.
pub fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ];
    const H0: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let mut state = H0;
    let bit_len = (bytes.len() as u64).wrapping_mul(8);

    // Message schedule with FIPS 180-4 padding: 0x80, zeros, 64-bit big-endian length.
    let mut padded = Vec::with_capacity((bytes.len() + 72) & !63);
    padded.extend_from_slice(bytes);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_slice().as_chunks::<64>().0 {
        for (i, word) in chunk.as_slice().as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in state {
        for byte in word.to_be_bytes() {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Returns a deterministic permutation of `0..keys.len()` ordered by
/// `SHA-256("{seed:016x}:{idx:08x}:{key}")`.
///
/// Identical `(keys, seed)` inputs always produce the same ordering, and ties are broken by
/// original index so duplicate keys remain stable.
pub fn sha256_keyed_shuffle<K: AsRef<str>>(keys: &[K], seed: u64) -> Vec<usize> {
    let mut scored: Vec<(String, usize)> = keys
        .iter()
        .enumerate()
        .map(|(idx, key)| {
            let mut input = String::with_capacity(26 + key.as_ref().len());
            let _ = write!(&mut input, "{seed:016x}:{idx:08x}:{}", key.as_ref());
            (sha256_hex(input.as_bytes()), idx)
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

/// Computes a quantile of an ascending-sorted slice using R-7 linear interpolation.
///
/// `p` is clamped to `[0.0, 1.0]`; empty slices return `0.0`.
pub fn quantile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = if p.is_nan() { 0.0 } else { p.clamp(0.0, 1.0) };
    let h = (sorted.len() - 1) as f64 * p;
    let lo = h.floor() as usize;
    let hi = h.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = h - lo as f64;
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

/// Latency, tail, dispersion, and distance statistics for a group of route results.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LatencyStats {
    /// Number of sampled executions.
    pub count: usize,
    /// Number of passing executions.
    pub pass: usize,
    /// Number of failing executions.
    pub fail: usize,
    /// Sum of all latencies in milliseconds.
    pub total_ms: f64,
    /// Minimum latency in milliseconds.
    pub min_ms: f64,
    /// Arithmetic mean latency in milliseconds.
    pub mean_ms: f64,
    /// Median (p50) latency in milliseconds.
    pub median_ms: f64,
    /// Alias for median latency in milliseconds.
    pub p50_ms: f64,
    /// 25th percentile latency in milliseconds.
    pub q25_ms: f64,
    /// 75th percentile latency in milliseconds.
    pub q75_ms: f64,
    /// Interquartile range (`q75 - q25`) in milliseconds.
    pub iqr_ms: f64,
    /// Median absolute deviation from the median in milliseconds.
    pub mad_ms: f64,
    /// Population standard deviation in milliseconds.
    pub stddev_ms: f64,
    /// Coefficient of variation (`stddev / mean`), zero when mean is zero.
    pub cv: f64,
    /// 90th percentile latency in milliseconds.
    pub p90_ms: f64,
    /// 95th percentile latency in milliseconds.
    pub p95_ms: f64,
    /// 99th percentile latency in milliseconds.
    pub p99_ms: f64,
    /// Maximum latency in milliseconds.
    pub max_ms: f64,
    /// Sum of routed distances in meters.
    pub total_distance_m: f64,
}

impl LatencyStats {
    /// Computes full distribution statistics from raw latency samples in milliseconds.
    pub fn from_samples(
        samples: &[f64],
        pass: usize,
        fail: usize,
        total_distance_m: f64,
    ) -> Self {
        let count = samples.len();
        if count == 0 {
            return Self {
                count,
                pass,
                fail,
                total_distance_m,
                ..Self::default()
            };
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let total_ms: f64 = sorted.iter().sum();
        let mean_ms = total_ms / count as f64;
        let median_ms = quantile(&sorted, 0.5);
        let q25_ms = quantile(&sorted, 0.25);
        let q75_ms = quantile(&sorted, 0.75);
        let mad_ms = {
            let mut deviations: Vec<f64> = sorted.iter().map(|v| (v - median_ms).abs()).collect();
            deviations.sort_by(|a, b| a.total_cmp(b));
            quantile(&deviations, 0.5)
        };
        let variance = sorted
            .iter()
            .map(|v| {
                let d = v - mean_ms;
                d * d
            })
            .sum::<f64>()
            / count as f64;
        let stddev_ms = variance.sqrt();
        let cv = if mean_ms.abs() > 1e-12 {
            stddev_ms / mean_ms
        } else {
            0.0
        };
        Self {
            count,
            pass,
            fail,
            total_ms,
            min_ms: sorted[0],
            mean_ms,
            median_ms,
            p50_ms: median_ms,
            q25_ms,
            q75_ms,
            iqr_ms: q75_ms - q25_ms,
            mad_ms,
            stddev_ms,
            cv,
            p90_ms: quantile(&sorted, 0.9),
            p95_ms: quantile(&sorted, 0.95),
            p99_ms: quantile(&sorted, 0.99),
            max_ms: sorted[count - 1],
            total_distance_m,
        }
    }
}

/// Classification of a paired latency comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Significance {
    /// Candidate is significantly faster than baseline.
    SignificantSpeedup,
    /// Candidate is significantly slower than baseline.
    SignificantRegression,
    /// Delta is within the configured noise band or confidence interval straddles zero.
    WithinNoise,
    /// Not enough paired samples to run a bootstrap comparison.
    InsufficientData,
}

impl Significance {
    /// Returns a compact uppercase badge suitable for console and Markdown reports.
    pub fn badge(self) -> &'static str {
        match self {
            Self::SignificantSpeedup => "SPEEDUP",
            Self::SignificantRegression => "REGRESSION",
            Self::WithinNoise => "NOISE",
            Self::InsufficientData => "INSUFFICIENT",
        }
    }

    /// Returns a human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::SignificantSpeedup => "Significant speedup",
            Self::SignificantRegression => "Significant regression",
            Self::WithinNoise => "Within noise",
            Self::InsufficientData => "Insufficient data",
        }
    }
}

impl std::fmt::Display for Significance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Result of a deterministic paired bootstrap comparison of `(baseline, candidate)` pairs.
///
/// Positive `delta_pct` means the candidate is slower (latency regression).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedBootstrapResult {
    /// Number of paired route observations.
    pub n_pairs: usize,
    /// Median baseline latency in milliseconds.
    pub baseline_median_ms: f64,
    /// Median candidate latency in milliseconds.
    pub candidate_median_ms: f64,
    /// Candidate minus baseline median latency in milliseconds.
    pub delta_ms: f64,
    /// Relative latency delta in percent.
    pub delta_pct: f64,
    /// Lower bound of the bootstrap 95% confidence interval in percent.
    pub ci_low_pct: f64,
    /// Upper bound of the bootstrap 95% confidence interval in percent.
    pub ci_high_pct: f64,
    /// Two-sided bootstrap p-value.
    pub p_value: f64,
    /// Significance classification.
    pub significance: Significance,
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Runs a deterministic paired bootstrap confidence interval for `(baseline_ms, candidate_ms)`
/// pairs.
///
/// `threshold_pct` is the minimum absolute relative delta required to classify a result as a
/// significant speedup or regression (in addition to the 95% CI excluding zero and `p < 0.05`).
pub fn paired_bootstrap_ci(
    pairs: &[(f64, f64)],
    n_resamples: usize,
    seed: u64,
    threshold_pct: f64,
) -> PairedBootstrapResult {
    let n_pairs = pairs.len();
    if n_pairs == 0 {
        return PairedBootstrapResult {
            n_pairs: 0,
            baseline_median_ms: 0.0,
            candidate_median_ms: 0.0,
            delta_ms: 0.0,
            delta_pct: 0.0,
            ci_low_pct: 0.0,
            ci_high_pct: 0.0,
            p_value: 1.0,
            significance: Significance::InsufficientData,
        };
    }

    let mut base: Vec<f64> = pairs.iter().map(|p| p.0).collect();
    let mut cand: Vec<f64> = pairs.iter().map(|p| p.1).collect();
    base.sort_by(|a, b| a.total_cmp(b));
    cand.sort_by(|a, b| a.total_cmp(b));
    let baseline_median_ms = quantile(&base, 0.5);
    let candidate_median_ms = quantile(&cand, 0.5);
    let delta_ms = candidate_median_ms - baseline_median_ms;
    let delta_pct = if baseline_median_ms.abs() > 1e-12 {
        delta_ms / baseline_median_ms * 100.0
    } else {
        0.0
    };

    if n_pairs < 2 || n_resamples == 0 {
        return PairedBootstrapResult {
            n_pairs,
            baseline_median_ms,
            candidate_median_ms,
            delta_ms,
            delta_pct,
            ci_low_pct: 0.0,
            ci_high_pct: 0.0,
            p_value: 1.0,
            significance: Significance::InsufficientData,
        };
    }

    let mut rng = SplitMix64::new(seed ^ 0xa076_1d64_78bd_642f);
    let mut boot = Vec::with_capacity(n_resamples);
    let mut sample_base = Vec::with_capacity(n_pairs);
    let mut sample_cand = Vec::with_capacity(n_pairs);
    for _ in 0..n_resamples {
        sample_base.clear();
        sample_cand.clear();
        for _ in 0..n_pairs {
            let idx = (rng.next_u64() % n_pairs as u64) as usize;
            sample_base.push(pairs[idx].0);
            sample_cand.push(pairs[idx].1);
        }
        sample_base.sort_by(|a, b| a.total_cmp(b));
        sample_cand.sort_by(|a, b| a.total_cmp(b));
        let bm = quantile(&sample_base, 0.5);
        let cm = quantile(&sample_cand, 0.5);
        let rel = if bm.abs() > 1e-12 {
            (cm - bm) / bm * 100.0
        } else {
            0.0
        };
        boot.push(rel);
    }
    boot.sort_by(|a, b| a.total_cmp(b));
    let ci_low_pct = quantile(&boot, 0.025);
    let ci_high_pct = quantile(&boot, 0.975);
    let le_zero = boot.iter().filter(|&&d| d <= 0.0).count();
    let ge_zero = boot.iter().filter(|&&d| d >= 0.0).count();
    let tail = le_zero.min(ge_zero) as f64;
    let p_value = (2.0 * (tail + 1.0) / (n_resamples as f64 + 1.0)).min(1.0);

    let threshold = threshold_pct.abs();
    let significance = if delta_pct <= -threshold && ci_high_pct < 0.0 && p_value < 0.05 {
        Significance::SignificantSpeedup
    } else if delta_pct >= threshold && ci_low_pct > 0.0 && p_value < 0.05 {
        Significance::SignificantRegression
    } else {
        Significance::WithinNoise
    };

    PairedBootstrapResult {
        n_pairs,
        baseline_median_ms,
        candidate_median_ms,
        delta_ms,
        delta_pct,
        ci_low_pct,
        ci_high_pct,
        p_value,
        significance,
    }
}

/// Selects `n` deterministic, balanced indices across `(category, profile)` strata.
///
/// Every non-empty stratum receives at least one sample when `n` covers all strata; remaining
/// quota is distributed proportionally to stratum capacity using Hamilton largest-remainder.
/// The returned indices are unique and sorted ascending. If `n >= strata.len()`, all indices
/// are returned.
pub fn stratified_indices(strata: &[(String, String)], n: usize, seed: u64) -> Vec<usize> {
    let total = strata.len();
    if total == 0 || n == 0 {
        return Vec::new();
    }
    if n >= total {
        return (0..total).collect();
    }

    let mut groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (idx, stratum) in strata.iter().enumerate() {
        groups.entry(stratum.clone()).or_default().push(idx);
    }
    let keys: Vec<(String, String)> = groups.keys().cloned().collect();
    let k = keys.len();
    let mut quotas: BTreeMap<(String, String), usize> = BTreeMap::new();

    if n >= k {
        for key in &keys {
            quotas.insert(key.clone(), 1);
        }
        let remaining = n - k;
        let capacities: Vec<usize> = keys.iter().map(|key| groups[key].len() - 1).collect();
        let cap_total: usize = capacities.iter().sum();
        if remaining > 0 && cap_total > 0 {
            let mut alloc: Vec<usize> = capacities
                .iter()
                .map(|&cap| remaining * cap / cap_total)
                .collect();
            let mut fractions: Vec<(f64, usize)> = keys
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let ideal = remaining as f64 * capacities[i] as f64 / cap_total as f64;
                    (ideal - alloc[i] as f64, i)
                })
                .collect();
            fractions.sort_by(|a, b| {
                b.0.total_cmp(&a.0)
                    .then_with(|| keys[a.1].cmp(&keys[b.1]))
            });
            let mut leftover = remaining - alloc.iter().sum::<usize>();
            let mut cursor = 0usize;
            while leftover > 0 {
                let i = fractions[cursor % fractions.len()].1;
                if alloc[i] < capacities[i] {
                    alloc[i] += 1;
                    leftover -= 1;
                }
                cursor += 1;
                if cursor > fractions.len() * 2 {
                    for (i, slot) in alloc.iter_mut().enumerate() {
                        while leftover > 0 && *slot < capacities[i] {
                            *slot += 1;
                            leftover -= 1;
                        }
                    }
                }
            }
            for (i, key) in keys.iter().enumerate() {
                *quotas.get_mut(key).expect("quota present") += alloc[i];
            }
        }
    } else {
        let mut ranked: Vec<(usize, &(String, String))> = keys
            .iter()
            .map(|key| (groups[key].len(), key))
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        for (_, key) in ranked.into_iter().take(n) {
            quotas.insert(key.clone(), 1);
        }
    }

    let mut selected = Vec::with_capacity(n);
    for (key, indices) in &groups {
        let quota = quotas.get(key).copied().unwrap_or(0);
        if quota == 0 {
            continue;
        }
        let stratified_keys: Vec<String> = indices
            .iter()
            .map(|&idx| format!("{}/{}#{idx}", key.0, key.1))
            .collect();
        let order = sha256_keyed_shuffle(&stratified_keys, seed);
        for offset in order.into_iter().take(quota) {
            selected.push(indices[offset]);
        }
    }
    selected.sort_unstable();
    selected
}

/// Snapshot of process memory usage in MiB during a benchmark run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemorySnapshot {
    /// Resident set size before warmup/measurement in MiB.
    pub idle_mb: f64,
    /// Resident set size after warmup in MiB.
    pub warm_mb: f64,
    /// Median RSS observed while the benchmark was running in MiB.
    pub steady_median_mb: f64,
    /// Peak RSS observed by the sampler in MiB.
    pub peak_mb: f64,
    /// Kernel-reported peak resident set size (`VmHWM`) in MiB.
    pub hwm_mb: f64,
}

/// Reads `(VmRSS, VmHWM)` in MiB from `/proc/self/status` on Linux; returns `None` elsewhere.
pub fn read_proc_memory_mb() -> Option<(f64, f64)> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/status").ok()?;
        let mut rss = None;
        let mut hwm = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                {
                    rss = Some(kb / 1024.0);
                }
            } else if let Some(rest) = line.strip_prefix("VmHWM:")
                && let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
            {
                hwm = Some(kb / 1024.0);
            }
        }
        let rss = rss?;
        Some((rss, hwm.unwrap_or(rss)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Lightweight background RSS sampler polling `/proc/self/status` every 50 ms on Linux.
///
/// Off Linux this becomes a no-op and [`RssSampler::finish`] returns `None`.
#[derive(Debug)]
pub struct RssSampler {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Vec<(f64, f64)>>>,
}

impl RssSampler {
    /// Starts a sampler polling every 50 ms.
    pub fn start() -> Self {
        Self::start_with_interval(Duration::from_millis(50))
    }

    /// Starts a sampler polling at a custom interval (clamped to at least 1 ms).
    pub fn start_with_interval(interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        {
            let stop_thread = Arc::clone(&stop);
            let interval = interval.max(Duration::from_millis(1));
            let handle = std::thread::Builder::new()
                .name("brouter-rss-sampler".to_owned())
                .spawn(move || {
                    let mut samples = Vec::new();
                    while !stop_thread.load(Ordering::Relaxed) {
                        if let Some((rss, hwm)) = read_proc_memory_mb() {
                            samples.push((rss, hwm));
                        }
                        std::thread::sleep(interval);
                    }
                    samples
                })
                .ok();
            Self { stop, handle }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = interval;
            Self { stop, handle: None }
        }
    }

    /// Stops sampling and returns a [`MemorySnapshot`] combining caller-supplied `idle_mb` and
    /// `warm_mb` with collected steady/peak/HWM observations.
    pub fn finish(mut self, idle_mb: f64, warm_mb: f64) -> Option<MemorySnapshot> {
        self.stop.store(true, Ordering::Relaxed);
        let handle = self.handle.take()?;
        let mut raw_samples = handle.join().unwrap_or_default();
        if raw_samples.is_empty()
            && let Some(pair) = read_proc_memory_mb()
        {
            raw_samples.push(pair);
        }
        if raw_samples.is_empty() {
            return None;
        }
        let mut rss_samples: Vec<f64> = raw_samples.iter().map(|(rss, _)| *rss).collect();
        let mut hwm_mb = raw_samples
            .iter()
            .map(|(_, hwm)| *hwm)
            .fold(0.0_f64, f64::max);
        rss_samples.sort_by(|a, b| a.total_cmp(b));
        let steady_median_mb = quantile(&rss_samples, 0.5);
        let peak_mb = rss_samples.last().copied().unwrap_or(steady_median_mb);
        if let Some((_, hwm)) = read_proc_memory_mb() {
            hwm_mb = hwm_mb.max(hwm);
        }
        if hwm_mb <= 0.0 {
            hwm_mb = peak_mb;
        }
        Some(MemorySnapshot {
            idle_mb,
            warm_mb,
            steady_median_mb,
            peak_mb,
            hwm_mb,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(b"hello world"),
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn quantile_uses_r7_linear_interpolation() {
        let data = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(quantile(&data, 0.0), 1.0);
        assert_eq!(quantile(&data, 0.25), 1.75);
        assert_eq!(quantile(&data, 0.5), 2.5);
        assert_eq!(quantile(&data, 0.75), 3.25);
        assert_eq!(quantile(&data, 1.0), 4.0);
        assert_eq!(quantile(&[], 0.5), 0.0);
        assert_eq!(quantile(&[7.0], 0.5), 7.0);
    }

    #[test]
    fn latency_stats_compute_dispersion_metrics() {
        let stats = LatencyStats::from_samples(&[5.0, 1.0, 3.0, 2.0, 4.0], 5, 0, 1234.0);
        assert_eq!(stats.count, 5);
        assert_eq!(stats.pass, 5);
        assert_eq!(stats.fail, 0);
        assert_eq!(stats.total_ms, 15.0);
        assert_eq!(stats.mean_ms, 3.0);
        assert_eq!(stats.median_ms, 3.0);
        assert_eq!(stats.p50_ms, 3.0);
        assert_eq!(stats.q25_ms, 2.0);
        assert_eq!(stats.q75_ms, 4.0);
        assert_eq!(stats.iqr_ms, 2.0);
        assert_eq!(stats.mad_ms, 1.0);
        assert!((stats.stddev_ms - 2.0_f64.sqrt()).abs() < 1e-12);
        assert!((stats.cv - 2.0_f64.sqrt() / 3.0).abs() < 1e-12);
        assert_eq!(stats.min_ms, 1.0);
        assert_eq!(stats.max_ms, 5.0);
        assert_eq!(stats.total_distance_m, 1234.0);
    }

    #[test]
    fn paired_bootstrap_detects_speedup_regression_noise_and_insufficient() {
        let speedup: Vec<(f64, f64)> = (0..24)
            .map(|i| (100.0 + f64::from(i % 5), 80.0 + f64::from(i % 5)))
            .collect();
        let res = paired_bootstrap_ci(&speedup, 1000, 7, 5.0);
        assert_eq!(res.significance, Significance::SignificantSpeedup);
        assert!(res.delta_pct < -15.0);
        assert!(res.ci_high_pct < 0.0);
        assert!(res.p_value < 0.05);
        assert_eq!(res, paired_bootstrap_ci(&speedup, 1000, 7, 5.0));

        let regression: Vec<(f64, f64)> = (0..24)
            .map(|i| (100.0 + f64::from(i % 5), 126.0 + f64::from(i % 5)))
            .collect();
        let reg = paired_bootstrap_ci(&regression, 1000, 7, 5.0);
        assert_eq!(reg.significance, Significance::SignificantRegression);
        assert!(reg.delta_pct > 20.0);
        assert!(reg.ci_low_pct > 0.0);

        let noise: Vec<(f64, f64)> = (0..24)
            .map(|i| {
                let base = 100.0 + f64::from(i % 5);
                (base, base * (1.0 + f64::from(i % 3 - 1) * 0.005))
            })
            .collect();
        let noise_res = paired_bootstrap_ci(&noise, 1000, 7, 5.0);
        assert_eq!(noise_res.significance, Significance::WithinNoise);

        let one = paired_bootstrap_ci(&[(100.0, 80.0)], 1000, 7, 5.0);
        assert_eq!(one.significance, Significance::InsufficientData);
        let none = paired_bootstrap_ci(&[], 1000, 7, 5.0);
        assert_eq!(none.significance, Significance::InsufficientData);
        assert_eq!(none.n_pairs, 0);
    }

    #[test]
    fn keyed_shuffle_is_deterministic_and_valid_permutation() {
        let keys = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let order = sha256_keyed_shuffle(&keys, 42);
        assert_eq!(order, sha256_keyed_shuffle(&keys, 42));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..keys.len()).collect::<Vec<_>>());
        let different_seed = sha256_keyed_shuffle(&keys, 43);
        assert_eq!(different_seed.len(), keys.len());
        assert_ne!(order, different_seed);
    }

    #[test]
    fn stratified_indices_balanced_and_reproducible() {
        let mut strata = Vec::new();
        for category in ["micro", "short", "medium"] {
            for profile in ["trekking", "fastbike"] {
                let repeat = if category == "micro" { 20 } else { 10 };
                for _ in 0..repeat {
                    strata.push((category.to_owned(), profile.to_owned()));
                }
            }
        }
        let selected = stratified_indices(&strata, 18, 99);
        assert_eq!(selected.len(), 18);
        assert_eq!(selected, stratified_indices(&strata, 18, 99));
        let unique: std::collections::BTreeSet<_> = selected.iter().copied().collect();
        assert_eq!(unique.len(), 18);

        let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        for &idx in &selected {
            *counts.entry(strata[idx].clone()).or_default() += 1;
        }
        assert_eq!(counts.len(), 6, "every stratum must be covered");
        let min = *counts.values().min().unwrap();
        let max = *counts.values().max().unwrap();
        assert!(min >= 1);
        assert!(max - min <= 2, "unbalanced allocation: {counts:?}");

        let all = stratified_indices(&strata, strata.len() + 5, 99);
        assert_eq!(all, (0..strata.len()).collect::<Vec<_>>());
        assert!(stratified_indices(&strata, 0, 99).is_empty());

        let fewer = stratified_indices(&strata, 3, 99);
        assert_eq!(fewer.len(), 3);
        let fewer_strata: std::collections::BTreeSet<_> =
            fewer.iter().map(|&i| strata[i].clone()).collect();
        assert_eq!(fewer_strata.len(), 3, "n < strata selects distinct strata");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rss_sampler_reports_memory_snapshot() {
        let sampler = RssSampler::start_with_interval(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(25));
        let snap = sampler.finish(1.0, 2.0).expect("linux snapshot");
        assert_eq!(snap.idle_mb, 1.0);
        assert_eq!(snap.warm_mb, 2.0);
        assert!(snap.steady_median_mb > 0.0);
        assert!(snap.peak_mb >= snap.steady_median_mb);
        assert!(snap.hwm_mb > 0.0);
    }
}
