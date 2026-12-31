//! Turn-by-turn voice hint generation matching `VoiceHint`, `VoiceHintList`, and `VoiceHintProcessor`.

use std::borrow::Cow;
use std::fmt;

use brouter_mapaccess::WaypointType;
use brouter_util::{RawCoord, calc_angle, distance, whole_meters};

use crate::config::TurnInstructionMode;
use crate::track::{Detour, MessageData, OsmTrack};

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
            Self::TurnLeft => ("TL", "Turn left", "left", 4, 1000),
            Self::TurnSlightlyLeft => ("TSLL", "Turn slightly left", "slight_left", 3, 1017),
            Self::TurnSharplyLeft => ("TSHL", "Turn sharp left", "sharp_left", 5, 1019),
            Self::TurnRight => ("TR", "Turn right", "right", 7, 1001),
            Self::TurnSlightlyRight => ("TSLR", "Turn slightly right", "slight_right", 6, 1016),
            Self::TurnSharplyRight => ("TSHR", "Turn sharp right", "sharp_right", 8, 1018),
            Self::KeepLeft => ("KL", "Keep left", "keep_left", 9, 1015),
            Self::KeepRight => ("KR", "Keep right", "keep_right", 10, 1014),
            Self::UTurnLeft => ("TLU", "Make a U-turn", "uturn", 13, 1003),
            Self::UTurnRight => ("TRU", "Make a U-turn", "uturn", 14, 1003),
            Self::OffRoute => ("OFFR", "Off route", "offroute", 0, 1002),
            Self::RoundaboutRight => ("RNDB", "", "roundabout", 26, 1008),
            Self::RoundaboutLeft => ("RNLB", "", "roundabout", 26, 1008),
            Self::UTurn180 => ("TU", "Make a U-turn", "uturn", 12, 1003),
            Self::Beeline => ("BL", "Proceed directly (beeline)", "beeline", 1, 1002),
            Self::ExitLeft => ("EL", "Exit left", "exit_left", 15, 1015),
            Self::ExitRight => ("ER", "Exit right", "exit_right", 16, 1014),
            Self::End => ("END", "Arrive at destination", "arrive", 50, 1020),
        }
    }

    /// The command as files for this mode name it. Only the apps behind two modes know "exit",
    /// the others get "keep left" or "keep right" as in `Formatter.getCommandString`.
    pub fn written_for(self, mode: TurnInstructionMode) -> Self {
        let knows_exits =
            matches!(mode, TurnInstructionMode::LocusStyle | TurnInstructionMode::CommentStyle2);
        match self {
            Self::ExitLeft if !knows_exits => Self::KeepLeft,
            Self::ExitRight if !knows_exits => Self::KeepRight,
            _ => self,
        }
    }

    pub fn symbol(self) -> &'static str {
        self.meta().0
    }

    pub fn write_human_label<W: fmt::Write + ?Sized>(
        self,
        exit: i32,
        out: &mut W,
    ) -> fmt::Result {
        if matches!(self, Self::RoundaboutRight | Self::RoundaboutLeft) {
            write!(out, "Take roundabout exit {}", exit.unsigned_abs())
        } else {
            out.write_str(self.meta().1)
        }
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
            roundabout_exit: 0,
        }
    }

    pub fn calc_command(&mut self) {
        let (cmd, lower, higher) = calc_command_parts(
            self.good_way.turnangle,
            self.bad_ways.iter(),
            self.angle,
            self.roundabout_exit,
            self.cmd,
            self.lower_bad_way_angle,
            self.higher_bad_way_angle,
        );
        self.lower_bad_way_angle = lower;
        self.higher_bad_way_angle = higher;
        self.cmd = cmd;
    }

    pub fn write_geometry<W: fmt::Write + ?Sized>(&self, out: &mut W) -> fmt::Result {
        let old_prio = self.old_way.as_ref().map_or(0, |w| w.priorityclassifier);
        write!(
            out,
            " {}({}){}",
            old_prio,
            (self.good_way.turnangle + 0.5) as i32,
            self.good_way.priorityclassifier
        )?;
        for b in &self.bad_ways {
            write!(
                out,
                " ({}){}",
                (b.turnangle + 0.5) as i32,
                b.priorityclassifier
            )?;
        }
        Ok(())
    }
}

