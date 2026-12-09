//! A tiny subcell phosphor buffer for the animated ignition artwork.
//!
//! Each terminal cell stores the eight samples of a Unicode braille glyph:
//! two columns by four rows. Keeping the light at that resolution preserves
//! thin strokes without asking the terminal to draw a bitmap.

use ratatui::layout::Rect;
use ratatui::style::Color;

const DOT_BITS: [u8; 8] = [0, 3, 1, 4, 2, 5, 6, 7];
const PIXELS_PER_CELL_X: usize = 2;
const PIXELS_PER_CELL_Y: usize = 4;
const VISIBLE_FLOOR: f32 = 0.015;

pub(super) struct Phosphor {
    width: usize,
    height: usize,
    pixels: Vec<f32>,
}

impl Phosphor {
    /// Creates an empty buffer measured in terminal cells.
    pub(super) fn new(width: u16, height: u16) -> Self {
        let width = usize::from(width) * PIXELS_PER_CELL_X;
        let height = usize::from(height) * PIXELS_PER_CELL_Y;
        Self {
            width,
            height,
            pixels: vec![0.0; width.saturating_mul(height)],
        }
    }

    /// Adds light at one subpixel, retaining the strongest hit at that point.
    pub(super) fn dot(&mut self, x: f32, y: f32, light: f32) {
        if !x.is_finite() || !y.is_finite() || !light.is_finite() || light <= 0.0 {
            return;
        }
        if x < 0.0 || y < 0.0 || x >= self.width as f32 || y >= self.height as f32 {
            return;
        }
        self.add_pixel(
            x.floor() as usize,
            y.floor() as usize,
            light.clamp(0.0, 1.0),
        );
    }

    /// Draws a one-subpixel-wide line, clipping it before sampling so even
    /// endpoints far beyond the canvas have work bounded by the canvas size.
    pub(super) fn line(&mut self, a: (f32, f32), b: (f32, f32), light: f32) {
        if self.width == 0
            || self.height == 0
            || !a.0.is_finite()
            || !a.1.is_finite()
            || !b.0.is_finite()
            || !b.1.is_finite()
            || !light.is_finite()
            || light <= 0.0
        {
            return;
        }

        let Some((x0, y0, x1, y1)) = self.clip_line(
            f64::from(a.0),
            f64::from(a.1),
            f64::from(b.0),
            f64::from(b.1),
        ) else {
            return;
        };

        let dx = x1 - x0;
        let dy = y1 - y0;
        // One sample per dominant-axis subpixel is enough for a continuous
        // thin path. The clipped endpoints ensure this loop is canvas-bounded.
        let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as usize;
        let light = light.clamp(0.0, 1.0);
        for step in 0..=steps {
            let t = step as f64 / steps as f64;
            let x = (x0 + dx * t).floor() as usize;
            let y = (y0 + dy * t).floor() as usize;
            self.add_pixel(x, y, light);
        }
    }

    /// Paints nonempty braille cells over the existing frame, changing only
    /// their foreground color and leaving the terminal background untouched.
    pub(super) fn paint(&self, frame: &mut ratatui::Frame<'_>, area: Rect, accent: Color) {
        let cell_width = (self.width / PIXELS_PER_CELL_X).min(usize::from(area.width)) as u16;
        let cell_height = (self.height / PIXELS_PER_CELL_Y).min(usize::from(area.height)) as u16;
        let canvas = Rect::new(area.x, area.y, cell_width, cell_height);
        let visible = canvas.intersection(frame.area());
        if visible.width == 0 || visible.height == 0 {
            return;
        }

        for row in 0..visible.height {
            let y = visible.y + row;
            let local_y = usize::from(y - area.y);
            for column in 0..visible.width {
                let x = visible.x + column;
                let local_x = usize::from(x - area.x);
                let (mask, level) = self.cell(local_x, local_y);
                if mask == 0 {
                    continue;
                }

                // Solid ink gives the letters weight; the airborne filaments keep their dots.
                let symbol = match mask {
                    0xff => '█',
                    0x1b => '▀',
                    0xe4 => '▄',
                    0x47 => '▌',
                    0xb8 => '▐',
                    _ => char::from_u32(0x2800 + u32::from(mask)).unwrap(),
                };
                let color = phosphor_color(level, accent, x, y);
                frame.buffer_mut()[(x, y)].set_char(symbol).set_fg(color);
            }
        }
    }

