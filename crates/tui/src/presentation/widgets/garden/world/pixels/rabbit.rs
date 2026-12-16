use super::super::Facing;
use super::{Activity, Area, Motion, Rgb, Scene, Size};

const FRONT: &[&[u8]] = &[
    b"..##...##..",
    b".#ww#.#ww#.",
    b".#wp#.#pw#.",
    b".#wp#.#pw#.",
    b".#wwwwwsw#.",
    b"#wwwwwwwws#",
    b"#ww#www#ws#",
    b"#wpww#wwps#",
    b".#swwwwws#.",
    b".#wwwwwsw#.",
    b"..#######..",
];
const PROFILE: &[&[u8]] = &[
    b"...##.##....",
    b"...#w#w#....",
    b"...#p#p#....",
    b"...#wwww##..",
    b"...#wwwwww#.",
    b"..#wwwww#w#.",
    b".#wwwwwpws#.",
    b"##wwwwwww#..",
    b"#swswwwws#..",
    b".#wss##sw#..",
    b"..###..##...",
];
const REST: &[&[u8]] = &[
    b"....##..##..",
    b"...#ww##ww#.",
    b"...#wp#wpw#.",
    b"..##wwwwww#.",
    b".#wwwwwwwws#",
    b"##www##ww#w#",
    b"#swsswpwwps#",
    b".#wwwssssw#.",
    b"..########..",
];

const QUESTION: &[&[u8]] = &[
    b".wwwwwww.",
    b"www###www",
    b"ww#www#ww",
    b"wwwww#www",
    b"wwww#wwww",
    b"wwwwwwwww",
    b".www#www.",
];
const LEAF: &[&[u8]] = &[b".w..w", b"ww.ww", b".www.", b"..w.."];
const DROP: &[&[u8]] = &[b"..w..", b".www.", b".www.", b"..w.."];
const ALERT: &[&[u8]] = &[b".w.", b".w.", b".w.", b"...", b".w."];
const SPARK: &[&[u8]] = &[b"..w..", b".www.", b"wwwww", b".www.", b"..w.."];
const FUR: [Rgb; 5] = [
    [255, 243, 204],
    [255, 204, 181],
    [255, 224, 239],
    [220, 204, 255],
    [200, 242, 255],
];

impl Scene {
    fn stamp(&mut self, x: usize, y: usize, pattern: &[&[u8]], flip: bool, fur: Rgb) {
        for (row, line) in pattern.iter().enumerate() {
            for (column, value) in line.iter().enumerate() {
                let dot = match value {
                    b'#' => [26, 22, 48],
                    b'w' => fur,
                    b'p' => [237, 137, 148],
                    b's' => fur.map(|c| c.saturating_sub(41)),
                    _ => continue,
                };
                let offset = if flip {
                    line.len() - 1 - column
                } else {
                    column
                };
                self.dots[(y + row) * self.width + x + offset] = dot;
            }
        }
    }