fn calc_command_parts<'a>(
    good_turnangle: f32,
    bad_ways: impl Iterator<Item = &'a MessageData>,
    angle: f32,
    roundabout_exit: i32,
    current_cmd: VoiceCmd,
    mut lower_bad_way_angle: f32,
    mut higher_bad_way_angle: f32,
) -> (VoiceCmd, f32, f32) {
    for bad in bad_ways {
        if bad.is_bad_oneway() {
            continue;
        }
        if lower_bad_way_angle < bad.turnangle && bad.turnangle < good_turnangle {
            lower_bad_way_angle = bad.turnangle;
        }
        if higher_bad_way_angle > bad.turnangle && bad.turnangle > good_turnangle {
            higher_bad_way_angle = bad.turnangle;
        }
    }

    let cmd_angle = if angle == f32::MAX {
        good_turnangle
    } else {
        angle
    };
    if current_cmd == VoiceCmd::Beeline {
        return (current_cmd, lower_bad_way_angle, higher_bad_way_angle);
    }

    let cmd = if roundabout_exit > 0 {
        VoiceCmd::RoundaboutRight
    } else if roundabout_exit < 0 {
        VoiceCmd::RoundaboutLeft
    } else if is_180_deg(cmd_angle)
        && cmd_angle <= -179.0
        && higher_bad_way_angle == 181.0
        && lower_bad_way_angle == -181.0
    {
        VoiceCmd::UTurn180
    } else if cmd_angle < -159.0 {
        VoiceCmd::UTurnLeft
    } else if cmd_angle < -135.0 {
        VoiceCmd::TurnSharplyLeft
    } else if cmd_angle < -45.0 {
        if cmd_angle < -95.0 && higher_bad_way_angle < -30.0 && lower_bad_way_angle < -180.0 {
            VoiceCmd::TurnSharplyLeft
        } else if cmd_angle > -85.0 && lower_bad_way_angle > -180.0 && higher_bad_way_angle > -10.0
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
        // The other way is to the left as well, so "slightly left" would be wrong.
        if current_cmd == VoiceCmd::KeepRight {
            VoiceCmd::KeepRight
        } else {
            VoiceCmd::TurnSlightlyLeft
        }
    } else if cmd_angle < -5.0 {
        if lower_bad_way_angle < -100.0 && higher_bad_way_angle < 45.0 {
            VoiceCmd::TurnSlightlyLeft
        } else if lower_bad_way_angle >= -100.0 && higher_bad_way_angle < 45.0 {
            VoiceCmd::KeepLeft
        } else if lower_bad_way_angle > -35.0 && higher_bad_way_angle > 55.0 {
            VoiceCmd::KeepRight
        } else {
            VoiceCmd::Continue
        }
    } else if cmd_angle < 5.0 {
        if lower_bad_way_angle > -30.0 {
            VoiceCmd::KeepRight
        } else if higher_bad_way_angle < 30.0 {
            VoiceCmd::KeepLeft
        } else {
            VoiceCmd::Continue
        }
    } else if cmd_angle < 21.0 {
        if lower_bad_way_angle > -45.0 && higher_bad_way_angle > 100.0 {
            VoiceCmd::TurnSlightlyRight
        } else if lower_bad_way_angle > -45.0 && higher_bad_way_angle <= 100.0 {
            VoiceCmd::KeepRight
        } else if lower_bad_way_angle < -55.0 && higher_bad_way_angle < 35.0 {
            VoiceCmd::KeepLeft
        } else {
            VoiceCmd::Continue
        }
    } else if cmd_angle < 45.0 {
        VoiceCmd::TurnSlightlyRight
    } else if cmd_angle < 135.0 {
        if cmd_angle < 85.0 && higher_bad_way_angle < 180.0 && lower_bad_way_angle < 10.0 {
            VoiceCmd::TurnSlightlyRight
        } else if (cmd_angle > 95.0 && lower_bad_way_angle > 30.0 && higher_bad_way_angle > 180.0)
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
        && higher_bad_way_angle == 181.0
        && lower_bad_way_angle == -181.0
    {
        VoiceCmd::UTurn180
    } else {
        VoiceCmd::UTurnRight
    };

    (cmd, lower_bad_way_angle, higher_bad_way_angle)
}

#[inline]
fn is_180_deg(angle: f32) -> bool {
    let a = angle.abs();
    (179.0..=180.0).contains(&a)
}

#[derive(Debug, Clone, Default)]
pub struct VoiceHintList {
    pub turn_instruction_mode: TurnInstructionMode,
    pub list: Vec<VoiceHint>,
}

/// Turns closer together than this count as one, in meters.
const NEAR: f64 = 2.0;
/// Bends this close behind a junction belong to its turn, in meters.
const WIDE: f64 = 10.0;
const SIGNIFICANT_ANGLE: f32 = 22.5;

/// One point of the track with all ways that meet there, while its hint is worked out.
#[derive(Debug)]
struct Junction<'a> {
    index_in_track: usize,
    old_way: &'a MessageData,
    good_way: &'a MessageData,
    detours: Cow<'a, [Detour]>,
    /// Angle between the old and the good way, and length of the good way up to the next point.
    turn_angle: f32,
    link_distance: f64,
    turn_angle_consumed: bool,

    cmd: Option<VoiceCmd>,
    angle: f32,
    lower_bad_way_angle: f32,
    higher_bad_way_angle: f32,
    roundabout_exit: i32,
    distance_to_next: f64,
    needs_real_turn: bool,
    max_bad_prio: i32,
}

