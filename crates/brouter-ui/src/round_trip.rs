//! Finds a round trip of a wanted length. The engine only takes a radius, and the length for a
//! given radius depends on the roads, so one corrected second run may be needed.

use std::f64::consts::PI;
use std::future::Future;

/// Compass directions in the order of a compass, with degrees clockwise from north.
pub const DIRECTIONS: [(&str, u16); 8] = [
    ("North", 0),
    ("North-east", 45),
    ("East", 90),
    ("South-east", 135),
    ("South", 180),
    ("South-west", 225),
    ("West", 270),
    ("North-west", 315),
];

pub const LENGTH_KM: (f64, f64) = (2.0, 300.0);
const RADIUS_KM: (f64, f64) = (0.1, 100.0);
/// Roads are this much longer than straight lines between the points of the loop: the value
/// that needed the fewest second runs for 128 loops of 20 to 120 km.
const DETOUR: f64 = 1.40;

/// Reads a typed length that is possible. Comma and point both work as the decimal mark.
pub fn parse_km(typed: &str) -> Option<f64> {
    let km = typed.trim().replace(',', ".").parse().ok()?;
    (LENGTH_KM.0..=LENGTH_KM.1).contains(&km).then_some(km)
}

pub fn length_error() -> String {
    format!("The length can be {} to {} km.", LENGTH_KM.0, LENGTH_KM.1)
}

pub fn first_radius_km(wanted_km: f64, points: usize) -> f64 {
    let n = points as f64;
    let straight_per_radius = 2.0 * n * (PI / n).sin();
    (wanted_km / (DETOUR * straight_per_radius)).clamp(RADIUS_KM.0, RADIUS_KM.1)
}

/// The radius for a second run, or `None` when the first loop is close enough.
pub fn second_radius_km(radius_km: f64, wanted_km: f64, actual_km: f64) -> Option<f64> {
    if actual_km <= 0.0 || (actual_km - wanted_km).abs() <= (0.12 * wanted_km).max(1.0) {
        return None;
    }
    let factor = (wanted_km / actual_km).clamp(0.5, 1.8);
    let second = (radius_km * factor).clamp(RADIUS_KM.0, RADIUS_KM.1);
    (second != radius_km).then_some(second)
}

/// Tells the user when even the closest loop is far from the wanted length.
pub fn length_note(wanted_km: f64, actual_km: f64) -> Option<String> {
    // 1 km is fine on a short loop, as for the second run.
    ((actual_km - wanted_km).abs() > (0.2 * wanted_km).max(1.0))
        .then(|| format!("Closest loop found: {actual_km:.0} km"))
}

/// Runs `calculate` for one radius, or two, and returns the loop closest to `wanted_km`.
/// `calculate` returns `None` when it was cancelled.
pub async fn find_loop<T, F>(
    wanted_km: f64,
    points: usize,
    length_km: impl Fn(&T) -> f64,
    calculate: impl Fn(f64) -> F,
) -> Option<Result<T, String>>
where
    F: Future<Output = Option<Result<T, String>>>,
{
    let radius = first_radius_km(wanted_km, points);
    let first = match calculate(radius).await? {
        Ok(first) => first,
        Err(e) => return Some(Err(e)),
    };
    let Some(second_radius) = second_radius_km(radius, wanted_km, length_km(&first)) else {
        return Some(Ok(first));
    };
    let off = |found: &T| (length_km(found) - wanted_km).abs();
    Some(Ok(match calculate(second_radius).await? {
        Ok(second) if off(&second) < off(&first) => second,
        _ => first,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::task::{Context, Poll, Waker};

    #[test]
    fn reads_both_decimal_marks_and_rejects_the_rest() {
        assert_eq!(parse_km("25,5"), Some(25.5));
        assert_eq!(parse_km(" 25.5 "), Some(25.5));
        for typed in ["", "abc", "1.000,5", "1.9", "301", "inf", "NaN"] {
            assert_eq!(parse_km(typed), None, "{typed}");
        }
    }

    /// Feeds the search with one reply per run. Returns the radii it asked for and its result.
    fn search(
        wanted: f64,
        replies: &[Option<Result<f64, String>>],
    ) -> (Vec<f64>, Option<Result<f64, String>>) {
        let radii = RefCell::new(Vec::new());
        let result = {
            let future = find_loop(
                wanted,
                5,
                |km: &f64| *km,
                |radius| {
                    radii.borrow_mut().push(radius);
                    std::future::ready(replies[radii.borrow().len() - 1].clone())
                },
            );
            match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(result) => result,
                Poll::Pending => unreachable!("replies are ready"),
            }
        };
        (radii.into_inner(), result)
    }

    #[test]
    fn first_radius_follows_length_and_number_of_points() {
        assert!((first_radius_km(40.0, 5) - 4.861).abs() < 0.001);
        assert!((first_radius_km(80.0, 5) / first_radius_km(40.0, 5) - 2.0).abs() < 1e-9);
        // A triangle is shorter than a polygon with 12 corners on the same circle.
        assert!(first_radius_km(40.0, 3) > first_radius_km(40.0, 12));
        assert_eq!(first_radius_km(0.1, 5), 0.1);
        assert_eq!(first_radius_km(5000.0, 5), 100.0);
    }

    #[test]
    fn second_radius_is_only_needed_outside_the_tolerance() {
        assert_eq!(second_radius_km(5.0, 40.0, 44.8), None);
        assert_eq!(second_radius_km(0.5, 3.0, 4.0), None); // 1 km is fine on a short loop
        assert_eq!(second_radius_km(5.0, 40.0, 50.0), Some(4.0));
        assert_eq!(second_radius_km(5.0, 40.0, 200.0), Some(2.5));
        assert_eq!(second_radius_km(5.0, 40.0, 10.0), Some(9.0));
        assert_eq!(second_radius_km(5.0, 40.0, 0.0), None);
        assert_eq!(second_radius_km(0.1, 2.0, 4.0), None); // already the smallest radius
    }

    #[test]
    fn note_appears_only_when_the_loop_is_far_off() {
        assert_eq!(length_note(40.0, 48.0), None);
        assert_eq!(length_note(40.0, 32.0), None);
        assert_eq!(length_note(2.0, 2.45), None);
        assert_eq!(
            length_note(40.0, 51.7).as_deref(),
            Some("Closest loop found: 52 km")
        );
    }

    #[test]
    fn search_runs_once_or_twice_and_keeps_the_closer_loop() {
        let (radii, result) = search(40.0, &[Some(Ok(42.0))]);
        assert_eq!((radii.len(), result), (1, Some(Ok(42.0))));

        let (radii, result) = search(40.0, &[Some(Ok(50.0)), Some(Ok(41.0))]);
        assert!((radii[1] / radii[0] - 0.8).abs() < 1e-9);
        assert_eq!(result, Some(Ok(41.0)));

        let (radii, result) = search(40.0, &[Some(Ok(50.0)), Some(Ok(20.0))]);
        assert_eq!((radii.len(), result), (2, Some(Ok(50.0))));
    }

    #[test]
    fn search_survives_a_failed_second_run_and_stops_when_cancelled() {
        let failed = || Some(Err("no track found".to_owned()));
        assert_eq!(
            search(40.0, &[failed()]),
            (search(40.0, &[None]).0, failed())
        );
        assert_eq!(search(40.0, &[Some(Ok(50.0)), failed()]).1, Some(Ok(50.0)));
        assert_eq!(search(40.0, &[Some(Ok(50.0)), None]).1, None);
    }
}