    pub(super) fn rabbit(&mut self, motion: Motion, seed: u64, tick: u64, size: Size) -> Area {
        let fur = FUR[usize::try_from(seed % 5).expect("one of five colours")];
        let frame = tick / 4 + seed % 5;
        let activity = motion.activity;
        let small = size == Size::Small;
        let front = matches!(
            activity,
            Activity::Waiting | Activity::Interrupted | Activity::Celebrating | Activity::Looking
        );
        let pattern = match (activity, small) {
            (Activity::Sleeping, true) => SMALL_REST,
            (Activity::Sleeping, false) => REST,
            (_, true) if front => SMALL_FRONT,
            (_, false) if front => FRONT,
            (_, true) => SMALL_PROFILE,
            (_, false) => PROFILE,
        };
        let flip = match activity {
            Activity::Walking => motion.facing == Facing::Left,
            _ => seed.is_multiple_of(2),
        };
        let hop = matches!(activity, Activity::Walking | Activity::Celebrating)
            && frame.is_multiple_of(2);
        let width = pattern[0].len();
        let x = usize::try_from(motion.point.x).expect("garden column");
        let floor =
            (usize::try_from(motion.point.y).expect("garden row") + size.dimensions().1) * 2;
        // Stagger feet within a plot without borrowing from adjacent targets.
        let offset = match activity {
            Activity::Sleeping => 4 + usize::try_from(seed % 4).expect("small offset"),
            Activity::Waiting
            | Activity::Interrupted
            | Activity::Celebrating
            | Activity::Drinking
            | Activity::Eating => 0,
            _ => 1 + usize::try_from(seed % 3).expect("small offset"),
        };
        let bottom = floor - offset - usize::from(hop);
        let y = bottom - pattern.len();
        if bottom < floor {
            let start = bottom * self.width + x;
            for dot in &mut self.dots[start + 1..start + width - 1] {
                *dot = dot.map(|c| c / 2);
            }
        }

        // Only substitute rows within the silhouette. A blink or a raised
        // paw never changes the clickable rectangle or obscures the badge.
        if tick != 0 && matches!(activity, Activity::Waiting | Activity::Looking) {
            let mut pose = [b"" as &[u8]; FRONT.len()];
            let rows = &mut pose[..pattern.len()];
            rows.copy_from_slice(pattern);
            animate_face(rows, activity, seed, tick, small);
            self.stamp(x, y, rows, flip, fur);
        } else {
            self.stamp(x, y, pattern, flip, fur);
        }

        let mark = match activity {
            Activity::Waiting => Some((
                if small { SMALL_QUESTION } else { QUESTION },
                [255, 205, 74],
            )),
            Activity::Interrupted => Some((ALERT, [255, 107, 121])),
            Activity::Celebrating => Some((SPARK, [255, 240, 122])),
            Activity::Eating => Some((LEAF, [126, 217, 88])),
            Activity::Drinking => Some((DROP, [109, 216, 255])),
            _ => None,
        };
        let mut top = y;
        if let Some((symbol, color)) = mark {
            let gap = activity != Activity::Waiting && !(small && hop);
            top -= symbol.len() + usize::from(gap);
            self.stamp(x + (width - symbol[0].len()) / 2, top, symbol, false, color);
        }
        Area {
            x,
            y: top / 2,
            width,
            height: bottom.div_ceil(2) - top / 2,
        }
    }
}

fn animate_face(rows: &mut [&[u8]], activity: Activity, seed: u64, tick: u64, small: bool) {
    use super::super::LIFESTYLE_CYCLE_TICKS;
    // Looking spans the last ten ticks and the first thirty of the local
    // cycle. Every rabbit gets one wash, regardless of its random start.
    let phase = if activity == Activity::Looking {
        (tick + seed % LIFESTYLE_CYCLE_TICKS + 10) % LIFESTYLE_CYCLE_TICKS / 2
    } else {
        (tick / 2 + seed % 30) % 30
    };
    let eyes = if small { 4 } else { 6 };
    let wash = activity == Activity::Looking && (11..=15).contains(&phase);
    if phase == 3 || wash {
        rows[eyes] = if small { b"###www###" } else { b"#w##www##s#" };
    }
    if (7..=8).contains(&phase) {
        rows[0] = if small { b"##...##.." } else { b".##....##.." };
        rows[1] = if small { b"#p#.#p#.." } else { b".#pw#.#ww#." };
    }
    if wash {
        let raised = (12..=14).contains(&phase);
        if small {
            rows[5] = if raised { b"#psw#wsp#" } else { b"#wpw#wps#" };
            rows[6] = b".#wsssw#.";
        } else {
            rows[7] = if raised {
                b"#psww#wwsp#"
            } else {
                b"#wpww#wwps#"
            };
            rows[8] = if raised {
                b".#wsswssw#."
            } else {
                b".#swwwwws#."
            };
            rows[9] = b".#wsswssw#.";
        }
    }
}

const SMALL_FRONT: &[&[u8]] = &[
    b".##..##..",
    b".#p#.#p#.",
    b".#wwwww#.",
    b"#wwwwwws#",
    b"#w#www#w#",
    b"#wpw#wps#",
    b".#swwws#.",
    b"..#####..",
];
const SMALL_PROFILE: &[&[u8]] = &[
    b"..##.##..",
    b"..#p#p#..",
    b"..#wwww#.",
    b".#wwww#w#",
    b"##wwwpws#",
    b"#swwwww#.",
    b".#ws#sw#.",
    b"..##.##..",
];
const SMALL_REST: &[&[u8]] = &[
    b"...##.##.",
    b"..#wp#p#.",
    b".#wwwwww#",
    b"#sww##ww#",
    b".#sswpws#",
    b"..######.",
];
const SMALL_QUESTION: &[&[u8]] = &[
    b".wwwww.", b"ww###ww", b"wwww#ww", b"www#www", b"wwwwwww", b".ww#ww.",
];