impl Junction<'_> {
    fn bad_ways(&self) -> impl Iterator<Item = &MessageData> + Clone {
        self.detours.iter().map(|detour| &detour.way)
    }

    fn calc_command(&mut self) {
        let (cmd, lower, higher) = calc_command_parts(
            self.turn_angle,
            self.bad_ways(),
            self.angle,
            self.roundabout_exit,
            self.cmd.unwrap_or(VoiceCmd::Continue),
            self.lower_bad_way_angle,
            self.higher_bad_way_angle,
        );
        self.cmd = Some(cmd);
        self.lower_bad_way_angle = lower;
        self.higher_bad_way_angle = higher;
    }

    fn is(&self, cmd: VoiceCmd) -> bool {
        self.cmd == Some(cmd)
    }

    /// Straight on, with or without another way close by.
    fn is_straight(&self) -> bool {
        matches!(
            self.cmd,
            Some(VoiceCmd::Continue | VoiceCmd::KeepRight | VoiceCmd::KeepLeft)
        )
    }

    fn has_give_way(&self) -> bool {
        let Some(node) = self.old_way.node_key_values.as_deref() else {
            return false;
        };
        let way = self.old_way.way_key_values.as_deref().unwrap_or_default();
        (node.contains("highway=give_way") || node.contains("highway=stop"))
            && node.contains("direction=backward") == way.contains("reversedirection=yes")
    }

    /// Off a motorway onto a ramp.
    fn leaves_motorway(&self) -> bool {
        self.good_way.prio() == 29 && self.max_bad_prio == 30
    }

    fn mark_motorway_exit(&mut self) {
        self.cmd = match self.cmd {
            Some(VoiceCmd::KeepRight | VoiceCmd::TurnSlightlyRight) => Some(VoiceCmd::ExitRight),
            Some(VoiceCmd::KeepLeft | VoiceCmd::TurnSlightlyLeft) => Some(VoiceCmd::ExitLeft),
            cmd => cmd,
        };
    }
}

