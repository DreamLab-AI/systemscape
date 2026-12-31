//! Half-block pixel canvas: two square pixels per terminal cell, antialiased.
//!
//! The 3D scene is rasterised onto a supersampled surface and averaged down to
//! twice the terminal's row count. Each pair of pixel rows is then emitted as
//! one row of `▀` cells whose foreground is the top pixel and whose background
//! is the bottom pixel. Text labels sit on a separate cell layer so they stay
//! crisp over the shaded scene.
use gemini_engine::core::{Canvas, ColChar, Modifier, Vec2D};
use std::fmt::Write;

pub type Rgb = (u8, u8, u8);

/// Terminal columns a character occupies: 0 for combining marks and joiners,
/// 2 for East Asian wide characters and most emoji, 1 otherwise. An
/// approximation of `wcwidth` covering the ranges seen in agent transcripts.
pub fn char_width(c: char) -> usize {
    match u32::from(c) {
        0x0300..=0x036F
        | 0x200B..=0x200F
        | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F
        | 0xE0100..=0xE01EF => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x1FA70..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Marks the cell covered by the right half of a wide character.
const CONTINUATION: char = '\0';

/// Linear blend from `a` (t = 0) to `b` (t = 1).
pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    (lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2))
}

/// Samples per output pixel along each axis. The scene is rasterised at this
/// multiple and box-filtered down, so an edge pixel takes the blend of what it
/// partly covers instead of snapping from one colour to the next.
fn sample_scale() -> usize {
    // The probe runs between frames, before the first focused scene.
    #[cfg(feature = "tgk")]
    if crate::tgk::active() {
        return 4;
    }
    2
}

/// Visual colour themes shared across Telemetry and Activity views (`C` key).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Midnight,
    Obsidian,
    Amber,
    Frost,
}

impl Theme {
    pub fn next(self) -> Self {
        match self {
            Self::Midnight => Self::Obsidian,
            Self::Obsidian => Self::Amber,
            Self::Amber => Self::Frost,
            Self::Frost => Self::Midnight,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Midnight => "",
            Self::Obsidian => "OBSIDIAN",
            Self::Amber => "AMBER",
            Self::Frost => "FROST",
        }
    }

    /// (zenith, horizon_bloom, foreground_fade)
    pub fn sky(self) -> (Rgb, Rgb, Rgb) {
        match self {
            Self::Midnight => ((6, 9, 18), (24, 34, 58), (11, 16, 28)),
            Self::Obsidian => ((2, 3, 7), (14, 24, 42), (4, 6, 12)),
            Self::Amber => ((9, 6, 3), (38, 24, 11), (14, 9, 4)),
            Self::Frost => ((10, 16, 28), (34, 52, 78), (16, 24, 38)),
        }
    }

    pub fn panel(self) -> Rgb {
        match self {
            Self::Midnight => (10, 14, 22),
            Self::Obsidian => (5, 7, 12),
            Self::Amber => (14, 9, 5),
            Self::Frost => (13, 20, 32),
        }
    }

    pub fn hairline(self) -> Rgb {
        match self {
            Self::Midnight => (40, 54, 76),
            Self::Obsidian => (34, 52, 74),
            Self::Amber => (82, 54, 24),
            Self::Frost => (62, 86, 114),
        }
    }

    pub fn pill_bg(self) -> Rgb {
        match self {
            Self::Midnight => (22, 32, 48),
            Self::Obsidian => (16, 26, 40),
            Self::Amber => (42, 26, 12),
            Self::Frost => (28, 44, 66),
        }
    }

    pub fn accent(self) -> Rgb {
        match self {
            Self::Midnight => (63, 235, 255),
            Self::Obsidian => (90, 250, 255),
            Self::Amber => (255, 188, 66),
            Self::Frost => (130, 225, 255),
        }
    }

