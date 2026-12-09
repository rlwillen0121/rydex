//! A pair of racing filaments writes the wordmark. Its ink then flies into the welcome badge.
mod phosphor;
mod wordmark;

use std::f32::consts::{PI, TAU};
use std::sync::LazyLock;

use ratatui::Frame;
use ratatui::layout::Rect;

use phosphor::Phosphor;

type Point = (f32, f32);
pub(super) const LANDING: u8 = crate::brand::STARTUP_FRAMES - 1;

struct Grain {
    letter: Point,
    badge: Point,
    lane: f32,
}

fn hash(mut number: u32) -> u32 {
    number ^= number >> 16;
    number = number.wrapping_mul(0x7feb352d);
    number ^ (number >> 15)
}

// A single fixed sample cloud supplies both silhouettes, so the final R is made of
// the exact same ink as the five letters. Build it lazily, once per process.
static INK: LazyLock<Vec<Grain>> = LazyLock::new(|| {
    let mut badge = Vec::new();
    for (row, line) in crate::brand::LOGO.iter().enumerate() {
        for (col, glyph) in line.chars().enumerate() {
            for y in 0..4 {
                if glyph == '█' || (glyph == '▀' && y < 2) || (glyph == '▄' && y >= 2) {
                    for x in 0..2 {
                        badge.push(((col * 2 + x) as f32, (row * 4 + y) as f32));
                    }
                }
            }
        }
    }
    badge.sort_unstable_by_key(|&(x, y)| hash(x as u32 + 24 * y as u32));
    let mut ink = Vec::new();
    for glyph in wordmark::LETTERS {
        let min_x = glyph[0].iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let max_x = glyph[0].iter().map(|p| p.0).fold(0., f32::max);
        for col in (min_x * 3.).floor() as i32..(max_x * 3.).ceil() as i32 {
            for row in 0..(wordmark::HEIGHT * 3.).ceil() as i32 {
                let p = ((col as f32 + 0.5) / 3., (row as f32 + 0.5) / 3.);
                if glyph
                    .iter()
                    .fold(false, |inside, ring| inside ^ contains(ring, p))
                {
                    let index = ink.len();
                    ink.push(Grain {
                        letter: p,
                        badge: badge[index % badge.len()],
                        lane: (hash(index as u32) % 1000) as f32 / 999.,
                    });
                }
            }
        }
    }
    ink
});

fn contains(ring: &[Point], (x, y): Point) -> bool {
    let mut inside = false;
    let mut a = ring[ring.len() - 1];
    for &b in ring {
        if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
        a = b;
    }
    inside
}

fn phase(t: f32, start: f32, end: f32) -> f32 {
    ((t - start) / (end - start)).clamp(0., 1.)
}