    fn add_pixel(&mut self, x: usize, y: usize, light: f32) {
        let Some(pixel) = self
            .pixels
            .get_mut(y.saturating_mul(self.width).saturating_add(x))
        else {
            return;
        };
        *pixel = pixel.max(light.clamp(0.0, 1.0));
    }

    fn cell(&self, cell_x: usize, cell_y: usize) -> (u8, f32) {
        let mut mask = 0;
        let mut peak = 0.0_f32;
        for sub_y in 0..PIXELS_PER_CELL_Y {
            for sub_x in 0..PIXELS_PER_CELL_X {
                let pixel_x = cell_x * PIXELS_PER_CELL_X + sub_x;
                let pixel_y = cell_y * PIXELS_PER_CELL_Y + sub_y;
                let brightness = self.pixels[pixel_y * self.width + pixel_x];
                if brightness > VISIBLE_FLOOR {
                    let row_major = sub_y * PIXELS_PER_CELL_X + sub_x;
                    mask |= 1 << DOT_BITS[row_major];
                    peak = peak.max(brightness);
                }
            }
        }
        (mask, peak)
    }

    fn clip_line(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> Option<(f64, f64, f64, f64)> {
        let max_x = self.width.checked_sub(1)? as f64;
        let max_y = self.height.checked_sub(1)? as f64;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let mut enter: f64 = 0.0;
        let mut leave: f64 = 1.0;

        for (direction, distance) in [(-dx, x0), (dx, max_x - x0), (-dy, y0), (dy, max_y - y0)] {
            if direction == 0.0 {
                if distance < 0.0 {
                    return None;
                }
                continue;
            }
            let intersection = distance / direction;
            if direction < 0.0 {
                enter = enter.max(intersection);
            } else {
                leave = leave.min(intersection);
            }
            if enter > leave {
                return None;
            }
        }

        Some((
            (x0 + enter * dx).clamp(0.0, max_x),
            (y0 + enter * dy).clamp(0.0, max_y),
            (x0 + leave * dx).clamp(0.0, max_x),
            (y0 + leave * dy).clamp(0.0, max_y),
        ))
    }
}

fn phosphor_color(level: f32, accent: Color, x: u16, y: u16) -> Color {
    let (red, green, blue) = rgb(accent);
    let is_pink = accent == Color::Rgb(255, 79, 184);
    let selective_glint = level >= 0.94 && (u32::from(x) + 3 * u32::from(y)) % 11 == 0;
    if selective_glint {
        return Color::Rgb(255, 236, 222);
    }

    if is_pink {
        return if level < 0.30 {
            mix_rgb((90, 12, 40), (152, 20, 64), level / 0.30)
        } else if level < 0.55 {
            mix_rgb((152, 20, 64), (239, 32, 105), (level - 0.30) / 0.25)
        } else if level < 0.80 {
            mix_rgb((239, 32, 105), (255, 79, 184), (level - 0.55) / 0.25)
        } else {
            mix_rgb((255, 79, 184), (255, 112, 201), (level - 0.80) / 0.20)
        };
    }

    let base = (red, green, blue);
    let gain = if level < 0.30 {
        0.42 + level / 0.30 * 0.28
    } else if level < 0.72 {
        0.70 + (level - 0.30) / 0.42 * 0.30
    } else {
        1.0
    };
    let derived = scale_rgb(base, gain);
    if level > 0.82 {
        mix_rgb(derived, (255, 235, 222), (level - 0.82) * 0.45)
    } else {
        Color::Rgb(derived.0, derived.1, derived.2)
    }
}

fn mix_rgb(from: (u8, u8, u8), to: (u8, u8, u8), amount: f32) -> Color {
    let amount = amount.clamp(0.0, 1.0);
    let mix = |left: u8, right: u8| {
        (f32::from(left) + (f32::from(right) - f32::from(left)) * amount).round() as u8
    };
    Color::Rgb(mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

fn scale_rgb(color: (u8, u8, u8), gain: f32) -> (u8, u8, u8) {
    let scale = |channel: u8| (f32::from(channel) * gain).round() as u8;
    (scale(color.0), scale(color.1), scale(color.2))
}

fn rgb(color: Color) -> (u8, u8, u8) {
    use Color::*;
    match color {
        Rgb(red, green, blue) => (red, green, blue),
        Indexed(index) => indexed_rgb(index),
        Black => (0, 0, 0),
        Red => (128, 0, 0),
        Green => (0, 128, 0),
        Yellow => (128, 128, 0),
        Blue => (0, 0, 128),
        Magenta => (128, 0, 128),
        Cyan => (0, 128, 128),
        Gray => (192, 192, 192),
        DarkGray => (128, 128, 128),
        LightRed => (255, 0, 0),
        LightGreen => (0, 255, 0),
        LightYellow => (255, 255, 0),
        LightBlue => (0, 0, 255),
        LightMagenta => (255, 0, 255),
        LightCyan => (0, 255, 255),
        White => (255, 255, 255),
        Reset => (255, 79, 184),
    }
}

fn indexed_rgb(index: u8) -> (u8, u8, u8) {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let value = usize::from(index - 16);
            (
                LEVELS[value / 36],
                LEVELS[(value / 6) % 6],
                LEVELS[value % 6],
            )
        }
        _ => {
            let gray = 8 + (index - 232) * 10;
            (gray, gray, gray)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    const PINK: Color = Color::Rgb(255, 79, 184);

    #[test]
    fn braille_cells_preserve_subpixel_shape_and_light_levels() {
        let mut phosphor = Phosphor::new(1, 1);
        phosphor.dot(0.0, 0.0, 0.15);
        phosphor.dot(1.0, 3.0, 0.8);
        let backend = TestBackend::new(1, 1);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                phosphor.paint(frame, area, PINK);
            })
            .expect("draw phosphor");

        let cell = &terminal.backend().buffer()[(0, 0)];
        assert_eq!(
            cell.symbol(),
            "⢁",
            "upper-left and lower-right dots are set"
        );
        assert_eq!(
            cell.fg,
            Color::Rgb(255, 79, 184),
            "a strong pink core uses the accent"
        );
        assert_eq!(phosphor.pixels[0], 0.15);
    }

    #[test]
    fn repeated_dots_keep_the_strongest_energy_and_paint_only_their_cell() {
        let mut phosphor = Phosphor::new(3, 1);
        phosphor.dot(4.0, 2.0, 0.8);
        phosphor.dot(4.0, 2.0, 0.6);
        phosphor.dot(-1.0, 1.0, 1.0);
        let backend = TestBackend::new(3, 1);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                phosphor.paint(frame, area, PINK);
            })
            .expect("draw phosphor");

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert_eq!(buffer[(1, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].symbol(), "⠄");
        assert_eq!(phosphor.pixels[2 * phosphor.width + 4], 0.8);
    }

