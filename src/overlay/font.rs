//! Text for the overlay's labels: the desktop's sans font (found with fontconfig, mapped
//! read-only), drawn from its outlines with tiny-skia.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, PixmapMut, Transform};

/// The most the letters kept ready to draw take, in bytes.
const GLYPHS_MAX: usize = 96 << 10;

/// A letter as drawn: how much of each pixel it covers, placed from the pen's whole pixel.
struct Glyph {
    left: i32,
    top: i32,
    w: usize,
    cover: Vec<u8>,
}

/// Which letter, at which size (as bits), how far into a pixel the pen is (quarters, x and y).
type GlyphKey = (char, u32, u8, u8);

#[derive(Default)]
struct Glyphs {
    /// How far the pen goes on after a letter, at 1 px.
    advances: HashMap<char, f32>,
    drawn: HashMap<GlyphKey, Glyph>,
    bytes: usize,
}

pub struct Font {
    ptr: *const u8,
    len: usize,
    index: u32,
    /// Letters drawn before: the list says much the same each time it opens.
    glyphs: RefCell<Glyphs>,
}

// SAFETY: the mapping is read-only and owned by the Font.
unsafe impl Send for Font {}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: ptr/len come from the mmap in Font::open.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

impl Glyph {
    /// Lays the letter in a colour over what is there, its pen at the pixel (x, y).
    fn put(&self, pm: &mut PixmapMut, x: i32, y: i32, rgba: [u8; 4]) {
        let (pw, ph) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        for (row, line) in self.cover.chunks_exact(self.w.max(1)).enumerate() {
            let py = y + self.top + row as i32;
            if !(0..ph).contains(&py) {
                continue;
            }
            for (col, &cover) in line.iter().enumerate() {
                let at = x + self.left + col as i32;
                if cover == 0 || !(0..pw).contains(&at) {
                    continue;
                }
                let a = cover as u32 * rgba[3] as u32 / 255;
                let i = (py * pw + at) as usize * 4;
                for k in 0..4 {
                    let ink = if k == 3 { 255 } else { rgba[k] as u32 };
                    let was = data[i + k] as u32;
                    data[i + k] = ((ink * a + was * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    }
}

struct Outline<'a> {
    pb: &'a mut PathBuilder,
}

impl ttf_parser::OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.pb.close();
    }
}

impl Font {
    /// The desktop's sans font, medium weight, as fontconfig picks it.
    pub fn system() -> Option<Font> {
        let out = std::process::Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}", "sans-serif:weight=medium"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let mut lines = text.lines();
        let path = lines.next()?.trim().to_string();
        let index = lines
            .next()
            .and_then(|i| i.trim().parse().ok())
            .unwrap_or(0);
        Font::open(std::path::Path::new(&path), index)
    }

    pub fn open(path: &std::path::Path, index: u32) -> Option<Font> {
        let f = std::fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        if len == 0 || len > 64 << 20 {
            return None;
        }
        // SAFETY: a private read-only mapping of a regular file, checked below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                f.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        let font = Font {
            ptr: ptr as *const u8,
            len,
            index,
            glyphs: RefCell::default(),
        };
        ttf_parser::Face::parse(font.data(), index).ok()?;
        Some(font)
    }

    fn data(&self) -> &[u8] {
        // SAFETY: the mapping lives as long as self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn face(&self) -> Option<ttf_parser::Face<'_>> {
        ttf_parser::Face::parse(self.data(), self.index).ok()
    }

    /// The width of `text` at `px` pixels.
    pub fn width(&self, text: &str, px: f32) -> f32 {
        text.chars().map(|c| self.advance(c) * px).sum()
    }

    /// How far the pen goes on after a letter, at 1 px.
    fn advance(&self, c: char) -> f32 {
        if let Some(a) = self.glyphs.borrow().advances.get(&c) {
            return *a;
        }
        let a = self.face().map_or(0.0, |f| {
            let g = f.glyph_index(c).and_then(|g| f.glyph_hor_advance(g));
            g.unwrap_or(0) as f32 / f.units_per_em() as f32
        });
        let mut g = self.glyphs.borrow_mut();
        if g.advances.len() >= 2048 {
            g.advances.clear();
        }
        g.advances.insert(c, a);
        a
    }

    /// Draws `text` with its baseline at (x, y) from letters kept ready, to a quarter of a pixel:
    /// for words at a few fixed sizes.
    pub fn write(&self, pm: &mut PixmapMut, text: &str, x: f32, y: f32, px: f32, rgba: [u8; 4]) {
        let quarters = |v: f32| {
            let q = (v * 4.0).round() as i32;
            (q.div_euclid(4), q.rem_euclid(4) as u8)
        };
        let (y, fy) = quarters(y);
        let mut pen = x;
        for c in text.chars() {
            let (x, fx) = quarters(pen);
            pen += self.advance(c) * px;
            let key = (c, px.to_bits(), fx, fy);
            if !self.glyphs.borrow().drawn.contains_key(&key) {
                let g = self.glyph(c, px, fx, fy);
                let mut all = self.glyphs.borrow_mut();
                if all.bytes + g.cover.len() > GLYPHS_MAX {
                    all.drawn.clear();
                    all.bytes = 0;
                }
                all.bytes += g.cover.len();
                all.drawn.insert(key, g);
            }
            if let Some(g) = self.glyphs.borrow().drawn.get(&key) {
                g.put(pm, x, y, rgba);
            }
        }
    }

