//! Turn-by-turn voice hint generation matching `VoiceHint`, `VoiceHintList`, and `VoiceHintProcessor`.

use brouter_util::RawCoord;

use crate::config::TurnInstructionMode;
use crate::track::{MessageData, OsmTrack};

/// Turn-by-turn navigation command matching `VoiceHint` constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VoiceCmd {
    Continue = 1,
    TurnLeft = 2,
    TurnSlightlyLeft = 3,
    TurnSharplyLeft = 4,
    TurnRight = 5,
    TurnSlightlyRight = 6,
    TurnSharplyRight = 7,
    KeepLeft = 8,
    KeepRight = 9,
    UTurnLeft = 10,
    UTurnRight = 11,
    OffRoute = 12,
    RoundaboutRight = 13,
    RoundaboutLeft = 14,
    UTurn180 = 15,
    Beeline = 16,
    ExitLeft = 17,
    ExitRight = 18,
    End = 100,
}

impl VoiceCmd {
    const fn meta(self) -> (&'static str, &'static str, &'static str, i32, i32) {
        // (symbol, human_label, osmand_command, locus_action, orux_action)
        match self {
            Self::Continue => ("C", "Continue straight", "straight", 1, 1002),
            Self::TurnLeft => ("TL", "Turn left", "left", 4, 1003),
            Self::TurnSlightlyLeft => ("TSLL", "Turn slightly left", "slight_left", 3, 1004),
            Self::TurnSharplyLeft => ("TSHL", "Turn sharp left", "sharp_left", 5, 1005),
            Self::TurnRight => ("TR", "Turn right", "right", 7, 1000),
            Self::TurnSlightlyRight => ("TSLR", "Turn slightly right", "slight_right", 6, 1001),
            Self::TurnSharplyRight => ("TSHR", "Turn sharp right", "sharp_right", 8, 1006),
            Self::KeepLeft => ("KL", "Keep left", "keep_left", 9, 1004),
            Self::KeepRight => ("KR", "Keep right", "keep_right", 10, 1001),
            Self::UTurnLeft => ("TLU", "Make a U-turn", "uturn", 13, 1007),
            Self::UTurnRight => ("TRU", "Make a U-turn", "uturn", 14, 1007),
            Self::OffRoute => ("OFFR", "Off route", "offroute", 0, 1002),
            Self::RoundaboutRight => ("RNDB", "", "roundabout", 26, 1008),
            Self::RoundaboutLeft => ("RNLB", "", "roundabout", 26, 1008),
            Self::UTurn180 => ("TU", "Make a U-turn", "uturn", 12, 1007),
            Self::Beeline => ("BL", "Proceed directly (beeline)", "beeline", 1, 1002),
            Self::ExitLeft => ("EL", "Exit left", "exit_left", 15, 1004),
            Self::ExitRight => ("ER", "Exit right", "exit_right", 16, 1001),
            Self::End => ("END", "Arrive at destination", "arrive", 50, 1020),
        }
    }

    pub fn symbol(self) -> &'static str {
        self.meta().0
    }

    pub fn human_label(self, exit: i32) -> String {
        if matches!(self, Self::RoundaboutRight | Self::RoundaboutLeft) {
            format!("Take roundabout exit {}", exit.unsigned_abs())
        } else {
            self.meta().1.into()
        }
    }

    /// Maps command to JSON numeric index matching `Formatter.getJsonCommandIndex`.
    pub fn json_index(self) -> u8 {
        self as u8
    }

    pub fn osmand_command(self) -> &'static str {
        self.meta().2
    }

    pub fn locus_action(self, exit: i32) -> i32 {
        let base = self.meta().3;
        if matches!(self, Self::RoundaboutRight | Self::RoundaboutLeft) {
            base + exit.abs().clamp(1, 8)
        } else {
            base
        }
    }

    pub fn orux_action(self, exit: i32) -> i32 {
        let base = self.meta().4;
        if matches!(self, Self::RoundaboutRight | Self::RoundaboutLeft) {
            base + exit.abs().clamp(1, 8)
        } else {
            base
        }
    }
}