    /// Adapt a semantic channel/floor colour to the active theme.
    /// `Midnight` leaves colours untouched; `Amber` maps into warm CRT phosphor
    /// while preserving urgent reds; `Obsidian` boosts contrast; `Frost` cools.
    pub fn tint(self, c: Rgb) -> Rgb {
        match self {
            Self::Midnight => c,
            Self::Obsidian => {
                // Slightly punchier saturation against pitch-black sky.
                let avg = (u16::from(c.0) + u16::from(c.1) + u16::from(c.2)) / 3;
                let boost = |v: u8| {
                    let d = i32::from(v) - i32::from(avg);
                    (i32::from(avg) + (d * 118) / 100).clamp(0, 255) as u8
                };
                (boost(c.0), boost(c.1), boost(c.2))
            }
            Self::Amber => {
                // Preserve high-urgency red hues; map others to warm phosphor amber-gold.
                if c.0 > 210 && c.1 < 100 && c.2 < 110 {
                    (255, 84, 52)
                } else {
                    let lum =
                        (0.30 * f64::from(c.0) + 0.58 * f64::from(c.1) + 0.12 * f64::from(c.2))
                            / 255.0;
                    // Subtle hue variation from the original channel so bands stay distinct.
                    let shift = (f64::from(c.0) - f64::from(c.2)) / 510.0;
                    let r = (255.0 * (0.28 + 0.72 * lum)).clamp(0.0, 255.0) as u8;
                    let g = (195.0 * (0.20 + 0.78 * lum) + 28.0 * shift).clamp(0.0, 255.0) as u8;
                    let b = (72.0 * (0.12 + 0.70 * lum) - 18.0 * shift).clamp(0.0, 255.0) as u8;
                    (r, g, b)
                }
            }
            Self::Frost => mix(c, (175, 222, 255), 0.18),
        }
    }
}

pub(crate) trait SceneCells {
    fn append(&self, line: &mut String, row: usize, start: usize, end: usize);
}

pub struct PixelCanvas {
    pub width: usize,
    pub rows: usize,
    samples: Vec<Rgb>,
    /// `(glyph, fg, optional explicit bg for pill badges)`.
    text: Vec<Option<(char, Rgb, Option<Rgb>)>>,
}

impl PixelCanvas {
    /// A canvas of `width` × `rows` cells filled with a vertical gradient.
    pub fn new(width: usize, rows: usize, top: Rgb, bottom: Rgb) -> Self {
        let scale = sample_scale();
        let (sample_width, sample_height) = (width * scale, rows * 2 * scale);
        let mut samples = Vec::with_capacity(sample_width * sample_height);
        for y in 0..sample_height {
            let shade = mix(top, bottom, y as f64 / sample_height.max(2) as f64);
            samples.extend(std::iter::repeat_n(shade, sample_width));
        }
        Self {
            width,
            rows,
            samples,
            text: vec![None; width * rows],
        }
    }

    /// A canvas with a cinematic atmospheric horizon bloom behind the 3D scene:
    /// deep zenith at top, soft radial glow at `horizon_frac`, darker foreground below.
    pub fn new_atmospheric(
        width: usize,
        rows: usize,
        zenith: Rgb,
        horizon: Rgb,
        foreground: Rgb,
        horizon_frac: f64,
    ) -> Self {
        let scale = sample_scale();
        let (sw, sh) = (width * scale, rows * 2 * scale);
        let mut samples = Vec::with_capacity(sw * sh);
        let h_y = (sh as f64 * horizon_frac).max(1.0);
        let cx = sw as f64 * 0.5;
        let max_dx = cx.max(1.0);
        for y in 0..sh {
            let yf = y as f64;
            let base = if yf <= h_y {
                let t = (yf / h_y).powf(1.35);
                mix(zenith, horizon, t)
            } else {
                let t = ((yf - h_y) / (sh as f64 - h_y).max(1.0)).powf(0.9);
                mix(horizon, foreground, t)
            };
            // Subtle centered horizon bloom in the band near `h_y`.
            let dy = ((yf - h_y) / (sh as f64 * 0.24).max(1.0)).abs();
            let v_glow = (1.0 - dy).clamp(0.0, 1.0).powi(2);
            if v_glow < 0.01 {
                samples.extend(std::iter::repeat_n(base, sw));
            } else {
                let bloom_target = mix(horizon, (130, 180, 235), 0.22);
                for x in 0..sw {
                    let dx = ((x as f64 - cx) / max_dx).abs();
                    let h_glow = (1.0 - dx * 0.85).clamp(0.0, 1.0).powi(2);
                    samples.push(mix(base, bloom_target, v_glow * h_glow * 0.45));
                }
            }
        }
        Self {
            width,
            rows,
            samples,
            text: vec![None; width * rows],
        }
    }

