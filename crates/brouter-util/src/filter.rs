//! Edge-reduced median filter and byte-slice interner.

use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Result, UtilError};

/// Median filter with additional edge reduction (port of `ReducedMedianFilter`).
#[derive(Debug, Clone)]
pub struct ReducedMedianFilter {
    weights: Vec<f64>,
    values: Vec<i32>,
}

impl ReducedMedianFilter {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            weights: Vec::with_capacity(cap),
            values: Vec::with_capacity(cap),
        }
    }

    pub fn reset(&mut self) {
        self.weights.clear();
        self.values.clear();
    }

    pub fn add_sample(&mut self, weight: f64, value: i32) {
        if weight.is_nan() || weight <= 0.0 {
            return;
        }
        for (i, &v) in self.values.iter().enumerate() {
            if v == value {
                self.weights[i] += weight;
                return;
            }
        }
        self.weights.push(weight);
        self.values.push(value);
    }

    pub fn calc_edge_reduced_median(&mut self, fraction: f64) -> Result<f64> {
        let trim = (1.0 - fraction) / 2.0;
        self.remove_edge_weight(trim, true)?;
        self.remove_edge_weight(trim, false)?;

        let mut total_weight = 0.0;
        let mut total_value = 0.0;
        for (&w, &v) in self.weights.iter().zip(self.values.iter()) {
            total_weight += w;
            total_value += w * f64::from(v);
        }
        Ok(total_value / total_weight)
    }

    fn remove_edge_weight(&mut self, mut excess_weight: f64, high: bool) -> Result<()> {
        while excess_weight > 0.0 {
            let mut total_weight = 0.0;
            let mut minmax = 0i32;
            for (&w, &v) in self.weights.iter().zip(self.values.iter()) {
                if w > 0.0 {
                    if total_weight == 0.0 || (if high { v > minmax } else { v < minmax }) {
                        minmax = v;
                    }
                    total_weight += w;
                }
            }
            if total_weight < excess_weight {
                return Err(UtilError::InsufficientFilterWeight {
                    requested: excess_weight,
                    available: total_weight,
                });
            }
            for (w, &v) in self.weights.iter_mut().zip(self.values.iter()) {
                if v == minmax && *w > 0.0 {
                    if excess_weight > *w {
                        excess_weight -= *w;
                        *w = 0.0;
                    } else {
                        *w -= excess_weight;
                        excess_weight = 0.0;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Interning deduplicator for immutable byte slices (port of `ByteArrayUnifier`).
#[derive(Debug, Default)]
pub struct ByteArrayUnifier {
    interned: HashSet<Arc<[u8]>>,
}

impl ByteArrayUnifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unify(&mut self, data: &[u8]) -> Arc<[u8]> {
        if let Some(existing) = self.interned.get(data) {
            return Arc::clone(existing);
        }
        let arc: Arc<[u8]> = Arc::from(data);
        self.interned.insert(Arc::clone(&arc));
        arc
    }

    pub fn len(&self) -> usize {
        self.interned.len()
    }

    pub fn is_empty(&self) -> bool {
        self.interned.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduced_median_matches_expected() {
        let mut f = ReducedMedianFilter::with_capacity(8);
        f.add_sample(0.2, 10);
        f.add_sample(0.2, 20);
        f.add_sample(0.2, 30);
        f.add_sample(0.2, 40);
        f.add_sample(0.2, 50);
        let res = f.calc_edge_reduced_median(0.6).unwrap();
        assert!((res - 30.0).abs() < 1e-9);
    }

    #[test]
    fn unifier_deduplicates_slices() {
        let mut u = ByteArrayUnifier::new();
        let a = u.unify(b"highway=cycleway");
        let b = u.unify(b"highway=cycleway");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(u.len(), 1);
    }
}