/// Sums up the bends within `range` meters behind `junctions[at]` that no hint covers yet.
fn take_angles_within(junctions: &mut [Junction<'_>], at: usize, range: f64) -> f32 {
    let (mut angle, mut distance) = (0.0, 0.0);
    for junction in junctions[..=at].iter_mut().rev() {
        if distance >= range
            || junction.turn_angle_consumed
            || junction.is(VoiceCmd::Beeline)
            || junction.is(VoiceCmd::End)
        {
            break;
        }
        angle += junction.turn_angle;
        distance += junction.link_distance;
        junction.turn_angle_consumed = true;
    }
    angle
}

/// Lists the points of the track from its end to its start.
fn collect_junctions<'a>(
    track: &'a OsmTrack,
    mut detours: &'a [Detour],
    mode: TurnInstructionMode,
    default_msg: &'a MessageData,
) -> Vec<Junction<'a>> {
    let nodes = &track.nodes;
    let message = |i: usize| nodes[i].message.as_ref().unwrap_or(default_msg);
    let writes_beelines = matches!(
        mode,
        TurnInstructionMode::LocusStyle
            | TurnInstructionMode::CommentStyle
            | TurnInstructionMode::CruiserStyle
            | TurnInstructionMode::CommentStyle2
    );
    let mut junctions = Vec::with_capacity(nodes.len());
    for i in (0..nodes.len()).rev() {
        // They are sorted by junction, so those of this one are at the end.
        let (before, here) = detours.split_at(detours.partition_point(|d| d.node < i));
        detours = before;
        // The end has no way that leaves it, so it repeats the last one.
        let is_end = i + 1 == nodes.len();
        let to = if is_end { i } else { i + 1 };
        let (a, b) = (nodes[to - 1].coord, nodes[to].coord);
        // Legs are joined at stops, so the angles and lengths of the search do not fit there.
        let turn_angle = if to < 2 {
            0.0
        } else {
            let before = nodes[to - 2].coord;
            calc_angle(before.ilon, before.ilat, a.ilon, a.ilat, b.ilon, b.ilat).angle_deg as f32
        };
        let link_distance = f64::from(whole_meters(distance(a.ilon, a.ilat, b.ilon, b.ilat)));
        let mut junction = Junction {
            index_in_track: i,
            old_way: message(i),
            good_way: message(to),
            detours: Cow::Borrowed(&[]),
            turn_angle,
            link_distance,
            turn_angle_consumed: false,
            cmd: is_end.then_some(VoiceCmd::End),
            angle: f32::MAX,
            lower_bad_way_angle: -181.0,
            higher_bad_way_angle: 181.0,
            roundabout_exit: 0,
            distance_to_next: 0.0,
            needs_real_turn: false,
            max_bad_prio: -1,
        };
        if !is_end {
            if writes_beelines
                && track
                    .matched_waypoints
                    .iter()
                    .find(|wp| wp.index_in_track == i)
                    .is_some_and(|wp| wp.wpt_type == WaypointType::Direct)
            {
                junction.cmd = Some(VoiceCmd::Beeline);
                junction.angle = turn_angle;
                junction.distance_to_next = link_distance;
            }
            junction.detours = Cow::Borrowed(here);
        }
        junctions.push(junction);
    }
    junctions
}

/// Sums up a roundabout on the way from its exit to its entry.
#[derive(Debug, Default)]
struct Roundabout {
    angle: f32,
    exit: i32,
    /// The point where the route leaves it.
    left_at: Option<usize>,
}

