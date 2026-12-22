//! Codex pets. A pet is a folder in $CODEX_HOME/pets/<name>/: pet.json and one sprite sheet
//! (spritesheet.webp, or .png), 8 columns by 9 rows (11 in its second version) of 192 × 208 frames, a row
//! per animation. Codex's app plays them; the overlay plays them for Codex sessions, a row per
//! state, each frame scaled once to the size shown and then only copied.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

/// A frame's size in the sheet as Codex draws it (the sheet may be scaled as a whole).
const FRAME: (u32, u32) = (192, 208);
/// A sheet bigger than this isn't read.
const SHEET_MAX: u64 = 16 << 20;

/// The animations the overlay plays: Codex's rows, their frames, and how long a loop takes (ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mood {
    Idle,
    Waving,
    Jumping,
    Failed,
    Waiting,
    Running,
}

impl Mood {
    pub const ALL: [Mood; 6] = [
        Mood::Idle,
        Mood::Waving,
        Mood::Jumping,
        Mood::Failed,
        Mood::Waiting,
        Mood::Running,
    ];

    fn row(self) -> u32 {
        match self {
            Mood::Idle => 0,
            Mood::Waving => 3,
            Mood::Jumping => 4,
            Mood::Failed => 5,
            Mood::Waiting => 6,
            Mood::Running => 7,
        }
    }

    pub fn frames(self) -> u32 {
        match self {
            Mood::Idle | Mood::Waiting | Mood::Running => 6,
            Mood::Waving => 4,
            Mood::Jumping => 5,
            Mood::Failed => 8,
        }
    }

    pub fn loop_ms(self) -> i64 {
        match self {
            Mood::Idle => 1100,
            Mood::Waving => 700,
            Mood::Jumping => 840,
            Mood::Failed => 1220,
            Mood::Waiting => 1010,
            Mood::Running => 820,
        }
    }

    /// The frame shown \`ms\` into the animation.
    pub fn frame_at(self, ms: i64) -> u32 {
        let per = (self.loop_ms() / self.frames() as i64).max(1);
        (ms.max(0) / per) as u32 % self.frames()
    }
}

/// Codex's pets folder.
pub fn dir() -> PathBuf {
    super::codex::home().join("pets")
}

/// A pet's folder name as Codex and the gallery use them: short, lowercase, no paths.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Manifest {
    display_name: String,
    spritesheet_path: String,
}

fn manifest(folder: &Path) -> Option<Manifest> {
    use std::io::Read;
    // A pet's manifest is a few lines: anything past 64 KB is not one.
    let mut text = String::new();
    std::fs::File::open(folder.join("pet.json"))
        .ok()?
        .take(64 << 10)
        .read_to_string(&mut text)
        .ok()?;
    serde_json::from_str(&text).ok()
}

/// A pet's sprite sheet (inside its folder only).
pub fn sheet_path(name: &str) -> Option<PathBuf> {
    if !valid_name(name) {
        return None;
    }
    let folder = dir().join(name);
    let m = manifest(&folder)?;
    let file = if m.spritesheet_path.is_empty() {
        "spritesheet.webp".to_string()
    } else {
        m.spritesheet_path
    };
    if file.contains('/')
        || file.starts_with('.')
        || !(file.ends_with(".webp") || file.ends_with(".png"))
    {
        return None;
    }
    let p = folder.join(file);
    p.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= SHEET_MAX)
        .then_some(p)
}

/// The pets installed: (folder name, the name it goes by).
pub fn installed() -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(dir()) else {
        return vec![];
    };
    let mut v: Vec<(String, String)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            sheet_path(&name)?;
            let m = manifest(&e.path())?;
            let shown = if m.display_name.trim().is_empty() {
                name.clone()
            } else {
                m.display_name.trim().chars().take(60).collect()
            };
            Some((name, shown))
        })
        .collect();
    v.sort();
    v
}

