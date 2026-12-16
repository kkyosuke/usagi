//! A terminal cell carries two pixels. All motion and click rectangles stay
//! in cell coordinates. Only the artwork and the final SGR writer use pixels.

mod lake;

use std::fmt::Write;

use chrono::{NaiveTime, Timelike};

use super::super::sidebar::ViewOptions;
use super::{
    ANIMATION_CYCLE_TICKS, Activity, Area, DispatchAgentStatus, FOOTER_ROWS, Facing, GardenFrame,
    GardenSession, HEADER_ROWS, Motion, SIDE_PADDING, SessionLifecycle, Style, agent_motion, grid,
    observed_agents, pad_to_width, roaming_places, stable_hash,
};
use crate::presentation::theme::current_appearance;

const SPRITE: (usize, usize) = (12, 9);
type Rgb = [u8; 3];

pub(in super::super) fn fits(height: usize, width: usize, sessions: &[GardenSession]) -> bool {
    let count = sessions
        .iter()
        .filter(|s| s.agents_observed)
        .map(|s| s.agents.len())
        .sum::<usize>();
    let rows = height.saturating_sub(HEADER_ROWS + FOOTER_ROWS);
    !current_appearance().no_color
        && rows >= SPRITE.1 * 2
        && count <= ((width - 2 * SIDE_PADDING) / SPRITE.0) * (rows.div_ceil(2) / SPRITE.1)
}

/// Pair consecutive ticks without rendering a whole landscape just to
/// compare the frame keys. Tick zero is also the static pose.
pub(in super::super) fn canonical_tick(tick: u64, reduced: bool) -> u64 {
    let tick = tick % ANIMATION_CYCLE_TICKS;
    if reduced {
        0
    } else {
        tick.saturating_sub(u64::from(tick.is_multiple_of(2)))
    }
}

pub(in super::super) fn render(
    height: usize,
    width: usize,
    sessions: &[GardenSession],
    options: ViewOptions,
    time: NaiveTime,
) -> GardenFrame {
    let tick = canonical_tick(options.tick, options.reduced_motion);
    let mut scene = Scene::new(
        width - 2 * SIDE_PADDING,
        height - HEADER_ROWS - FOOTER_ROWS,
        time,
        tick,
    );
    let meadow = Area {
        x: 0,
        y: scene.rows / 2,
        width: scene.width,
        height: scene.rows.div_ceil(2),
    };
    let agents = observed_agents(sessions).collect::<Vec<_>>();
    // Prefer space between neighbours when there is room for a second row.
    let spacing = (SPRITE.0 * 2, SPRITE.1);
    let minimum = if agents.len() <= (meadow.width / spacing.0) * (meadow.height / spacing.1) {
        spacing
    } else {
        SPRITE
    };
    let areas = grid(meadow, agents.len(), minimum);
    let mut hitboxes = Vec::with_capacity(agents.len());
    for ((session, agent), mut area) in agents.into_iter().zip(areas) {
        // Leave the edge of the meadow clear when the layout allows it.
        let inset = (area.width - SPRITE.0) / 6;
        area.x += inset;
        area.width -= 2 * inset;
        area.height -= (area.height - SPRITE.1).min(2);
        let seed = stable_hash(&agent.runtime_id.as_str());
        let mut places = roaming_places(area, SPRITE);
        // Keep a resting or waiting rabbit away from the edge of a large plot.
        places.home.x += super::coordinate((area.width - SPRITE.0) / 2);
        places.home.y -= super::coordinate((area.height - SPRITE.1) / 2);
        let mut motion = agent_motion(
            agent.phase,
            session.agent_status,
            session.pr_merged,
            places,
            tick,
            seed,
            options.reduced_motion,
        );
        if session.lifecycle != SessionLifecycle::Available
            || session.agent_status == Some(DispatchAgentStatus::Starting)
        {
            motion.point = places.home;
            motion.activity = match session.lifecycle {
                SessionLifecycle::Failed => Activity::Interrupted,
                SessionLifecycle::Deleting => Activity::Sleeping,
                _ => Activity::Working,
            };
        }
        let mut target = scene.rabbit(motion, seed, tick).hitbox(session);
        target.agent = Some(agent.runtime_id);
        hitboxes.push(target);
    }

    // The sidebar compositor supplies the full-width header and footer.
    let mut rows = Vec::with_capacity(height);
    rows.push(String::new());
    let clock = format!(
        "  {:02}:{:02}  {}",
        time.hour(),
        time.minute(),
        match time.hour() {
            5..=7 => "Dawn",
            8..=15 => "Day",
            16..=18 => "Dusk",
            _ => "Night",
        }
    );
    rows.push(pad_to_width(&Style::new().dim().paint(&clock), width));
    scene.write_rows(&mut rows, current_appearance().true_color);
    if sessions.is_empty() {
        rows[1] = super::super::centered(
            width,
            &Style::new().dim().paint("No sessions in the garden"),
        );
    }
    rows.push(String::new());
    GardenFrame { rows, hitboxes }
}