#[derive(Debug, Clone)]
pub struct VoiceHint {
    pub coord: RawCoord,
    pub selev: i16,
    pub cmd: VoiceCmd,
    pub old_way: Option<MessageData>,
    pub good_way: MessageData,
    pub bad_ways: Vec<MessageData>,
    pub distance_to_next: f64,
    pub index_in_track: usize,
    pub angle: f32,
    pub lower_bad_way_angle: f32,
    pub higher_bad_way_angle: f32,
    pub turn_angle_consumed: bool,
    pub needs_real_turn: bool,
    pub max_bad_prio: i32,
    pub roundabout_exit: i32,
}

impl VoiceHint {
    pub fn new(coord: RawCoord, selev: i16, index_in_track: usize, good_way: MessageData) -> Self {
        Self {
            coord,
            selev,
            cmd: VoiceCmd::Continue,
            old_way: None,
            good_way,
            bad_ways: Vec::new(),
            distance_to_next: 0.0,
            index_in_track,
            angle: f32::MAX,
            lower_bad_way_angle: -181.0,
            higher_bad_way_angle: 181.0,
            turn_angle_consumed: false,
            needs_real_turn: false,
            max_bad_prio: -1,
            roundabout_exit: 0,
        }
    }

    pub fn time(&self) -> f32 {
        self.old_way.as_ref().map_or(0.0, |w| w.time)
    }

    pub fn calc_command(&mut self) {
        for bad in &self.bad_ways {
            if bad.is_bad_oneway() {
                continue;
            }
            if self.lower_bad_way_angle < bad.turnangle && bad.turnangle < self.good_way.turnangle {
                self.lower_bad_way_angle = bad.turnangle;
            }
            if self.higher_bad_way_angle > bad.turnangle && bad.turnangle > self.good_way.turnangle {
                self.higher_bad_way_angle = bad.turnangle;
            }
        }

        let cmd_angle = if self.angle == f32::MAX {
            self.good_way.turnangle
        } else {
            self.angle
        };
        if self.cmd == VoiceCmd::Beeline {
            return;
        }

        self.cmd = if self.roundabout_exit > 0 {
            VoiceCmd::RoundaboutRight
        } else if self.roundabout_exit < 0 {
            VoiceCmd::RoundaboutLeft
        } else if is_180_deg(cmd_angle)
            && cmd_angle <= -179.0
            && self.higher_bad_way_angle == 181.0
            && self.lower_bad_way_angle == -181.0
        {
            VoiceCmd::UTurn180
        } else if cmd_angle < -159.0 {
            VoiceCmd::UTurnLeft
        } else if cmd_angle < -135.0 {
            VoiceCmd::TurnSharplyLeft
        } else if cmd_angle < -45.0 {
            if cmd_angle < -95.0
                && self.higher_bad_way_angle < -30.0
                && self.lower_bad_way_angle < -180.0
            {
                VoiceCmd::TurnSharplyLeft
            } else if cmd_angle > -85.0
                && self.lower_bad_way_angle > -180.0
                && self.higher_bad_way_angle > -10.0
            {
                VoiceCmd::TurnSlightlyLeft
            } else if cmd_angle < -110.0 {
                VoiceCmd::TurnSharplyLeft
            } else if cmd_angle > -60.0 {
                VoiceCmd::TurnSlightlyLeft
            } else {
                VoiceCmd::TurnLeft
            }
        } else if cmd_angle < -21.0 {
            VoiceCmd::TurnSlightlyLeft
        } else if cmd_angle < -5.0 {
            if self.lower_bad_way_angle < -100.0 && self.higher_bad_way_angle < 45.0 {
                VoiceCmd::TurnSlightlyLeft
            } else if self.lower_bad_way_angle >= -100.0 && self.higher_bad_way_angle < 45.0 {
                VoiceCmd::KeepLeft
            } else if self.lower_bad_way_angle > -35.0 && self.higher_bad_way_angle > 55.0 {
                VoiceCmd::KeepRight
            } else {
                VoiceCmd::Continue
            }
        } else if cmd_angle < 5.0 {
            if self.lower_bad_way_angle > -30.0 {
                VoiceCmd::KeepRight
            } else if self.higher_bad_way_angle < 30.0 {
                VoiceCmd::KeepLeft
            } else {
                VoiceCmd::Continue
            }
        } else if cmd_angle < 21.0 {
            if self.lower_bad_way_angle > -45.0 && self.higher_bad_way_angle > 100.0 {
                VoiceCmd::TurnSlightlyRight
            } else if self.lower_bad_way_angle > -45.0 && self.higher_bad_way_angle <= 100.0 {
                VoiceCmd::KeepRight
            } else if self.lower_bad_way_angle < -55.0 && self.higher_bad_way_angle < 35.0 {
                VoiceCmd::KeepLeft
            } else {
                VoiceCmd::Continue
            }
        } else if cmd_angle < 45.0 {
            VoiceCmd::TurnSlightlyRight
        } else if cmd_angle < 135.0 {
            if cmd_angle < 85.0
                && self.higher_bad_way_angle < 180.0
                && self.lower_bad_way_angle < 10.0
            {
                VoiceCmd::TurnSlightlyRight
            } else if (cmd_angle > 95.0
                && self.lower_bad_way_angle > 30.0
                && self.higher_bad_way_angle > 180.0)
                || cmd_angle > 110.0
            {
                VoiceCmd::TurnSharplyRight
            } else if cmd_angle < 60.0 {
                VoiceCmd::TurnSlightlyRight
            } else {
                VoiceCmd::TurnRight
            }
        } else if cmd_angle < 159.0 {
            VoiceCmd::TurnSharplyRight
        } else if is_180_deg(cmd_angle)
            && cmd_angle >= 179.0
            && self.higher_bad_way_angle == 181.0
            && self.lower_bad_way_angle == -181.0
        {
            VoiceCmd::UTurn180
        } else {
            VoiceCmd::UTurnRight
        };
    }