    #[test]
    fn lines_clip_huge_endpoints_before_sampling() {
        let mut phosphor = Phosphor::new(3, 2);
        phosphor.line((-100_000.0, 1.0), (100_000.0, 1.0), 0.2);

        let lit: Vec<_> = phosphor
            .pixels
            .iter()
            .enumerate()
            .filter_map(|(index, value)| (*value > 0.0).then_some(index))
            .collect();
        assert_eq!(
            lit,
            (phosphor.width..phosphor.width * 2).collect::<Vec<_>>()
        );
        assert!(
            lit.len() <= phosphor.width,
            "sampling is bounded by the clipped canvas"
        );
    }

    #[test]
    fn off_canvas_and_non_finite_points_are_ignored() {
        let mut phosphor = Phosphor::new(2, 2);
        phosphor.dot(f32::NAN, 0.0, 1.0);
        phosphor.dot(0.0, 0.0, f32::INFINITY);
        phosphor.line((f32::INFINITY, 0.0), (1.0, 1.0), 1.0);
        phosphor.line((-4.0, -1.0), (-1.0, -4.0), 1.0);
        assert!(phosphor.pixels.iter().all(|value| *value == 0.0));
    }

    #[test]
    fn non_pink_accents_keep_their_selected_hue() {
        for accent in [Color::Rgb(130, 201, 255), Color::Rgb(69, 215, 185)] {
            let mut phosphor = Phosphor::new(1, 1);
            phosphor.dot(0.0, 0.0, 0.8);
            let backend = TestBackend::new(1, 1);
            let mut terminal = Terminal::new(backend).expect("test backend");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    phosphor.paint(frame, area, accent);
                })
                .expect("draw phosphor");
            assert_eq!(terminal.backend().buffer()[(0, 0)].fg, accent);
        }
    }
}