    /// Soft wet-floor mirrored reflection: softly blends vertically flipped
    /// scene samples from above `pivot_row` downward into the dark foreground.
    pub fn reflect_band(&mut self, pivot_row: usize, band_rows: usize, max_alpha: f64) {
        if pivot_row == 0 || band_rows == 0 || pivot_row >= self.rows {
            return;
        }
        let scale = sample_scale();
        let stride = self.width * scale;
        let pivot_sy = pivot_row * 2 * scale;
        let band_sy = (band_rows * 2 * scale).min(self.rows * 2 * scale - pivot_sy);
        if band_sy == 0 {
            return;
        }
        for dy in 0..band_sy {
            let src_sy = pivot_sy.saturating_sub(1 + dy * 2);
            let dst_sy = pivot_sy + dy;
            let fade = 1.0 - dy as f64 / band_sy as f64;
            let alpha = max_alpha * fade * fade;
            if alpha < 0.01 {
                continue;
            }
            let src_row = src_sy * stride;
            let dst_row = dst_sy * stride;
            for sx in 0..stride {
                let s = self.samples[src_row + sx];
                let d = self.samples[dst_row + sx];
                // Only reflect luminous scene pixels brighter than the dark floor.
                let lum_s = u16::from(s.0) + u16::from(s.1) + u16::from(s.2);
                let lum_d = u16::from(d.0) + u16::from(d.1) + u16::from(d.2);
                if lum_s > lum_d + 24 {
                    self.samples[dst_row + sx] = mix(d, s, alpha);
                }
            }
        }
    }

    /// Size of the surface the 3D scene is drawn to, in samples.
    pub fn sample_dims(&self) -> (usize, usize) {
        Self::samples_for(self.width, self.rows)
    }

    /// Sample-surface size of a canvas of `width` × `rows` cells.
    pub fn samples_for(width: usize, rows: usize) -> (usize, usize) {
        let scale = sample_scale();
        (width * scale, rows * 2 * scale)
    }

    /// The text cell (column, row) containing a sample position.
    pub fn cell_of(sample: Vec2D) -> (i64, i64) {
        let scale = sample_scale();
        (
            sample.x.div_euclid(scale as i64),
            sample.y.div_euclid(2 * scale as i64),
        )
    }

    /// Average the block of samples behind output pixel (`x`, `y`).
    fn pixel(&self, x: usize, y: usize) -> Rgb {
        let scale = sample_scale();
        let stride = self.width * scale;
        let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
        for sy in 0..scale {
            for sx in 0..scale {
                let s = self.samples[(y * scale + sy) * stride + x * scale + sx];
                r += u32::from(s.0);
                g += u32::from(s.1);
                b += u32::from(s.2);
            }
        }
        let n = (scale * scale) as u32;
        ((r / n) as u8, (g / n) as u8, (b / n) as u8)
    }

    /// Paint whole text rows `from..to` one colour, as a backdrop for text.
    pub fn fill_rows(&mut self, from: usize, to: usize, colour: Rgb) {
        let scale = sample_scale();
        let per_row = self.width * scale * 2 * scale;
        let end = (to.min(self.rows) * per_row).min(self.samples.len());
        let start = (from * per_row).min(end);
        self.samples[start..end].fill(colour);
    }

    /// Blend a cell-aligned rectangle towards `colour` by `alpha` (0..1),
    /// giving floating callouts and overlays a readable backdrop over 3D scenes.
    pub fn tint_rect(
        &mut self,
        col: i64,
        row: i64,
        width: i64,
        height: i64,
        colour: Rgb,
        alpha: f64,
    ) {
        let scale = sample_scale();
        let x0 = col.clamp(0, self.width as i64) as usize * scale;
        let x1 = (col + width).clamp(0, self.width as i64) as usize * scale;
        let y0 = row.clamp(0, self.rows as i64) as usize * 2 * scale;
        let y1 = (row + height).clamp(0, self.rows as i64) as usize * 2 * scale;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.width * scale;
        for sy in y0..y1 {
            let row_start = sy * stride;
            for sx in x0..x1 {
                let idx = row_start + sx;
                self.samples[idx] = mix(self.samples[idx], colour, alpha);
            }
        }
    }