    pub fn format_geometry(&self) -> String {
        let old_prio = self.old_way.as_ref().map_or(0, |w| w.priorityclassifier);
        let mut s = format!(
            " {}({}){}",
            old_prio,
            (self.good_way.turnangle + 0.5) as i32,
            self.good_way.priorityclassifier
        );
        for b in &self.bad_ways {
            s.push_str(&format!(
                " ({}){}",
                (b.turnangle + 0.5) as i32,
                b.priorityclassifier
            ));
        }
        s
    }
}

#[inline]
fn is_180_deg(angle: f32) -> bool {
    let a = angle.abs();
    (179.0..=180.0).contains(&a)
}

#[derive(Debug, Clone, Default)]
pub struct VoiceHintList {
    pub turn_instruction_mode: TurnInstructionMode,
    pub transport_mode: u8, // 0=foot, 1=bike, 2=car
    pub list: Vec<VoiceHint>,
}

/// Processes a finished `OsmTrack` to generate filtered turn-by-turn voice hints.
pub fn process_voice_hints(
    track: &mut OsmTrack,
    mode: TurnInstructionMode,
    explicit_roundabouts: bool,
    catching_range: f64,
    car_mode: bool,
    bike_mode: bool,
) {
    let transport_mode = if car_mode {
        2
    } else if bike_mode {
        1
    } else {
        0
    };
    let mut vhl = VoiceHintList {
        turn_instruction_mode: mode,
        transport_mode,
        list: Vec::new(),
    };
    if mode == TurnInstructionMode::None || track.nodes.len() < 2 {
        track.voice_hints = Some(vhl);
        return;
    }

    // Build reverse-order input sequence matching `OsmTrack.processVoiceHints`
    let mut inputs = Vec::with_capacity(track.nodes.len());
    for i in (1..track.nodes.len()).rev() {
        let cur = &track.nodes[i];
        let prev = &track.nodes[i - 1];
        let good_way = cur.message.clone().unwrap_or_default();
        let old_way = prev.message.clone().or_else(|| cur.message.clone());

        let mut vh = VoiceHint::new(prev.coord, prev.selev, i - 1, good_way);
        vh.old_way = old_way;
        if let Some(detours) = track.detour_map.get(&prev.coord.pack_id()) {
            vh.bad_ways.extend(detours.iter().cloned());
        }
        inputs.push(vh);
    }

    let mut results = Vec::new();
    let mut distance = 0.0f64;
    let mut roundabout_angle = 0.0f32;
    let mut roundabout_exit = 0i32;

    for input in &inputs {
        let turn_angle = input.good_way.turnangle;
        distance += f64::from(input.good_way.linkdist);

        let current_prio = input.good_way.prio();
        let old_prio = input
            .old_way
            .as_ref()
            .map_or(current_prio, MessageData::prio);
        let min_prio = old_prio.min(current_prio);

        let old_is_ra = input
            .old_way
            .as_ref()
            .is_some_and(MessageData::is_roundabout);
        if explicit_roundabouts && old_is_ra {
            roundabout_angle += turn_angle;
            let mut is_exit = roundabout_exit == 0;
            for b in &input.bad_ways {
                if !b.is_bad_oneway() && b.is_good_for_cars() {
                    is_exit = true;
                    break;
                }
            }
            if is_exit {
                roundabout_exit += 1;
            }
            continue;
        }

        if roundabout_exit > 0 {
            let mut vh = input.clone();
            vh.angle = roundabout_angle;
            vh.good_way.turnangle = roundabout_angle;
            vh.distance_to_next = distance;
            vh.roundabout_exit = if roundabout_angle < 0.0 {
                roundabout_exit
            } else {
                -roundabout_exit
            };
            vh.calc_command();
            results.push(vh);
            distance = 0.0;
            roundabout_angle = 0.0;
            roundabout_exit = 0;
            continue;
        }

        let mut max_prio_all = -1;
        let mut max_prio_cand = -1;
        let mut min_abs_angle = 180.0f32;
        let mut is_bad_link = false;

        for bad in &input.bad_ways {
            let bp = bad.prio();
            if bad.is_link_type() {
                is_bad_link = true;
            }
            if bp > max_prio_all {
                max_prio_all = bp;
            }
            if bad.is_bad_oneway() {
                if min_abs_angle == 180.0 {
                    min_abs_angle = turn_angle.abs();
                }
                continue;
            }
            if bad.turnangle.abs() - turn_angle.abs() > 80.0 {
                if min_abs_angle == 180.0 {
                    min_abs_angle = turn_angle.abs();
                }
                continue;
            }
            if bad.costfactor < 20.0 && bad.turnangle.abs() < min_abs_angle {
                min_abs_angle = bad.turnangle.abs();
            }
            if bp > max_prio_cand {
                max_prio_cand = bp;
            }
        }

        let old_is_link = input
            .old_way
            .as_ref()
            .is_some_and(MessageData::is_link_type);
        let cur_is_link = input.good_way.is_link_type();
        let is_link_to_hw = old_is_link && !cur_is_link;
        let is_hw_to_link = !old_is_link && cur_is_link;

        let has_something_straight = turn_angle.abs() > 35.0 && !input.bad_ways.is_empty();
        let no_link_bad_prio = max_prio_all > min_prio && !is_link_to_hw;
        let bad_has_prio = max_prio_cand > current_prio;
        let is_uturn = is_180_deg(turn_angle);
        let bad_link_no_link = !is_hw_to_link && is_bad_link && turn_angle.abs() > 5.0;
        let same_prio_small_bad = current_prio == old_prio
            && (min_prio - max_prio_all <= 2)
            && !is_bad_link
            && min_abs_angle != 180.0
            && min_abs_angle < 35.0;

        let unconditional = has_something_straight
            || no_link_bad_prio
            || bad_has_prio
            || is_uturn
            || bad_link_no_link
            || same_prio_small_bad;
        let conditional = max_prio_cand >= min_prio;

        if unconditional || conditional {
            let mut vh = input.clone();
            vh.angle = turn_angle;
            vh.calc_command();
            let is_straight = vh.cmd == VoiceCmd::Continue;
            vh.needs_real_turn = !unconditional && is_straight;
            if !vh.needs_real_turn || vh.angle.abs() >= 22.5 {
                vh.distance_to_next = distance;
                distance = 0.0;
                results.push(vh);
            }
        }
    }

    // Reverse back to travel order (start -> end) and apply upstream post-process rules
    results.reverse();
    let min_range = match transport_mode {
        2 => 20.0,
        0 => 3.0,
        _ => 5.0,
    };
    const SIGNIFICANT_ANGLE: f32 = 22.5;

    let mut final_list: Vec<VoiceHint> = Vec::with_capacity(results.len());
    let mut i = 0usize;
    while i < results.len() {
        let mut input = results[i].clone();
        let next_opt = results.get(i + 1).cloned();

        if catching_range > 0.0
            && let Some(next_input) = next_opt
                && input.distance_to_next < catching_range {
                    let angles = input.angle + next_input.angle;
                    let mut save = false;
                    let mut skip_next = false;

                    if matches!(input.cmd, VoiceCmd::Continue | VoiceCmd::KeepRight | VoiceCmd::KeepLeft)
                        && !input.good_way.is_link_type()
                    {
                        if let Some(last_saved) = final_list.last_mut() {
                            last_saved.distance_to_next += input.distance_to_next;
                        }
                    } else if input.good_way.prio() == 29
                        && input.bad_ways.iter().any(|b| b.prio() == 30)
                    {
                        match input.cmd {
                            VoiceCmd::KeepRight | VoiceCmd::TurnSlightlyRight => {
                                input.cmd = VoiceCmd::ExitRight;
                            }
                            VoiceCmd::KeepLeft | VoiceCmd::TurnSlightlyLeft => {
                                input.cmd = VoiceCmd::ExitLeft;
                            }
                            _ => {}
                        }
                        save = true;
                    } else if is_180_deg(input.angle) {
                        save = true;
                    } else if (transport_mode == 2 && angles.abs() > 180.0 - SIGNIFICANT_ANGLE)
                        || (angles.abs() < SIGNIFICANT_ANGLE && input.distance_to_next < min_range)
                    {
                        input.angle = angles;
                        input.calc_command();
                        input.distance_to_next += next_input.distance_to_next;
                        save = true;
                        skip_next = true;
                    } else if input.angle.abs() > SIGNIFICANT_ANGLE {
                        save = true;
                    } else if let Some(last_saved) = final_list.last_mut() {
                        last_saved.distance_to_next += input.distance_to_next;
                    }

                    if save {
                        final_list.push(input);
                    }
                    i += if skip_next { 2 } else { 1 };
                    continue;
                }

        if input.cmd == VoiceCmd::Continue && input.bad_ways.is_empty() && catching_range > 0.0 {
            if let Some(last_saved) = final_list.last_mut() {
                last_saved.distance_to_next += input.distance_to_next;
            }
        } else {
            final_list.push(input);
        }
        i += 1;
    }

    vhl.list = final_list;
    track.voice_hints = Some(vhl);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calc_command_resets_stale_keep_right_on_left_turn() {
        let mut vh = VoiceHint::new(RawCoord::new(188_000_000, 140_000_000), 400, 1, MessageData::default());
        vh.cmd = VoiceCmd::KeepRight;
        vh.angle = -30.0;
        vh.calc_command();
        assert_eq!(vh.cmd, VoiceCmd::TurnSlightlyLeft);
    }

    #[test]
    fn process_voice_hints_includes_final_segment_distance() {
        use crate::track::PathElement;

        let mut track = OsmTrack::new("turn_dist");
        let c0 = RawCoord::new(188_000_000, 140_000_000);
        let c1 = RawCoord::new(188_000_000, 140_003_000);
        let c2 = RawCoord::new(188_005_000, 140_003_000);

        let seg1 = MessageData {
            linkdist: 300,
            priorityclassifier: 20,
            turnangle: 0.0,
            ..Default::default()
        };
        let seg2 = MessageData {
            linkdist: 500,
            priorityclassifier: 20,
            turnangle: 90.0,
            ..Default::default()
        };
        track.nodes = vec![
            PathElement::new(c0, 400, 0, None),
            PathElement::new(c1, 400, 300, Some(seg1)),
            PathElement::new(c2, 400, 800, Some(seg2)),
        ];
        // Add a straight-ahead side road at c1 so a TurnRight hint is emitted at c1
        track.detour_map.insert(
            c1.pack_id(),
            vec![MessageData {
                linkdist: 200,
                priorityclassifier: 20,
                turnangle: 0.0,
                costfactor: 1.0,
                ..Default::default()
            }],
        );

        process_voice_hints(
            &mut track,
            TurnInstructionMode::OsmAndStyle,
            true,
            40.0,
            false,
            true,
        );
        let hints = &track.voice_hints.as_ref().unwrap().list;
        let turn = hints
            .iter()
            .find(|h| h.index_in_track == 1)
            .expect("expected right turn hint at junction c1");
        assert_eq!(turn.cmd, VoiceCmd::TurnRight);
        assert!(
            (turn.distance_to_next - 500.0).abs() < 1e-6,
            "final segment length (500 m) must be included in distance_to_next, got {}",
            turn.distance_to_next
        );
    }
}
