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
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Continue => "C",
            Self::TurnLeft => "TL",
            Self::TurnSlightlyLeft => "TSLL",
            Self::TurnSharplyLeft => "TSHL",
            Self::TurnRight => "TR",
            Self::TurnSlightlyRight => "TSLR",
            Self::TurnSharplyRight => "TSHR",
            Self::KeepLeft => "KL",
            Self::KeepRight => "KR",
            Self::UTurnLeft => "TLU",
            Self::UTurnRight => "TRU",
            Self::OffRoute => "OFFR",
            Self::RoundaboutRight => "RNDB",
            Self::RoundaboutLeft => "RNLB",
            Self::UTurn180 => "TU",
            Self::Beeline => "BL",
            Self::ExitLeft => "EL",
            Self::ExitRight => "ER",
            Self::End => "END",
        }
    }

    pub fn human_label(self, exit: i32) -> String {
        match self {
            Self::Continue => "Continue straight".into(),
            Self::TurnLeft => "Turn left".into(),
            Self::TurnSlightlyLeft => "Turn slightly left".into(),
            Self::TurnSharplyLeft => "Turn sharp left".into(),
            Self::TurnRight => "Turn right".into(),
            Self::TurnSlightlyRight => "Turn slightly right".into(),
            Self::TurnSharplyRight => "Turn sharp right".into(),
            Self::KeepLeft => "Keep left".into(),
            Self::KeepRight => "Keep right".into(),
            Self::UTurnLeft | Self::UTurnRight | Self::UTurn180 => "Make a U-turn".into(),
            Self::RoundaboutRight | Self::RoundaboutLeft => {
                format!("Take roundabout exit {}", exit.unsigned_abs())
            }
            Self::Beeline => "Proceed directly (beeline)".into(),
            Self::ExitLeft => "Exit left".into(),
            Self::ExitRight => "Exit right".into(),
            Self::OffRoute => "Off route".into(),
            Self::End => "Arrive at destination".into(),
        }
    }

    /// Maps command to JSON numeric index matching `Formatter.getJsonCommandIndex`.
    pub fn json_index(self) -> u8 {
        self as u8
    }

    pub fn osmand_command(self) -> &'static str {
        match self {
            Self::Continue => "straight",
            Self::TurnLeft => "left",
            Self::TurnSlightlyLeft => "slight_left",
            Self::TurnSharplyLeft => "sharp_left",
            Self::TurnRight => "right",
            Self::TurnSlightlyRight => "slight_right",
            Self::TurnSharplyRight => "sharp_right",
            Self::KeepLeft => "keep_left",
            Self::KeepRight => "keep_right",
            Self::UTurnLeft | Self::UTurnRight | Self::UTurn180 => "uturn",
            Self::RoundaboutRight | Self::RoundaboutLeft => "roundabout",
            Self::ExitLeft => "exit_left",
            Self::ExitRight => "exit_right",
            Self::Beeline => "beeline",
            Self::OffRoute => "offroute",
            Self::End => "arrive",
        }
    }

    pub fn locus_action(self, exit: i32) -> i32 {
        match self {
            Self::Continue => 1,
            Self::TurnLeft => 4,
            Self::TurnSlightlyLeft => 3,
            Self::TurnSharplyLeft => 5,
            Self::TurnRight => 7,
            Self::TurnSlightlyRight => 6,
            Self::TurnSharplyRight => 8,
            Self::KeepLeft => 9,
            Self::KeepRight => 10,
            Self::UTurnLeft => 13,
            Self::UTurnRight => 14,
            Self::UTurn180 => 12,
            Self::RoundaboutRight | Self::RoundaboutLeft => 26 + exit.abs().clamp(1, 8),
            Self::ExitLeft => 15,
            Self::ExitRight => 16,
            Self::Beeline => 1,
            Self::OffRoute => 0,
            Self::End => 50,
        }
    }

    pub fn orux_action(self, exit: i32) -> i32 {
        match self {
            Self::Continue => 1002,
            Self::TurnLeft => 1003,
            Self::TurnSlightlyLeft => 1004,
            Self::TurnSharplyLeft => 1005,
            Self::TurnRight => 1000,
            Self::TurnSlightlyRight => 1001,
            Self::TurnSharplyRight => 1006,
            Self::KeepLeft => 1004,
            Self::KeepRight => 1001,
            Self::UTurnLeft | Self::UTurnRight | Self::UTurn180 => 1007,
            Self::RoundaboutRight | Self::RoundaboutLeft => 1008 + exit.abs().clamp(1, 8),
            Self::ExitLeft => 1004,
            Self::ExitRight => 1001,
            Self::Beeline => 1002,
            Self::OffRoute => 1002,
            Self::End => 1020,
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
            if self.cmd != VoiceCmd::KeepRight {
                VoiceCmd::TurnSlightlyLeft
            } else {
                self.cmd
            }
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

    for (idx, input) in inputs.iter().enumerate() {
        let turn_angle = input.good_way.turnangle;
        if idx > 0 {
            distance += f64::from(input.good_way.linkdist);
        }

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

        if catching_range > 0.0 {
            if let Some(next_input) = next_opt {
                if input.distance_to_next < catching_range {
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
            }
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

    if matches!(final_list.last().map(|h| h.cmd), Some(VoiceCmd::End)) {
        final_list.pop();
    }

    vhl.list = final_list;
    track.voice_hints = Some(vhl);
}
