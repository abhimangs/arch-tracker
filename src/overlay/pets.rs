//! Codex pets. A pet is a folder in $CODEX_HOME/pets/<name>/: pet.json and one sprite sheet
//! (spritesheet.webp, or .png), 8 columns by 9 rows (11 in its second version) of 192 × 208 frames, a row
//! per animation. Codex's app plays them; the overlay plays them for Codex sessions, a row per
//! state, each frame scaled once to the size shown and then only copied.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

/// The tallest a pet is unpacked, in pixels.
const HEIGHT_MAX: u32 = 1024;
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
#[derive(Default)]
pub struct Pet {
    moods: HashMap<(Mood, u32), Frames>,
    /// The process that unpacks its sheet now, and until when it may.
    job: Option<(std::process::Child, std::time::Instant)>,
    /// The heights it was unpacked for (each once: a sheet that can't be isn't tried forever).
    tried: std::collections::HashSet<u32>,
    /// Which version of the sheet the moods are of.
    stamp: Option<(u64, u64)>,
}

impl Drop for Pet {
    fn drop(&mut self) {
        if let Some((mut child, _)) = self.job.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A mood's frames, each with what differs between it and the one before it in the loop.
type Frames = Vec<(Packed, Rect)>;

/// A frame without its empty pixels (about half of one): the rest, premultiplied RGBA, in runs
/// along its rows.
#[derive(Clone)]
pub struct Packed {
    w: u32,
    /// Where each run starts (y * w + x) and how many pixels it has.
    runs: Vec<(u32, u32)>,
    px: Vec<[u8; 4]>,
    /// Per row: its first run and first pixel.
    rows: Vec<(u32, u32)>,
}

impl Packed {
    pub fn of(p: &Pixmap) -> Packed {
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
        Packed::new(w, p.height(), runs, px)
    }

    fn new(w: u32, h: u32, runs: Vec<(u32, u32)>, px: Vec<[u8; 4]>) -> Packed {
        let mut rows = Vec::with_capacity(h as usize);
        let (mut run, mut first) = (0usize, 0u32);
        for y in 0..h {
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

/// A pet's whole sheet, as pixels, and the size of one frame on it.
struct Sheet {
    w: u32,
    px: Vec<u8>,
    frame: (u32, u32),
}

impl Sheet {
    fn read(path: &Path) -> Result<Sheet> {
        let (w, h, px) = decode(&std::fs::read(path)?)?;
        let (_, frame) = layout(w, h).context("not a pet's sprite sheet")?;
        Ok(Sheet { w, px, frame })
    }

    /// A mood's frames, scaled to this height.
    fn frames(&self, mood: Mood, height: u32) -> Result<Frames> {
        let (fw, fh) = self.frame;
        let height = height.max(8);
        let width = ((height as f32) * fw as f32 / fh as f32).round().max(1.0) as u32;
        let mut drawn: Vec<Pixmap> = vec![];
        for k in 0..mood.frames() {
            let mut src = Pixmap::new(fw, fh).context("frame")?;
            let (x0, y0) = (k * fw, mood.row() * fh);
            let stride = self.w as usize * 4;
            for row in 0..fh as usize {
                let at = (y0 as usize + row) * stride + x0 as usize * 4;
                let to = row * fw as usize * 4;
                src.data_mut()[to..to + fw as usize * 4]
                    .copy_from_slice(&self.px[at..at + fw as usize * 4]);
            }
            let mut out = Pixmap::new(width, height).context("frame")?;
            let paint = PixmapPaint {
                quality: FilterQuality::Bicubic,
                ..Default::default()
            };
            let t = Transform::from_scale(width as f32 / fw as f32, height as f32 / fh as f32);
            out.draw_pixmap(0, 0, src.as_ref(), &paint, t, None);
            drawn.push(out);
        }
        let frames = drawn.iter().enumerate().map(|(k, p)| {
            let before = &drawn[(k + drawn.len() - 1) % drawn.len()];
            (Packed::of(p), difference(before, p))
        });
        Ok(frames.collect())
    }
}

impl Pet {
    /// Reads a pet and scales the frames the overlay plays to each height.
    #[cfg(test)]
    pub fn load(name: &str, heights: &[u32]) -> Result<Pet> {
        let path = sheet_path(name).context("no such pet, or its sheet is neither WebP nor PNG")?;
        Pet::from_sheet(&path, heights)
    }

    #[cfg(test)]
    pub(super) fn from_sheet(path: &Path, heights: &[u32]) -> Result<Pet> {
        let sheet = Sheet::read(path)?;
        let mut pet = Pet::default();
        for &height in heights {
            for mood in Mood::ALL {
                let frames = sheet.frames(mood, height)?;
                pet.moods.insert((mood, height.max(8)), frames);
            }
        }
        Ok(pet)
    }

    /// Has these moods at these heights to play, or on their way (see has). Reading a whole sheet takes some 20 MB
    /// for a moment, so a process of its own does it, once per pet and height, and leaves the
    /// frames in the cache folder: here only the moods on screen are read from there.
    pub fn want(&mut self, name: &str, wants: &[(Mood, u32)]) -> Result<()> {
        if let Some((child, until)) = &mut self.job {
            match child.try_wait()? {
                Some(s) => {
                    self.job = None;
                    if !s.success() {
                        bail!("could not unpack the pet's sheet");
                    }
                }
                None if std::time::Instant::now() > *until => {
                    bail!("unpacking the pet's sheet took too long")
                }
                None => {}
            }
        }
        let wants: Vec<(Mood, u32)> = wants.iter().map(|(m, h)| (*m, (*h).max(8))).collect();
        // (A size left behind may have to be unpacked again: its file makes room for newer ones.)
        self.tried.retain(|h| wants.iter().any(|w| w.1 == *h));
        if wants.iter().any(|w| w.1 > HEIGHT_MAX) {
            bail!("too big for a pet");
        }
        let mut missing: Vec<(Mood, u32)> = (wants.iter().copied())
            .filter(|k| !self.moods.contains_key(k))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let sheet =
            sheet_path(name).context("no such pet, or its sheet is neither WebP nor PNG")?;
        let stamp = stamp_of(&sheet)?;
        if self.stamp != Some(stamp) {
            self.stamp = Some(stamp);
            // Another version of the sheet: no two of its moods from different ones.
            self.tried.clear();
            self.moods.clear();
            missing = wants;
        }
        for (mood, height) in missing {
            if let Some(f) = read_mood(&cache_file(name, height), stamp, mood, height) {
                self.moods.insert((mood, height), f);
                self.tried.remove(&height);
                continue;
            }
            if self.job.is_none() {
                if !self.tried.insert(height) {
                    bail!("its unpacked frames can't be read");
                }
                self.job = Some((
                    unpack_apart(name, height)?,
                    std::time::Instant::now() + UNPACK_MAX,
                ));
            }
        }
        Ok(())
    }

    /// Whether a mood is there to play at this height.
    pub fn has(&self, mood: Mood, height: u32) -> bool {
        self.moods.contains_key(&(mood, height.max(8)))
    }

    /// Whether its sheet is being unpacked.
    pub fn unpacking(&self) -> bool {
        self.job.is_some()
    }

    /// Forgets every mood but these.
    pub fn keep(&mut self, wants: &[(Mood, u32)]) {
        self.moods
            .retain(|(m, h), _| wants.iter().any(|(wm, wh)| (wm, &(*wh).max(8)) == (m, h)));
        self.moods.shrink_to_fit();
    }

    /// Where a mood's frame `to` differs from its frame `from` (through those between).
    pub fn changed(&self, mood: Mood, from: u32, to: u32, height: u32) -> Option<Rect> {
        let n = mood.frames();
        let steps = (to + n - from) % n;
        (1..=steps)
            .map(|s| {
                let f = self.moods.get(&(mood, height.max(8)))?;
                Some(f.get(((from + s) % n) as usize)?.1)
            })
            .try_fold((0, 0, 0, 0), |all, r| Some(joined(all, r?)))
    }

    pub fn frame(&self, mood: Mood, k: u32, height: u32) -> Option<&Packed> {
        Some(&self.moods.get(&(mood, height.max(8)))?.get(k as usize)?.0)
    }
}

const CACHE_MAGIC: &[u8; 8] = b"ATPETS1\n";
/// So many unpacked pets (one file per pet and height, a few megabytes) are kept.
const CACHE_FILES: usize = 6;
/// The process that unpacks a pet has this long.
const UNPACK_MAX: std::time::Duration = std::time::Duration::from_secs(10);

/// The cache folder, or, when that can't be written to, one that lasts as long as the session.
fn cache_dir() -> PathBuf {
    let dir = crate::util::xdg("XDG_CACHE_HOME", ".cache").join("arch-tracker/pets");
    let open = |d: &Path| {
        use std::os::unix::ffi::OsStrExt;
        let Ok(p) = std::ffi::CString::new(d.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: a path that ends in a zero byte, only looked at.
        unsafe { libc::access(p.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    };
    if open(&dir) || (std::fs::create_dir_all(&dir).is_ok() && open(&dir)) {
        return dir;
    }
    crate::util::runtime_dir().join("arch-tracker-pets")
}

fn cache_file(name: &str, height: u32) -> PathBuf {
    cache_dir().join(format!("{name}-{height}.frames"))
}

/// Which version of a sheet a cache file was made from: its size and time.
fn stamp_of(sheet: &Path) -> Result<(u64, u64)> {
    let m = sheet.metadata()?;
    let t = m.modified()?.duration_since(std::time::UNIX_EPOCH)?;
    Ok((m.len(), t.as_nanos() as u64))
}

/// What the process that unpacks a pet does: its frames at this height, into the cache folder.
pub fn unpack(name: &str, height: u32) -> Result<()> {
    let height = height.clamp(8, HEIGHT_MAX);
    let sheet = sheet_path(name).context("no such pet, or its sheet is neither WebP nor PNG")?;
    let stamp = stamp_of(&sheet)?;
    let sheet = Sheet::read(&sheet)?;
    std::fs::create_dir_all(cache_dir())?;
    let frames = |mood| sheet.frames(mood, height);
    write_moods(&cache_file(name, height), stamp, frames)?;
    // The ones made last stay.
    let mut all: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(cache_dir())?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "frames"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    all.sort_by(|a, b| b.cmp(a));
    for (_, old) in all.into_iter().skip(CACHE_FILES) {
        let _ = std::fs::remove_file(old);
    }
    // What one that was stopped halfway left.
    for e in std::fs::read_dir(cache_dir())?.flatten() {
        let part = (e.path().extension()).is_some_and(|x| x.to_string_lossy().starts_with("part"));
        let old = (e.metadata().ok())
            .and_then(|m| m.modified().ok()?.elapsed().ok())
            .is_some_and(|t| t > UNPACK_MAX * 6);
        if part && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(())
}

/// Starts `unpack` in a process of its own (this program, also when it was replaced meanwhile).
fn unpack_apart(name: &str, height: u32) -> Result<std::process::Child> {
    let null = std::process::Stdio::null;
    Ok(std::process::Command::new("/proc/self/exe")
        .args(["unpack-pet", name, &height.to_string()])
        .stdin(null())
        .stdout(null())
        // (What it stops on is for the journal.)
        .stderr(std::process::Stdio::inherit())
        .spawn()?)
}

/// The file: magic, the sheet's stamp, where each mood starts and how long it is, then per frame
/// its size, what changed in it, its runs and its pixels.
/// One mood at a time: all of them at once are tens of megabytes when he is shown large.
fn write_moods(
    file: &Path,
    stamp: (u64, u64),
    frames: impl Fn(Mood) -> Result<Frames>,
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let part = file.with_extension(format!("part{}", std::process::id()));
    let put = || -> Result<()> {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&part)?);
        let mut at = HEAD + Mood::ALL.len() * 8;
        let mut index: Vec<u8> = vec![];
        f.write_all(CACHE_MAGIC)?;
        f.write_all(&stamp.0.to_le_bytes())?;
        f.write_all(&stamp.1.to_le_bytes())?;
        f.write_all(&vec![0; at - HEAD])?;
        for mood in Mood::ALL {
            let from = at;
            for (p, r) in frames(mood)? {
                let head = [p.w, p.rows.len() as u32];
                let rect = [r.0, r.1, r.2, r.3].map(|v| v as u32);
                let counts = [p.runs.len() as u32, p.px.len() as u32];
                for v in head.iter().chain(&rect).chain(&counts) {
                    f.write_all(&v.to_le_bytes())?;
                }
                for (a, n) in &p.runs {
                    f.write_all(&a.to_le_bytes())?;
                    f.write_all(&n.to_le_bytes())?;
                }
                f.write_all(p.px.as_flattened())?;
                at += 32 + p.runs.len() * 8 + p.px.len() * 4;
            }
            index.extend((from as u32).to_le_bytes());
            index.extend(((at - from) as u32).to_le_bytes());
        }
        f.seek(SeekFrom::Start(HEAD as u64))?;
        f.write_all(&index)?;
        f.flush()?;
        Ok(std::fs::rename(&part, file)?)
    };
    let done = put();
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// The bytes before the index: magic and stamp.
const HEAD: usize = 24;

/// Reads one mood (None: no such file, one of another version of the sheet, or a broken one).
fn read_mood(file: &Path, stamp: (u64, u64), mood: Mood, height: u32) -> Option<Frames> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(file).ok()?;
    let mut head = [0u8; HEAD + Mood::ALL.len() * 8];
    f.read_exact(&mut head).ok()?;
    let long = |i: usize| Some(u64::from_le_bytes(head[i..i + 8].try_into().ok()?));
    if &head[..8] != CACHE_MAGIC || (long(8)?, long(16)?) != stamp {
        return None;
    }
    let i = HEAD + Mood::ALL.iter().position(|m| *m == mood)? * 8;
    let short = |i: usize| Some(u32::from_le_bytes(head[i..i + 4].try_into().ok()?));
    let (at, len) = (short(i)? as u64, short(i + 4)? as u64);
    if at + len > f.metadata().ok()?.len() {
        return None;
    }
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut r = std::io::BufReader::with_capacity(16 << 10, f).take(len);
    let mut frames = Vec::with_capacity(mood.frames() as usize);
    for _ in 0..mood.frames() {
        let mut n = [0u8; 32];
        r.read_exact(&mut n).ok()?;
        let v = |i: usize| u32::from_le_bytes([n[i * 4], n[i * 4 + 1], n[i * 4 + 2], n[i * 4 + 3]]);
        let (w, h, runs_n, px_n) = (v(0), v(1), v(6), v(7));
        let area = w.checked_mul(h).filter(|a| (1..=4096 * 4096).contains(a))?;
        // As high as asked for, and no more than the file still has.
        let bytes = runs_n as u64 * 8 + px_n as u64 * 4;
        if h != height || w > 4096 || runs_n > px_n || px_n > area || bytes > r.limit() {
            return None;
        }
        let mut runs = vec![(0u32, 0u32); runs_n as usize];
        let (mut end, mut sum) = (0u32, 0u32);
        for run in &mut runs {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).ok()?;
            let (a, n) = b.split_at(4);
            *run = (
                u32::from_le_bytes(a.try_into().ok()?),
                u32::from_le_bytes(n.try_into().ok()?),
            );
            // In order, within one row each, as many pixels in all as there are.
            if run.0 < end || run.1 == 0 || run.1 > w - run.0 % w || run.0 >= area {
                return None;
            }
            end = run.0 + run.1;
            sum += run.1;
        }
        if sum != px_n {
            return None;
        }
        let mut px = vec![[0u8; 4]; px_n as usize];
        r.read_exact(px.as_flattened_mut()).ok()?;
        let rect = (v(2) as i32, v(3) as i32, v(4) as i32, v(5) as i32);
        frames.push((Packed::new(w, h, runs, px), rect));
    }
    Some(frames)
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
        assert!(pet.frame(Mood::Waving, 3, 26).is_some());
        assert!(pet.frame(Mood::Waving, 4, 26).is_none());
    }

    #[test]
    fn unpacked_frames_come_back_as_they_were() {
        let mut p = Pixmap::new(9, 8).unwrap();
        let mut pet = Pet::default();
        for mood in Mood::ALL {
            let frames = (0..mood.frames()).map(|k| {
                for (i, c) in p.data_mut().chunks_mut(4).enumerate() {
                    let on = !(i + k as usize + mood.row() as usize).is_multiple_of(4);
                    c.copy_from_slice(&if on { [k as u8, 7, 9, 200] } else { [0; 4] });
                }
                (Packed::of(&p), (k as i32, 1, 2, 3))
            });
            let frames = frames.collect();
            pet.moods.insert((mood, 8), frames);
        }
        let file = std::env::temp_dir().join(format!("at-pets-{}.frames", std::process::id()));
        write_moods(&file, (5, 6), |m| Ok(pet.moods[&(m, 8)].clone())).unwrap();
        for mood in Mood::ALL {
            let got = read_mood(&file, (5, 6), mood, 8).unwrap();
            let want = &pet.moods[&(mood, 8)];
            assert_eq!(got.len(), want.len());
            for ((a, ra), (b, rb)) in got.iter().zip(want) {
                assert_eq!((a.w, &a.runs, &a.px, ra), (b.w, &b.runs, &b.px, rb));
                assert_eq!(a.rows, b.rows);
            }
        }
        // Another height than it says, another version of the sheet, a file cut short, one with bytes changed.
        assert!(read_mood(&file, (5, 6), Mood::Idle, 9).is_none());
        assert!(read_mood(&file, (5, 7), Mood::Idle, 8).is_none());
        let whole = std::fs::read(&file).unwrap();
        std::fs::write(&file, &whole[..whole.len() - 9]).unwrap();
        assert!(read_mood(&file, (5, 6), Mood::Running, 8).is_none());
        for i in (HEAD..whole.len()).step_by(3) {
            let mut bad = whole.clone();
            bad[i] ^= 0xff;
            std::fs::write(&file, &bad).unwrap();
            for mood in Mood::ALL {
                // Refused or drawn: never a panic.
                for (f, _) in read_mood(&file, (5, 6), mood, 8).unwrap_or_default() {
                    f.draw(&mut Pixmap::new(12, 12).unwrap().as_mut(), (1, 1));
                }
            }
        }
        std::fs::remove_file(&file).ok();
        pet.keep(&[(Mood::Idle, 3), (Mood::Running, 90)]);
        assert_eq!(pet.moods.len(), 1);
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
            Pet::load(&name, &[64]).unwrap_or_else(|e| panic!("{name}: {e:#}"));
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