/// A sheet's layout from its size: the rows (9 or 11) and one frame's size, when it is a pet's.
pub fn layout(w: u32, h: u32) -> Option<(u32, (u32, u32))> {
    [9u32, 11].into_iter().find_map(|rows| {
        let ok = w.is_multiple_of(8)
            && h.is_multiple_of(rows)
            && w as u64 * rows as u64 * FRAME.1 as u64 == h as u64 * 8 * FRAME.0 as u64;
        ok.then_some((rows, (w / 8, h / rows)))
    })
}

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// A sheet's file kind from its first bytes: "png" or "webp" (None: neither).
pub fn kind_of(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(PNG_MAGIC) {
        Some("png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// A sheet's size from its header alone.
pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    match kind_of(bytes)? {
        "png" => {
            let r = png::Decoder::new(std::io::Cursor::new(bytes))
                .read_info()
                .ok()?;
            let i = r.info();
            Some((i.width, i.height))
        }
        _ => image_webp::WebPDecoder::new(std::io::Cursor::new(bytes))
            .ok()
            .map(|d| d.dimensions()),
    }
}

/// Reads a PNG sheet as straight RGBA.
fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = d.read_info().context("not a PNG picture")?;
    let (w, h) = (r.info().width, r.info().height);
    if w as u64 * h as u64 > 4096 * 4096 {
        bail!("the sheet is too big");
    }
    let n = r.output_buffer_size().context("the sheet is too big")?;
    let mut buf = vec![0u8; n];
    let f = r.next_frame(&mut buf).context("could not read the sheet")?;
    let px = &buf[..f.line_size * h as usize];
    let rgba = match f.color_type {
        png::ColorType::Rgba => px.to_vec(),
        png::ColorType::Rgb => px
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => px
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
        png::ColorType::Indexed => bail!("could not read the sheet's colours"),
    };
    Ok((w, h, rgba))
}

/// Reads a sheet: its size and its pixels, premultiplied RGBA.
pub fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let (w, h, mut rgba) = if kind_of(bytes) == Some("png") {
        decode_png(bytes)?
    } else {
        decode_webp(bytes)?
    };
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
    Ok((w, h, rgba))
}

/// Reads a WebP sheet as straight RGBA.
fn decode_webp(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut d =
        image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).context("not a WebP picture")?;
    let (w, h) = d.dimensions();
    if w as u64 * h as u64 > 4096 * 4096 {
        bail!("the sheet is too big");
    }
    let n = d.output_buffer_size().context("the sheet is too big")?;
    let mut buf = vec![0u8; n];
    d.read_image(&mut buf).context("could not read the sheet")?;
    let rgba = if d.has_alpha() {
        buf
    } else {
        buf.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    };
    Ok((w, h, rgba))
}

type Rect = (i32, i32, i32, i32);

/// The smallest rectangle around both (one without a size counts for nothing).
fn joined(a: Rect, b: Rect) -> Rect {
    match (a.2 > 0 && a.3 > 0, b.2 > 0 && b.3 > 0) {
        (true, true) => super::draw::union(a, b),
        (true, false) => a,
        _ => b,
    }
}

/// Where two pictures of one size differ (no size: nowhere).
fn difference(a: &Pixmap, b: &Pixmap) -> Rect {
    let w = a.width() as usize;
    let (a, b) = (a.data().as_chunks::<4>().0, b.data().as_chunks::<4>().0);
    let mut all: Option<(usize, usize, usize, usize)> = None;
    for (y, (ra, rb)) in a.chunks(w).zip(b.chunks(w)).enumerate() {
        let Some(from) = ra.iter().zip(rb).position(|(p, q)| p != q) else {
            continue;
        };
        let till = (ra.iter().zip(rb).rposition(|(p, q)| p != q)).unwrap_or(from);
        all = Some(all.map_or((from, y, till, y), |(l, t, r, _)| {
            (l.min(from), t, r.max(till), y)
        }));
    }
    all.map_or((0, 0, 0, 0), |(l, t, r, e)| {
        (l as i32, t as i32, (r - l + 1) as i32, (e - t + 1) as i32)
    })
}

/// A pet's frames at the heights shown (Clawd's, the list's).
pub struct Pet {
    frames: HashMap<(Mood, u32, u32), Packed>,
    /// What differs between a frame and the one before it in its loop.
    changes: HashMap<(Mood, u32, u32), Rect>,
}

/// A frame without its empty pixels (about half of one): the rest, premultiplied RGBA, in runs
/// along its rows.
pub struct Packed {
    w: u32,
    /// Where each run starts (y * w + x) and how many pixels it has.
    runs: Vec<(u32, u32)>,
    px: Vec<[u8; 4]>,
    /// Per row: its first run and first pixel.
    rows: Vec<(u32, u32)>,
}