    /// Write text into the cell layer, clipped to the canvas. Wide characters
    /// take two cells and zero-width ones are dropped, so every row keeps
    /// exactly the canvas width on screen.
    pub fn label(&mut self, col: i64, row: i64, text: &str, colour: Rgb) {
        self.label_bg(col, row, text, colour, None);
    }

    /// Draw a padded pill badge (` text `) with an explicit tinted background,
    /// returning the column immediately after the pill.
    pub fn pill(&mut self, col: i64, row: i64, text: &str, fg: Rgb, bg: Rgb) -> i64 {
        let padded = format!(" {text} ");
        let w: i64 = padded.chars().map(|c| char_width(c) as i64).sum();
        self.label_bg(col, row, &padded, fg, Some(bg));
        col + w
    }

    /// Draw a subtle full-width horizontal hairline divider on `row`.
    pub fn hairline(&mut self, row: i64, colour: Rgb) {
        if row < 0 || row >= self.rows as i64 {
            return;
        }
        let line = "─".repeat(self.width);
        self.label(0, row, &line, colour);
    }

    /// Write text with an optional explicit cell background colour.
    pub fn label_bg(&mut self, col: i64, row: i64, text: &str, colour: Rgb, bg: Option<Rgb>) {
        if row < 0 || row >= self.rows as i64 {
            return;
        }
        let base = row as usize * self.width;
        let width = self.width as i64;
        let mut x = col;
        for c in text.chars().filter(|c| !c.is_control()) {
            let cells = char_width(c) as i64;
            if cells == 0 {
                continue;
            }
            if x >= width {
                break;
            }
            if x >= 0 {
                let glyph = if cells == 2 && x + 1 >= width { ' ' } else { c };
                self.put(base, x as usize, glyph, colour, bg);
                if glyph != ' ' && cells == 2 {
                    self.put(base, x as usize + 1, CONTINUATION, colour, bg);
                }
            }
            x += if x + 1 >= width { 1 } else { cells };
        }
    }

    /// Set one cell, blanking the other half of any wide character it splits.
    fn put(&mut self, base: usize, x: usize, c: char, colour: Rgb, bg: Option<Rgb>) {
        let continuation =
            |cell: Option<(char, Rgb, Option<Rgb>)>| matches!(cell, Some((CONTINUATION, _, _)));
        let old = self.text[base + x];
        if continuation(old) {
            // Over the right half of a wide character: blank its left half.
            if x > 0 {
                self.text[base + x - 1] = Some((' ', colour, bg));
            }
        } else if x + 1 < self.width && continuation(self.text[base + x + 1]) {
            // Over the left half of a wide character: drop its right half.
            self.text[base + x + 1] = None;
        }
        self.text[base + x] = Some((c, colour, bg));
    }

    /// One ANSI string per terminal row, each covering the full width.
    pub fn rows(&self) -> Vec<String> {
        self.text_rows(None)
    }

    pub fn scene_rows(&self) -> Vec<String> {
        #[cfg(feature = "tgk")]
        if let Some(image) =
            crate::tgk::image(self.width, self.rows, self.sample_dims(), &self.samples)
        {
            let mut rows = self.text_rows(Some(&image));
            rows[0].insert_str(0, &image.upload);
            return rows;
        }
        self.rows()
    }

