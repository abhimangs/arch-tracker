//! Text for the overlay's labels: the desktop's sans font (found with fontconfig, mapped
//! read-only), drawn from its outlines with tiny-skia.

use std::os::fd::AsRawFd;
use tiny_skia::{FillRule, Paint, PathBuilder, PixmapMut, Transform};

pub struct Font {
    ptr: *const u8,
    len: usize,
    index: u32,
}

// SAFETY: the mapping is read-only and owned by the Font.
unsafe impl Send for Font {}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: ptr/len come from the mmap in Font::open.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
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
        let Some(face) = self.face() else { return 0.0 };
        let scale = px / face.units_per_em() as f32;
        text.chars()
            .map(|c| {
                face.glyph_index(c)
                    .and_then(|g| face.glyph_hor_advance(g))
                    .unwrap_or(0) as f32
                    * scale
            })
            .sum()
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