impl Packed {
    fn of(p: &Pixmap) -> Packed {
        let w = p.width();
        let (mut runs, mut px): (Vec<(u32, u32)>, Vec<[u8; 4]>) = (vec![], vec![]);
        for (i, c) in p.data().as_chunks::<4>().0.iter().enumerate() {
            if c[3] == 0 {
                continue;
            }
            let i = i as u32;
            match runs.last_mut() {
                Some((at, n)) if *at + *n == i && !i.is_multiple_of(w) => *n += 1,
                _ => runs.push((i, 1)),
            }
            px.push(*c);
        }
        runs.shrink_to_fit();
        px.shrink_to_fit();
        let mut rows = Vec::with_capacity(p.height() as usize);
        let (mut run, mut first) = (0usize, 0u32);
        for y in 0..p.height() {
            rows.push((run as u32, first));
            while let Some((at, n)) = runs.get(run)
                && at / w == y
            {
                first += n;
                run += 1;
            }
        }
        Packed { w, runs, px, rows }
    }

    /// Puts the frame at (x, y) over what is there; what falls outside is left out.
    pub fn draw(&self, to: &mut tiny_skia::PixmapMut, at: (i32, i32)) {
        self.draw_part(to, at, (0, 0, self.w as i32, self.rows.len() as i32));
    }

    /// The same, but only this part of the frame.
    pub fn draw_part(&self, to: &mut tiny_skia::PixmapMut, (x, y): (i32, i32), part: Rect) {
        let (tw, th) = (to.width() as i32, to.height() as i32);
        let dst = to.data_mut().as_chunks_mut::<4>().0;
        let (left, right) = ((x + part.0).max(0), (x + part.0 + part.2).min(tw));
        let last = (part.1 + part.3).min(self.rows.len() as i32);
        let Some(&(run, first)) = self.rows.get(part.1.max(0) as usize) else {
            return;
        };
        let mut px = &self.px[first as usize..];
        for &(at, n) in &self.runs[run as usize..] {
            if (at / self.w) as i32 >= last {
                break;
            }
            let (run, rest) = px.split_at(n as usize);
            px = rest;
            let (rx, ry) = (x + (at % self.w) as i32, y + (at / self.w) as i32);
            let (from, till) = (rx.max(left), (rx + n as i32).min(right));
            if ry < 0 || ry >= th || from >= till {
                continue;
            }
            let row = (ry * tw) as usize;
            let cells = &mut dst[row + from as usize..row + till as usize];
            for (d, s) in cells.iter_mut().zip(&run[(from - rx) as usize..]) {
                if s[3] == 255 {
                    *d = *s;
                    continue;
                }
                let k = 255 - s[3] as u32;
                for c in 0..4 {
                    d[c] = (s[c] as u32 + (d[c] as u32 * k + 127) / 255).min(255) as u8;
                }
            }
        }
    }
}

impl Pet {
    /// Reads a pet and scales the frames the overlay plays to each height.
    pub fn load(name: &str, heights: &[u32]) -> Result<Pet> {
        let path = sheet_path(name).context("no such pet, or its sheet is neither WebP nor PNG")?;
        Pet::from_sheet(&path, heights)
    }

    pub(super) fn from_sheet(path: &Path, heights: &[u32]) -> Result<Pet> {
        let bytes = std::fs::read(path)?;
        let (w, h, px) = decode(&bytes)?;
        let (_, (fw, fh)) = layout(w, h).context("not a pet's sprite sheet")?;
        let (mut frames, mut changes) = (HashMap::new(), HashMap::new());
        for &height in heights {
            let height = height.max(8);
            let width = ((height as f32) * fw as f32 / fh as f32).round().max(1.0) as u32;
            for mood in Mood::ALL {
                let mut drawn: Vec<Pixmap> = vec![];
                for k in 0..mood.frames() {
                    let mut src = Pixmap::new(fw, fh).context("frame")?;
                    let (x0, y0) = (k * fw, mood.row() * fh);
                    let stride = w as usize * 4;
                    for row in 0..fh as usize {
                        let at = (y0 as usize + row) * stride + x0 as usize * 4;
                        let to = row * fw as usize * 4;
                        src.data_mut()[to..to + fw as usize * 4]
                            .copy_from_slice(&px[at..at + fw as usize * 4]);
                    }
                    let mut out = Pixmap::new(width, height).context("frame")?;
                    let paint = PixmapPaint {
                        quality: FilterQuality::Bicubic,
                        ..Default::default()
                    };
                    let t =
                        Transform::from_scale(width as f32 / fw as f32, height as f32 / fh as f32);
                    out.draw_pixmap(0, 0, src.as_ref(), &paint, t, None);
                    frames.insert((mood, k, height), Packed::of(&out));
                    drawn.push(out);
                }
                for (k, p) in drawn.iter().enumerate() {
                    let before = &drawn[(k + drawn.len() - 1) % drawn.len()];
                    changes.insert((mood, k as u32, height), difference(before, p));
                }
            }
        }
        Ok(Pet { frames, changes })
    }

