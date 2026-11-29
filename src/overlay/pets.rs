//! Codex pets. A pet is a folder in $CODEX_HOME/pets/<name>/: pet.json and one sprite sheet
//! (spritesheet.webp), 8 columns by 9 rows (11 in its second version) of 192 × 208 frames, a row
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
    let text = std::fs::read_to_string(folder.join("pet.json")).ok()?;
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
    if file.contains('/') || file.starts_with('.') || !file.ends_with(".webp") {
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

/// Reads a sheet: its size and its pixels, premultiplied RGBA.
pub fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut d =
        image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).context("not a WebP picture")?;
    let (w, h) = d.dimensions();
    if w as u64 * h as u64 > 4096 * 4096 {
        bail!("the sheet is too big");
    }
    let n = d.output_buffer_size().context("the sheet is too big")?;
    let mut buf = vec![0u8; n];
    d.read_image(&mut buf).context("could not read the sheet")?;
    let mut rgba = if d.has_alpha() {
        buf
    } else {
        buf.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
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

/// A pet's frames at the heights shown (Clawd's, the list's).
pub struct Pet {
    frames: HashMap<(Mood, u32, u32), Pixmap>,
}

impl Pet {
    /// Reads a pet and scales the frames the overlay plays to each height.
    pub fn load(name: &str, heights: &[u32]) -> Result<Pet> {
        let path = sheet_path(name).context("no such pet, or not a WebP sheet")?;
        Pet::from_sheet(&path, heights)
    }

    fn from_sheet(path: &Path, heights: &[u32]) -> Result<Pet> {
        let bytes = std::fs::read(path)?;
        let (w, h, px) = decode(&bytes)?;
        let (_, (fw, fh)) = layout(w, h).context("not a pet's sprite sheet")?;
        let mut frames = HashMap::new();
        for &height in heights {
            let height = height.max(8);
            let width = ((height as f32) * fw as f32 / fh as f32).round().max(1.0) as u32;
            for mood in Mood::ALL {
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
                    frames.insert((mood, k, height), out);
                }
            }
        }
        Ok(Pet { frames })
    }

    pub fn has(&self, height: u32) -> bool {
        self.frames.contains_key(&(Mood::Idle, 0, height.max(8)))
    }

    pub fn frame(&self, mood: Mood, k: u32, height: u32) -> Option<&Pixmap> {
        self.frames.get(&(mood, k, height.max(8)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!((f.width(), f.height()), (59, 64));
        let mid = ((32 * f.width() + 29) * 4) as usize;
        assert_eq!(&f.data()[mid..mid + 3], &[60, 175, 200]);
        assert!(pet.has(26) && pet.frame(Mood::Waving, 3, 26).is_some());
        assert!(pet.frame(Mood::Waving, 4, 26).is_none());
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
