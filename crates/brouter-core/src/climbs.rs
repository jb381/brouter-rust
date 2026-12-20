//! Classified climbs from a distance/elevation profile, in riding order.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Four,
    Three,
    Two,
    One,
    HorsCategorie,
}

impl Category {
    /// Strava's published cutoffs are strict. Score = length in metres ×
    /// average grade in percent = net rise in metres × 100. Use the latter
    /// directly so rounding the grade cannot change a boundary result.
    /// <https://support.strava.com/en-us/articles/15402015-how-does-strava-categorize-climbs>
    fn from_rise(rise_m: f64) -> Option<Self> {
        let score = rise_m * 100.0;
        if score > 80_000.0 {
            Some(Self::HorsCategorie)
        } else if score > 64_000.0 {
            Some(Self::One)
        } else if score > 32_000.0 {
            Some(Self::Two)
        } else if score > 16_000.0 {
            Some(Self::Three)
        } else if score > 8_000.0 {
            Some(Self::Four)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Climb {
    pub start_m: f64,
    pub end_m: f64,
    pub rise_m: f64,
    pub category: Category,
}

impl Climb {
    pub fn length_m(self) -> f64 {
        self.end_m - self.start_m
    }

    pub fn grade_pct(self) -> f64 {
        100.0 * self.rise_m / self.length_m()
    }
}

#[derive(Clone, Copy)]
struct Sample {
    distance: f64,
    elevation: f64,
}

impl Sample {
    // Measure progress relative to a 2% incline. A flat approach then
    // moves the foot forward and a flat summit doesn't extend the climb.
    fn progress_from(self, other: Self) -> f64 {
        self.elevation - other.elevation - 0.02 * (self.distance - other.distance)
    }
}

/// Find sustained ascents in one pass over (cumulative metres, elevation
/// metres). Missing data breaks a run. Equal distances keep the first sample.
///
/// Segment boundaries are a BRouter heuristic independent of the scoring
/// rules. Allow up to 15 m of lost progress from the best summit so a short
/// dip doesn't split a climb, but a descent or 750 m of flat road does.
pub fn detect_climbs(profile: impl IntoIterator<Item = (f64, Option<f64>)>) -> Vec<Climb> {
    let mut climbs = Vec::new();
    let mut finish = |foot: Sample, summit: Sample| {
        let rise_m = summit.elevation - foot.elevation;
        if let Some(category) = Category::from_rise(rise_m) {
            climbs.push(Climb {
                start_m: foot.distance,
                end_m: summit.distance,
                rise_m,
                category,
            });
        }
    };

    let mut run = None;
    let mut previous = None;
    for (distance, elevation) in profile {
        let Some(elevation) = elevation.filter(|e| e.is_finite() && distance.is_finite()) else {
            if let Some((foot, summit)) = run.take() {
                finish(foot, summit);
            }
            previous = None;
            continue;
        };
        if previous.is_some_and(|d| distance <= d) {
            continue;
        }
        previous = Some(distance);

        let point = Sample {
            distance,
            elevation,
        };
        let (foot, summit) = run.get_or_insert((point, point));
        if point.progress_from(*summit) <= -15.0 || point.progress_from(*foot) <= 0.0 {
            finish(*foot, *summit);
            *foot = point;
            *summit = point;
        } else if point.progress_from(*summit) > 0.0 {
            *summit = point;
        }
    }
    if let Some((foot, summit)) = run {
        finish(foot, summit);
    }
    climbs
}

#[cfg(test)]
mod tests {
    use super::*;
    use Category::*;

    #[test]
    fn exact_cutoffs_stay_in_the_lower_category() {
        let mut lower = None;
        for (rise, next) in [
            (80.0, Four),
            (160.0, Three),
            (320.0, Two),
            (640.0, One),
            (800.0, HorsCategorie),
        ] {
            assert_eq!(Category::from_rise(rise), lower);
            lower = Some(next);
            assert_eq!(Category::from_rise(rise + 0.25), lower);
        }
    }

    #[test]
    fn trims_flat_ends_and_scores_net_rise_across_a_dip() {
        let profile = [
            (0., 0.),
            (500., 0.),
            (1500., 85.),
            (1600., 75.),
            (2500., 160.),
            (3000., 160.),
        ];
        let climbs = detect_climbs(profile.map(|(d, h)| (d, Some(h))));
        assert_eq!(
            climbs,
            [Climb {
                start_m: 500.,
                end_m: 2500.,
                rise_m: 160.,
                category: Four
            }]
        );
        assert_eq!(climbs[0].grade_pct(), 8.0);
    }

    #[test]
    fn splits_at_descents_and_long_flats_and_includes_route_end() {
        let profile = [
            (0., 0.),
            (2000., 110.),
            (2500., 60.),
            (5500., 260.),
            (6500., 260.),
            (11500., 600.),
        ];
        let climbs = detect_climbs(profile.map(|(d, h)| (d, Some(h))));
        assert_eq!(
            climbs
                .iter()
                .map(|c| (c.start_m, c.end_m, c.category))
                .collect::<Vec<_>>(),
            [
                (0., 2000., Four),
                (2500., 5500., Three),
                (6500., 11500., Two)
            ]
        );
    }

    #[test]
    fn ignores_duplicates_and_never_bridges_missing_data() {
        assert!(detect_climbs([]).is_empty());
        assert!(
            detect_climbs([
                (0., Some(0.)),
                (0., Some(1000.)),
                (500., Some(50.)),
                (600., None),
                (700., Some(200.)),
                (1000., Some(180.)),
                (11000., Some(280.)),
            ])
            .is_empty()
        );
    }
}