    /// A letter's coverage (empty: a space, or one the font lacks).
    fn glyph(&self, c: char, px: f32, fx: u8, fy: u8) -> Glyph {
        let none = Glyph {
            left: 0,
            top: 0,
            w: 0,
            cover: vec![],
        };
        let Some(face) = self.face() else { return none };
        let scale = px / face.units_per_em() as f32;
        let mut pb = PathBuilder::new();
        let drawn =
            (face.glyph_index(c)).and_then(|g| face.outline_glyph(g, &mut Outline { pb: &mut pb }));
        let (Some(_), Some(path)) = (drawn, pb.finish()) else {
            return none;
        };
        let (fx, fy) = (fx as f32 / 4.0, fy as f32 / 4.0);
        let b = path.bounds();
        // (The font's y goes up.)
        let (left, top) = (
            (b.left() * scale + fx).floor() - 1.0,
            (fy - b.bottom() * scale).floor() - 1.0,
        );
        let (right, bottom) = (
            (b.right() * scale + fx).ceil() + 1.0,
            (fy - b.top() * scale).ceil() + 1.0,
        );
        let Some(mut p) = Pixmap::new((right - left) as u32, (bottom - top) as u32) else {
            return none;
        };
        let mut paint = Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        let ts = Transform::from_row(scale, 0.0, 0.0, -scale, fx - left, fy - top);
        p.fill_path(&path, &paint, FillRule::Winding, ts, None);
        Glyph {
            left: left as i32,
            top: top as i32,
            w: p.width() as usize,
            cover: p.pixels().iter().map(|p| p.alpha()).collect(),
        }
    }

    /// The longest start of `text` that fits `max` px, with an ellipsis when cut.
    pub fn fit(&self, text: &str, px: f32, max: f32) -> String {
        if self.width(text, px) <= max {
            return text.to_string();
        }
        let mut s = String::new();
        for c in text.chars() {
            if self.width(&format!("{s}{c}…"), px) > max {
                break;
            }
            s.push(c);
        }
        format!("{}…", s.trim_end())
    }

    /// Draws `text` with its baseline at (x, y).
    pub fn draw(&self, pm: &mut PixmapMut, text: &str, x: f32, y: f32, px: f32, rgba: [u8; 4]) {
        let Some(face) = self.face() else { return };
        let scale = px / face.units_per_em() as f32;
        let mut paint = Paint::default();
        paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
        let mut pen = x;
        for c in text.chars() {
            let Some(g) = face.glyph_index(c) else {
                continue;
            };
            let mut pb = PathBuilder::new();
            if face
                .outline_glyph(g, &mut Outline { pb: &mut pb })
                .is_some()
                && let Some(path) = pb.finish()
            {
                let ts = Transform::from_row(scale, 0.0, 0.0, -scale, pen, y);
                pm.fill_path(&path, &paint, FillRule::Winding, ts, None);
            }
            pen += face.glyph_hor_advance(g).unwrap_or(0) as f32 * scale;
        }
    }

    /// Ascent above the baseline at `px` pixels.
    pub fn ascent(&self, px: f32) -> f32 {
        self.face().map_or(px * 0.75, |f| {
            f.ascender() as f32 * px / f.units_per_em() as f32
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_kept_ready_look_like_letters_drawn() {
        // (No font on this machine: nothing to compare.)
        let Some(f) = Font::system() else { return };
        let (mut a, mut b) = (Pixmap::new(300, 40).unwrap(), Pixmap::new(300, 40).unwrap());
        let ink = [236, 160, 130, 255];
        let text = "Codex · needs your answer…";
        for _ in 0..2 {
            a.fill(tiny_skia::Color::TRANSPARENT);
            b.fill(tiny_skia::Color::TRANSPARENT);
            f.draw(&mut a.as_mut(), text, 5.0, 28.0, 21.0, ink);
            f.write(&mut b.as_mut(), text, 5.0, 28.0, 21.0, ink);
        }
        let sum = |p: &Pixmap| p.data().iter().map(|v| *v as u64).sum::<u64>();
        assert!(sum(&a) > 0);
        assert!(sum(&a).abs_diff(sum(&b)) < sum(&a) / 100);
        let far: u64 = (a.data().iter().zip(b.data()))
            .map(|(p, q)| p.abs_diff(*q) as u64)
            .sum();
        // (Each pen place is at most an eighth of a pixel off.)
        assert!(far < sum(&a) / 8, "{far} of {}", sum(&a));
        // What is kept stays small, and off the edge is no place to write.
        for px in 8..60 {
            f.write(&mut b.as_mut(), text, 290.0, 3.0, px as f32, ink);
            f.write(&mut b.as_mut(), text, -20.0, 45.0, px as f32, ink);
        }
        assert!(f.glyphs.borrow().bytes <= GLYPHS_MAX);
    }
}
