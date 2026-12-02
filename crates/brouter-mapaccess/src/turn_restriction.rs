//! Turn restrictions matching `btools.mapaccess.TurnRestriction`.

/// A single turn restriction attached to a via node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnRestriction {
    pub is_positive: bool,
    pub exceptions: i16,
    pub from_lon: i32,
    pub from_lat: i32,
    pub to_lon: i32,
    pub to_lat: i32,
}

impl TurnRestriction {
    #[inline]
    pub const fn except_bikes(self) -> bool {
        (self.exceptions & 1) != 0
    }

    #[inline]
    pub const fn except_motorcars(self) -> bool {
        (self.exceptions & 2) != 0
    }
}

/// Checks whether turning from `(from_lon, from_lat)` through a node to `(to_lon, to_lat)`
/// is forbidden given the node's restrictions and vehicle mode.
pub fn is_turn_forbidden(
    restrictions: &[TurnRestriction],
    from_lon: i32,
    from_lat: i32,
    to_lon: i32,
    to_lat: i32,
    bike_mode: bool,
    car_mode: bool,
) -> bool {
    let mut has_any_positive = false;
    let mut has_positive = false;
    let mut has_negative = false;

    for &tr in restrictions {
        if (tr.except_bikes() && bike_mode) || (tr.except_motorcars() && car_mode) {
            continue;
        }
        if tr.from_lon == from_lon && tr.from_lat == from_lat {
            if tr.is_positive {
                has_any_positive = true;
            }
            if tr.to_lon == to_lon && tr.to_lat == to_lat {
                if tr.is_positive {
                    has_positive = true;
                } else {
                    has_negative = true;
                }
            }
        }
    }

    !has_positive && (has_any_positive || has_negative)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_and_positive_restrictions() {
        let trs = [
            TurnRestriction {
                is_positive: false,
                exceptions: 1, // except bicycles
                from_lon: 1,
                from_lat: 2,
                to_lon: 3,
                to_lat: 4,
            },
            TurnRestriction {
                is_positive: true,
                exceptions: 0,
                from_lon: 10,
                from_lat: 20,
                to_lon: 30,
                to_lat: 40,
            },
        ];

        assert!(!is_turn_forbidden(&trs, 1, 2, 3, 4, true, false));
        assert!(is_turn_forbidden(&trs, 1, 2, 3, 4, false, true));
        // Positive "only" restriction allows (30,40) and forbids (99,99)
        assert!(!is_turn_forbidden(&trs, 10, 20, 30, 40, true, false));
        assert!(is_turn_forbidden(&trs, 10, 20, 99, 99, true, false));
    }
}