impl Roundabout {
    fn pass(&mut self, junctions: &mut [Junction<'_>], at: usize) {
        let is_last = *self.left_at.get_or_insert(at) == at;
        self.angle += take_angles_within(junctions, at, NEAR);
        let junction = &junctions[at];
        let mut open_ways = junction.bad_ways().filter(|bad| !bad.is_bad_oneway());
        if is_last && !junction.detours.is_empty() {
            // Measured as if the route went on in the roundabout.
            self.angle -= junction.turn_angle;
            self.angle += open_ways.clone().map(|bad| bad.turnangle).sum::<f32>();
        }
        // The first one is where the route leaves.
        if self.exit == 0 || open_ways.any(MessageData::is_good_for_cars) {
            self.exit += 1;
        }
    }

    /// Makes the point where the route enters the roundabout tell about all of it.
    fn enter(self, junctions: &mut [Junction<'_>], at: usize) {
        // The other exits, seen from the entry.
        let mut angle = 0.0;
        let mut exits = Vec::new();
        for passed in junctions[self.left_at.map_or(at, |i| i + 1)..at].iter().rev() {
            angle += passed.turn_angle;
            for _ in passed.bad_ways().filter(|bad| !bad.is_bad_oneway()) {
                let way = MessageData {
                    linkdist: passed.link_distance as i32,
                    priorityclassifier: passed.good_way.priorityclassifier,
                    turnangle: angle,
                    ..MessageData::default()
                };
                exits.push(Detour { node: junctions[at].index_in_track, way });
            }
        }
        let junction = &mut junctions[at];
        junction.angle = self.angle;
        junction.turn_angle = self.angle;
        junction.turn_angle_consumed = true;
        junction.roundabout_exit = if self.angle < 0.0 { self.exit } else { -self.exit };
        junction.detours = Cow::Owned(exits);
    }
}

/// Whether the ways that meet at `junctions[at]` make a hint useful. Also notes the command.
fn needs_hint(junctions: &mut [Junction<'_>], at: usize, foot: bool) -> bool {
    let give_way_before = junctions.get(at + 1).is_some_and(Junction::has_give_way);
    let junction = &mut junctions[at];
    let turn_angle = junction.turn_angle;
    let current_prio = junction.good_way.prio();
    let old_prio = junction.old_way.prio();
    let min_prio = old_prio.min(current_prio);

    let mut max_prio_all = -1;
    let mut max_prio_candidates = -1;
    let mut max_angle = -180.0f32;
    let mut min_angle = 180.0f32;
    let mut min_abs_angle = 180.0f32;
    let mut is_bad_link = false;
    for Detour { way: bad, .. } in junction.detours.iter() {
        is_bad_link |= bad.is_link_type();
        max_prio_all = max_prio_all.max(bad.prio());
        // Ways that must not be used, and ways from behind.
        if bad.is_bad_oneway() || bad.turnangle.abs() - turn_angle.abs() > 80.0 {
            if min_abs_angle == 180.0 {
                min_abs_angle = turn_angle.abs();
            }
            continue;
        }
        if bad.costfactor < 20.0 {
            min_abs_angle = min_abs_angle.min(bad.turnangle.abs());
        }
        max_prio_candidates = max_prio_candidates.max(bad.prio());
        max_angle = max_angle.max(bad.turnangle);
        min_angle = min_angle.min(bad.turnangle);
    }
    junction.max_bad_prio = max_prio_all;

    let old_is_link = junction.old_way.is_link_type();
    let is_link = junction.good_way.is_link_type();
    let is_link_to_highway = old_is_link && !is_link;
    let is_highway_to_link = !old_is_link && is_link;
    let has_bad_ways = !junction.detours.is_empty();

    let has_something_straighter = turn_angle.abs() > 35.0 && has_bad_ways;
    let bad_way_is_bigger = max_prio_all > min_prio && !is_link_to_highway;
    let candidate_is_bigger = max_prio_candidates > current_prio;
    // The end repeats the last angle, but nobody turns there.
    let is_uturn = is_180_deg(turn_angle) && !junction.is(VoiceCmd::End);
    let passes_link = !is_highway_to_link && is_bad_link && turn_angle.abs() > 5.0;
    let goes_straight_onto_link = is_highway_to_link && !is_bad_link && turn_angle.abs() < 5.0;
    let same_prio_small_bad_angle = current_prio == old_prio
        && min_prio - max_prio_all <= 2
        && !is_bad_link
        && min_abs_angle != 180.0
        && min_abs_angle < 35.0;
    let must_give_way = !foot
        && has_bad_ways
        && !candidate_is_bigger
        && (junction.has_give_way() || give_way_before);

    let unconditional = has_something_straighter
        || bad_way_is_bigger
        || candidate_is_bigger
        || is_uturn
        || passes_link
        || goes_straight_onto_link
        || same_prio_small_bad_angle
        || must_give_way;
    if !unconditional && max_prio_candidates < min_prio {
        return false;
    }

    junction.angle = turn_angle;
    junction.calc_command();
    junction.needs_real_turn = !unconditional && junction.is(VoiceCmd::Continue);
    if turn_angle.abs() > 5.0 {
        if max_angle < turn_angle && max_angle > turn_angle - 45.0 - turn_angle.max(0.0) {
            junction.cmd = Some(VoiceCmd::KeepRight);
        }
        if min_angle > turn_angle && min_angle < turn_angle + 45.0 - turn_angle.min(0.0) {
            junction.cmd = Some(VoiceCmd::KeepLeft);
        }
    }
    true
}

/// Finds the junctions that may need a hint and joins those that are almost at the same place
/// (port of `VoiceHintProcessor.process`). The result is in the direction of travel.
fn find_hints(
    junctions: &mut [Junction<'_>],
    explicit_roundabouts: bool,
    foot: bool,
) -> Vec<usize> {
    let mut found: Vec<usize> = Vec::new();
    let mut distance = 0.0;
    let mut roundabout = Roundabout::default();
    for at in 0..junctions.len() {
        if junctions[at].is(VoiceCmd::Beeline) {
            found.push(at);
            continue;
        }
        if at != 0 {
            distance += junctions[at].link_distance;
        }
        if explicit_roundabouts && junctions[at].old_way.is_roundabout() {
            roundabout.pass(junctions, at);
            continue;
        }
        if roundabout.exit > 0 {
            std::mem::take(&mut roundabout).enter(junctions, at);
            junctions[at].distance_to_next = distance;
            distance = 0.0;
            found.push(at);
            continue;
        }
        if needs_hint(junctions, at, foot) {
            if explicit_roundabouts {
                junctions[at].angle = take_angles_within(junctions, at, WIDE);
            } else {
                junctions[at].turn_angle_consumed = true;
            }
            junctions[at].distance_to_next = distance;
            distance = 0.0;
            found.push(at);
        }
        if distance < NEAR
            && let Some(&last) = found.last()
        {
            junctions[last].angle += take_angles_within(junctions, at, NEAR);
        }
    }

    let mut hints: Vec<usize> = Vec::with_capacity(found.len());
    while let Some(mut at) = found.pop() {
        if junctions[at].cmd.is_none() {
            junctions[at].calc_command();
        }
        if junctions[at].is(VoiceCmd::End) || junctions[at].is(VoiceCmd::Beeline) {
            hints.push(at);
            continue;
        }
        if junctions[at].needs_real_turn && junctions[at].is(VoiceCmd::Continue) {
            if let Some(&last) = hints.last() {
                junctions[last].distance_to_next += junctions[at].distance_to_next;
            }
            continue;
        }
        let mut distance = junctions[at].distance_to_next;
        while distance < NEAR
            && let Some(next) = found.pop_if(|next| !junctions[*next].is(VoiceCmd::Beeline))
        {
            distance = junctions[next].distance_to_next;
            junctions[at].distance_to_next += distance;
            junctions[at].angle += junctions[next].angle;
            if junctions[next].roundabout_exit != 0 {
                junctions[next].angle = junctions[at].angle;
                at = next;
                break;
            }
        }
        junctions[at].calc_command();
        hints.push(at);
    }
    hints
}

/// Whether going straight on deserves a hint.
fn keeps_straight_hint(junction: &Junction<'_>, last_saved: Option<f64>, min_range: f64) -> bool {
    let (lower, higher) = (junction.lower_bad_way_angle, junction.higher_bad_way_angle);
    let (has_lower, has_higher) = (lower != -181.0, higher != 181.0);
    if junction.index_in_track == 0
        || (!has_lower && !has_higher && junction.bad_ways().any(MessageData::is_bad_oneway))
        || (has_lower && lower.abs() > 135.0 && higher.abs() > 35.0)
        || (has_higher && higher > 135.0 && lower.abs() > 35.0)
    {
        return false;
    }
    let prio = junction.good_way.prio();
    (lower.abs() < 35.0
        || higher < 35.0
        || prio < junction.max_bad_prio
        || prio > junction.old_way.prio())
        && last_saved.is_none_or(|distance| distance > min_range)
        && junction.distance_to_next > min_range
}

/// Whether the route leaves the motorway for good, not just for a service area.
fn leaves_motorway_for_good(junctions: &[Junction<'_>], next: &[usize]) -> bool {
    next.iter()
        .take(3)
        .map(|&at| junctions[at].good_way.prio())
        .find(|&prio| prio != 29)
        .is_some_and(|prio| prio < 29)
}

/// Drops hints that say nothing new and joins those within `catching_range` (port of
/// `VoiceHintProcessor.postProcess`).
fn filter_hints(
    junctions: &mut [Junction<'_>],
    hints: &[usize],
    catching_range: f64,
    min_range: f64,
    car: bool,
) -> Vec<usize> {
    let mut results: Vec<usize> = Vec::with_capacity(hints.len());
    let mut last: Option<usize> = None;
    let mut last_saved: Option<usize> = None;
    let mut i = 0;
    while i < hints.len() {
        let at = hints[i];
        let next = hints.get(i + 1).copied();
        i += 1;
        if junctions[at].is(VoiceCmd::Beeline) {
            results.push(at);
            continue;
        }
        let distance = junctions[at].distance_to_next;
        let saved_distance = last_saved.map(|s| junctions[s].distance_to_next);
        let is_straight = junctions[at].is_straight();
        let is_link = junctions[at].good_way.is_link_type();

        let Some(next) = next else {
            if junctions[at].is(VoiceCmd::End) {
                break;
            }
            if !is_straight || is_link || keeps_straight_hint(&junctions[at], saved_distance, min_range)
            {
                results.push(at);
            } else if let Some(last) = last {
                junctions[last].distance_to_next += distance;
            }
            break;
        };

        let mut save = false;
        // The distance belongs to the hint before if this one is dropped.
        let mut extend_saved = false;
        if saved_distance.is_some_and(|d| d > catching_range) || distance > catching_range {
            if is_straight {
                save = keeps_straight_hint(&junctions[at], saved_distance, min_range);
            } else if junctions[at].leaves_motorway()
                && leaves_motorway_for_good(junctions, &hints[i..])
            {
                junctions[at].mark_motorway_exit();
                save = true;
            } else {
                let junction = &junctions[at];
                let angle = junction.angle.abs();
                save = !matches!(junction.good_way.prio(), 26 | 28 | 30)
                    || junction.roundabout_exit != 0
                    || angle > 21.0
                    || angle - junction.lower_bad_way_angle < 21.0;
            }
            extend_saved = !save;
        } else if distance < catching_range {
            let angles = junctions[at].angle + junctions[next].angle;
            let angle = junctions[at].angle;
            if is_straight && !is_link {
                if junctions[at].good_way.prio() >= junctions[at].max_bad_prio {
                    extend_saved = true;
                } else if !car
                    && last_saved.is_some_and(|s| !junctions[s].is(VoiceCmd::Continue))
                    && saved_distance.is_some_and(|d| d > min_range)
                {
                    save = true;
                    if junctions[next].is(VoiceCmd::Continue)
                        && !junctions[next].good_way.is_link_type()
                    {
                        junctions[at].distance_to_next += junctions[next].distance_to_next;
                        i += 1;
                    }
                }
            } else if junctions[at].leaves_motorway() {
                junctions[at].mark_motorway_exit();
                save = true;
            } else if is_180_deg(angle) {
                save = true;
            } else if (car && angles.abs() > 180.0 - SIGNIFICANT_ANGLE)
                || (angles.abs() < SIGNIFICANT_ANGLE && distance < min_range)
            {
                // Two left turns make a U-turn, and a left and a right turn go straight on.
                junctions[at].angle = angles;
                junctions[at].calc_command();
                junctions[at].distance_to_next += junctions[next].distance_to_next;
                save = true;
                i += 1;
            } else if angle.abs() > SIGNIFICANT_ANGLE {
                save = true;
            }
        } else {
            save = true;
        }

        if save {
            results.push(at);
            last_saved = Some(at);
        } else if extend_saved
            && let Some(last_saved) = last_saved
        {
            junctions[last_saved].distance_to_next += distance;
        }
        last = Some(at);
    }
    results.retain(|&at| !junctions[at].is(VoiceCmd::End));
    results
}

/// Processes a finished `OsmTrack` to generate filtered turn-by-turn voice hints,
/// consuming `track.detours` once hint generation completes.
///
/// Port of `OsmTrack.processVoiceHints` and `VoiceHintProcessor`. Only the distance to the next
/// hint differs: Java loses the length of some dropped hints, here it always fits the track.
pub fn process_voice_hints(
    track: &mut OsmTrack,
    mode: TurnInstructionMode,
    explicit_roundabouts: bool,
    catching_range: f64,
    car_mode: bool,
    bike_mode: bool,
) {
    let detours = std::mem::take(&mut track.detours);
    let mut list = Vec::new();
    let has_straight_sections =
        track.matched_waypoints.iter().any(|wp| wp.wpt_type == WaypointType::Direct);
    if mode != TurnInstructionMode::None
        && track.nodes.len() >= 2
        && (!detours.is_empty() || has_straight_sections)
    {
        let default_msg = MessageData::default();
        let mut junctions = collect_junctions(track, &detours, mode, &default_msg);
        let foot = !car_mode && !bike_mode;
        let found = find_hints(&mut junctions, explicit_roundabouts, foot);
        let min_range = match (car_mode, bike_mode) {
            (true, _) => 20.0,
            (false, true) => 5.0,
            (false, false) => 3.0,
        };
        let kept = filter_hints(&mut junctions, &found, catching_range, min_range, car_mode);
        list = finish_hints(track, junctions, &kept);
    }
    track.voice_hints = Some(VoiceHintList { turn_instruction_mode: mode, list });
}

fn finish_hints(
    track: &OsmTrack,
    mut junctions: Vec<Junction<'_>>,
    kept: &[usize],
) -> Vec<VoiceHint> {
    let mut list = Vec::with_capacity(kept.len());
    for (i, &at) in kept.iter().enumerate() {
        // The end comes first in `junctions`.
        let next = kept.get(i + 1).copied().unwrap_or(0);
        let distance_to_next = junctions[next + 1..=at].iter().map(|j| j.link_distance).sum();
        let junction = &mut junctions[at];
        let node = &track.nodes[junction.index_in_track];
        list.push(VoiceHint {
            coord: node.coord,
            selev: node.selev,
            cmd: junction.cmd.unwrap_or(VoiceCmd::Continue),
            old_way: Some(junction.old_way.clone()),
            good_way: MessageData {
                turnangle: junction.turn_angle,
                ..junction.good_way.clone()
            },
            bad_ways: junction.bad_ways().cloned().collect(),
            distance_to_next,
            index_in_track: junction.index_in_track,
            angle: junction.angle,
            lower_bad_way_angle: junction.lower_bad_way_angle,
            higher_bad_way_angle: junction.higher_bad_way_angle,
            roundabout_exit: junction.roundabout_exit,
        });
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::PathElement;

    #[test]
    fn calc_command_leaves_keep_right_on_a_bend_to_the_left() {
        let mut vh = VoiceHint::new(RawCoord::new(188_000_000, 140_000_000), 400, 1, MessageData::default());
        vh.cmd = VoiceCmd::KeepRight;
        vh.angle = -30.0;
        vh.calc_command();
        assert_eq!(vh.cmd, VoiceCmd::KeepRight);
        vh.angle = -50.0;
        vh.calc_command();
        assert_eq!(vh.cmd, VoiceCmd::TurnSlightlyLeft);
    }

    #[test]
    fn process_voice_hints_includes_final_segment_distance() {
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
            linkdist: 358,
            priorityclassifier: 20,
            turnangle: 90.0,
            ..Default::default()
        };
        track.nodes = vec![
            PathElement::new(c0, 400, 0, None),
            PathElement::new(c1, 400, 300, Some(seg1)),
            PathElement::new(c2, 400, 658, Some(seg2)),
        ];
        // Add a straight-ahead side road at c1 so a TurnRight hint is emitted at c1
        track.detours = vec![Detour {
            node: 1,
            way: MessageData {
                linkdist: 200,
                priorityclassifier: 20,
                turnangle: 0.0,
                costfactor: 1.0,
                ..Default::default()
            },
        }];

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
            (turn.distance_to_next - 358.0).abs() < 1e-6,
            "final segment length (358 m) must be included in distance_to_next, got {}",
            turn.distance_to_next
        );
    }

    #[test]
    fn a_route_that_ends_right_after_a_u_turn_has_only_one() {
        let way = || MessageData { priorityclassifier: 20, costfactor: 1.0, ..Default::default() };
        let mut track = OsmTrack::new("u_turn");
        track.nodes = [(0, None), (3_000, Some(way())), (1_000, Some(way()))]
            .map(|(north, way)| {
                PathElement::new(RawCoord::new(188_000_000, 140_000_000 + north), 400, 0, way)
            })
            .into();
        track.detours = vec![Detour { node: 1, way: way() }];
        process_voice_hints(&mut track, TurnInstructionMode::OsmAndStyle, true, 40.0, false, true);
        let hints = &track.voice_hints.as_ref().unwrap().list;
        assert_eq!(hints.iter().map(|h| h.index_in_track).collect::<Vec<_>>(), [1]);
    }
}