fn smooth(t: f32) -> f32 {
    t * t * (3. - 2. * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

struct Stage {
    size: Point,
    center: Point,
    scale: f32,
    dock: Point,
}

impl Stage {
    fn flight(&self, grain: &Grain, t: f32) -> Point {
        let (x, y) = grain.letter;
        let from = (
            self.center.0 + (x - wordmark::WIDTH * 0.5) * self.scale,
            self.center.1 + (y - wordmark::HEIGHT * 0.5) * self.scale,
        );
        let to = (self.dock.0 + grain.badge.0, self.dock.1 + grain.badge.1);
        let sweep = x / wordmark::WIDTH;
        let launch = 0.61 + 0.10 * sweep + 0.015 * grain.lane;
        let f = smooth(phase(t, launch, 0.91));
        if f == 0. {
            return from;
        }
        let arc = 4. * f * (1. - f);
        (
            lerp(from.0, to.0, f) + arc * self.size.0 * (0.14 + 0.12 * sweep),
            lerp(from.1, to.1, f) + arc * self.size.1 * (0.11 + 0.32 * sweep - 0.10 * grain.lane),
        )
    }

    fn ribbon(&self, angle: f32, lane: f32, fade: f32) -> Point {
        let x = angle.cos();
        let y = (2. * angle + 0.42).sin();
        (
            self.center.0 + self.size.0 * (0.43 * x + 0.018 * lane * angle.sin()),
            self.center.1 + self.size.1 * (0.28 * y + 0.065 * x + 0.023 * lane) * fade,
        )
    }
}

fn draw_filaments(screen: &mut Phosphor, stage: &Stage, t: f32) {
    let fade = 1. - smooth(phase(t, 0.30, 0.60));
    if fade == 0. {
        return;
    }
    // Two writing heads counter-rotate around a banked figure eight. Offset
    // filaments turn edge-on at the crossing and open up again around its ends.
    let turn = TAU * (0.04 + 1.10 * smooth(phase(t, -0.14, 0.54)));
    for side in [0., PI] {
        for lane in -2..=2 {
            let lane = lane as f32;
            let head = side + turn + lane * 0.038;
            let mut last = stage.ribbon(head, lane, fade);
            let length = 1.30 + 1.45 * phase(t, 0., 0.22);
            for step in 1..=56 {
                let tail = step as f32 / 56.;
                let p = stage.ribbon(head - length * tail, lane, fade);
                let light = fade * (1.0 - tail).powi(2) * (0.98 - 0.24 * lane.abs());
                screen.line(last, p, light);
                last = p;
            }
        }
    }
}

pub(super) fn draw(frame: &mut Frame<'_>, body: Rect, tick: u8, badge: Option<Rect>) {
    // Bound work on wall-sized terminals. The viewport follows the ink into
    // its corner, leaving the composer at its real terminal position throughout.
    let t = tick as f32 / (crate::brand::STARTUP_FRAMES - 1) as f32;
    let w = body.width.min(148);
    let h = body.height.min(38);
    let travel = smooth(phase(t, 0.62, 0.91));
    let x = (f32::from(body.width - w) * 0.5 * (1. - travel)).round() as u16;
    let y = (f32::from(body.height - h) * 0.5 * (1. - travel)).round() as u16;
    let viewport = Rect::new(body.x + x, body.y + y, w, h);
    let size = (f32::from(w) * 2., f32::from(h) * 4.);
    let dock = badge.map_or((2., 4.), |r| {
        (
            (i32::from(r.x) - i32::from(viewport.x)) as f32 * 2.,
            (i32::from(r.y) - i32::from(viewport.y)) as f32 * 4.,
        )
    });
    let stage = Stage {
        size,
        scale: (size.0 * 0.77 / wordmark::WIDTH).min(size.1 * 0.38 / wordmark::HEIGHT),
        center: (size.0 * 0.5, size.1 * 0.47),
        dock,
    };
    let mut screen = Phosphor::new(w, h);
    draw_filaments(&mut screen, &stage, t);
    let reveal = phase(t, 0.14, 0.46) * 1.35 - 0.16;
    // Each stroke lights at its cutting edge, then cools to the selected neon.
    for (i, grain) in INK.iter().enumerate() {
        let across = grain.letter.0 / wordmark::WIDTH;
        let cut = reveal - across - grain.letter.1 / wordmark::HEIGHT * 0.032;
        if cut < 0. {
            continue;
        }
        let p = stage.flight(grain, t);
        let bevel = 1. - grain.letter.1 / wordmark::HEIGHT;
        let hot = (1. - cut * 8.).clamp(0., 1.);
        let glint = (1. - ((across - phase(t, 0.44, 0.62) * 1.5 + 0.18) * 9.).abs()).max(0.);
        let light = 0.54 + 0.24 * bevel + 0.23 * hot.max(glint);
        if t > 0.62 && t < 0.91 && i % 11 == 0 {
            screen.line(stage.flight(grain, t - 0.032), p, 0.24);
        }
        screen.dot(p.0, p.1, light);
    }
    screen.paint(frame, viewport, super::accent());
}
