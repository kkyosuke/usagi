//! A terminal cell carries two pixels. All motion and click rectangles stay
//! in cell coordinates. Only the artwork and the final SGR writer use pixels.

mod lake;
mod rabbit;
mod scenery;

use std::fmt::Write;

use chrono::{NaiveTime, Timelike};

use super::super::sidebar::ViewOptions;
use super::{
    ANIMATION_CYCLE_TICKS, Activity, Area, DispatchAgentStatus, FOOTER_ROWS, GardenFrame,
    GardenSession, HEADER_ROWS, Motion, SIDE_PADDING, SessionLifecycle, Style, agent_motion, grid,
    observed_agents, pad_to_width, roaming_places, stable_hash,
};
use crate::presentation::theme::current_appearance;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in super::super) enum Size {
    Regular,
    Small,
}

impl Size {
    const fn dimensions(self) -> (usize, usize) {
        match self {
            Self::Regular => (12, 9),
            Self::Small => (9, 7),
        }
    }
}

type Rgb = [u8; 3];

pub(in super::super) fn size(
    height: usize,
    width: usize,
    sessions: &[GardenSession],
) -> Option<Size> {
    let count = sessions
        .iter()
        .filter(|s| s.agents_observed)
        .map(|s| s.agents.len())
        .sum::<usize>();
    let rows = height.saturating_sub(HEADER_ROWS + FOOTER_ROWS);
    if current_appearance().no_color || rows < 18 {
        return None;
    }
    [Size::Regular, Size::Small].into_iter().find(|size| {
        let (w, h) = size.dimensions();
        count <= ((width - 2 * SIDE_PADDING) / w) * (rows.div_ceil(2) / h)
    })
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
    size: Size,
) -> GardenFrame {
    let tick = canonical_tick(options.tick, options.reduced_motion);
    let sprite = size.dimensions();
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
    let spacing = (sprite.0 * 2, sprite.1);
    let minimum = if agents.len() <= (meadow.width / spacing.0) * (meadow.height / spacing.1) {
        spacing
    } else {
        sprite
    };
    let areas = grid(meadow, agents.len(), minimum);
    let mut hitboxes = Vec::with_capacity(agents.len());
    for ((session, agent), mut area) in agents.into_iter().zip(areas) {
        // Leave the edge of the meadow clear when the layout allows it.
        let inset = (area.width - sprite.0) / 6;
        area.x += inset;
        area.width -= 2 * inset;
        area.height -= (area.height - sprite.1).min(2);
        let seed = stable_hash(&agent.runtime_id.as_str());
        let mut places = roaming_places(area, sprite);
        // Keep a resting or waiting rabbit away from the edge of a large plot.
        places.home.x += super::coordinate((area.width - sprite.0) / 2);
        places.home.y -= super::coordinate((area.height - sprite.1) / 2);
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
        let mut target = scene.rabbit(motion, seed, tick, size).hitbox(session);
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

#[cfg(test)]
mod tests;