    fn text_rows(&self, image: Option<&dyn SceneCells>) -> Vec<String> {
        let mut out = Vec::with_capacity(self.rows);
        for row in 0..self.rows {
            let mut line = String::with_capacity(self.width * 12);
            let (mut fg, mut bg): (Option<Rgb>, Option<Rgb>) = (None, None);
            let mut next = 0;
            for x in 0..self.width {
                if x < next {
                    continue;
                }
                if let Some(image) = image {
                    let cells = &self.text[row * self.width..(row + 1) * self.width];
                    if cells[x].is_none() {
                        next = (x + 1..self.width)
                            .find(|&i| cells[i].is_some())
                            .unwrap_or(self.width);
                        image.append(&mut line, row, x, next);
                        fg = None;
                        bg = None;
                        continue;
                    }
                }
                let top = self.pixel(x, row * 2);
                let bottom = self.pixel(x, row * 2 + 1);
                let (glyph, want_fg, want_bg) = match self.text[row * self.width + x] {
                    // The wide character to the left already covers this cell.
                    Some((CONTINUATION, _, _)) => continue,
                    // Explicit pill background, or darken the scene behind text for legibility.
                    Some((c, colour, Some(pill))) => (c, Some(colour), pill),
                    Some((c, colour, None)) => {
                        (c, Some(colour), mix(mix(top, bottom, 0.5), (0, 0, 0), 0.5))
                    }
                    None if top == bottom => (' ', None, top),
                    None => ('▀', Some(top), bottom),
                };
                if bg != Some(want_bg) {
                    let _ = write!(line, "\x1b[48;2;{};{};{}m", want_bg.0, want_bg.1, want_bg.2);
                    bg = Some(want_bg);
                }
                if let Some(c) = want_fg.filter(|c| fg != Some(*c)) {
                    let _ = write!(line, "\x1b[38;2;{};{};{}m", c.0, c.1, c.2);
                    fg = Some(c);
                }
                line.push(glyph);
            }
            line.push_str("\x1b[0m");
            out.push(line);
        }
        out
    }
}

impl Canvas for PixelCanvas {
    fn plot(&mut self, pos: Vec2D, c: ColChar) {
        let (width, height) = self.sample_dims();
        if pos.x < 0 || pos.y < 0 || pos.x >= width as i64 || pos.y >= height as i64 {
            return;
        }
        if let Modifier::Colour(colour) = c.modifier {
            self.samples[pos.y as usize * width + pos.x as usize] = (colour.r, colour.g, colour.b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_cover_the_canvas_and_pair_pixels_into_half_blocks() {
        let mut canvas = PixelCanvas::new(4, 2, (0, 0, 0), (0, 0, 0));
        let red = ColChar::SOLID.with_mod(Modifier::Colour(gemini_engine::core::Colour::rgb(
            255, 0, 0,
        )));
        // Cover output pixel (1, 0) fully and pixel (2, 0) by half.
        for (x, y) in [(2, 0), (3, 0), (2, 1), (3, 1), (4, 0), (4, 1)] {
            canvas.plot(Vec2D::new(x, y), red);
        }
        canvas.plot(Vec2D::new(99, 99), ColChar::SOLID); // out of bounds: ignored
        canvas.label(2, 1, "ok!", (1, 2, 3)); // clipped at the right edge
        let rows = canvas.rows();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("\x1b[38;2;255;0;0m▀"));
        assert!(
            rows[0].contains("\x1b[38;2;127;0;0m▀"),
            "half-covered pixel blends"
        );
        assert!(rows[1].contains("ok") && !rows[1].contains('!'));
        let visible = |s: &str| {
            let mut n = 0;
            let mut escape = false;
            for c in s.chars() {
                match (escape, c) {
                    (false, '\x1b') => escape = true,
                    (true, 'm') => escape = false,
                    (false, _) => n += 1,
                    _ => {}
                }
            }
            n
        };
        assert!(rows.iter().all(|r| visible(r) == 4));

        // Wide characters take two cells; a split pair is blanked, not left half.
        let mut canvas = PixelCanvas::new(6, 1, (0, 0, 0), (0, 0, 0));
        canvas.label(0, 0, "日本e\u{301}x", (9, 9, 9));
        let row = &canvas.rows()[0];
        assert!(row.contains("日本ex"), "{row:?}");
        assert_eq!(visible(row) + 2, 6, "two wide glyphs cover four cells");
        canvas.label(1, 0, "z", (9, 9, 9)); // lands on the right half of 日
        let row = &canvas.rows()[0];
        assert!(row.contains(" z本"), "{row:?}");
        canvas.label(5, 0, "語", (9, 9, 9)); // no room for both halves
        assert!(!canvas.rows()[0].contains('語'));
        // A wide glyph straddling two others blanks the half of each it splits.
        let mut canvas = PixelCanvas::new(6, 1, (0, 0, 0), (0, 0, 0));
        canvas.label(0, 0, "日本", (9, 9, 9));
        canvas.label(1, 0, "語", (9, 9, 9));
        let row = &canvas.rows()[0];
        assert!(row.contains(" 語 "), "{row:?}");
        assert_eq!(visible(row) + 1, 6, "one wide glyph and four narrow cells");
    }
}