struct Scene {
    width: usize,
    rows: usize,
    dots: Vec<Rgb>,
}

impl Scene {
    fn new(width: usize, rows: usize, time: NaiveTime, tick: u64) -> Self {
        let light = Light::at(time);
        let mut swatches = lake::SWATCHES;
        if !current_appearance().true_color {
            for (swatch, night) in swatches.iter_mut().zip(lake::NIGHT_256) {
                swatch[0] = night;
            }
        }
        let palette = swatches.map(|swatch| light.color(swatch));
        let mut dots = Vec::with_capacity(width * rows * 2);
        let phase = usize::try_from(tick % ANIMATION_CYCLE_TICKS).expect("bounded tick");
        for y in 0..rows * 2 {
            let v = y * lake::HEIGHT / (rows * 2);
            for x in 0..width {
                let u = x * lake::WIDTH / width;
                let index = lake::LANDSCAPE[v][u];
                let base = palette[usize::from(index - b'A')];
                dots.push(light.pixel(index, base, u, v, phase));
            }
        }
        Self { width, rows, dots }
    }

    fn write_rows(&self, rows: &mut Vec<String>, true_color: bool) {
        let padding = " ".repeat(SIDE_PADDING);
        for pair in self.dots.chunks_exact(2 * self.width) {
            let (top, bottom) = pair.split_at(self.width);
            let mut line = padding.clone();
            let mut previous = None;
            for (&upper, &lower) in top.iter().zip(bottom) {
                if previous != Some((upper, lower)) {
                    // Reset each run separately so an incremental frame span
                    // can replay either colour without inheriting earlier SGR.
                    line.push_str("\x1b[0m");
                    // Paint the top with the cell background. Lower blocks
                    // avoid the thin gaps above upper blocks in Menlo.
                    if upper != lower {
                        color(&mut line, 38, lower, true_color);
                    }
                    color(&mut line, 48, upper, true_color);
                    previous = Some((upper, lower));
                }
                line.push(if upper == lower { ' ' } else { '▄' });
            }
            line.push_str("\x1b[0m");
            line.push_str(&padding);
            rows.push(line);
        }
    }
}

fn color(line: &mut String, plane: u8, [r, g, b]: Rgb, true_color: bool) {
    if true_color {
        write!(line, "\x1b[{plane};2;{r};{g};{b}m")
    } else if r.max(g).max(b) < 80 {
        // The cube has no intermediate shades below 95. Use the finer
        // grey ramp (8, 18, 28, …) for silhouettes and shadows.
        let grey = (r + g + b) / 3;
        let index = 232 + grey.saturating_sub(3) / 10;
        write!(line, "\x1b[{plane};5;{index}m")
    } else {
        // xterm's six levels are 0, 95, 135, 175, 215 and 255.
        let level = |c: u8| {
            if c < 48 {
                0
            } else {
                1 + c.saturating_sub(75) / 40
            }
        };
        let index = 16 + 36 * level(r) + 6 * level(g) + level(b);
        write!(line, "\x1b[{plane};5;{index}m")
    }
    .expect("writing to String");
}

struct Light {
    from: usize,
    to: usize,
    weight: u32,
    night: bool,
    x: usize,
    y: usize,
}

