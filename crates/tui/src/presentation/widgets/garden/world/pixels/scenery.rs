//! Stretch the landscape to the viewport, but place the cottage and the
//! celestial bodies in destination dots so their proportions do not change.

use chrono::{NaiveTime, Timelike};

use super::{Rgb, Scene, current_appearance, lake};

impl Scene {
    pub(super) fn new(width: usize, rows: usize, time: NaiveTime, tick: u64) -> Self {
        let height = rows * 2;
        let light = Light::at(time, width, height);
        let mut swatches = lake::SWATCHES;
        if !current_appearance().true_color {
            for (swatch, night) in swatches.iter_mut().zip(lake::NIGHT_256) {
                swatch[0] = night;
            }
        }
        let palette = swatches.map(|swatch| light.color(swatch));
        let phase = usize::try_from(tick).expect("canonical garden tick");
        let mut dots = Vec::with_capacity(width * height);
        for y in 0..height {
            let v = y * lake::HEIGHT / height;
            for x in 0..width {
                let u = x * lake::WIDTH / width;
                let index = tile(u, v, light.hour, phase);
                let base = palette[usize::from(index - b'A')];
                dots.push(light.pixel(index, base, x, y, phase));
            }
        }

        let cabin = if width >= 90 && height >= 60 {
            lake::CABIN
        } else {
            lake::SMALL_CABIN
        };
        let left = 89 * width / lake::WIDTH - cabin[0].len() / 2;
        let top = 33 * height / lake::HEIGHT - cabin.len();
        for (dy, line) in cabin.iter().enumerate() {
            for (dx, &index) in line.iter().enumerate() {
                if index != b'.' {
                    dots[(top + dy) * width + left + dx] = palette[usize::from(index - b'A')];
                }
            }
        }
        Self { width, rows, dots }
    }
}

// Sample only the moving layer at its offset. Cloud edges stop at the ridge,
// and the flower heads move one dot while their stems stay rooted.
fn tile(u: usize, v: usize, hour: u32, tick: usize) -> u8 {
    let row = lake::LANDSCAPE[v];
    let index = row[u];
    if (8..16).contains(&hour) && matches!(index, b'A'..=b'I') {
        let drift = tick.min(300 - tick) / 24;
        let shifted = row[u.saturating_sub(drift)];
        if matches!(shifted, b'H' | b'I') {
            return shifted;
        }
        if matches!(index, b'H' | b'I') {
            return b'A' + u8::try_from(v / 4).expect("sky row");
        }
    }
    if (5..8).contains(&hour) && v >= 36 && (tick / 8 + v / 8) % 9 == 1 {
        let shifted = row[u.saturating_sub(1)];
        let petal = |c| matches!(c, b'g' | b'h' | b'l' | b'p' | b'q');
        if (petal(index) || petal(shifted)) && !matches!(index, b'b' | b'c') {
            return shifted;
        }
    }
    index
}

struct Light {
    from: usize,
    to: usize,
    weight: u32,
    hour: u32,
    darkness: u32,
    night: bool,
    width: usize,
    x: usize,
    y: usize,
    radius: usize,
    reflection: bool,
}

impl Light {
    fn at(time: NaiveTime, width: usize, height: usize) -> Self {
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
        let elevation = 8 + (15 * distance * distance + 64_800) / 129_600;
        Self {
            from,
            to,
            weight: (minute - start) * 256 / (end - start),
            hour: time.hour(),
            darkness: minute.abs_diff(720).saturating_sub(330).min(120) * 256 / 120,
            night: !(360..1080).contains(&minute),
            width,
            x: (34 * 720 + 42 * phase) * width / (720 * lake::WIDTH),
            y: (elevation * height + lake::HEIGHT / 2) / lake::HEIGHT,
            radius: (6 * width / lake::WIDTH).min(6 * height / lake::HEIGHT),
            reflection: elevation < 21,
        }
    }

    fn color(&self, swatch: [Rgb; 4]) -> Rgb {
        blend(swatch[self.from], swatch[self.to], self.weight)
    }

    fn pixel(&self, index: u8, base: Rgb, x: usize, y: usize, tick: usize) -> Rgb {
        let seed = (x * 173 + y * 83 + x * y * 31) % 997;
        let shimmer = (tick / 4 + seed) % 15;
        let glow = if self.night {
            [255, 238, 197]
        } else {
            [255, 252, 211]
        };
        match index {
            b'A'..=b'I' => {
                let dx = x.abs_diff(self.x);
                let dy = y.abs_diff(self.y);
                let distance = dx * dx + dy * dy;
                let radius = self.radius * (self.radius + 1);
                if distance < radius {
                    if self.night && y > self.y + self.radius / 3 {
                        return [255, 218, 167];
                    }
                    return glow;
                }
                if (5..8).contains(&self.hour) && bird(x, y, self.width, tick) {
                    return [74, 63, 96];
                }
                if index >= b'H' {
                    return base;
                }
                if distance < radius * 2 {
                    return base.map(|c| c.saturating_add(16));
                }
                if self.darkness == 256
                    && let Some(weight) = meteor(x, y, self.width, tick)
                {
                    return blend(base, [255, 244, 213], weight);
                }
                if seed < 26 && shimmer < 12 {
                    // Brighter stars appear first at dusk and fade last at dawn.
                    let threshold = u32::try_from(seed).expect("star index") * 8;
                    let strength = self.darkness.saturating_sub(threshold).min(48);
                    let star = if shimmer < 4 {
                        [255, 238, 197]
                    } else {
                        [166, 169, 217]
                    };
                    return blend(base, star, strength * 256 / 48);
                }
            }
            b'M'..=b'Q' if self.reflection => {
                let wave = (y * 3 + tick.div_ceil(4)) % 5;
                if x.abs_diff(self.x + wave - 2) < self.radius / 2 + y % 3 {
                    return if self.night && y.is_multiple_of(2) {
                        [238, 174, 172]
                    } else {
                        glow
                    };
                }
            }
            b'V'..=b'_' if seed < 4 && shimmer < 6 => {
                return blend(base, [241, 220, 140], self.darkness);
            }
            _ => {}
        }
        base
    }
}

fn blend(a: Rgb, b: Rgb, weight: u32) -> Rgb {
    [0, 1, 2].map(|c| {
        let value = u32::from(a[c]) * (256 - weight) + u32::from(b[c]) * weight;
        u8::try_from(value / 256).expect("weighted average of two bytes")
    })
}

/// Two birds cross once per cycle. The second follows a little lower.
fn bird(x: usize, y: usize, width: usize, tick: usize) -> bool {
    if !(30..150).contains(&tick) {
        return false;
    }
    let flight = (tick - 30) * (width + 16) / 120;
    [0, 1].into_iter().any(|i| {
        let dx = (x + 3 + i * 9).abs_diff(flight);
        let baseline = 3 + i * 2 + (tick / 30) % 2;
        let wings = (tick / 4 + i) % 2;
        dx <= 2 && y + dx.saturating_sub(wings) == baseline
    })
}

/// A short streak in the upper sky, with a fading tail.
fn meteor(x: usize, y: usize, width: usize, tick: usize) -> Option<u32> {
    if !(186..198).contains(&tick) {
        return None;
    }
    let step = (tick - 186) / 2;
    let head = width * 3 / 4 - 2 * step;
    let tail = x.checked_sub(head)?;
    if tail > 5 || y + tail / 2 != 2 + step {
        return None;
    }
    Some(256 - 42 * u32::try_from(tail).expect("short tail"))
}
