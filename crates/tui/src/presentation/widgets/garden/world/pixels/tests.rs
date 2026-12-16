use super::super::{Facing, Point};
use super::*;

fn at(hour: u32, minute: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, minute, 0).unwrap()
}

#[test]
fn sun_and_moon_stay_round_and_reflect_below_the_disc() {
    for (width, rows) in [(112, 36), (112, 21), (60, 36), (60, 18)] {
        for (hour, color) in [(12, [255, 252, 211]), (0, [255, 238, 197])] {
            let scene = Scene::new(width, rows, at(hour, 0), 0);
            let centre = 55 * width / 112;
            let y = (8 * rows * 2 + 36) / 72;
            let disc = |x: usize, y: usize| {
                let dot = scene.dots[y * width + x];
                dot == color || dot == [255, 218, 167]
            };
            let diameter = 2 * (6 * width / 112).min(6 * rows * 2 / 72) + 1;
            assert!(
                (0..diameter)
                    .all(|d| disc(centre + d - diameter / 2, y)
                        && disc(centre, y + d - diameter / 2))
            );
            assert!(!disc(centre + diameter / 2 + 1, y));
            assert!(!disc(centre, y + diameter / 2 + 1));
            assert!(
                (rows * 2 * 28 / 72..rows)
                    .any(|v| disc(centre, v) || scene.dots[v * width + centre] == [238, 174, 172])
            );
        }
    }
}

#[test]
fn scenery_moves_in_its_time_window_and_reduced_motion_freezes_it() {
    let scene = |hour, tick| Scene::new(112, 36, at(hour, 30), tick);
    let morning = scene(6, 69);
    let day = scene(12, 69);
    let night = scene(22, 193);
    let bird = [74, 63, 96];
    assert!(morning.dots.contains(&bird));
    assert!(!day.dots.contains(&bird));
    assert!(!scene(6, 0).dots.contains(&bird));
    assert!(night.dots.contains(&[255, 244, 213]));
    assert!(!scene(22, 0).dots.contains(&[255, 244, 213]));
    assert!(!scene(12, 193).dots.contains(&[255, 244, 213]));
    let meadow = 112 * 38..112 * 70;
    let petals = scene(6, 0).dots[meadow.clone()].to_vec();
    assert!(
        (1..75)
            .step_by(4)
            .any(|t| scene(6, t).dots[meadow.clone()] != petals)
    );
    assert_eq!(scene(12, 0).dots[meadow.clone()], day.dots[meadow]);
    assert_ne!(scene(12, 0).dots[..112 * 12], day.dots[..112 * 12]);
    for hour in [6, 12, 17, 22] {
        let still = |tick| scene(hour, canonical_tick(tick, true)).dots;
        assert_eq!(still(69), still(193));
    }
}

#[test]
fn all_gestures_and_badges_fit_their_reserved_rectangle() {
    for size in [Size::Regular, Size::Small] {
        let (width, rows) = size.dimensions();
        let pose = |activity, tick, seed| {
            let mut scene = Scene {
                width,
                rows,
                dots: vec![[0, 0, 0]; width * rows * 2],
            };
            let motion = Motion {
                activity,
                point: Point { x: 0, y: 0 },
                facing: Facing::Left,
            };
            let hit = scene.rabbit(motion, seed, tick, size);
            assert!(hit.x + hit.width <= width && hit.y + hit.height <= rows);
            for (i, dot) in scene.dots.iter().enumerate() {
                if *dot != [0, 0, 0] {
                    assert!(
                        i % width < hit.width
                            && (hit.y..hit.y + hit.height).contains(&(i / width / 2))
                    );
                }
            }
            (hit, scene.dots)
        };
        for activity in [
            Activity::Sleeping,
            Activity::Waiting,
            Activity::Walking,
            Activity::Looking,
            Activity::Drinking,
            Activity::Eating,
            Activity::Interrupted,
            Activity::Celebrating,
            Activity::Working,
        ] {
            for seed in 0..4 {
                for tick in (0..300).step_by(2) {
                    pose(activity, tick, seed);
                }
            }
        }
        let idle = pose(Activity::Looking, 0, 0);
        for tick in [297, 5, 13, 17] {
            let gesture = pose(Activity::Looking, tick, 0);
            assert_eq!(idle.0, gesture.0);
            assert_ne!(idle.1, gesture.1);
        }
        assert_eq!(
            pose(Activity::Sleeping, 0, 0),
            pose(Activity::Sleeping, 17, 0)
        );
    }
}

#[test]
fn windows_warm_at_dusk_and_stars_fade_in_at_different_times() {
    let scene = |h, m| Scene::new(112, 36, at(h, m), 1);
    let day = scene(12, 0);
    let dusk = scene(17, 30);
    let first = scene(18, 0);
    let night = scene(19, 30);
    let window = 29 * 112 + 92;
    assert!(day.dots[window][0] < dusk.dots[window][0]);
    assert!(dusk.dots[window][1] < night.dots[window][1]);
    // The upper left star is the first to light up. Other points in the
    // same strip of clear sky are still fading in after sunset.
    assert_ne!(dusk.dots[0], night.dots[0]);
    assert_eq!(first.dots[0], night.dots[0]);
    let stars = |frame: &Scene| {
        frame.dots[..112 * 5]
            .iter()
            .filter(|&&c| matches!(c, [255, 238, 197] | [166, 169, 217]))
            .count()
    };
    assert!(stars(&first) < stars(&night));
}