    /// Forgets the frames of this height.
    pub fn drop_height(&mut self, height: u32) {
        self.frames.retain(|(_, _, h), _| *h != height);
        self.frames.shrink_to_fit();
        self.changes.retain(|(_, _, h), _| *h != height);
    }

    pub fn has(&self, height: u32) -> bool {
        self.frames.contains_key(&(Mood::Idle, 0, height.max(8)))
    }

    /// Where a mood's frame `to` differs from its frame `from` (through those between).
    pub fn changed(&self, mood: Mood, from: u32, to: u32, height: u32) -> Option<Rect> {
        let n = mood.frames();
        let steps = (to + n - from) % n;
        (1..=steps)
            .map(|s| {
                self.changes
                    .get(&(mood, (from + s) % n, height.max(8)))
                    .copied()
            })
            .try_fold((0, 0, 0, 0), |all, r| Some(joined(all, r?)))
    }

    pub fn frame(&self, mood: Mood, k: u32, height: u32) -> Option<&Packed> {
        self.frames.get(&(mood, k, height.max(8)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(f: &Packed, x: u32, y: u32) -> [u8; 3] {
        let mut p = Pixmap::new(f.w, y + 1).unwrap();
        f.draw(&mut p.as_mut(), (0, 0));
        let c = p.pixel(x, y).unwrap();
        [c.red(), c.green(), c.blue()]
    }

    #[test]
    fn a_packed_frame_is_the_same_picture() {
        // Holes, half-clear pixels, runs that end at one row's edge and go on at the next.
        let mut src = Pixmap::new(13, 9).unwrap();
        for (i, c) in src.data_mut().chunks_mut(4).enumerate() {
            match i * 7 % 5 {
                0 => {}
                1 => c.copy_from_slice(&[40, 20, 10, 90]),
                _ => c.copy_from_slice(&[(i % 200) as u8, 9, 3, 255]),
            }
        }
        let packed = Packed::of(&src);
        let paint = tiny_skia::PixmapPaint::default();
        for at in [(0, 0), (4, 3), (-5, -2), (15, 12), (40, 0), (-20, 0)] {
            let mut a = Pixmap::new(20, 15).unwrap();
            a.fill(tiny_skia::Color::from_rgba8(10, 80, 60, 200));
            let mut b = a.clone();
            packed.draw(&mut a.as_mut(), at);
            b.draw_pixmap(
                at.0,
                at.1,
                src.as_ref(),
                &paint,
                Transform::identity(),
                None,
            );
            for (p, q) in a.data().iter().zip(b.data()) {
                assert!(p.abs_diff(*q) <= 2, "{at:?}");
            }
        }
    }

    #[test]
    fn sheets_are_known_by_their_size() {
        assert_eq!(layout(1536, 1872), Some((9, (192, 208))));
        assert_eq!(layout(1536, 2288), Some((11, (192, 208))));
        // Scaled down whole: still a pet's.
        assert_eq!(layout(768, 936), Some((9, (96, 104))));
        assert_eq!(layout(1536, 1536), None);
        assert_eq!(layout(1000, 1872), None);
    }

    #[test]
    fn a_sheet_becomes_frames_at_the_sizes_shown() {
        // A sheet at half Codex's size: 8 × 96 by 9 × 104, each frame one colour (row, column).
        let (w, h) = (8 * 96u32, 9 * 104u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[
                    (x / 96 * 30) as u8,
                    (y / 104 * 25) as u8,
                    200,
                    255,
                ]);
            }
        }
        let mut webp = vec![];
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&px, w, h, image_webp::ColorType::Rgba8)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("at-pet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("spritesheet.webp");
        std::fs::write(&sheet, &webp).unwrap();
        let pet = Pet::from_sheet(&sheet, &[64, 26]).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        // Running is row 7: frame 2 of it is the colour of (column 2, row 7).
        let f = pet.frame(Mood::Running, 2, 64).unwrap();
        assert_eq!(f.w, 59);
        assert_eq!(pixel(f, 29, 32), [60, 175, 200]);
        // Every pixel of these differs from one frame to the next.
        assert_eq!(pet.changed(Mood::Running, 1, 2, 64), Some((0, 0, 59, 64)));
        assert_eq!(pet.changed(Mood::Running, 5, 0, 64), Some((0, 0, 59, 64)));
        assert_eq!(pet.changed(Mood::Running, 3, 3, 64), Some((0, 0, 0, 0)));
        assert_eq!(pet.changed(Mood::Running, 1, 2, 65), None);
        assert!(pet.has(26) && pet.frame(Mood::Waving, 3, 26).is_some());
        assert!(pet.frame(Mood::Waving, 4, 26).is_none());
    }

    #[test]
    fn a_part_of_a_frame_is_put_where_two_differ() {
        let mut a = Pixmap::new(30, 20).unwrap();
        for (i, c) in a.data_mut().chunks_mut(4).enumerate() {
            if i % 7 != 3 {
                c.copy_from_slice(&[(i % 90) as u8, 40, 10, if i % 5 == 0 { 120 } else { 255 }]);
            }
        }
        let mut b = a.clone();
        for (x, y) in [(4, 6), (21, 6), (9, 13)] {
            b.data_mut()[(y * 30 + x) * 4..][..4].copy_from_slice(&[200, 200, 200, 255]);
        }
        let r = difference(&a, &b);
        assert_eq!(r, (4, 6, 18, 8));
        assert_eq!(difference(&a, &a), (0, 0, 0, 0));
        // On a frame that shows a, clearing that part and drawing b's makes it b.
        let mut shown = Pixmap::new(40, 30).unwrap();
        Packed::of(&a).draw(&mut shown.as_mut(), (5, 5));
        for y in r.1..r.1 + r.3 {
            let at = ((y + 5) * 40 + r.0 + 5) as usize * 4;
            shown.data_mut()[at..at + r.2 as usize * 4].fill(0);
        }
        Packed::of(&b).draw_part(&mut shown.as_mut(), (5, 5), r);
        let mut want = Pixmap::new(40, 30).unwrap();
        Packed::of(&b).draw(&mut want.as_mut(), (5, 5));
        assert!(shown.data() == want.data());
    }

    #[test]
    fn a_png_sheet_reads_like_a_webp_one() {
        let (w, h) = (8 * 24u32, 11 * 26u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for (i, p) in px.chunks_mut(4).enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            p.copy_from_slice(&[(x / 24 * 30) as u8, (y / 26 * 20) as u8, 90, 255]);
        }
        let mut bytes = vec![];
        {
            let mut e = png::Encoder::new(&mut bytes, w, h);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(&px).unwrap();
        }
        assert_eq!(kind_of(&bytes), Some("png"));
        assert_eq!(dimensions(&bytes), Some((w, h)));
        assert_eq!(layout(w, h), Some((11, (24, 26))));
        let dir = std::env::temp_dir().join(format!("at-pet-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("spritesheet.png");
        std::fs::write(&sheet, &bytes).unwrap();
        let pet = Pet::from_sheet(&sheet, &[26]).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        // Waving is row 3: frame 1 is the colour of (column 1, row 3).
        let f = pet.frame(Mood::Waving, 1, 26).unwrap();
        assert_eq!(pixel(f, 12, 13), [30, 60, 90]);
        assert_eq!(kind_of(b"RIFF\0\0\0\0WEBPVP8L"), Some("webp"));
        assert_eq!(kind_of(b"GIF89a"), None);
    }

    #[test]
    #[ignore]
    fn every_installed_pet_loads() {
        let all = installed();
        assert!(!all.is_empty());
        for (name, _) in all {
            let pet = Pet::load(&name, &[64]).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert!(pet.has(64), "{name}");
        }
    }

    #[test]
    fn rows_play_at_codexs_pace() {
        assert_eq!(Mood::Running.frame_at(0), 0);
        assert_eq!(Mood::Running.frame_at(140), 1);
        assert_eq!(Mood::Running.frame_at(820), 0);
        assert_eq!(Mood::Waving.frame_at(175 * 3), 3);
        assert!(valid_name("boba") && valid_name("mecha-xiaobai-2"));
        assert!(!valid_name("../x") && !valid_name("A") && !valid_name(""));
    }
}