impl Light {
    fn at(time: NaiveTime) -> Self {
        let minute = time.num_seconds_from_midnight() / 60;
        // Fixed civil hours deliberately avoid any location or network input.
        let (from, to, start, end) = match minute {
            270..375 => (0, 1, 270, 375),
            375..540 => (1, 2, 375, 540),
            540..900 => (2, 2, 540, 900),
            900..1050 => (2, 3, 900, 1050),
            1050..1170 => (3, 0, 1050, 1170),
            _ => (0, 0, 0, 1440),
        };
        let phase = usize::try_from((minute + 360) % 720).expect("minutes in half a day");
        let distance = phase.abs_diff(360);
        Self {
            from,
            to,
            weight: (minute - start) * 256 / (end - start),
            night: !(360..1080).contains(&minute),
            x: 34 + (42 * phase + 360) / 720,
            y: 8 + (15 * distance * distance + 64_800) / 129_600,
        }
    }

    fn color(&self, swatch: [Rgb; 4]) -> Rgb {
        let a = swatch[self.from];
        let b = swatch[self.to];
        [0, 1, 2].map(|c| {
            let value = u32::from(a[c]) * (256 - self.weight) + u32::from(b[c]) * self.weight;
            u8::try_from(value / 256).expect("weighted average of two bytes")
        })
    }

    fn pixel(&self, index: u8, base: Rgb, x: usize, y: usize, tick: usize) -> Rgb {
        let dx = x.abs_diff(self.x);
        let dy = y.abs_diff(self.y);
        let seed = (x * 173 + y * 83 + x * y * 31) % 997;
        let shimmer = (tick / 4 + seed) % 15;
        let glow = if self.night {
            [255, 238, 197]
        } else {
            [255, 252, 211]
        };
        match index {
            b'A'..=b'G' => {
                let radius = dx * dx + dy * dy;
                if radius <= 41 {
                    if self.night && y > self.y + 2 {
                        return [255, 218, 167];
                    }
                    return glow;
                }
                if radius < 87 {
                    return base.map(|c| c.saturating_add(16));
                }
                if self.night && seed < 26 && shimmer < 12 {
                    return if shimmer < 4 { glow } else { [166, 169, 217] };
                }
            }
            b'M'..=b'Q' if self.y < 21 => {
                let wave = (y * 3 + tick.div_ceil(4)) % 5;
                if x.abs_diff(self.x + wave - 2) < 3 + y % 3 {
                    return if self.night && y.is_multiple_of(2) {
                        [238, 174, 172]
                    } else {
                        glow
                    };
                }
            }
            b'V'..=b'_' if self.night && seed < 4 && shimmer < 6 => return [241, 220, 140],
            _ => {}
        }
        base
    }
}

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

    fn rabbit(&mut self, motion: Motion, seed: u64, tick: u64) -> Area {
        let fur = FUR[usize::try_from(seed % 5).expect("one of five colours")];
        let frame = tick / 4 + seed % 5;
        let activity = motion.activity;
        let pattern = match activity {
            Activity::Sleeping => REST,
            Activity::Waiting
            | Activity::Interrupted
            | Activity::Celebrating
            | Activity::Looking => FRONT,
            _ => PROFILE,
        };
        let flip = match activity {
            Activity::Walking => motion.facing == Facing::Left,
            _ => seed.is_multiple_of(2),
        };
        let hop = matches!(activity, Activity::Walking | Activity::Celebrating)
            && frame.is_multiple_of(2);
        let width = pattern[0].len();
        let x = usize::try_from(motion.point.x).expect("garden column");
        let floor = (usize::try_from(motion.point.y).expect("garden row") + SPRITE.1) * 2;
        // Stagger the feet inside the reserved plot. Sleeping rabbits have
        // room to rest above the foreground flowers, clear of the key hints.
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
        self.stamp(x, y, pattern, flip, fur);
        let mark = match activity {
            Activity::Waiting => Some((QUESTION, [255, 205, 74])),
            Activity::Interrupted => Some((ALERT, [255, 107, 121])),
            Activity::Celebrating => Some((SPARK, [255, 240, 122])),
            Activity::Eating => Some((LEAF, [158, 240, 107])),
            Activity::Drinking => Some((DROP, [109, 216, 255])),
            _ => None,
        };
        if matches!(activity, Activity::Waiting | Activity::Looking) && frame % 6 == 5 {
            self.stamp(x + 1, y, &[b".ww.", b"wpw."], false, fur);
        }
        let mut top = y;
        if let Some((symbol, color)) = mark {
            top -= symbol.len() + usize::from(activity != Activity::Waiting);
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
