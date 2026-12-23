//! One frame of the overlay: each session's Clawd with the subagents it sent out below him, the
//! count badge, and on hover a label and the × that hides the overlay.

use super::agents::{Agent, CELEBRATE_MS, End, FADE_MS};
use super::anim::{Area, Doc, Scratch};
use super::font::Font;
use super::pets::{Mood, Pet};
use super::sessions::{Need, State};
use crate::config::Pictures;
use std::collections::{HashMap, HashSet};
use tiny_skia::{
    FillRule, FilterQuality, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform,
};

/// The part of Clawd's pictures each cell shows (picture units): his body with room for the
/// hammer, the anvil, the beacon's light and the Zzz.
pub const AREA: Area = Area {
    x: -4.0,
    y: -6.0,
    w: 29.0,
    h: 23.0,
};

/// Which picture a sprite plays: a session's, by its state, or a subagent's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Session(State),
    Agent,
    AgentDone,
}

impl Role {
    /// The state whose frame rate it moves at.
    fn pace(self) -> State {
        match self {
            Role::Session(s) => s,
            Role::Agent => State::Working,
            Role::AgentDone => State::Done,
        }
    }

    fn picture(self, p: &Pictures) -> &str {
        match self {
            Role::Session(State::Working) => &p.working,
            Role::Session(State::Waiting) => &p.waiting,
            Role::Session(State::Done) => &p.done,
            Role::Session(State::Idle) => &p.idle,
            Role::Session(State::Limit) => &p.limit,
            Role::Agent => &p.agent,
            Role::AgentDone => &p.agent_done,
        }
    }
}

/// A subagent's size next to Clawd's.
const MINI_SCALE: f32 = 0.5;
/// Subagents shown under a Clawd; with more, the last place says "+n".
pub const MINIS_MAX: usize = 4;
/// How long a new subagent takes to come out of Clawd and reach its place (ms).
pub const SPAWN_MS: i64 = 450;
/// The label area's width, beside the Clawds.
const LABEL_W: u32 = 300;
/// The list of sessions on hover (in the label area): its header, each row, its padding, and the
/// most rows it shows.
const LIST_HEAD: u32 = 26;
const LIST_ROW: u32 = 30;
const LIST_PAD: u32 = 6;
pub const LIST_MAX: usize = 10;
/// The moment of its picture a row's small Clawd shows.
const ROW_POSE_MS: i64 = 1400;

/// How many rows of the list fit on a screen `height` high with Clawd `off` from its edge (the
/// rest scroll).
pub fn list_fits(height: i32, off: i32) -> usize {
    let room = (height as f32 * 0.8) as i32;
    let room = room.min(height - off) - (LIST_HEAD + 2 * LIST_PAD) as i32;
    ((room / LIST_ROW as i32).max(3) as usize).min(LIST_MAX)
}

/// Where labels go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Labels {
    Hover,
    Always,
    Never,
}

/// A rectangle in device pixels: x, y, w, h.
pub type Rect = (i32, i32, i32, i32);

/// The smallest rectangle holding both (an empty one adds nothing).
pub fn union(a: Rect, b: Rect) -> Rect {
    if a.2 <= 0 || a.3 <= 0 {
        return b;
    }
    if b.2 <= 0 || b.3 <= 0 {
        return a;
    }
    let (x0, y0) = (a.0.min(b.0), a.1.min(b.1));
    let (x1, y1) = ((a.0 + a.2).max(b.0 + b.2), (a.1 + a.3).max(b.1 + b.3));
    (x0, y0, x1 - x0, y1 - y0)
}

/// The part of `r` on a w × h surface (None: nothing of it).
pub fn clip(r: Rect, w: u32, h: u32) -> Option<Rect> {
    let (x0, y0) = (r.0.max(0), r.1.max(0));
    let (x1, y1) = ((r.0 + r.2).min(w as i32), (r.1 + r.3).min(h as i32));
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// A picture drawn this frame.
struct Job {
    /// Where, in device px (its sprite's size).
    rect: Rect,
    role: Role,
    since: i64,
    /// A subagent coming out of Clawd or fading: drawn with this opacity, and transform.
    alpha: f32,
    grow: Option<Transform>,
    /// A Codex pet's animation, instead of a picture of Clawd.
    pet: Option<Mood>,
}

impl Job {
    /// Moving or fading: the whole frame is drawn again while it does.
    fn passing(&self) -> bool {
        self.grow.is_some() || self.alpha < 1.0
    }
}

/// Which frame of its picture a sprite shows.
#[derive(Debug, Clone, Copy)]
enum Moment {
    /// Frame n of a loop drawn at f frames a second (kept once drawn).
    Loop(u32, u32),
    /// Frames a and b of the two layers of a split picture, drawn at f frames a second.
    Parts(u32, u32, u32),
    /// The moment (ms into the picture) of a picture drawn live.
    Live(f64),
}

/// How what is on screen moves: frames played over and over (see reel.rs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Beat {
    /// What is shown.
    pub key: u64,
    /// How long each frame stays (ms), the first one, and how many there are.
    pub step: f64,
    pub first: i64,
    pub frames: usize,
}

/// Of a loop too long to keep, a stretch to play over and over is looked for from and until
/// here (ms).
const SEAM_WITHIN_MS: f64 = 30_000.0;
const SEAM_AFTER_MS: f64 = 5_000.0;
/// It is no shorter than this, or than all there is room for if that is LEAST_FRAMES or more.
const SEAM_LEAST_MS: f64 = 1_400.0;
const LEAST_FRAMES: usize = 8;
/// How high (px) Clawd is on the frames drawn to look for it.
const SEAM_PX: f32 = 32.0;
/// If it can't be had at the full rate, it is looked for at this one (ms a frame).
const SEAM_SLOW: f64 = 100.0;

/// The middle of frame `k`, `step` ms each: what it shows doesn't hang on a rounding.
pub fn middle(k: i64, step: f64) -> i64 {
    ((k as f64 + 0.5) * step).round() as i64
}

/// The same cells, all started at 0.
pub fn timeless(cells: &[Cell]) -> Vec<Cell> {
    let mut v = cells.to_vec();
    for c in &mut v {
        c.since = 0;
        for a in &mut c.minis {
            a.since = 0;
        }
    }
    v
}

fn lcm(a: u64, b: u64) -> u64 {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    a / x.max(1) * b
}

/// The frame on screen, kept so that the next one redraws only the pictures that moved: what
/// lies over them (badges, labels, the list's words) is drawn once, and again only when it
/// changes.
#[derive(Default)]
pub struct Composer {
    back: Option<Pixmap>,
    /// Per picture drawn (as `slots`).
    over: Vec<Option<Over>>,
    key: u64,
    /// The pictures drawn: where, and which of their frames.
    slots: Vec<(Rect, u64, Option<Painted>)>,
    /// The list's row under the pointer: where it is on the frame, and what was there before it
    /// was lit.
    lit: Option<(usize, Rect, Vec<u8>)>,
    /// The frame of the other size, from before the list opened or closed: it is put back as it
    /// was if nothing on it changed meanwhile.
    spare: Option<Box<Composer>>,
}

/// A frame bigger than this isn't kept for later (many sessions' list).
const SPARE_MAX: usize = 1_500_000;

impl Composer {
    /// The spare frame takes the place of the one on screen if it is the one wanted now.
    fn put_back(&mut self, (bw, bh): (u32, u32), key: u64) -> bool {
        let fits = |c: &Composer| {
            c.key == key && (c.back.as_ref()).is_some_and(|b| (b.width(), b.height()) == (bw, bh))
        };
        if fits(self) || !self.spare.as_deref().is_some_and(fits) {
            return false;
        }
        let Some(spare) = self.spare.take() else {
            return false;
        };
        let was = std::mem::replace(self, *spare);
        self.keep(was);
        true
    }

    /// Keeps a frame for later, without the light on a row.
    fn keep(&mut self, mut was: Composer) {
        was.spare = None;
        was.light(None, 1.0);
        let small = |b: &Pixmap| b.data().len() <= SPARE_MAX;
        self.spare = was.back.as_ref().is_some_and(small).then(|| Box::new(was));
    }

    /// Lights the list's row `k` (at `at`, inside the frame) in place of the one lit before,
    /// without drawing anything again. Returns what changed.
    fn light(&mut self, row: Option<(usize, Rect)>, scale: f32) -> Option<Rect> {
        if row.map(|r| r.0) == self.lit.as_ref().map(|l| l.0) {
            return None;
        }
        let back = self.back.as_mut()?;
        let (bw, bh) = (back.width(), back.height());
        let line = |r: Rect, y: i32| {
            let i = ((r.1 + y) as usize * bw as usize + r.0 as usize) * 4;
            i..i + r.2 as usize * 4
        };
        let mut dirty = None;
        if let Some((_, r, was)) = self.lit.take() {
            for (y, px) in was.chunks_exact(r.2 as usize * 4).enumerate() {
                back.data_mut()[line(r, y as i32)].copy_from_slice(px);
            }
            dirty = Some(r);
        }
        if let Some((k, at)) = row
            && let Some(r) = clip(at, bw, bh)
            && let Some(mut shape) = Pixmap::new(r.2 as u32, r.3 as u32)
        {
            let (w, h) = (r.2 as f32, r.3 as f32);
            let c = [255; 4];
            pill(
                &mut shape.as_mut(),
                0.0,
                0.0,
                w,
                h,
                8.0 * scale,
                c,
                c,
                scale,
            );
            let mut was = Vec::with_capacity(r.2 as usize * r.3 as usize * 4);
            for y in 0..r.3 {
                let px = &mut back.data_mut()[line(r, y)];
                was.extend_from_slice(px);
                let from = y as usize * r.2 as usize * 4;
                for (p, m) in px
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(shape.data()[from..].as_chunks::<4>().0)
                {
                    // Lighter where the panel shows, the less the lighter it is already (words).
                    let top = p[0].max(p[1]).max(p[2]) as u32;
                    let add = 21 * (255 - top) * m[3] as u32 / (255 * 255);
                    for v in &mut p[..3] {
                        *v = (*v as u32 + add).min(255) as u8;
                    }
                    p[3] = (p[3] as u32 + (255 - p[3] as u32) * m[3] as u32 / 255) as u8;
                }
            }
            self.lit = Some((k, r, was));
            dirty = Some(dirty.map_or(r, |d| union(d, r)));
        }
        dirty
    }
}

/// What lies over a picture that moves (a badge, his ✕): that part of it, and where it is.
struct Over {
    pix: super::pets::Packed,
    at: Rect,
}

impl Over {
    /// The part of `whole` over `at` (None: nothing is there).
    fn part(whole: &Pixmap, at: Rect) -> Option<Over> {
        let at = clip(at, whole.width(), whole.height())?;
        let mut pix = Pixmap::new(at.2 as u32, at.3 as u32)?;
        let (from, to) = (whole.width() as usize * 4, at.2 as usize * 4);
        for (k, row) in pix.data_mut().chunks_exact_mut(to).enumerate() {
            let i = (at.1 as usize + k) * from + at.0 as usize * 4;
            row.copy_from_slice(&whole.data()[i..i + to]);
        }
        let empty = pix.data().iter().all(|b| *b == 0);
        (!empty).then(|| Over {
            pix: super::pets::Packed::of(&pix),
            at,
        })
    }

    /// Puts what of it lies within `r` on the frame.
    fn put(&self, back: &mut Pixmap, r: Rect) {
        let (x, y) = (self.at.0, self.at.1);
        let r = (r.0 - x, r.1 - y, r.2, r.3);
        if let Some(r) = clip(r, self.at.2 as u32, self.at.3 as u32) {
            self.pix.draw_part(&mut back.as_mut(), (x, y), r);
        }
    }
}

impl Composer {
    /// The frame as composed: premultiplied RGBA.
    pub fn bytes(&self) -> &[u8] {
        self.back.as_ref().map_or(&[], |b| b.data())
    }

    /// Forgets the frame (the overlay hid): the next one is drawn whole.
    pub fn clear(&mut self) {
        *self = Composer::default();
    }
}

/// The list's panel: its left edge and width (logical px), clear of the column by a gap.
fn list_box(geo: &Geometry) -> Option<(f32, f32)> {
    let (lx, _, lw, _) = geo.list_rect()?;
    let gap = 6.0;
    let bx = if geo.labels_left {
        lx as f32
    } else {
        lx as f32 + gap
    };
    Some((bx, lw as f32 - gap))
}

/// What the pointer changes in a frame. While the list is open Clawd's × stays, wherever the pointer
/// is: nothing is drawn again as it goes from him to the list and away.
fn held(geo: &Geometry, hover: Option<(usize, Part)>) -> Option<(usize, Part)> {
    match hover {
        Some((_, Part::Close | Part::Agent(_))) => hover,
        // (Another Clawd of a stack: the × is his.)
        Some((i, Part::Clawd)) if i > 0 => hover,
        _ if geo.list > 0 => Some((0, Part::Clawd)),
        _ => hover,
    }
}

/// The pet animation for a state: at work it runs, wanting you it waves, done it jumps (or, on an
/// error, looks sorry), waiting for the usage limit it waits, asleep it idles.
fn mood_of(state: State, failed: bool) -> Mood {
    match state {
        State::Working => Mood::Running,
        State::Waiting => Mood::Waving,
        State::Done if failed => Mood::Failed,
        State::Done => Mood::Jumping,
        State::Limit => Mood::Waiting,
        State::Idle => Mood::Idle,
    }
}

/// "4 open · 2 want you"
fn list_head((open, want): (usize, usize)) -> String {
    match want {
        0 => format!("{open} open"),
        n => format!("{open} open · {n} want you"),
    }
}

fn agents_at_work(c: &Cell) -> usize {
    c.minis.iter().filter(|a| a.end.is_none()).count()
}

/// Whether a cell shows its label (the list of sessions takes its place).
fn shows_label(geo: &Geometry, labels: Labels, part: Option<Part>) -> bool {
    geo.list == 0
        && geo.label_w > 0
        && (labels == Labels::Always
            || (labels == Labels::Hover && matches!(part, Some(Part::Clawd | Part::Close))))
}

/// Copies a sprite's pixels to (x, y) as they are (what was there goes).
fn copy_pixmap(pm: &mut PixmapMut, sp: &Pixmap, x: i32, y: i32) {
    let (pw, ph) = (pm.width(), pm.height());
    let Some((cx, cy, cw, ch)) = clip((x, y, sp.width() as i32, sp.height() as i32), pw, ph) else {
        return;
    };
    let (ds, ss) = (pw as usize * 4, sp.width() as usize * 4);
    let (src, dst) = (sp.data(), pm.data_mut());
    let n = cw as usize * 4;
    for row in 0..ch {
        let d = (cy + row) as usize * ds + cx as usize * 4;
        let s = (cy + row - y) as usize * ss + (cx - x) as usize * 4;
        dst[d..d + n].copy_from_slice(&src[s..s + n]);
    }
}

/// Copies into `r` of `dst` what `src`, with its corner at (x, y), has there (`r` inside both).
fn copy_part(dst: &mut Pixmap, src: &Pixmap, (x, y): (i32, i32), r: Rect) {
    let (ds, ss) = (dst.width() as usize * 4, src.width() as usize * 4);
    let (from, to) = (src.data(), dst.data_mut());
    let n = r.2 as usize * 4;
    for row in r.1..r.1 + r.3 {
        let d = row as usize * ds + r.0 as usize * 4;
        let s = (row - y) as usize * ss + (r.0 - x) as usize * 4;
        if let (Some(from), Some(to)) = (from.get(s..s + n), to.get_mut(d..d + n)) {
            to.copy_from_slice(from);
        }
    }
}

fn clear_rect(dst: &mut Pixmap, r: Rect) {
    let stride = dst.width() as usize * 4;
    let (x, y, w, h) = (r.0 as usize, r.1 as usize, r.2 as usize, r.3 as usize);
    let d = dst.data_mut();
    for row in y..y + h {
        let at = row * stride + x * 4;
        d[at..at + w * 4].fill(0);
    }
}

/// What one cell shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    /// The session a click goes to.
    pub pid: u32,
    pub state: State,
    pub need: Option<Need>,
    /// When its state began (ms): its animation starts there.
    pub since: i64,
    /// When its turn began (ms), for "working 4m".
    pub turn_since: Option<i64>,
    pub project: String,
    /// Sessions open (shown as a badge when above one, in one-logo mode).
    pub count: usize,
    /// Of those, the ones that want you: need you or are done (the second badge).
    pub wanting: usize,
    /// Its subagents on screen, in the order they started.
    pub minis: Vec<Agent>,
    /// When the usage limit it waits for resets (ms).
    pub limit_until: Option<i64>,
    /// A Codex session: its pet plays (else Clawd, with Codex's mark).
    pub codex: bool,
    /// It runs in a desktop app (a Codex one: ChatGPT).
    pub app: bool,
    /// It runs in the background, without a terminal.
    pub background: bool,
    /// Its turn stopped on an error (Codex).
    pub failed: bool,
    /// It ended while the list is open: its row stays, so the others don't move.
    pub gone: bool,
}

/// Whose session it is.
fn who(c: &Cell) -> &'static str {
    match (c.codex, c.app) {
        (true, true) => "ChatGPT",
        (true, false) => "Codex",
        _ => "Claude",
    }
}

/// What is under the pointer in a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    Clawd,
    Close,
    /// A subagent's place under him.
    Agent(usize),
    /// The list of sessions on hover, and row k in it.
    List,
    Row(usize),
}

/// The layout, in logical px: a column of cells (a Clawd, and under him a row of places for his
/// subagents), with the label area beside it.
#[derive(Debug, Clone, PartialEq, Hash)]
pub struct Geometry {
    pub cell: (u32, u32),
    pub mini: (u32, u32),
    /// Per cell: places for subagents (MINIS_MAX at most).
    pub rows: Vec<usize>,
    pub gap: u32,
    pub label_w: u32,
    pub labels_left: bool,
    /// Cells stack upwards (the overlay hangs from a bottom corner): subagents go above him.
    pub upwards: bool,
    /// Rows in the list of sessions beside the column (0: no list).
    pub list: usize,
    /// Sessions in the whole list, how many of them want you, and the first one on screen.
    pub list_all: (usize, usize),
    pub list_top: usize,
}

impl Geometry {
    /// minis: subagents on screen per cell.
    pub fn new(
        size: u32,
        minis: &[usize],
        labels: Labels,
        labels_left: bool,
        upwards: bool,
    ) -> Geometry {
        let h = size.clamp(24, 256);
        let w = (h as f32 * AREA.w / AREA.h).round() as u32;
        let mh = ((h as f32 * MINI_SCALE).round() as u32).max(14);
        let mw = (mh as f32 * AREA.w / AREA.h).round() as u32;
        let rows = if minis.is_empty() {
            vec![0]
        } else {
            minis.iter().map(|n| (*n).min(MINIS_MAX)).collect()
        };
        Geometry {
            cell: (w, h),
            mini: (mw, mh),
            rows,
            gap: 2,
            label_w: if labels == Labels::Never { 0 } else { LABEL_W },
            labels_left,
            upwards,
            list: 0,
            list_all: (0, 0),
            list_top: 0,
        }
    }

    /// With the list of sessions (`rows` of them, at most LIST_MAX, from the `top`th) in the
    /// label area; `all`: how many there are, and want you.
    pub fn with_list(mut self, rows: usize, all: (usize, usize), top: usize) -> Geometry {
        self.list = rows.min(LIST_MAX);
        self.list_all = all;
        self.list_top = top;
        if self.list > 0 {
            self.label_w = LABEL_W;
        }
        self
    }

    /// The Clawds' blocks, one above the other.
    fn blocks_h(&self) -> u32 {
        let n = self.n();
        (0..n).map(|i| self.block_h(i)).sum::<u32>() + self.gap * (n as u32 - 1)
    }

    fn list_h(&self) -> u32 {
        if self.list == 0 {
            0
        } else {
            LIST_PAD * 2 + LIST_HEAD + self.list as u32 * LIST_ROW
        }
    }

    /// Where the column starts: at the top, or (from a bottom corner) as low as it goes.
    fn col_y(&self) -> i32 {
        if self.upwards {
            (self.size().1 - self.blocks_h()) as i32
        } else {
            0
        }
    }

    /// The list's panel: in the label area, level with Clawd's top (his bottom from a bottom
    /// corner).
    pub fn list_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.list == 0 {
            return None;
        }
        let h = self.list_h();
        let x = if self.labels_left {
            0
        } else {
            self.col_w() as i32
        };
        let y = if self.upwards {
            (self.size().1 - h) as i32
        } else {
            0
        };
        Some((x, y, self.label_w as i32, h as i32))
    }

    /// Row k of the list.
    pub fn row_rect(&self, k: usize) -> (i32, i32, i32, i32) {
        let (x, y, w, _) = self.list_rect().unwrap_or_default();
        let top = (LIST_PAD + LIST_HEAD + k as u32 * LIST_ROW) as i32;
        (x, y + top, w, LIST_ROW as i32)
    }

    pub fn n(&self) -> usize {
        self.rows.len()
    }

    fn row_w(&self, k: usize) -> u32 {
        k as u32 * self.mini.0
    }

    fn col_w(&self) -> u32 {
        self.rows
            .iter()
            .map(|k| self.row_w(*k))
            .max()
            .unwrap_or(0)
            .max(self.cell.0)
    }

    fn col_x(&self) -> i32 {
        if self.labels_left {
            self.label_w as i32
        } else {
            0
        }
    }

    fn block_h(&self, i: usize) -> u32 {
        self.cell.1 + if self.rows[i] > 0 { self.mini.1 } else { 0 }
    }

    pub fn size(&self) -> (u32, u32) {
        (
            self.col_w() + self.label_w,
            self.blocks_h().max(self.list_h()),
        )
    }

    /// Cell i's Clawd: (x, y, w, h). He keeps to the side the overlay hangs from, so a row of
    /// subagents wider than him grows toward the screen's middle.
    pub fn cell_rect(&self, i: usize) -> (i32, i32, i32, i32) {
        let x = if self.labels_left {
            self.col_x() + (self.col_w() - self.cell.0) as i32
        } else {
            self.col_x()
        };
        let before: u32 = if self.upwards {
            ((i + 1)..self.n())
                .map(|j| self.block_h(j) + self.gap)
                .sum()
        } else {
            (0..i).map(|j| self.block_h(j) + self.gap).sum()
        };
        let above = if self.upwards && self.rows[i] > 0 {
            self.mini.1
        } else {
            0
        };
        (
            x,
            self.col_y() + (before + above) as i32,
            self.cell.0 as i32,
            self.cell.1 as i32,
        )
    }

    /// Place j for cell i's subagents: under him (over him from a bottom corner), centred when
    /// the row fits his width.
    pub fn mini_rect(&self, i: usize, j: usize) -> (i32, i32, i32, i32) {
        let (cx, cy, cw, ch) = self.cell_rect(i);
        let rw = self.row_w(self.rows[i]) as i32;
        let x0 = if rw <= cw {
            cx + (cw - rw) / 2
        } else if self.labels_left {
            cx + cw - rw
        } else {
            cx
        };
        let y = if self.upwards {
            cy - self.mini.1 as i32
        } else {
            cy + ch
        };
        let (mw, mh) = (self.mini.0 as i32, self.mini.1 as i32);
        (x0 + j as i32 * mw, y, mw, mh)
    }

    /// The column's span at height y..y+h, for a subagent's label beside it.
    fn column_rect(&self, y: i32, h: i32) -> (i32, i32, i32, i32) {
        (self.col_x(), y, self.col_w() as i32, h)
    }

    /// The × on cell i.
    pub fn close_rect(&self, i: usize) -> (i32, i32, i32, i32) {
        let (x, y, w, _) = self.cell_rect(i);
        let d = close_size(self.cell.1) as i32;
        (x + w - d - 1, y + 1, d, d)
    }

    /// What takes the pointer: each Clawd and each place for a subagent (the rest lets clicks
    /// through to the windows below).
    pub fn input_rects(&self) -> Vec<(i32, i32, i32, i32)> {
        let mut v = vec![];
        for i in 0..self.n() {
            v.push(self.cell_rect(i));
            for j in 0..self.rows[i] {
                v.push(self.mini_rect(i, j));
            }
        }
        v.extend(self.list_rect());
        v
    }

    /// The cell at (x, y) and the part of it there.
    pub fn hit(&self, x: f64, y: f64) -> Option<(usize, Part)> {
        let inside = |(rx, ry, rw, rh): (i32, i32, i32, i32)| {
            x >= rx as f64 && x < (rx + rw) as f64 && y >= ry as f64 && y < (ry + rh) as f64
        };
        if let Some(r) = self.list_rect()
            && inside(r)
        {
            let k = (y.floor() as i32 - r.1 - (LIST_PAD + LIST_HEAD) as i32)
                .div_euclid(LIST_ROW as i32);
            let part = match usize::try_from(k) {
                Ok(k) if k < self.list => Part::Row(k),
                _ => Part::List,
            };
            return Some((0, part));
        }
        for i in 0..self.n() {
            if inside(self.cell_rect(i)) {
                let part = if inside(self.close_rect(i)) {
                    Part::Close
                } else {
                    Part::Clawd
                };
                return Some((i, part));
            }
            if let Some(j) = (0..self.rows[i]).find(|j| inside(self.mini_rect(i, *j))) {
                return Some((i, Part::Agent(j)));
            }
        }
        None
    }
}

/// The subagent in place j (None: the "+n" place).
fn shown_agent(c: &Cell, j: usize) -> Option<&Agent> {
    if c.minis.len() > MINIS_MAX && j == MINIS_MAX - 1 {
        return None;
    }
    c.minis.get(j)
}

fn close_size(cell_h: u32) -> u32 {
    (cell_h / 4).clamp(12, 22)
}

/// "arch-tracker · working 4m · 2 agents · 3 sessions"
pub fn label(c: &Cell, now: i64) -> String {
    let mut parts = vec![];
    if !c.project.is_empty() {
        parts.push(c.project.clone());
    }
    if c.codex {
        parts.push(who(c).into());
    }
    if c.background {
        parts.push("background".into());
    }
    parts.push(what(c, now));
    match c.minis.iter().filter(|a| a.end.is_none()).count() {
        0 => {}
        1 => parts.push("1 agent".into()),
        n => parts.push(format!("{n} agents")),
    }
    // The badges' numbers, said.
    if c.count > 1 {
        parts.push(format!("{} sessions", c.count));
    }
    if c.count > 1 && c.wanting > 0 {
        parts.push(format!("{} want you", c.wanting));
    }
    parts.join(" · ")
}

/// What a session is doing: "working 4m", "needs your permission".
pub fn what(c: &Cell, now: i64) -> String {
    let what = match (c.state, c.need) {
        _ if c.gone => "ended".to_string(),
        (State::Idle, _) => "idle".to_string(),
        (State::Limit, _) => match c.limit_until {
            Some(u) => format!("usage limit · resets in {}", ago(u - now)),
            None => "usage limit".into(),
        },
        (State::Done, _) if c.failed => format!("stopped on an error {}", ago(now - c.since)),
        (State::Done, _) => format!("done {}", ago(now - c.since)),
        (State::Working, _) => format!("working {}", ago(now - c.turn_since.unwrap_or(c.since))),
        (State::Waiting, Some(Need::Permission)) => "needs your permission".into(),
        (State::Waiting, Some(Need::Answer)) => "needs your answer".into(),
        (State::Waiting, Some(Need::Dialog)) => "has a dialog open".into(),
        (State::Waiting, _) => "needs you".into(),
    };
    what.trim_end().to_string()
}

/// A subagent: "Count to ten · working 12s" (its task, else its type).
pub fn agent_label(a: &Agent, now: i64) -> String {
    let who = if a.what.trim().is_empty() {
        a.kind.trim()
    } else {
        a.what.trim()
    };
    let what = match a.end {
        None => format!("working {}", ago(now - a.since)),
        Some((End::Finished, _)) => "done".into(),
        Some((End::Stopped, _)) => "stopped".into(),
    };
    let who = if who.is_empty() { "agent" } else { who };
    format!("{who} · {what}")
}

fn ago(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    if s < 60 {
        // (In steps: each change draws the words anew.)
        format!("{}s", s / 5 * 5)
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h {:02}m", s / 3600, s / 60 % 60)
    }
}

/// The pictures, their cached frames and the font.
pub struct Art {
    /// The pictures played so far, parsed once; `index` finds them by name.
    docs: Vec<Doc>,
    /// Per picture: how to draw it in two layers, when its whole loop is too long.
    splits: Vec<Option<Split>>,
    /// Per picture: when it settles and its loop's length (when that fits LOOP_CAP_MS), and its
    /// warm-up. Worked out once (walking the picture's nodes for them every frame cost more than
    /// drawing it).
    timing: Vec<(Option<(u64, u64)>, u64)>,
    index: HashMap<String, usize>,
    pictures: Pictures,
    /// (picture, width, height, frame rate) -> the frames of its loop, for pictures that repeat
    /// within LOOP_CAP_MS (or stand still).
    cache: HashMap<LoopKey, Loop>,
    cache_bytes: usize,
    /// What the loops and the frames drawn ahead may hold now: CACHE_MAX, less beside a big frame.
    cache_max: usize,
    /// Frames composed: tells the loops on screen from those left over.
    drawn: u64,
    /// Loops that did not fit CACHE_MAX: drawn live.
    too_big: HashSet<LoopKey>,
    /// Pictures drawn live: the next few frames of each, drawn together (see `Ahead`).
    ahead: HashMap<(LoopKey, i64), Ahead>,
    ahead_bytes: usize,
    /// How many times the pictures were changed (a picture's number in `docs` is not the same
    /// picture after that).
    sets: u32,
    /// How each scene shown moves (see beat).
    beats: HashMap<u64, Option<Beat>>,
    scratch: Scratch,
    sprite: Option<Pixmap>,
    font: Option<Option<Font>>,
    /// The Codex pet to play (its folder name; empty: none), as loaded, and the load that
    /// failed last (not tried again for a while).
    pet_name: String,
    pet: Option<Pet>,
    pet_failed: Option<std::time::Instant>,
    /// What the pet plays now, and how high.
    pet_wants: Vec<(Mood, u32)>,
}

/// What the cached loops and the frames drawn ahead may hold in all (a loop: its frames' changes
/// and one whole frame).
const CACHE_MAX: usize = 8 << 20;

/// What the loops may hold beside a frame of `frame` bytes: it is in memory about four times (as
/// drawn, in two buffers, and while it changes), and all of it has to fit in the 20 MB.
fn cache_beside(frame: usize) -> usize {
    (9_usize << 20)
        .saturating_sub(4 * frame)
        .clamp(1 << 20, CACHE_MAX)
}

/// Pictures whose animations all repeat within this many ms have their frames cached.
const LOOP_CAP_MS: u64 = 30_000;

/// How many frames of a loop are seen before the memory it needs is reckoned.
const SAMPLE_FRAMES: u32 = 12;

/// The most changes put together to reach a frame (a loop's next frame is one).
const ROLL_MAX: u32 = 16;

/// (picture, width, height, frame rate): one loop. A picture drawn in two layers (see Split) has
/// a loop for each: its index with the layer shifted in above PART_SHIFT.
type LoopKey = (usize, u32, u32, u32);

const PART_SHIFT: u32 = 20;

/// The key of layer `part` (0: the whole picture, 1: the lower layer, 2: the upper).
fn part_key(pic: usize, part: usize, w: u32, h: u32, fps: u32) -> LoopKey {
    (pic | part << PART_SHIFT, w, h, fps)
}

/// A picture whose whole loop is too long to keep (its waves repeat every 2 s, its body every
/// 24 s): drawn as two layers, each kept as a loop of its own, the upper one over the lower.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Split {
    /// The lower layer is the picture's first `k` parts.
    k: usize,
    /// Each layer's (settle, period) in ms.
    lower: (u64, u64),
    upper: (u64, u64),
}

/// The longest loop the lower layer of a split picture may have (it is kept whole in frames).
const SPLIT_CAP_MS: u64 = 4000;

/// The frames in a loop of `period` ms at `fps`.
fn loop_frames(period: u64, fps: u32) -> u32 {
    (period.saturating_mul(fps as u64) / 1000).clamp(1, u32::MAX as u64) as u32
}

/// What one frame of a loop changed from the one before it: the runs of pixels (in the
/// picture, row after row) that differ, with their new pixels, and the smallest rectangle
/// holding them (what the compositor is told). No runs: nothing changed.
struct Delta {
    /// How wide the picture is.
    width: u32,
    rect: Rect,
    /// (first pixel, how many): in order, apart. A run with CLEARED set is all transparent, and
    /// has no pixels in `data` (what a moving ring leaves behind).
    runs: Vec<(u32, u32)>,
    /// The other runs' pixels, one after the other.
    data: Vec<u8>,
}

/// Marks a run of transparent pixels (see Delta).
const CLEARED: u32 = 1 << 31;

/// Equal pixels between two changed ones that still make one run (a run costs eight bytes).
const RUN_GAP: usize = 6;

impl Delta {
    /// What `new` changes in `old` (premultiplied pixels, `w` wide).
    fn between(old: &[u8], new: &[u8], w: usize) -> Delta {
        let w = w.max(1);
        let (old, new) = (old.as_chunks::<4>().0, new.as_chunks::<4>().0);
        let n = old.len().min(new.len());
        let mut d = Delta {
            width: w as u32,
            rect: (0, 0, 0, 0),
            runs: vec![],
            data: vec![],
        };
        let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
        let mut i = 0;
        while i < n {
            if old[i] == new[i] {
                i += 1;
                continue;
            }
            let start = i;
            let (mut end, mut j, mut same) = (i + 1, i + 1, 0);
            while j < n && same < RUN_GAP {
                if old[j] != new[j] {
                    end = j + 1;
                    same = 0;
                } else {
                    same += 1;
                }
                j += 1;
            }
            if new[start..end].iter().all(|px| *px == [0; 4]) {
                d.runs.push((start as u32, (end - start) as u32 | CLEARED));
            } else {
                d.runs.push((start as u32, (end - start) as u32));
                for px in &new[start..end] {
                    d.data.extend_from_slice(px);
                }
            }
            let (ya, yb) = (start / w, (end - 1) / w);
            y0 = y0.min(ya);
            y1 = y1.max(yb + 1);
            if ya == yb {
                x0 = x0.min(start % w);
                x1 = x1.max((end - 1) % w + 1);
            } else {
                x0 = 0;
                x1 = w;
            }
            i = end;
        }
        if !d.runs.is_empty() {
            d.rect = (x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32);
        }
        // What it holds is what the cache counts (a vector grown by pushes holds up to twice).
        d.data.shrink_to_fit();
        d.runs.shrink_to_fit();
        d
    }

    /// What it holds, in bytes.
    fn bytes(&self) -> usize {
        self.data.len() + self.runs.len() * 8
    }

    /// Puts its pixels into `dst` as they are, the picture's corner at (x, y); the part of
    /// `dst` it may have changed (None: nothing).
    fn put(&self, dst: &mut Pixmap, x: i32, y: i32) -> Option<Rect> {
        let w = self.width as usize;
        let (dw, dh) = (dst.width() as i32, dst.height() as i32);
        let stride = dst.width() as usize * 4;
        let pixels = dst.data_mut();
        let mut at = 0;
        for &(first, len) in &self.runs {
            let clear = len & CLEARED != 0;
            let (mut p, mut left) = (first as usize, (len & !CLEARED) as usize);
            while left > 0 {
                let (px, py) = (p % w, p / w);
                let seg = left.min(w - px);
                let (cx, cy) = (x + px as i32, y + py as i32);
                // The part of this row's piece on `dst`.
                let (from, to) = ((cx).max(0), (cx + seg as i32).min(dw));
                if cy >= 0 && cy < dh && to > from {
                    let src = at + (from - cx) as usize * 4;
                    let n = (to - from) as usize * 4;
                    let d = cy as usize * stride + from as usize * 4;
                    let to = pixels.get_mut(d..d + n)?;
                    if clear {
                        to.fill(0);
                    } else {
                        to.copy_from_slice(self.data.get(src..src + n)?);
                    }
                }
                if !clear {
                    at += seg * 4;
                }
                p += seg;
                left -= seg;
            }
        }
        if self.runs.is_empty() {
            return None;
        }
        clip(
            (x + self.rect.0, y + self.rect.1, self.rect.2, self.rect.3),
            dst.width(),
            dst.height(),
        )
    }
}

/// How a picture is drawn in two layers: the most parts (bottom first) that repeat within
/// SPLIT_CAP_MS, with the rest above them repeating within LOOP_CAP_MS. None when the picture's
/// loop is short, or it can't be so divided.
fn split_of(d: &Doc, whole: Option<(u64, u64)>) -> Option<Split> {
    let n = d.parts();
    if n < 2 || whole.is_some_and(|(_, p)| p <= SPLIT_CAP_MS) {
        return None;
    }
    (1..n).rev().find_map(|k| {
        Some(Split {
            k,
            lower: d.steady_of(0..k, SPLIT_CAP_MS)?,
            upper: d.steady_of(k..n, LOOP_CAP_MS)?,
        })
    })
}

/// The frame of a loop with (settle, period) at time `t` ms, `fps` frames a second.
fn loop_frame((settle, period): (u64, u64), t: f64, fps: u32) -> u32 {
    let frames = loop_frames(period, fps);
    let at = (((t - settle as f64).max(0.0) as u64 % period.max(1)) * fps as u64 / 1000) as u32;
    at % frames
}

/// The smallest rectangle holding every pixel of `p` that is not transparent (empty: none).
fn content_of(p: &Pixmap) -> Rect {
    let w = p.width() as usize;
    let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
    for (y, row) in p.data().chunks_exact((w * 4).max(4)).enumerate() {
        let px = row.as_chunks::<4>().0;
        let (Some(a), Some(b)) = (
            px.iter().position(|c| c[3] != 0),
            px.iter().rposition(|c| c[3] != 0),
        ) else {
            continue;
        };
        x0 = x0.min(a);
        x1 = x1.max(b + 1);
        y0 = y0.min(y);
        y1 = y + 1;
    }
    if y1 <= y0 {
        return (0, 0, 0, 0);
    }
    (x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32)
}

/// Puts `r` of `src` over `dst`, `src`'s corner at (x, y) (premultiplied).
fn blend_at(dst: &mut Pixmap, src: &Pixmap, (x, y): (i32, i32), r: Rect) {
    let Some(r) = clip(r, src.width(), src.height()) else {
        return;
    };
    let Some((cx, cy, cw, ch)) = clip((x + r.0, y + r.1, r.2, r.3), dst.width(), dst.height())
    else {
        return;
    };
    let (ds, ss) = (dst.width() as usize * 4, src.width() as usize * 4);
    let (sdata, ddata) = (src.data(), dst.data_mut());
    for row in 0..ch {
        let d = (cy + row) as usize * ds + cx as usize * 4;
        let s = (cy + row - y) as usize * ss + (cx - x) as usize * 4;
        let n = cw as usize * 4;
        let (Some(from), Some(to)) = (sdata.get(s..s + n), ddata.get_mut(d..d + n)) else {
            return;
        };
        for (dp, sp) in to
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(from.as_chunks::<4>().0)
        {
            match sp[3] {
                0 => {}
                255 => *dp = *sp,
                a => {
                    let k = 255 - a as u32;
                    for c in 0..4 {
                        dp[c] = (sp[c] as u32 + (dp[c] as u32 * k + 127) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

/// A loop's frames: kept as what each changed from the frame before, so that a picture that
/// moves in a corner costs its corner (in memory, copying and what the compositor is told).
struct Loop {
    frames: u32,
    /// The frame composed (see Art::drawn) that last asked for it.
    used: u64,
    /// What it holds, in bytes.
    bytes: usize,
    /// How many of its frames have kept their change.
    seen: u32,
    /// Where anything in `pix` is (None: not looked for since it was drawn).
    content: Option<Rect>,
    /// The frame `pix` holds (None: not drawn yet).
    at: Option<u32>,
    pix: Pixmap,
    /// Per frame: what it changed from the one before (None: not seen going by yet).
    deltas: Vec<Option<Delta>>,
}

/// Frames drawn together, for a picture that is drawn live: the code that draws a picture and
/// the memory it touches are cold when a frame comes only every 70 ms and take several times what
/// they take in a row, so the next AHEAD_FRAMES frames are drawn in one go and handed out as they
/// come.
struct Ahead {
    /// The frame composed (see Art::drawn) that last took one.
    used: u64,
    /// The frame last taken.
    last: i64,
    /// The frame (steps of 1000 / fps ms) the first pixmap shows.
    first: i64,
    /// How many frames it draws at once.
    frames: usize,
    pix: Vec<Pixmap>,
}

/// How many frames a live picture draws in one go.
const AHEAD_FRAMES: usize = 6;

/// A pet that can't be played is tried again this long after.
const PET_AGAIN: std::time::Duration = std::time::Duration::from_secs(600);

/// Before a big frame is drawn whole, memory is given back if this much is in use.
const ROOM_FROM: u64 = 11 << 20;

/// For how many frames composed they are kept after the last one taken from them.
const AHEAD_KEPT: u64 = 8;
/// A loop not on screen for so many frames (a minute or more) is let go.
const LOOP_KEPT: u64 = 400;

/// What a picture's place on the frame holds: that frame of that loop, whole.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Painted {
    key: LoopKey,
    frame: u32,
    /// The upper layer's frame, for a picture drawn in two (0 otherwise).
    upper: u32,
    /// Which set of pictures the key's picture number was of (see Art::sets).
    sets: u32,
}

impl Art {
    pub fn new(pictures: &Pictures) -> Art {
        Art {
            docs: vec![],
            timing: vec![],
            splits: vec![],
            index: HashMap::new(),
            pictures: pictures.clone(),
            cache: HashMap::new(),
            cache_bytes: 0,
            cache_max: CACHE_MAX,
            drawn: 0,
            too_big: HashSet::new(),
            ahead: HashMap::new(),
            ahead_bytes: 0,
            sets: 0,
            beats: HashMap::new(),
            scratch: Scratch::default(),
            sprite: None,
            font: None,
            pet_name: String::new(),
            pet: None,
            pet_failed: None,
            pet_wants: vec![],
        }
    }

    /// Plays this Codex pet from now on (empty: Clawd with Codex's mark).
    pub fn set_pet(&mut self, name: &str) {
        if name != self.pet_name {
            self.pet_name = name.to_string();
            self.sets = self.sets.wrapping_add(1);
            self.pet = None;
            self.pet_failed = None;
        }
    }

    /// Whether there is a pet for the Codex sessions on screen, with what they play loaded: their
    /// moods, at Clawd's size and the list's (each for itself).
    fn pet_ok(
        &mut self,
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
    ) -> (bool, bool) {
        const NONE: (bool, bool) = (false, false);
        self.pet_wants.clear();
        if self.pet_name.is_empty() {
            return NONE;
        }
        let main = (geo.cell.1 as f32 * scale).round() as u32;
        let small = ((LIST_ROW as f32 - 4.0) * scale).round() as u32;
        let shown = (cells.iter().take(geo.n()).map(|c| (c, main)))
            .chain(rows.iter().take(geo.list).map(|c| (c, small)));
        for (c, h) in shown.filter(|(c, _)| c.codex) {
            let want = (mood_of(c.state, c.failed), h);
            if !self.pet_wants.contains(&want) {
                self.pet_wants.push(want);
            }
        }
        if self.pet_wants.is_empty() {
            // Nobody to unpack it for any more: that ends.
            if self.unpacking() {
                self.pet = None;
            }
            return NONE;
        }
        if self.pet_failed.is_some_and(|t| t.elapsed() < PET_AGAIN) {
            return NONE;
        }
        let pet = self.pet.get_or_insert_default();
        match pet.want(&self.pet_name, &self.pet_wants) {
            Ok(()) => {
                let all = |h: u32| {
                    let mut of = self.pet_wants.iter().filter(|w| w.1 == h);
                    of.all(|(m, h)| pet.has(*m, *h))
                };
                (all(main), all(small))
            }
            Err(e) => {
                tracing::warn!("codex pet {}: {e:#}", self.pet_name);
                self.pet = None;
                self.pet_failed = Some(std::time::Instant::now());
                NONE
            }
        }
    }

    /// Whether a pet is on its way (Clawd plays meanwhile).
    pub fn unpacking(&self) -> bool {
        self.pet.as_ref().is_some_and(Pet::unpacking)
    }

    /// Plays these pictures from now on.
    pub fn set_pictures(&mut self, p: &Pictures) {
        if *p != self.pictures {
            self.pictures = p.clone();
            self.sets = self.sets.wrapping_add(1);
            self.docs.clear();
            self.timing.clear();
            self.splits.clear();
            self.beats.clear();
            self.index.clear();
            self.cache.clear();
            self.cache_bytes = 0;
            self.too_big.clear();
            self.ahead.clear();
            self.ahead_bytes = 0;
        }
    }

    /// The picture a role plays, parsed the first time (the usual one if it can't be).
    fn doc(&mut self, role: Role) -> Option<usize> {
        if let Some(i) = self.index.get(role.picture(&self.pictures)) {
            return Some(*i);
        }
        let want = role.picture(&self.pictures).to_string();
        let usual = role.picture(&Pictures::default()).to_string();
        for name in [want, usual] {
            if let Some(i) = self.index.get(&name) {
                return Some(*i);
            }
            if let Some(d) = super::pictures::svg(&name).and_then(|s| Doc::parse(&s).ok()) {
                let steady = d.steady(LOOP_CAP_MS);
                self.timing.push((steady, d.warmup_ms()));
                self.splits.push(split_of(&d, steady));
                self.docs.push(d);
                self.index.insert(name, self.docs.len() - 1);
                return Some(self.docs.len() - 1);
            }
        }
        None
    }

    fn font(&mut self) -> Option<&Font> {
        self.font.get_or_insert_with(Font::system).as_ref()
    }

    /// Frames per second worth drawing for a state: sleeping moves slowly (a third), the
    /// beacon gently (two thirds); building and celebrating get the full rate. Never below
    /// MIN_FPS (or the setting itself, if that is lower): fewer frames look like stutter.
    pub fn fps(state: State, fps: u32) -> u32 {
        let fps = fps.clamp(5, 60);
        let floor = super::MIN_FPS.min(fps);
        match state {
            State::Idle | State::Limit => (fps / 3).max(floor),
            State::Waiting => (fps * 2 / 3).max(floor),
            _ => fps,
        }
    }

    /// Draws a whole frame (into a cleared pixmap): what compose() keeps up to date by parts.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        hover: Option<(usize, Part)>,
        labels: Labels,
        fps: u32,
        now: i64,
    ) {
        let hover = held(geo, hover);
        let pet = self.pet_ok(scale, geo, cells, rows);
        self.paint_under(pm, scale, geo);
        for j in &self.jobs(scale, geo, cells, rows, pet, now) {
            self.draw_job(pm, j, fps, now, false);
        }
        self.paint_over(pm, scale, geo, cells, rows, hover, labels, pet, now);
    }

    /// Draws the next frame into `comp`, redrawing only the pictures whose frame changed (with
    /// what lies under and over them); everything is drawn again only when something besides
    /// the pictures changed. Returns what changed (None: nothing did).
    #[allow(clippy::too_many_arguments)]
    pub fn compose(
        &mut self,
        comp: &mut Composer,
        (bw, bh): (u32, u32),
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        hover: Option<(usize, Part)>,
        labels: Labels,
        fps: u32,
        now: i64,
    ) -> Option<Rect> {
        // The row under the pointer is lit on the frame as it is.
        let row = match (hover, list_box(geo)) {
            (Some((_, Part::Row(k))), Some((x, w))) if k < geo.list => {
                let (_, y, _, h) = geo.row_rect(k);
                let s = |v: f32| (v * scale).round() as i32;
                let (l, t) = (s(x + 4.0), s(y as f32 + 1.0));
                let (r, b) = (s(x + w - 4.0), s((y + h) as f32 - 1.0));
                Some((k, (l, t, r - l, b - t)))
            }
            _ => None,
        };
        let hover = held(geo, hover);
        let drawn = self.compose_unlit(
            comp,
            (bw, bh),
            scale,
            geo,
            cells,
            rows,
            hover,
            labels,
            fps,
            now,
        );
        let lit = comp.light(row, scale);
        match (drawn, lit) {
            (Some(a), Some(b)) => Some(union(a, b)),
            (a, b) => a.or(b),
        }
    }

    /// The same without the light on the row under the pointer.
    #[allow(clippy::too_many_arguments)]
    fn compose_unlit(
        &mut self,
        comp: &mut Composer,
        (bw, bh): (u32, u32),
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        hover: Option<(usize, Part)>,
        labels: Labels,
        fps: u32,
        now: i64,
    ) -> Option<Rect> {
        self.drawn += 1;
        // Frames drawn ahead for pictures no longer on screen are let go, and later their loops.
        let drawn = self.drawn;
        self.cache.retain(|_, l| l.used + LOOP_KEPT >= drawn);
        self.cache_bytes = self.cache.values().map(|l| l.bytes).sum();
        self.ahead.retain(|_, a| a.used + AHEAD_KEPT >= drawn);
        self.ahead_bytes = self
            .ahead
            .iter()
            .map(|(k, a)| k.0.1 as usize * k.0.2 as usize * 4 * a.frames)
            .sum();
        let pet = self.pet_ok(scale, geo, cells, rows);
        let jobs = self.jobs(scale, geo, cells, rows, pet, now);
        let ids: Vec<u64> = jobs.iter().map(|j| self.frame_id(j, fps, now)).collect();
        let key = self.static_key((bw, bh), scale, geo, cells, rows, hover, labels, pet, now);
        let put_back = comp.put_back((bw, bh), key);
        let whole = comp
            .back
            .as_ref()
            .is_none_or(|b| (b.width(), b.height()) != (bw, bh))
            || comp.key != key
            || jobs.iter().any(Job::passing)
            || comp.slots.len() != jobs.len()
            || comp.slots.iter().zip(&jobs).any(|(s, j)| s.0 != j.rect)
            // The list's rows lie on its panel: one that changes is drawn with it.
            || (comp.slots.iter().zip(&ids))
                .take(geo.list.min(rows.len()))
                .any(|(s, id)| s.1 != *id);
        if whole {
            // A big one (the list, a stack) takes as much again for a moment.
            // (For the list, room was made as it opened.)
            if geo.list == 0 && bw * bh * 4 > 1 << 20 {
                crate::util::make_room(ROOM_FROM);
            }
            if (comp.back.as_ref()).is_some_and(|b| (b.width(), b.height()) != (bw, bh)) {
                let was = std::mem::take(comp);
                comp.keep(was);
            }
            let mut back = match comp.back.take() {
                Some(mut b) if (b.width(), b.height()) == (bw, bh) => {
                    b.fill(tiny_skia::Color::TRANSPARENT);
                    b
                }
                _ => Pixmap::new(bw, bh)?,
            };
            comp.over.clear();
            comp.lit = None;
            // What goes over the pictures is drawn first, on the empty frame, and kept packed
            // (it is mostly empty): no second frame is needed.
            let mut words = None;
            if self.paint_over(
                &mut back.as_mut(),
                scale,
                geo,
                cells,
                rows,
                hover,
                labels,
                pet,
                now,
            ) {
                words = Some(super::pets::Packed::of(&back));
                // (The list's rows hold still.)
                let still = geo.list.min(rows.len());
                let over = |(k, j): (usize, &Job)| {
                    (k >= still).then(|| Over::part(&back, j.rect)).flatten()
                };
                comp.over = jobs.iter().enumerate().map(over).collect();
                back.fill(tiny_skia::Color::TRANSPARENT);
            }
            if geo.list > 0 {
                self.paint_under(&mut back.as_mut(), scale, geo);
            }
            let painted: Vec<Option<Painted>> = jobs
                .iter()
                .map(|j| self.draw_job(&mut back.as_mut(), j, fps, now, false))
                .collect();
            if let Some(o) = words {
                o.draw(&mut back.as_mut(), (0, 0));
            }
            comp.back = Some(back);
            comp.key = key;
            comp.slots = jobs
                .iter()
                .zip(ids)
                .zip(painted)
                .map(|((j, id), p)| (j.rect, id, p))
                .collect();
            return Some((0, 0, bw as i32, bh as i32));
        }
        let back = comp.back.as_mut()?;
        let mut dirty: Option<Rect> = None;
        for (k, j) in jobs.iter().enumerate() {
            if comp.slots[k].1 == ids[k] {
                continue;
            }
            comp.slots[k].1 = ids[k];
            let Some(r) = clip(j.rect, bw, bh) else {
                continue;
            };
            let over = comp.over.get(k).and_then(Option::as_ref);
            // Nothing lies under him (the list's rows hold still): only what changed since the
            // frame his place holds is put in.
            if let Some((c, p)) = self.advance(back, over, j, fps, now, comp.slots[k].2) {
                comp.slots[k].2 = Some(p);
                if let Some(c) = c {
                    dirty = Some(dirty.map_or(c, |d| union(d, c)));
                }
                continue;
            }
            // A picture copied in whole (nothing under it) needs nothing cleared first.
            if j.pet.is_some() || j.passing() {
                clear_rect(back, r);
            }
            comp.slots[k].2 = self.draw_job(&mut back.as_mut(), j, fps, now, true);
            if let Some(o) = over {
                o.put(back, r);
            }
            dirty = Some(dirty.map_or(r, |d| union(d, r)));
        }
        if put_back {
            // (The frame shown before was another.)
            return Some((0, 0, bw as i32, bh as i32));
        }
        dirty
    }

    /// The pictures a frame shows: each row of the list's small Clawd, each Clawd, and his
    /// subagents (coming out of him, at work, celebrating, fading).
    fn jobs(
        &self,
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        pet: (bool, bool),
        now: i64,
    ) -> Vec<Job> {
        let s = |v: f32| v * scale;
        // A Codex pet's frame in a place h high: its own width, centred in `w`.
        let pet_rect = |(x, y, w, h): Rect| {
            let pw = (h as f32 * 192.0 / 208.0).round() as i32;
            (x + (w - pw).max(0) / 2, y, pw, h)
        };
        let mut v = vec![];
        if let Some((bx, _)) = list_box(geo) {
            for (k, c) in rows.iter().take(geo.list).enumerate() {
                let (_, ry, _, rh) = geo.row_rect(k);
                // His picture for that state, at the row's height.
                let sh = rh as f32 - 4.0;
                let sw = sh * AREA.w / AREA.h;
                let rect = (
                    s(bx + 8.0).round() as i32,
                    s(ry as f32 + 2.0).round() as i32,
                    s(sw).round() as i32,
                    s(sh).round() as i32,
                );
                let pet = (pet.1 && c.codex).then(|| mood_of(c.state, c.failed));
                v.push(Job {
                    rect: if pet.is_some() { pet_rect(rect) } else { rect },
                    role: Role::Session(c.state),
                    // One look of it, held still: a dozen moving at once would cost more than
                    // all else he does, and only make the list harder to read.
                    since: now - ROW_POSE_MS,
                    alpha: 1.0,
                    grow: None,
                    pet,
                });
            }
        }
        for (i, c) in cells.iter().enumerate().take(geo.n()) {
            let (cx, cy, cw, ch) = geo.cell_rect(i);
            let rect = (
                s(cx as f32).round() as i32,
                s(cy as f32).round() as i32,
                s(cw as f32).round() as i32,
                s(ch as f32).round() as i32,
            );
            let pet = (pet.0 && c.codex).then(|| mood_of(c.state, c.failed));
            v.push(Job {
                rect: if pet.is_some() { pet_rect(rect) } else { rect },
                role: Role::Session(c.state),
                // (Once he has moved long enough he holds the moment it ended.)
                since: super::moves_for(c.state).map_or(c.since, |ms| c.since.max(now - ms)),
                alpha: 1.0,
                grow: None,
                pet,
            });
            // Each subagent comes out of Clawd and drops to its place, builds while it works,
            // celebrates when done and fades away (a stopped one only fades).
            for j in 0..geo.rows[i] {
                let (sx, sy, sw, sh) = geo.mini_rect(i, j);
                let Some(a) = shown_agent(c, j) else {
                    continue; // the "+n" place: drawn with what goes over the pictures
                };
                let t = ((now - a.since) as f32 / SPAWN_MS as f32).clamp(0.0, 1.0);
                let e = 1.0 - (1.0 - t).powi(3);
                let from = (
                    cx as f32 + (cw - sw) as f32 / 2.0,
                    cy as f32 + (ch - sh) as f32 / 2.0,
                );
                let grow = 0.35 + 0.65 * e;
                let x = from.0 + (sx as f32 - from.0) * e + sw as f32 * (1.0 - grow) / 2.0;
                let y = from.1 + (sy as f32 - from.1) * e + sh as f32 * (1.0 - grow) / 2.0;
                let fade = |ms: i64| 1.0 - (ms as f32 / FADE_MS as f32).clamp(0.0, 1.0);
                let (role, since, alpha) = match a.end {
                    Some((End::Finished, at)) => {
                        (Role::AgentDone, at, fade(now - at - CELEBRATE_MS))
                    }
                    Some((End::Stopped, at)) => (Role::Agent, a.since, fade(now - at)),
                    None => (Role::Agent, a.since, 1.0),
                };
                let alpha = alpha * (0.2 + 0.8 * e);
                if alpha <= 0.0 {
                    continue;
                }
                let (tx, ty) = ((x * scale).round(), (y * scale).round());
                v.push(Job {
                    rect: (
                        tx as i32,
                        ty as i32,
                        s(sw as f32).round() as i32,
                        s(sh as f32).round() as i32,
                    ),
                    role,
                    since,
                    alpha,
                    grow: (e < 1.0).then(|| Transform::from_row(grow, 0.0, 0.0, grow, tx, ty)),
                    pet: None,
                });
            }
        }
        v
    }

    /// Draws one picture: copied as it is when `copy` (nothing under it), else over what is there.
    fn draw_job(
        &mut self,
        pm: &mut PixmapMut,
        j: &Job,
        fps: u32,
        now: i64,
        copy: bool,
    ) -> Option<Painted> {
        let (x, y, w, h) = j.rect;
        if w <= 0 || h <= 0 {
            return None;
        }
        let paint = PixmapPaint {
            opacity: j.alpha,
            quality: FilterQuality::Nearest,
            ..Default::default()
        };
        if let Some(mood) = j.pet {
            let k = mood.frame_at(now - j.since);
            if let Some(sp) = self.pet.as_ref().and_then(|p| p.frame(mood, k, h as u32)) {
                sp.draw(pm, (x, y));
                return Some(self.pet_painted(mood, k, w as u32, h as u32));
            }
            return None;
        }
        let painted = self.sprite(
            j.role,
            j.since,
            w as u32,
            h as u32,
            fps,
            now,
            |sp| match j.grow {
                Some(at) => pm.draw_pixmap(0, 0, sp.as_ref(), &paint, at, None),
                None if copy && j.alpha >= 1.0 => copy_pixmap(pm, sp, x, y),
                None => pm.draw_pixmap(x, y, sp.as_ref(), &paint, Transform::identity(), None),
            },
        );
        painted.filter(|_| !j.passing())
    }

    /// What a pet's place holds once its frame `k` is drawn.
    fn pet_painted(&self, mood: Mood, k: u32, w: u32, h: u32) -> Painted {
        Painted {
            key: (usize::MAX, w, h, mood as u32),
            frame: k,
            upper: 0,
            sets: self.sets,
        }
    }

    /// Which frame a picture shows now (equal ids: the same pixels).
    fn frame_id(&mut self, j: &Job, fps: u32, now: i64) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let (w, ht) = (j.rect.2.max(0) as u32, j.rect.3.max(0) as u32);
        if let Some(mood) = j.pet {
            let frame = mood.frame_at(now - j.since);
            // (Of another pet the same frame is another picture.)
            (3u8, self.sets, mood, frame, w, ht).hash(&mut h);
            return h.finish();
        }
        match self.moment(j.role, j.since, w, ht, fps, now) {
            Some((pic, Moment::Loop(frame, f))) => (pic, 0u8, frame, f).hash(&mut h),
            Some((pic, Moment::Parts(a, b, f))) => (pic, 3u8, a, b, f).hash(&mut h),
            Some((pic, Moment::Live(t))) => (pic, 1u8, t.to_bits()).hash(&mut h),
            None => 2u8.hash(&mut h),
        }
        (self.sets, w, ht, j.alpha.to_bits()).hash(&mut h);
        h.finish()
    }

    /// How the frame without a list, labels or a pointer on it moves, whenever its pictures
    /// started: at most `room` frames that repeat. None: it can't be kept (subagents coming or
    /// going, a pet still being unpacked, no room).
    pub fn beat(
        &mut self,
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        fps: u32,
        room: usize,
        now: i64,
    ) -> Option<Beat> {
        use std::hash::{Hash, Hasher};
        // (A subagent that ended goes on to celebrate and fade by the clock alone.)
        let ended = |c: &Cell| c.minis.iter().any(|a| a.end.is_some());
        if geo.list > 0 || geo.label_w > 0 || room == 0 || cells.iter().any(ended) {
            return None;
        }
        let pet = self.pet_ok(scale, geo, cells, &[]);
        if self.unpacking()
            || self
                .jobs(scale, geo, cells, &[], pet, now)
                .iter()
                .any(Job::passing)
        {
            return None;
        }
        let cells = &timeless(cells);
        let long = SEAM_AFTER_MS as i64 * 2;
        let jobs = self.jobs(scale, geo, cells, &[], pet, long);
        let still = self.static_key((0, 0), scale, geo, cells, &[], None, Labels::Never, pet, 0);
        let mut moves = std::collections::hash_map::DefaultHasher::new();
        (self.sets, fps, room).hash(&mut moves);
        for j in &jobs {
            (j.rect, j.pet, self.doc(j.role)).hash(&mut moves);
        }
        let mut key = moves.clone();
        still.hash(&mut key);
        // (Badges change nothing about how he moves.)
        let (key, moves) = (key.finish(), moves.finish());
        if let Some(b) = self.beats.get(&moves) {
            return b.map(|b| Beat { key, ..b });
        }
        let beat = (self.loops(&jobs, fps, long))
            .filter(|b| b.2 <= room)
            .or_else(|| self.seam(geo, cells, fps, room, &jobs))
            .map(|(step, first, frames)| Beat {
                key,
                step,
                first,
                frames,
            });
        if self.beats.len() > 200 {
            self.beats.clear();
        }
        self.beats.insert(moves, beat);
        beat
    }

    /// The frames after which all of these pictures repeat: how long each stays, the first one,
    /// and how many.
    fn loops(&mut self, jobs: &[Job], fps: u32, now: i64) -> Option<(f64, i64, usize)> {
        let rate = jobs.iter().map(|j| Art::fps(j.role.pace(), fps)).max()?;
        let mut step = 1000.0 / rate.max(1) as f64;
        let mut period = 1u64;
        for j in jobs {
            let own = if let Some(mood) = j.pet {
                let per = (mood.loop_ms() / mood.frames() as i64).max(1);
                if jobs.len() == 1 {
                    step = per as f64;
                }
                per as u64 * mood.frames() as u64
            } else {
                match self.moment(j.role, j.since, 1, 1, fps, now)? {
                    (pic, Moment::Loop(..)) => self.timing.get(pic)?.0?.1,
                    (pic, Moment::Parts(..)) => {
                        let sp = self.splits.get(pic).copied().flatten()?;
                        lcm(sp.lower.1.max(1), sp.upper.1.max(1))
                    }
                    (_, Moment::Live(_)) => return None,
                }
            };
            period = lcm(period, own.max(1));
            if period > LOOP_CAP_MS.max(60_000) {
                return None;
            }
        }
        let steps = period as f64 / step;
        let whole = (steps - steps.round()).abs() < 1e-6 && steps >= 1.0;
        whole.then(|| (step, (now as f64 / step) as i64, steps.round() as usize))
    }

    /// Of a longer loop: the stretch whose end meets its start best. Looked for once, on small
    /// frames.
    fn seam(
        &mut self,
        geo: &Geometry,
        cells: &[Cell],
        fps: u32,
        room: usize,
        jobs: &[Job],
    ) -> Option<(f64, i64, usize)> {
        if jobs.iter().any(|j| j.pet.is_some()) {
            return None;
        }
        let rate = jobs.iter().map(|j| Art::fps(j.role.pace(), fps)).max()?;
        let full = 1000.0 / rate.max(1) as f64;
        let mut best = None;
        for step in [full, SEAM_SLOW] {
            if step < full {
                break;
            }
            let least = ((SEAM_LEAST_MS / step).ceil() as usize).min(room);
            if least < LEAST_FRAMES || (step == full && (least as f64) * step < SEAM_LEAST_MS) {
                continue;
            }
            let (apart, usual, first, frames) = self.closest(geo, cells, fps, step, least, room)?;
            best = Some((step, first, frames));
            // Hardly to be seen among the changes from frame to frame.
            if apart <= usual / 4 {
                break;
            }
        }
        best
    }

    /// The stretch of `least` to `most` steps where the frame after its last is most like its
    /// first: how far they are apart, how far a frame usually is from the next, the first one and
    /// how many.
    fn closest(
        &mut self,
        geo: &Geometry,
        cells: &[Cell],
        fps: u32,
        step: f64,
        least: usize,
        most: usize,
    ) -> Option<(u64, u64, i64, usize)> {
        let (w, h) = geo.size();
        // (All those frames together take a megabyte or two for a moment.)
        let scale = (SEAM_PX / geo.cell.1 as f32).min((6_000.0 / (w * h) as f32).sqrt());
        let size = (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        );
        let (first, last) = (
            (SEAM_AFTER_MS / step).ceil() as i64,
            (SEAM_WITHIN_MS / step) as i64,
        );
        let mut comp = Composer::default();
        let drawn = self.drawn;
        let mut all: Vec<Box<[u8]>> = Vec::with_capacity((last - first) as usize);
        for k in first..last {
            let at = middle(k, step);
            self.compose(
                &mut comp,
                size,
                scale,
                geo,
                cells,
                &[],
                None,
                Labels::Never,
                fps,
                at,
            );
            all.push(comp.bytes().into());
        }
        self.drawn = drawn;
        self.drop_loops(geo, scale);
        let apart = |a: &[u8], b: &[u8]| -> u64 {
            a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum()
        };
        let mut usual: Vec<u64> = all.windows(2).map(|p| apart(&p[0], &p[1])).collect();
        usual.sort_unstable();
        let mut best: Option<(u64, usize, usize)> = None;
        for len in (least..=most.min(all.len().saturating_sub(1))).rev() {
            for s in 0..all.len() - len {
                let d = apart(&all[s], &all[s + len]);
                if best.is_none_or(|b| d < b.0) {
                    best = Some((d, s, len));
                }
            }
            // (The longest of those that meet.)
            if best.is_some_and(|b| b.0 == 0) {
                break;
            }
        }
        let (d, s, len) = best?;
        Some((d, *usual.get(usual.len() / 2)?, first + s as i64, len))
    }

    /// The loops played this big are kept as whole frames: they aren't needed any more.
    pub fn drop_loops(&mut self, geo: &Geometry, scale: f32) {
        let high = [geo.cell.1, geo.mini.1].map(|h| (h as f32 * scale).round() as u32);
        let near = |a: u32| high.iter().any(|h| a.abs_diff(*h) <= 1);
        self.cache.retain(|k, _| !near(k.2));
        self.ahead.retain(|k, _| !near(k.0.2));
        self.cache_bytes = self.cache.values().map(|l| l.bytes).sum();
        self.ahead_bytes = self
            .ahead
            .iter()
            .map(|(k, a)| k.0.1 as usize * k.0.2 as usize * 4 * a.frames)
            .sum();
    }

    /// What everything besides the pictures depends on: when it changes, all is drawn again.
    #[allow(clippy::too_many_arguments)]
    fn static_key(
        &self,
        size: (u32, u32),
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        hover: Option<(usize, Part)>,
        labels: Labels,
        pet: (bool, bool),
        now: i64,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (size, scale.to_bits(), geo, hover, labels, pet).hash(&mut h);
        if geo.list > 0 {
            for c in rows.iter().take(geo.list) {
                (
                    &c.project,
                    what(c, now),
                    c.state,
                    agents_at_work(c),
                    who(c),
                    c.background,
                )
                    .hash(&mut h);
            }
        }
        for (i, c) in cells.iter().enumerate().take(geo.n()) {
            let part = hover.filter(|(hi, _)| *hi == i).map(|(_, p)| p);
            (c.count, c.wanting, part, c.codex).hash(&mut h);
            if shows_label(geo, labels, part) {
                label(c, now).hash(&mut h);
            }
            if geo.label_w > 0
                && labels != Labels::Never
                && let Some(Part::Agent(j)) = part
                && let Some(a) = shown_agent(c, j)
            {
                agent_label(a, now).hash(&mut h);
            }
            if c.minis.len() > MINIS_MAX {
                c.minis.len().hash(&mut h);
            }
        }
        h.finish()
    }

    /// What lies under the pictures: the list's panel.
    fn paint_under(&mut self, pm: &mut PixmapMut, scale: f32, geo: &Geometry) {
        let Some((bx, bw)) = list_box(geo) else {
            return;
        };
        let Some((_, ly, _, lh)) = geo.list_rect() else {
            return;
        };
        let s = |v: f32| v * scale;
        panel(
            pm,
            s(bx),
            s(ly as f32),
            s(bw),
            s(lh as f32),
            s(11.0),
            [11, 11, 11, 240],
            [44, 44, 44, 255],
            scale,
        );
        // Longer than fits: where in it you are.
        // (Rows of sessions that ended meanwhile are still there.)
        let top = geo.list_top;
        let all = geo.list_all.0.max(top + geo.list);
        if all > geo.list {
            let (_, ry, _, _) = geo.row_rect(0);
            let track = (geo.list as u32 * LIST_ROW) as f32;
            let h = (track * geo.list as f32 / all as f32).max(18.0);
            let y = ry as f32 + (track - h) * top as f32 / (all - geo.list) as f32;
            let c = [84, 84, 84, 255];
            pill(
                pm,
                s(bx + bw - 4.0),
                s(y),
                s(2.5),
                s(h),
                s(1.25),
                c,
                c,
                scale,
            );
        }
    }

    /// What goes over the pictures: the list's words, the badges, the ×, labels and "+n".
    /// Returns whether there was anything.
    #[allow(clippy::too_many_arguments)]
    fn paint_over(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        cells: &[Cell],
        rows: &[Cell],
        hover: Option<(usize, Part)>,
        labels: Labels,
        pet: (bool, bool),
        now: i64,
    ) -> bool {
        let mut any = false;
        if geo.list > 0 {
            any = true;
            self.list_words(pm, scale, geo, rows, now);
        }
        for (i, c) in cells.iter().enumerate().take(geo.n()) {
            let (x, y, w, h) = geo.cell_rect(i);
            // A Codex session without a pet: Clawd, with Codex's mark at his foot.
            if c.codex && !pet.0 {
                any = true;
                self.codex_mark(pm, scale, (x, y, w, h));
            }
            if c.minis.len() > MINIS_MAX {
                any = true;
                let more = c.minis.len() + 1 - MINIS_MAX;
                self.more(pm, scale, geo.mini_rect(i, MINIS_MAX - 1), more);
            }
            let part = hover.filter(|(hi, _)| *hi == i).map(|(_, p)| p);
            let on_him = matches!(part, Some(Part::Clawd | Part::Close));
            // Grey: sessions open. Orange: those that want you (the × takes its place on hover).
            if c.count > 1 {
                any = true;
                self.badge(pm, scale, (x, y, w, h), c.count, false);
                if c.wanting > 0 && !on_him {
                    self.badge(pm, scale, (x, y, w, h), c.wanting, true);
                }
            }
            if on_him {
                any = true;
                draw_close(pm, scale, geo.close_rect(i), part == Some(Part::Close));
            }
            // The list of sessions takes the label's place.
            if shows_label(geo, labels, part) {
                any = true;
                self.label(pm, scale, geo, (x, y, w, h), &label(c, now));
            }
            if geo.label_w > 0
                && labels != Labels::Never
                && let Some(Part::Agent(j)) = part
                && let Some(a) = shown_agent(c, j)
            {
                any = true;
                let (_, my, _, mh) = geo.mini_rect(i, j);
                self.label(
                    pm,
                    scale,
                    geo,
                    geo.column_rect(my, mh),
                    &agent_label(a, now),
                );
            }
        }
        any
    }

    /// "+n" in the last place, for subagents that don't fit (the badge alone without a font).
    fn more(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        (x, y, w, h): (i32, i32, i32, i32),
        n: usize,
    ) {
        let r = (h as f32 / 4.0).clamp(7.0, 14.0) * scale;
        let (cx, cy) = (
            (x as f32 + w as f32 / 2.0) * scale,
            (y as f32 + h as f32 / 2.0) * scale,
        );
        let text = format!("+{n}");
        let px = r * 1.1;
        let tw = self
            .font()
            .map_or(px * 0.6 * text.len() as f32, |f| f.width(&text, px));
        let bw = (tw + r * 1.2).max(r * 2.0);
        pill(
            pm,
            cx - bw / 2.0,
            cy - r,
            bw,
            r * 2.0,
            r,
            [22, 22, 22, 240],
            [70, 70, 70, 255],
            scale,
        );
        if let Some(f) = self.font() {
            let asc = f.ascent(px);
            f.write(
                pm,
                &text,
                cx - tw / 2.0,
                cy + asc * 0.36,
                px,
                [236, 236, 236, 255],
            );
        }
    }

    /// The frame of a role's picture at `now`: a frame of its loop (kept once drawn) when it has
    /// settled into one that fits the cache, else the moment, quantised to the frame rate.
    fn moment(
        &mut self,
        role: Role,
        since: i64,
        w: u32,
        h: u32,
        fps: u32,
        now: i64,
    ) -> Option<(usize, Moment)> {
        let pic = self.doc(role)?;
        let (steady, warmup) = *self.timing.get(pic)?;
        let t = (now - since).max(0) as f64 + warmup as f64;
        let fps = Art::fps(role.pace(), fps).max(1);
        // Subagents share one phase: they play the same loop, which holds one frame at a time
        // (started apart, each would put it back to its own by drawing the picture afresh).
        let phase = if role == Role::Agent { now as f64 } else { t };
        if let Some((settle, period)) = steady
            && t >= settle as f64
            && !self.too_big.contains(&(pic, w, h, fps))
        {
            let frames = loop_frames(period, fps);
            let frame = (((phase - settle as f64).max(0.0) as u64 % period.max(1)) * fps as u64
                / 1000) as u32;
            return Some((pic, Moment::Loop(frame % frames, fps)));
        }
        if let Some(Some(sp)) = self.splits.get(pic)
            && t >= sp.lower.0.max(sp.upper.0) as f64
            && !self.too_big.contains(&part_key(pic, 1, w, h, fps))
            && !self.too_big.contains(&part_key(pic, 2, w, h, fps))
        {
            let (a, b) = (
                loop_frame(sp.lower, phase, fps),
                loop_frame(sp.upper, phase, fps),
            );
            return Some((pic, Moment::Parts(a, b, fps)));
        }
        // Live: quantised to the frame rate so equal moments look equal.
        let step = 1000.0 / fps as f64;
        Some((pic, Moment::Live((t / step).floor() * step)))
    }

    /// The loop's frame `frame` as a whole picture, drawn when it is new: the frame it holds
    /// moves on by the changes already seen, and by drawing the frames between that were not (each
    /// keeps its change). None: the loop is too big for the cache, or can't be drawn.
    fn loop_pix(&mut self, key: LoopKey, frame: u32) -> Option<&Pixmap> {
        let (id, w, h, fps) = key;
        let (pic, part) = (id & ((1 << PART_SHIFT) - 1), id >> PART_SHIFT);
        if self.too_big.contains(&key) {
            return None;
        }
        let split = self.splits.get(pic).copied().flatten();
        let (settle, period) = match (part, split) {
            (0, _) => self.timing.get(pic)?.0?,
            (1, Some(sp)) => sp.lower,
            (2, Some(sp)) => sp.upper,
            _ => return None,
        };
        let frames = loop_frames(period, fps);
        let frame = frame % frames;
        let whole = w as usize * h as usize * 4;
        let drawn = self.drawn;
        if let Some(l) = self.cache.get_mut(&key) {
            l.used = drawn;
        } else {
            if whole > self.cache_max / 4 || !self.make_room(whole, Some(key)) {
                self.give_up(key, whole > self.cache_max / 4);
                return None;
            }
            self.cache_bytes += whole;
            self.cache.insert(
                key,
                Loop {
                    frames,
                    used: drawn,
                    bytes: whole,
                    seen: 0,
                    content: None,
                    at: None,
                    pix: Pixmap::new(w, h)?,
                    deltas: (0..frames).map(|_| None).collect(),
                },
            );
        }
        let mut kept = 0;
        if self.cache.get(&key)?.at != Some(frame) {
            // The frames to pass through, one after the other: just this one when the loop holds
            // no frame yet or is far behind.
            let at = self.cache.get(&key)?.at;
            let steps = at.map_or(1, |at| (frame + frames - at) % frames);
            let (first, steps) = match at {
                Some(at) if steps <= ROLL_MAX => (at + 1, steps),
                _ => (frame, 1),
            };
            for s in 0..steps {
                let i = (first + s) % frames;
                let ft = settle as f64 + i as f64 * 1000.0 / fps.max(1) as f64;
                let lc = self.cache.get_mut(&key)?;
                if let Some(Some(d)) = lc.deltas.get(i as usize)
                    && lc.at.is_some_and(|at| (at + 1) % frames == i)
                {
                    d.put(&mut lc.pix, 0, 0);
                    lc.content = lc.content.map(|c| union(c, d.rect));
                    lc.at = Some(i);
                    continue;
                }
                let doc = self.docs.get(pic)?;
                let tmp = match &mut self.sprite {
                    Some(p) if p.width() == w && p.height() == h => {
                        p.fill(tiny_skia::Color::TRANSPARENT);
                        p
                    }
                    slot => slot.insert(Pixmap::new(w, h)?),
                };
                match (part, split) {
                    (1, Some(sp)) => doc.draw_parts(
                        0..sp.k,
                        ft,
                        &mut tmp.as_mut(),
                        AREA,
                        true,
                        &mut self.scratch,
                    ),
                    (2, Some(sp)) => doc.draw_parts(
                        sp.k..doc.parts(),
                        ft,
                        &mut tmp.as_mut(),
                        AREA,
                        true,
                        &mut self.scratch,
                    ),
                    _ => doc.draw(ft, &mut tmp.as_mut(), AREA, 1.0, true, &mut self.scratch),
                }
                let before = lc.content.take();
                if lc.at.is_some_and(|at| (at + 1) % frames == i)
                    && let Some(slot) = lc.deltas.get_mut(i as usize)
                    && slot.is_none()
                {
                    let d = Delta::between(lc.pix.data(), tmp.data(), w as usize);
                    kept += d.bytes();
                    lc.seen += 1;
                    lc.content = before.map(|c| union(c, d.rect));
                    *slot = Some(d);
                }
                std::mem::swap(&mut lc.pix, tmp);
                lc.at = Some(i);
            }
        }
        if kept > 0 {
            // The loop grows by what its new frames changed: it may push the others out, but if it
            // is too big all by itself it is not kept.
            // Some frames in, what the whole loop will need is known well enough: a loop that
            // will not fit is not drawn to the end (and so not drawn twice) to find out.
            let projected = self.cache.get(&key).map_or(0, |l| {
                let moved = (l.bytes + kept).saturating_sub(whole);
                whole + moved * l.frames as usize / l.seen.max(1) as usize
            });
            let too_much = self
                .cache
                .get(&key)
                .is_some_and(|l| l.seen >= SAMPLE_FRAMES)
                && projected > self.cache_max;
            if too_much || !self.make_room(kept, Some(key)) {
                if let Some(l) = self.cache.remove(&key) {
                    self.cache_bytes = self.cache_bytes.saturating_sub(l.bytes);
                }
                self.give_up(key, too_much);
                return None;
            }
            self.cache_bytes += kept;
            if let Some(l) = self.cache.get_mut(&key) {
                l.bytes += kept;
            }
        }
        self.cache.get(&key).map(|l| &l.pix)
    }

    /// A loop that did not fit. For good when it is too big by itself, or the pictures on screen
    /// leave it no room; not when a picture that just left the screen still holds the room.
    fn give_up(&mut self, key: LoopKey, too_big: bool) {
        let leaving = self.cache.values().any(|l| l.used + 1 == self.drawn);
        if too_big || !leaving {
            self.too_big.insert(key);
        }
    }

    /// Makes room for `more` bytes: the frames drawn ahead go first, then the loops but `keep`
    /// and those on screen (pictures taking each other's room would all be drawn afresh forever).
    /// Whether it fits now.
    fn make_room(&mut self, more: usize, keep: Option<LoopKey>) -> bool {
        if self.cache_bytes + self.ahead_bytes + more <= self.cache_max {
            return true;
        }
        self.ahead.clear();
        self.ahead_bytes = 0;
        if self.cache_bytes + more > self.cache_max {
            // (Its other layers stay too: a picture needs them together.)
            let group = |k: &LoopKey| (k.0 & ((1 << PART_SHIFT) - 1), k.1, k.2, k.3);
            let drawn = self.drawn;
            self.cache.retain(|k, l| {
                l.used + 1 >= drawn || keep.is_some_and(|keep| group(k) == group(&keep))
            });
            self.cache_bytes = self.cache.values().map(|l| l.bytes).sum();
        }
        self.cache_bytes + more <= self.cache_max
    }

    /// The loop's time for `frame`.
    fn loop_time(&self, pic: usize, frame: u32, fps: u32) -> f64 {
        let settle = self.timing.get(pic).and_then(|t| t.0).map_or(0, |s| s.0);
        settle as f64 + frame as f64 * 1000.0 / fps.max(1) as f64
    }

    /// Draws a role's picture, handing its pixels to `use_it`. What it painted, when that was a
    /// frame of a loop.
    #[allow(clippy::too_many_arguments)]
    fn sprite(
        &mut self,
        role: Role,
        since: i64,
        w: u32,
        h: u32,
        fps: u32,
        now: i64,
        use_it: impl FnOnce(&Pixmap),
    ) -> Option<Painted> {
        let (pic, moment) = self.moment(role, since, w, h, fps, now)?;
        let t = match moment {
            Moment::Loop(frame, f) => {
                let key = (pic, w, h, f);
                if let Some(p) = self.loop_pix(key, frame) {
                    use_it(p);
                    return Some(Painted {
                        key,
                        frame,
                        upper: 0,
                        sets: self.sets,
                    });
                }
                self.loop_time(pic, frame, f)
            }
            Moment::Parts(a, b, f) => {
                let (ka, kb) = (part_key(pic, 1, w, h, f), part_key(pic, 2, w, h, f));
                if self.parts_pix(ka, a, kb, b) {
                    let content = self.layer_content(kb);
                    let tmp = match &mut self.sprite {
                        Some(p) if p.width() == w && p.height() == h => p,
                        slot => slot.insert(Pixmap::new(w, h)?),
                    };
                    if let (Some(lower), Some(upper)) = (self.cache.get(&ka), self.cache.get(&kb)) {
                        tmp.data_mut().copy_from_slice(lower.pix.data());
                        blend_at(tmp, &upper.pix, (0, 0), content);
                        use_it(tmp);
                        return Some(Painted {
                            key: ka,
                            frame: a,
                            upper: b,
                            sets: self.sets,
                        });
                    }
                }
                let warmup = self.timing.get(pic).map_or(0, |t| t.1);
                let t = (now - since).max(0) as f64 + warmup as f64;
                (t * f as f64 / 1000.0).floor() * 1000.0 / f as f64
            }
            Moment::Live(t) => t,
        };
        let fps = Art::fps(role.pace(), fps).max(1);
        let n = (t * fps as f64 / 1000.0).round() as i64;
        let p = self.ahead_pix((pic, w, h, fps), since, n)?;
        use_it(p);
        None
    }

    /// Brings both layers of a split picture to their frames: whether both are kept.
    fn parts_pix(&mut self, lower: LoopKey, a: u32, upper: LoopKey, b: u32) -> bool {
        self.loop_pix(lower, a).is_some()
            && self.loop_pix(upper, b).is_some()
            && self.cache.contains_key(&lower)
    }

    /// Where anything is in a layer's current frame.
    fn layer_content(&mut self, key: LoopKey) -> Rect {
        self.cache.get_mut(&key).map_or((0, 0, 0, 0), |l| {
            *l.content.get_or_insert_with(|| content_of(&l.pix))
        })
    }

    /// Frame `n` (steps of 1000 / fps ms) of a picture drawn live: the frames from it on are
    /// drawn together when it is not among those drawn already.
    fn ahead_pix(&mut self, key: LoopKey, since: i64, n: i64) -> Option<&Pixmap> {
        let (pic, w, h, fps) = key;
        let whole = w as usize * h as usize * 4;
        let id = (key, since);
        // Several at once only while every frame is shown: with frames skipped (see the
        // governor) most of a batch would be drawn and thrown away.
        let in_turn = self.ahead.get(&id).is_none_or(|a| n == a.last + 1);
        let fresh = !self
            .ahead
            .get(&id)
            .is_some_and(|a| (a.first..a.first + a.pix.len() as i64).contains(&n));
        if fresh {
            // Its old frames make way for the new.
            if let Some(a) = self.ahead.remove(&id) {
                self.ahead_bytes = self.ahead_bytes.saturating_sub(whole * a.frames);
            }
            // Several frames at once when they fit beside the loops (those of pictures that left
            // go first), else one at a time.
            let room = |a: &Art| a.cache_max.saturating_sub(a.cache_bytes + a.ahead_bytes);
            if room(self) < whole * AHEAD_FRAMES {
                let drawn = self.drawn;
                self.ahead.retain(|_, a| a.used + 1 >= drawn);
                self.ahead_bytes = self
                    .ahead
                    .iter()
                    .map(|(k, a)| k.0.1 as usize * k.0.2 as usize * 4 * a.frames)
                    .sum();
            }
            let frames = if in_turn && room(self) >= whole * AHEAD_FRAMES {
                AHEAD_FRAMES
            } else {
                1
            };
            self.ahead_bytes += whole * frames;
            self.ahead.insert(
                id,
                Ahead {
                    used: self.drawn,
                    last: n,
                    first: n,
                    frames,
                    pix: vec![],
                },
            );
        }
        if fresh {
            let doc = self.docs.get(pic)?;
            let a = self.ahead.get_mut(&id)?;
            a.first = n;
            while a.pix.len() < a.frames {
                a.pix.push(Pixmap::new(w, h)?);
            }
            for (k, p) in a.pix.iter_mut().enumerate() {
                p.fill(tiny_skia::Color::TRANSPARENT);
                let t = (n + k as i64) as f64 * 1000.0 / fps as f64;
                doc.draw(t, &mut p.as_mut(), AREA, 1.0, true, &mut self.scratch);
            }
        }
        let drawn = self.drawn;
        let a = self.ahead.get_mut(&id)?;
        a.used = drawn;
        a.last = n;
        a.pix.get(usize::try_from(n - a.first).ok()?)
    }

    /// Brings a picture's place in `back` from the loop frame it holds (`prev`) to the one due,
    /// by only the rectangle that changed since (also after skipped frames), with what lies over
    /// the pictures put back on it. What changed (None: nothing) and what the place holds now.
    /// None: not that case, draw the picture.
    fn advance(
        &mut self,
        back: &mut Pixmap,
        over: Option<&Over>,
        j: &Job,
        fps: u32,
        now: i64,
        prev: Option<Painted>,
    ) -> Option<(Option<Rect>, Painted)> {
        if j.passing() {
            return None;
        }
        let prev = prev?;
        let (w, h) = (j.rect.2.max(0) as u32, j.rect.3.max(0) as u32);
        if let Some(mood) = j.pet {
            let k = mood.frame_at(now - j.since);
            let held = self.pet_painted(mood, k, w, h);
            if prev.key != held.key || prev.sets != held.sets {
                return None;
            }
            let pet = self.pet.as_ref()?;
            let c = pet.changed(mood, prev.frame, k, h)?;
            let (x, y) = (j.rect.0, j.rect.1);
            let Some(r) = clip((x + c.0, y + c.1, c.2, c.3), back.width(), back.height()) else {
                return Some((None, held));
            };
            clear_rect(back, r);
            pet.frame(mood, k, h)?.draw_part(
                &mut back.as_mut(),
                (x, y),
                (r.0 - x, r.1 - y, r.2, r.3),
            );
            if let Some(o) = over {
                o.put(back, r);
            }
            return Some((Some(r), held));
        }
        let (pic, moment) = self.moment(j.role, j.since, w, h, fps, now)?;
        let (key, frame, upper) = match moment {
            Moment::Loop(frame, f) => ((pic, w, h, f), frame, None),
            Moment::Parts(a, b, f) => (
                part_key(pic, 1, w, h, f),
                a,
                Some((part_key(pic, 2, w, h, f), b)),
            ),
            Moment::Live(_) => return None,
        };
        let held = Painted {
            key,
            frame,
            upper: upper.map_or(0, |u| u.1),
            // (After new pictures the same number is another picture.)
            sets: self.sets,
        };
        if prev.key != key || prev.sets != self.sets {
            return None;
        }
        if prev == held {
            return Some((None, held));
        }
        self.loop_pix(key, frame)?;
        if let Some((top, b)) = upper {
            self.loop_pix(top, b)?;
        }
        let mut changed = self.changed(key, prev.frame, frame)?;
        if let Some((top, b)) = upper {
            changed = union(changed, self.changed(top, prev.upper, b)?);
        }
        let (x, y) = (j.rect.0, j.rect.1);
        let Some(sub) = clip(changed, w, h) else {
            return Some((None, held));
        };
        let Some(r) = clip(
            (x + sub.0, y + sub.1, sub.2, sub.3),
            back.width(),
            back.height(),
        ) else {
            return Some((None, held));
        };
        copy_part(back, &self.cache.get(&key)?.pix, (x, y), r);
        if let Some((top, _)) = upper {
            blend_at(back, &self.cache.get(&top)?.pix, (x, y), sub);
        }
        if let Some(o) = over {
            o.put(back, r);
        }
        Some((Some(r), held))
    }

    /// The rectangle that differs between two frames of a loop (empty: none), from the changes
    /// kept on the way. None: too far apart, or a change on the way isn't known.
    fn changed(&self, key: LoopKey, from: u32, to: u32) -> Option<Rect> {
        let lc = self.cache.get(&key)?;
        if from >= lc.frames || to >= lc.frames {
            return None;
        }
        let steps = (to + lc.frames - from) % lc.frames;
        if steps > ROLL_MAX {
            return None;
        }
        (1..=steps).try_fold((0, 0, 0, 0), |all, s| {
            let d = lc.deltas.get(((from + s) % lc.frames) as usize)?.as_ref()?;
            Some(union(all, d.rect))
        })
    }

    /// Frees what is not on screen: the loops of pictures played before, and the moods a pet
    /// played. They are made again when they are needed.
    pub fn let_go(&mut self) {
        self.let_go_after(AHEAD_KEPT);
    }

    /// The same, but keeps the loops drawn within so many frames.
    pub fn let_go_after(&mut self, frames: u64) {
        let drawn = self.drawn;
        self.cache.retain(|_, l| l.used + frames >= drawn);
        self.cache.shrink_to_fit();
        self.cache_bytes = self.cache.values().map(|l| l.bytes).sum();
        if let Some(p) = &mut self.pet {
            p.keep(&self.pet_wants);
        }
    }

    /// A frame of this many bytes is on screen: the loops keep to what is left beside it.
    pub fn beside(&mut self, frame: usize) {
        let max = cache_beside(frame);
        if max == self.cache_max {
            return;
        }
        if max < self.cache_max && self.cache_bytes + self.ahead_bytes > max {
            self.trim();
        }
        self.cache_max = max;
        // (What didn't fit then may now.)
        self.too_big.clear();
    }

    /// Frees cached frames (the overlay hid, or its size changed).
    pub fn trim(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
        self.too_big.clear();
        self.ahead.clear();
        self.ahead_bytes = 0;
        self.sprite = None;
    }

    /// The list's words: its head ("4 open · 2 want you"), and per row the project and what it
    /// does, the ones that want you in orange.
    fn list_words(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        rows: &[Cell],
        now: i64,
    ) {
        let (Some((bx, bw)), Some((_, ly, _, _))) = (list_box(geo), geo.list_rect()) else {
            return;
        };
        let s = |v: f32| v * scale;
        let head = list_head(geo.list_all);
        let px = s(11.5);
        if let Some(f) = self.font() {
            let y = s(ly as f32 + LIST_PAD as f32 + 17.0).round();
            f.write(pm, &head, s(bx + 12.0), y, px, [150, 150, 150, 255]);
        }
        for (k, c) in rows.iter().take(geo.list).enumerate() {
            let (_, ry, _, rh) = geo.row_rect(k);
            let sh = rh as f32 - 4.0;
            let sw = sh * AREA.w / AREA.h;
            let tx = bx + 8.0 + sw + 8.0;
            let max = s(bx + bw - 10.0 - tx);
            let base = s(ry as f32 + rh as f32 / 2.0 + 4.5).round();
            let px = s(12.5);
            let agents = agents_at_work(c);
            let mut doing = format!("{} · {}", who(c), what(c, now));
            // What it wants of you comes first; there is no room for both.
            if c.background && c.state != State::Waiting {
                doing += " · background";
            }
            if agents > 0 {
                doing += &format!(" · {agents} agent{}", if agents == 1 { "" } else { "s" });
            }
            let Some(f) = self.font() else { continue };
            let name = if c.project.is_empty() {
                "~".to_string()
            } else {
                c.project.clone()
            };
            // What it does is never cut for a long name.
            let mut doing_w = f.width(&format!("  {doing}"), px);
            let room = max - f.width(&name, px).min(max * 0.3);
            if doing_w > room && c.state == State::Waiting {
                doing = doing.replace("needs your ", "needs ");
                doing_w = f.width(&format!("  {doing}"), px);
            }
            let name = f.fit(&name, px, (max - doing_w).max(max * 0.3));
            let nw = f.width(&name, px);
            f.write(pm, &name, s(tx), base, px, [236, 236, 236, 255]);
            let rest = f.fit(&format!("  {doing}"), px, (max - nw).max(0.0));
            let warm = matches!(c.state, State::Waiting | State::Done);
            let tone = if warm {
                [232, 160, 130, 255]
            } else {
                [150, 150, 150, 255]
            };
            f.write(pm, &rest, s(tx) + nw, base, px, tone);
        }
    }

    /// Codex's mark on a cell's bottom corner: ">_" in a dark dot.
    fn codex_mark(&mut self, pm: &mut PixmapMut, scale: f32, (x, y, w, h): (i32, i32, i32, i32)) {
        let r = (h as f32 / 7.0).clamp(7.0, 12.0) * scale;
        let cx = (x + w) as f32 * scale - r - 1.0;
        let cy = (y + h) as f32 * scale - r - 1.0;
        pill(
            pm,
            cx - r,
            cy - r,
            r * 2.0,
            r * 2.0,
            r,
            [16, 16, 16, 240],
            [96, 96, 96, 255],
            scale,
        );
        let px = r * 0.95;
        if let Some(f) = self.font() {
            let tw = f.width(">_", px);
            let asc = f.ascent(px);
            f.write(
                pm,
                ">_",
                cx - tw / 2.0,
                cy + asc * 0.36,
                px,
                [236, 236, 236, 255],
            );
        }
    }

    /// A number in a dot on a cell's top corner: grey on the left (sessions open), Claude's orange
    /// on the right (`warm`: sessions that want you).
    fn badge(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        (x, y, w, h): (i32, i32, i32, i32),
        n: usize,
        warm: bool,
    ) {
        let r = (h as f32 / 7.0).clamp(7.0, 12.0) * scale;
        let cx = if warm {
            (x + w) as f32 * scale - r - 1.0
        } else {
            x as f32 * scale + r + 1.0
        };
        let cy = y as f32 * scale + r + 1.0;
        let (fill, line) = if warm {
            ([217, 119, 87, 255], [240, 168, 140, 255])
        } else {
            ([22, 22, 22, 240], [70, 70, 70, 255])
        };
        pill(pm, cx - r, cy - r, r * 2.0, r * 2.0, r, fill, line, scale);
        let text = if n > 9 {
            "9+".to_string()
        } else {
            n.to_string()
        };
        let px = r * 1.15;
        if let Some(f) = self.font() {
            let tw = f.width(&text, px);
            let asc = f.ascent(px);
            f.write(
                pm,
                &text,
                cx - tw / 2.0,
                cy + asc * 0.36,
                px,
                [236, 236, 236, 255],
            );
        }
    }

    fn label(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        (x, y, w, h): (i32, i32, i32, i32),
        text: &str,
    ) {
        if geo.label_w == 0 {
            return;
        }
        let px = 12.5 * scale;
        let pad = 9.0 * scale;
        let height = 24.0 * scale;
        let gap = 6.0 * scale;
        let max = geo.label_w as f32 * scale - gap - pad * 2.0;
        let Some(f) = self.font() else { return };
        let text = f.fit(text, px, max);
        let tw = f.width(&text, px);
        let asc = f.ascent(px);
        let bw = tw + pad * 2.0;
        let cy = (y as f32 + h as f32 / 2.0) * scale;
        let bx = if geo.labels_left {
            x as f32 * scale - gap - bw
        } else {
            (x + w) as f32 * scale + gap
        };
        let by = cy - height / 2.0;
        pill(
            pm,
            bx,
            by,
            bw,
            height,
            height / 2.0,
            [11, 11, 11, 235],
            [44, 44, 44, 255],
            scale,
        );
        f.write(
            pm,
            &text,
            bx + pad,
            cy + asc * 0.36,
            px,
            [232, 232, 232, 255],
        );
    }
}

/// A tall pill on an empty place. All of it between its round ends is one row over and over: only
/// the ends and one such row are painted, the rest is copied.
#[allow(clippy::too_many_arguments)]
fn panel(
    pm: &mut PixmapMut,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    fill: [u8; 4],
    line: [u8; 4],
    scale: f32,
) {
    let more = (h - 2.0 * r - 8.0).floor();
    let (ox, oy) = (x.floor() - 1.0, y.floor() - 1.0);
    let (sw, sh) = (w.ceil() + 3.0, (h - more).ceil() + 3.0);
    let small = (more > 0.0)
        .then(|| Pixmap::new(sw as u32, sh as u32))
        .flatten();
    let Some(mut p) = small else {
        return pill(pm, x, y, w, h, r, fill, line, scale);
    };
    pill(
        &mut p.as_mut(),
        x - ox,
        y - oy,
        w,
        h - more,
        r,
        fill,
        line,
        scale,
    );
    let (ox, oy, more) = (ox as i32, oy as i32, more as i32);
    // The row that is the same up and down: past the round end and its line.
    let mid = (r + 4.0).ceil() as i32;
    let (from, to) = (sw as usize * 4, pm.width() as usize * 4);
    // (What reaches past the frame's sides is left out.)
    let (left, right) = (ox.max(0), (ox + sw as i32).min(pm.width() as i32));
    if left >= right {
        return;
    }
    let (skip, n) = ((left - ox) as usize * 4, (right - left) as usize * 4);
    let height = pm.height() as i32;
    let (src, dst) = (p.data(), pm.data_mut());
    for k in 0..sh as i32 + more {
        let at = oy + k;
        if !(0..height).contains(&at) {
            continue;
        }
        let k = if k <= mid { k } else { (k - more).max(mid) } as usize * from;
        let at = at as usize * to + left as usize * 4;
        dst[at..at + n].copy_from_slice(&src[k + skip..k + skip + n]);
    }
}

#[allow(clippy::too_many_arguments)]
fn pill(
    pm: &mut PixmapMut,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    fill: [u8; 4],
    line: [u8; 4],
    scale: f32,
) {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    let Some(path) = pb.finish() else { return };
    let mut p = Paint::default();
    p.set_color_rgba8(fill[0], fill[1], fill[2], fill[3]);
    pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    p.set_color_rgba8(line[0], line[1], line[2], line[3]);
    let stroke = Stroke {
        width: scale.max(1.0),
        ..Default::default()
    };
    pm.stroke_path(&path, &p, &stroke, Transform::identity(), None);
}

fn draw_close(pm: &mut PixmapMut, scale: f32, (x, y, w, h): (i32, i32, i32, i32), hot: bool) {
    let (x, y, w, h) = (
        x as f32 * scale,
        y as f32 * scale,
        w as f32 * scale,
        h as f32 * scale,
    );
    let fill = if hot {
        [58, 58, 58, 250]
    } else {
        [24, 24, 24, 240]
    };
    pill(pm, x, y, w, h, w / 2.0, fill, [80, 80, 80, 255], scale);
    let (cx, cy, d) = (x + w / 2.0, y + h / 2.0, w * 0.2);
    let mut pb = PathBuilder::new();
    pb.move_to(cx - d, cy - d);
    pb.line_to(cx + d, cy + d);
    pb.move_to(cx + d, cy - d);
    pb.line_to(cx - d, cy + d);
    let Some(path) = pb.finish() else { return };
    let mut p = Paint::default();
    p.set_color_rgba8(226, 226, 226, 255);
    let stroke = Stroke {
        width: (1.6 * scale).max(1.2),
        line_cap: tiny_skia::LineCap::Round,
        ..Default::default()
    };
    pm.stroke_path(&path, &p, &stroke, Transform::identity(), None);
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn no_state_draws_below_the_floor() {
        for setting in 5..=60u32 {
            for state in [
                State::Idle,
                State::Limit,
                State::Waiting,
                State::Working,
                State::Done,
            ] {
                let f = Art::fps(state, setting);
                assert!(
                    f >= setting.min(crate::overlay::MIN_FPS),
                    "{state:?} {setting}"
                );
                assert!(f <= setting, "{state:?} {setting}");
            }
        }
    }

    pub fn cell(state: State) -> Cell {
        Cell {
            pid: 1,
            state,
            need: None,
            since: 0,
            turn_since: Some(0),
            project: "demo".into(),
            count: 1,
            wanting: 0,
            minis: vec![],
            limit_until: None,
            codex: false,
            app: false,
            background: false,
            failed: false,
            gone: false,
        }
    }

    #[test]
    fn a_stack_shows_what_the_screen_has_room_for() {
        let stack = |n: u32| -> Vec<Cell> {
            (1..=n)
                .map(|pid| Cell {
                    pid,
                    ..cell(State::Idle)
                })
                .collect()
        };
        // Most wanted first: 7, then the others.
        let ranked: Vec<u32> = std::iter::once(7)
            .chain((1..=20).filter(|p| *p != 7))
            .collect();
        let mut v = stack(20);
        let hidden = crate::overlay::fit_stack(&mut v, &ranked, 136, 1271, 1.7);
        assert_eq!((v.len(), hidden), (7, 13));
        // Their order on screen stays, and the most wanted is there.
        assert_eq!(
            v.iter().map(|c| c.pid).collect::<Vec<_>>(),
            (1..=7).collect::<Vec<_>>()
        );
        let mut v = stack(3);
        assert_eq!(
            crate::overlay::fit_stack(&mut v, &ranked, 136, 1271, 1.7),
            0
        );
        // A screen too small for even one still shows one: the most wanted.
        let mut v = stack(20);
        crate::overlay::fit_stack(&mut v, &ranked, 136, 50, 1.7);
        assert_eq!(v.iter().map(|c| c.pid).collect::<Vec<_>>(), [7]);
    }

    #[test]
    fn with_the_list_open_the_close_button_is_on_the_clawd_under_the_pointer() {
        let g = Geometry::new(64, &[0, 0, 0], Labels::Never, true, false).with_list(3, (3, 0), 0);
        assert_eq!(held(&g, Some((2, Part::Clawd))), Some((2, Part::Clawd)));
        assert_eq!(held(&g, Some((2, Part::Close))), Some((2, Part::Close)));
        for part in [Part::Clawd, Part::List, Part::Row(1)] {
            assert_eq!(held(&g, Some((0, part))), Some((0, Part::Clawd)));
        }
        let closed = Geometry::new(64, &[0], Labels::Never, false, false);
        assert_eq!(held(&closed, None), None);
    }

    #[test]
    fn the_frame_from_before_the_list_is_put_back() {
        let frame = |w: u32, h: u32, key: u64, v: u8| {
            let mut p = Pixmap::new(w, h).unwrap();
            p.data_mut().fill(v);
            Composer {
                back: Some(p),
                key,
                ..Composer::default()
            }
        };
        let mut c = frame(20, 20, 2, 9);
        c.light(Some((0, (2, 2, 10, 10))), 1.0);
        let list = std::mem::replace(&mut c, frame(4, 4, 1, 7));
        c.keep(list);
        // Another key, or another size: not the one.
        assert!(!c.put_back((20, 20), 3));
        assert!(!c.put_back((21, 20), 2));
        // The list's, without the light on its row; then the small one again.
        assert!(c.put_back((20, 20), 2));
        assert_eq!(c.bytes(), [9; 1600]);
        assert!(c.put_back((4, 4), 1));
        assert_eq!(c.bytes(), [7; 64]);
        // A big one isn't kept.
        c.keep(frame(1000, 400, 5, 1));
        assert!(c.spare.is_none());
    }

    #[test]
    fn a_panel_is_the_pill_it_stands_for() {
        for (x, y, w, h, scale) in [
            (10.2, 8.5, 420.7, 530.4, 1.7),
            (12.0, 6.0, 250.0, 98.0, 1.0),
            (3.4, 5.1, 425.0, 40.0, 1.7),
            (0.0, 6.0, 420.0, 300.0, 1.7),
            (30.0, 0.0, 420.0, 560.0, 1.7),
        ] {
            let (fill, line) = ([11, 11, 11, 240], [44, 44, 44, 255]);
            let mut a = Pixmap::new(450, 560).unwrap();
            let mut b = a.clone();
            let r = 11.0 * scale;
            pill(&mut a.as_mut(), x, y, w, h, r, fill, line, scale);
            panel(&mut b.as_mut(), x, y, w, h, r, fill, line, scale);
            let far = (a.data().iter().zip(b.data())).map(|(p, q)| p.abs_diff(*q));
            // (Where the frame cuts a corner off, a few pixels of its edge may differ.)
            let few = if x < 1.0 || y < 1.0 { 140 } else { 0 };
            assert!(far.filter(|d| *d > 1).count() <= few, "{w} x {h}");
        }
    }

    #[test]
    fn what_is_no_longer_on_screen_is_let_go() {
        let mut art = Art::new(&Pictures::default());
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let mut comp = Composer::default();
        let mut now = 0;
        let mut play = |art: &mut Art, state, n| {
            for _ in 0..n {
                now += 66;
                let (c, l) = ([cell(state)], Labels::Never);
                art.compose(&mut comp, g.size(), 1.0, &g, &c, &[], None, l, 15, now);
            }
        };
        play(&mut art, State::Idle, 200);
        let first: Vec<LoopKey> = art.cache.keys().copied().collect();
        play(&mut art, State::Working, 200);
        assert!(!first.is_empty() && first.iter().all(|k| art.cache.contains_key(k)));
        art.let_go();
        assert!(!art.cache.is_empty() && !first.iter().any(|k| art.cache.contains_key(k)));
        let left: usize = art.cache.values().map(|l| l.bytes).sum();
        assert_eq!(art.cache_bytes, left);
        // On screen: kept.
        let on = art.cache.len();
        art.let_go();
        assert_eq!(art.cache.len(), on);
    }

    #[test]
    fn a_pet_redrawn_where_it_changed_is_the_pet_drawn_whole() {
        // A sheet whose frames share a body and move an arm, with half-clear edges.
        let (w, h) = (8 * 24u32, 9 * 26u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let (k, row, cx, cy) = (x / 24, y / 26, x % 24, y % 26);
                let body = (6..16).contains(&cx) && (8..24).contains(&cy);
                let arm = (16..20).contains(&cx) && (4 + k..8 + k).contains(&cy);
                if body || arm {
                    let i = ((y * w + x) * 4) as usize;
                    let a = if cy == 8 || arm && k % 2 == 1 {
                        130
                    } else {
                        255
                    };
                    px[i..i + 4].copy_from_slice(&[(row * 25) as u8, (cx * 9) as u8, 80, a]);
                }
            }
        }
        let mut webp = vec![];
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&px, w, h, image_webp::ColorType::Rgba8)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("at-pet-part-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("spritesheet.webp");
        std::fs::write(&sheet, &webp).unwrap();
        let small = LIST_ROW - 4;
        let load = || Pet::from_sheet(&sheet, &[small, 64]).unwrap();
        let (mut art, mut whole) = (
            Art::new(&Pictures::default()),
            Art::new(&Pictures::default()),
        );
        for a in [&mut art, &mut whole] {
            a.set_pet("made-up");
            a.pet = Some(load());
        }
        std::fs::remove_dir_all(&dir).ok();
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let mut comp = Composer::default();
        let (mut parts, mut now) = (0, 0);
        for state in [State::Working, State::Waiting, State::Done, State::Working] {
            for count in [1, 3] {
                for _ in 0..12 {
                    now += 173;
                    let mut c = cell(state);
                    (c.codex, c.count, c.wanting) = (true, count, 1);
                    let cells = [c];
                    let (l, none) = (Labels::Never, &[][..]);
                    let d =
                        art.compose(&mut comp, g.size(), 1.0, &g, &cells, none, None, l, 15, now);
                    parts += d.is_some_and(|d| d.2 * d.3 < 59 * 64 / 2) as u32;
                    let mut p = Pixmap::new(g.size().0, g.size().1).unwrap();
                    whole.paint(&mut p.as_mut(), 1.0, &g, &cells, none, None, l, 15, now);
                    assert!(
                        diff(comp.bytes(), p.data()) <= 3,
                        "{state:?} {count} at {now}"
                    );
                }
            }
        }
        assert!(parts > 40, "{parts}");
    }

    #[test]
    fn a_clawd_who_moved_long_enough_holds_still() {
        let mut art = Art::new(&Pictures::default());
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let mut comp = Composer::default();
        let mut draws = |state, t| {
            art.compose(
                &mut comp,
                g.size(),
                1.0,
                &g,
                &[cell(state)],
                &[],
                None,
                Labels::Never,
                15,
                t,
            )
        };
        assert!(draws(State::Idle, 5_000).is_some());
        assert!((1..9).any(|k| draws(State::Idle, 5_000 + k * 200).is_some()));
        draws(State::Idle, 25_000);
        for k in 1..9 {
            assert!(draws(State::Idle, 25_000 + k * 700).is_none());
        }
        // At work he never does.
        draws(State::Working, 900_000);
        assert!((1..9).any(|k| draws(State::Working, 900_000 + k * 200).is_some()));
    }

    fn agent(id: &str, since: i64, end: Option<(End, i64)>) -> Agent {
        Agent {
            id: id.into(),
            kind: "general-purpose".into(),
            what: format!("Task {id}"),
            depth: 1,
            since,
            end,
        }
    }

    /// The largest difference between two frames, byte by byte.
    fn diff(a: &[u8], b: &[u8]) -> u8 {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn composing_by_parts_draws_what_painting_whole_does() {
        let mut art = Art::new(&Pictures::default());
        let mut whole = Art::new(&Pictures::default());
        let mut c = cell(State::Working);
        c.count = 3;
        c.wanting = 1;
        let cells = std::slice::from_ref(&c);
        let g = Geometry::new(64, &[0], Labels::Hover, false, false);
        let (w, h) = g.size();
        let mut comp = Composer::default();
        let full = (0, 0, w as i32, h as i32);
        let at = |art: &mut Art, comp: &mut Composer, t: i64| {
            art.compose(
                comp,
                (w, h),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Hover,
                15,
                t,
            )
        };
        // The first frame is drawn whole; the same moment again changes nothing.
        assert_eq!(at(&mut art, &mut comp, 1000), Some(full));
        assert_eq!(at(&mut art, &mut comp, 1001), None);
        let (cx, cy, cw, ch) = g.cell_rect(0);
        for t in [1100, 1200, 1400, 2900, 7050] {
            let d = at(&mut art, &mut comp, t).expect("he moved");
            // Only his square changed...
            assert!(d.0 >= cx && d.1 >= cy && d.0 + d.2 <= cx + cw && d.1 + d.3 <= cy + ch);
            // ...and the frame is the one painting it whole gives (rounding aside).
            let mut p = Pixmap::new(w, h).unwrap();
            whole.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Hover,
                15,
                t,
            );
            assert!(diff(comp.bytes(), p.data()) <= 2, "at {t}");
        }
        // The pointer onto him: the × and the label come, so all of it is drawn again.
        let hover = Some((0, Part::Clawd));
        let g2 = Geometry::new(64, &[0], Labels::Hover, false, false);
        let d = art.compose(
            &mut comp,
            (w, h),
            1.0,
            &g2,
            cells,
            &[],
            hover,
            Labels::Hover,
            15,
            7120,
        );
        assert_eq!(d, Some(full));
    }

    #[test]
    fn steps_over_skipped_frames_under_a_badge_draw_what_painting_whole_does() {
        // One loop, two layers (the beacon) and a slow loop, each under the count badge.
        for state in [State::Working, State::Waiting, State::Idle] {
            let mut art = Art::new(&Pictures::default());
            let mut whole = Art::new(&Pictures::default());
            let mut c = cell(state);
            c.count = 3;
            c.wanting = 1;
            let cells = std::slice::from_ref(&c);
            let g = Geometry::new(64, &[0], Labels::Hover, false, false);
            let (w, h) = g.size();
            let mut comp = Composer::default();
            let mut t = 40_000;
            // Gaps of one to four frames, over many turns of the loops (the beacon's is 24 s).
            for k in 0..900 {
                t += [67, 134, 100, 267][k % 4];
                art.compose(
                    &mut comp,
                    (w, h),
                    1.0,
                    &g,
                    cells,
                    &[],
                    None,
                    Labels::Hover,
                    15,
                    t,
                );
                if k % 7 != 0 {
                    continue;
                }
                let mut p = Pixmap::new(w, h).unwrap();
                whole.paint(
                    &mut p.as_mut(),
                    1.0,
                    &g,
                    cells,
                    &[],
                    None,
                    Labels::Hover,
                    15,
                    t,
                );
                assert!(diff(comp.bytes(), p.data()) <= 2, "{state:?} at {t}");
            }
        }
    }

    #[test]
    fn the_list_redraws_only_its_small_clawds() {
        let mut art = Art::new(&Pictures::default());
        let mut whole = Art::new(&Pictures::default());
        let mut top = cell(State::Waiting);
        top.count = 3;
        top.wanting = 2;
        let rows = vec![
            cell(State::Waiting),
            cell(State::Done),
            cell(State::Working),
        ];
        let g = Geometry::new(64, &[0], Labels::Hover, false, false).with_list(
            rows.len(),
            (rows.len(), 2),
            0,
        );
        let (w, h) = g.size();
        let cells = std::slice::from_ref(&top);
        let hover = Some((0, Part::List));
        let mut comp = Composer::default();
        let first = art.compose(
            &mut comp,
            (w, h),
            1.0,
            &g,
            cells,
            &rows,
            hover,
            Labels::Hover,
            15,
            500,
        );
        assert_eq!(first, Some((0, 0, w as i32, h as i32)));
        // Within the same second: "done 0s" and the like stay as they are.
        for t in [567, 640, 933] {
            if let Some(d) = art.compose(
                &mut comp,
                (w, h),
                1.0,
                &g,
                cells,
                &rows,
                hover,
                Labels::Hover,
                15,
                t,
            ) {
                // Never the whole list: only pictures (his square, the rows' small Clawds).
                assert!(d.2 * d.3 < (w * h) as i32, "at {t}: {d:?}");
            }
            let mut p = Pixmap::new(w, h).unwrap();
            whole.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                cells,
                &rows,
                hover,
                Labels::Hover,
                15,
                t,
            );
            assert!(diff(comp.bytes(), p.data()) <= 3, "at {t}");
        }
        // The pointer over its rows lights one after the other, and leaves the frame as it was.
        let was = comp.bytes().to_vec();
        for part in [
            Part::Row(1),
            Part::Row(2),
            Part::Row(2),
            Part::Row(0),
            Part::List,
        ] {
            let d = art.compose(
                &mut comp,
                (w, h),
                1.0,
                &g,
                cells,
                &rows,
                Some((0, part)),
                Labels::Hover,
                15,
                933,
            );
            assert!(d.is_none_or(|d| d.3 < 3 * LIST_ROW as i32), "{part:?}");
            assert_eq!(comp.bytes() == was, part == Part::List, "{part:?}");
        }
    }

    #[test]
    fn geometry_hits_cells_and_their_close_button() {
        let g = Geometry::new(64, &[0, 0, 0], Labels::Hover, true, false);
        assert_eq!(g.cell, (81, 64));
        assert_eq!(g.size(), (81 + 300, 64 * 3 + 4));
        assert_eq!(g.cell_rect(0), (300, 0, 81, 64));
        assert_eq!(g.cell_rect(2), (300, 132, 81, 64));
        assert_eq!(g.hit(310.0, 140.0), Some((2, Part::Clawd)));
        let (cx, cy, cw, _) = g.close_rect(1);
        assert_eq!(
            g.hit((cx + cw / 2) as f64, (cy + 2) as f64),
            Some((1, Part::Close))
        );
        assert_eq!(
            g.hit(10.0, 10.0),
            None,
            "the label area lets clicks through"
        );
        // Hung from a bottom corner, the first cell sits at the bottom.
        let up = Geometry::new(64, &[0, 0, 0], Labels::Never, false, true);
        assert_eq!(up.cell_rect(0), (0, 132, 81, 64));
        assert_eq!(up.size().0, 81);
    }

    #[test]
    fn clawd_stays_where_he_is_left() {
        use super::super::window::{Corner, Place};
        let out = (1920, 1200);
        for at in [(0, 0), (700, 300), (1000, 700), (1839, 1136), (5, 1130)] {
            let corner = Corner::nearest((at.0, at.1, 81, 64), out);
            let place_for = |labels, minis: &[usize]| {
                let g = Geometry::new(64, minis, labels, corner.right(), corner.bottom());
                let (cx, cy, _, _) = g.cell_rect(0);
                let (sw, sh) = g.size();
                let p = Place::keeping(at, (cx, cy), corner, out, (sw as i32, sh as i32));
                let (sx, sy) = p.top_left(out, (sw as i32, sh as i32));
                assert_eq!((sx + cx, sy + cy), at);
                p
            };
            // His label area and rows of agents come and go around him: hung from the same
            // corner at the same distance, he doesn't move.
            let p = place_for(Labels::Never, &[0]);
            assert_eq!(place_for(Labels::Hover, &[0]), p);
            assert_eq!(place_for(Labels::Hover, &[4]), p);
            assert_eq!(place_for(Labels::Never, &[3]), p);
        }
    }

    #[test]
    fn the_list_of_sessions_sits_beside_clawd() {
        // From a top-right corner: the list on his left, level with his top.
        let g = Geometry::new(64, &[0], Labels::Never, true, false).with_list(3, (3, 0), 0);
        let (w, h) = g.size();
        assert_eq!(w, 81 + LABEL_W);
        assert_eq!(h, LIST_PAD * 2 + LIST_HEAD + 3 * LIST_ROW);
        let (lx, ly, lw, lh) = g.list_rect().unwrap();
        assert_eq!((lx, ly, lw, lh as u32), (0, 0, LABEL_W as i32, h));
        let (cx, cy, _, _) = g.cell_rect(0);
        assert_eq!((cx, cy), (LABEL_W as i32, 0));
        // A row under the pointer; the header and the edges are the list itself.
        let (_, ry, _, rh) = g.row_rect(1);
        assert_eq!(g.hit(10.0, (ry + rh / 2) as f64), Some((0, Part::Row(1))));
        assert_eq!(g.hit(10.0, 3.0), Some((0, Part::List)));
        assert_eq!(g.hit(cx as f64 + 5.0, 30.0), Some((0, Part::Clawd)));
        assert!(g.input_rects().contains(&(lx, ly, lw, lh)));
        // From a bottom-left corner: on his right, level with his bottom, where he stays.
        let g = Geometry::new(64, &[0], Labels::Never, false, true).with_list(5, (5, 0), 0);
        let (_, h) = g.size();
        let (lx, ly, _, lh) = g.list_rect().unwrap();
        assert_eq!(lx, 81);
        assert_eq!((ly + lh) as u32, h);
        let (_, cy, _, ch) = g.cell_rect(0);
        assert_eq!((cy + ch) as u32, h);
        // Opening the list never moves him: hung from his corner at the same distance.
        use super::super::window::{Corner, Place};
        let out = (1920, 1200);
        for (left, up, corner) in [
            (true, false, Corner::TopRight),
            (false, true, Corner::BottomLeft),
            (true, true, Corner::BottomRight),
        ] {
            let place = |g: &Geometry| {
                let (cx, cy, _, _) = g.cell_rect(0);
                let (sw, sh) = g.size();
                Place::keeping((900, 500), (cx, cy), corner, out, (sw as i32, sh as i32))
            };
            let plain = Geometry::new(64, &[2], Labels::Never, left, up);
            assert_eq!(place(&plain), place(&plain.clone().with_list(6, (6, 0), 0)));
        }
        assert_eq!(
            Geometry::new(64, &[0], Labels::Never, false, false)
                .with_list(20, (20, 0), 0)
                .list,
            LIST_MAX
        );
    }

    #[test]
    fn a_long_list_shows_what_fits_and_how_many_there_are() {
        assert_eq!(list_fits(2160, 0), LIST_MAX);
        assert!(list_fits(400, 0) < LIST_MAX);
        // Clawd halfway down: what there is under him.
        assert!(list_fits(440, 200) < list_fits(440, 0));
        assert_eq!(list_fits(0, 0), 3);
        assert_eq!(list_head((12, 0)), "12 open");
        assert_eq!(list_head((20, 3)), "20 open · 3 want you");
        let mut c = cell(State::Working);
        assert_eq!(who(&c), "Claude");
        c.codex = true;
        assert_eq!(who(&c), "Codex");
        c.app = true;
        assert_eq!(who(&c), "ChatGPT");
    }

    /// The list of sessions as it looks, raw RGBA at scale 2:
    /// AT_FRAMES=/tmp/frames cargo test render_list -- --ignored
    #[test]
    #[ignore]
    fn render_list() {
        let dir = std::path::PathBuf::from(std::env::var("AT_FRAMES").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let mut art = Art::new(&Pictures::default());
        let mut top = cell(State::Waiting);
        top.count = 4;
        top.wanting = 2;
        top.project = "arch-tracker".into();
        let mut rows = vec![top.clone()];
        for (state, project, since) in [
            (State::Done, "website", -300_000),
            (State::Working, "api", -720_000),
            (State::Idle, "dotfiles", -60_000),
        ] {
            let mut c = cell(state);
            c.project = project.into();
            c.since = since;
            c.turn_since = Some(since);
            rows.push(c);
        }
        rows[0].need = Some(Need::Permission);
        for (name, left, hover) in [
            ("list-right-corner", true, Some((0, Part::Row(1)))),
            ("list-left-corner", false, None),
        ] {
            let g = Geometry::new(64, &[0], Labels::Hover, left, false).with_list(
                rows.len(),
                (rows.len(), 2),
                0,
            );
            let (w, h) = g.size();
            let mut p = Pixmap::new(w * 2, h * 2).unwrap();
            for t in [0, 400] {
                art.paint(
                    &mut p.as_mut(),
                    2.0,
                    &g,
                    std::slice::from_ref(&top),
                    &rows,
                    hover,
                    Labels::Hover,
                    30,
                    t,
                );
            }
            std::fs::write(
                dir.join(format!("{name}-{}x{}.rgba", w * 2, h * 2)),
                p.data(),
            )
            .unwrap();
        }
        // The badges without the list: grey (open) and orange (want you).
        let g = Geometry::new(64, &[0], Labels::Hover, true, false);
        let (w, h) = g.size();
        let mut p = Pixmap::new(w * 2, h * 2).unwrap();
        art.paint(
            &mut p.as_mut(),
            2.0,
            &g,
            std::slice::from_ref(&top),
            &[],
            None,
            Labels::Hover,
            30,
            0,
        );
        std::fs::write(
            dir.join(format!("badges-{}x{}.rgba", w * 2, h * 2)),
            p.data(),
        )
        .unwrap();
    }

    #[test]
    fn subagents_line_up_below_clawd() {
        // Two fit under him, centred.
        let g = Geometry::new(64, &[2], Labels::Never, true, false);
        assert_eq!(g.mini, (40, 32));
        assert_eq!(g.size(), (81, 96));
        assert_eq!(g.cell_rect(0), (0, 0, 81, 64));
        assert_eq!(g.mini_rect(0, 0), (0, 64, 40, 32));
        assert_eq!(g.mini_rect(0, 1), (40, 64, 40, 32));
        assert_eq!(g.hit(45.0, 70.0), Some((0, Part::Agent(1))));
        assert_eq!(g.input_rects().len(), 3);
        // Four are wider than him: from a right corner he stays at the edge and the row grows
        // toward the middle of the screen.
        let g = Geometry::new(64, &[7], Labels::Hover, true, false);
        assert_eq!(g.rows, vec![MINIS_MAX]);
        assert_eq!(g.size(), (160 + 300, 96));
        assert_eq!(g.cell_rect(0), (300 + 160 - 81, 0, 81, 64));
        assert_eq!(g.mini_rect(0, 0), (300, 64, 40, 32));
        assert_eq!(g.mini_rect(0, 3), (420, 64, 40, 32));
        // From a left corner, toward the right.
        let g = Geometry::new(64, &[4], Labels::Hover, false, false);
        assert_eq!(g.cell_rect(0), (0, 0, 81, 64));
        assert_eq!(g.mini_rect(0, 3), (120, 64, 40, 32));
        // Hung from a bottom corner: they go above him, and he stays at the bottom.
        let g = Geometry::new(64, &[1, 0], Labels::Never, false, true);
        assert_eq!(g.size(), (81, 96 + 2 + 64));
        assert_eq!(g.cell_rect(0), (0, 98, 81, 64));
        assert_eq!(g.mini_rect(0, 0), (20, 66, 40, 32));
        assert_eq!(g.cell_rect(1), (0, 0, 81, 64));
        // Stacked, a row pushes the next session down.
        let g = Geometry::new(64, &[1, 0], Labels::Never, false, false);
        assert_eq!(g.cell_rect(1), (0, 98, 81, 64));
        // The smallest Clawd still has visible helpers.
        assert_eq!(
            Geometry::new(24, &[1], Labels::Never, false, false).mini.1,
            14
        );
    }

    #[test]
    fn labels_say_what_and_how_long() {
        let mut c = cell(State::Working);
        assert_eq!(label(&c, 4 * 60_000 + 5_000), "demo · working 4m");
        c.state = State::Waiting;
        c.need = Some(Need::Permission);
        assert_eq!(label(&c, 0), "demo · needs your permission");
        c.state = State::Done;
        c.since = 0;
        assert_eq!(label(&c, 2 * 3_600_000 + 7 * 60_000), "demo · done 2h 07m");
        c.project.clear();
        c.state = State::Idle;
        assert_eq!(label(&c, 0), "idle");
        // Its helpers at work and, in one-logo mode, what the badge counts.
        let mut c = cell(State::Working);
        c.minis = vec![
            agent("a", 0, None),
            agent("b", 0, None),
            agent("c", 0, Some((End::Finished, 9))),
        ];
        c.count = 2;
        assert_eq!(
            label(&c, 65_000),
            "demo · working 1m · 2 agents · 2 sessions"
        );
        c.minis.truncate(1);
        c.count = 1;
        assert_eq!(label(&c, 5_000), "demo · working 5s · 1 agent");
        let mut a = agent("a", 1_000, None);
        assert_eq!(agent_label(&a, 13_000), "Task a · working 10s");
        a.what = " ".into();
        a.end = Some((End::Finished, 2));
        assert_eq!(agent_label(&a, 0), "general-purpose · done");
        a.kind.clear();
        a.end = Some((End::Stopped, 2));
        assert_eq!(agent_label(&a, 0), "agent · stopped");
    }

    #[test]
    fn subagents_come_out_work_celebrate_and_fade() {
        let mut art = Art::new(&Pictures::default());
        let g = Geometry::new(64, &[4], Labels::Never, false, false);
        let (w, h) = g.size();
        let mut c = cell(State::Working);
        // Five: three shown, "+2" in the last place.
        c.minis = vec![
            agent("a", 0, None),
            agent("b", 0, Some((End::Finished, 1_000))),
            agent("c", 0, Some((End::Stopped, 1_000))),
            agent("d", 0, None),
            agent("e", 0, None),
        ];
        assert_eq!(shown_agent(&c, 3).map(|a| a.id.as_str()), None);
        assert_eq!(shown_agent(&c, 2).map(|a| a.id.as_str()), Some("c"));
        let inked = |p: &Pixmap, (x, y, w, h): (i32, i32, i32, i32)| {
            (y..y + h).any(|yy| {
                (x..x + w).any(|xx| {
                    p.pixel(xx as u32, yy as u32)
                        .is_some_and(|px| px.alpha() > 0)
                })
            })
        };
        let frame = |art: &mut Art, now: i64| {
            let mut p = Pixmap::new(w, h).unwrap();
            art.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                std::slice::from_ref(&c),
                &[],
                Some((0, Part::Agent(0))),
                Labels::Never,
                30,
                now,
            );
            p
        };
        // In place once out: working, celebrating, fading (stopped), and "+2".
        let p = frame(&mut art, 1_200);
        assert!(inked(&p, g.mini_rect(0, 0)), "working");
        assert!(inked(&p, g.mini_rect(0, 1)), "celebrating");
        assert!(inked(&p, g.mini_rect(0, 2)), "fading");
        assert!(inked(&p, g.mini_rect(0, 3)), "+2");
        let p = frame(&mut art, 1_000 + FADE_MS);
        assert!(!inked(&p, g.mini_rect(0, 2)), "stopped and gone");
        assert!(inked(&p, g.mini_rect(0, 1)), "still celebrating");
        // Later the finished one has faded too.
        let p = frame(&mut art, 1_000 + CELEBRATE_MS + FADE_MS);
        assert!(!inked(&p, g.mini_rect(0, 1)));
        // Just born: still inside Clawd, not yet in its place.
        c.minis = vec![agent("a", 10_000, None)];
        let g1 = Geometry::new(64, &[1], Labels::Never, false, false);
        let mut p = Pixmap::new(g1.size().0, g1.size().1).unwrap();
        art.paint(
            &mut p.as_mut(),
            1.0,
            &g1,
            std::slice::from_ref(&c),
            &[],
            None,
            Labels::Never,
            30,
            10_000,
        );
        let (mx, my, mw, mh) = g1.mini_rect(0, 0);
        assert!(
            !inked(&p, (mx, my + mh / 2, mw, mh / 2)),
            "starts from his middle"
        );
    }

    #[test]
    fn a_pictures_timing_is_worked_out_once() {
        let mut art = Art::new(&Pictures::default());
        // Building loops within the cap (its frames are cached); sleeping starts 4 s in, in its
        // loop of 18 s; the celebration's confetti never repeats within the cap: drawn live.
        let work = Role::Session(State::Working);
        let sleep = Role::Session(State::Idle);
        let done = Role::Session(State::Done);
        let (w, h) = (64, 64);
        assert!(matches!(
            art.moment(work, 0, w, h, 15, 1500),
            Some((_, Moment::Loop(..)))
        ));
        assert!(matches!(
            art.moment(sleep, 0, w, h, 10, 1500),
            Some((_, Moment::Loop(..)))
        ));
        assert!(matches!(
            art.moment(done, 0, w, h, 15, 1500),
            Some((_, Moment::Live(_)))
        ));
        // One entry per picture, kept as the picture reports it.
        assert_eq!(art.timing.len(), art.docs.len());
        for (d, t) in art.docs.iter().zip(&art.timing) {
            assert_eq!(*t, (d.steady(LOOP_CAP_MS), d.warmup_ms()));
        }
    }

    #[test]
    fn new_pictures_keep_their_own_timing() {
        let mut art = Art::new(&Pictures::default());
        let work = Role::Session(State::Working);
        art.moment(work, 0, 64, 64, 15, 0);
        let other = Pictures {
            working: Pictures::default().idle,
            ..Pictures::default()
        };
        art.set_pictures(&other);
        art.moment(work, 0, 64, 64, 15, 0);
        assert_eq!(art.timing.len(), art.docs.len());
        for (d, t) in art.docs.iter().zip(&art.timing) {
            assert_eq!(*t, (d.steady(LOOP_CAP_MS), d.warmup_ms()));
        }
    }

    /// A frame composed after `t` for one Clawd (nothing under or over him), and the same
    /// frame painted whole by an Art that has never seen the loop.
    fn composed_and_painted(
        art: &mut Art,
        comp: &mut Composer,
        state: State,
        size: u32,
        fps: u32,
        t: i64,
    ) -> (Option<Rect>, Vec<u8>, Vec<u8>) {
        let g = Geometry::new(size, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        let c = cell(state);
        let cells = std::slice::from_ref(&c);
        let d = art.compose(
            comp,
            (w, h),
            1.0,
            &g,
            cells,
            &[],
            None,
            Labels::Never,
            fps,
            t,
        );
        let mut p = Pixmap::new(w, h).unwrap();
        Art::new(&Pictures::default()).paint(
            &mut p.as_mut(),
            1.0,
            &g,
            cells,
            &[],
            None,
            Labels::Never,
            fps,
            t,
        );
        (d, comp.bytes().to_vec(), p.data().to_vec())
    }

    #[test]
    fn a_loop_played_by_its_changes_is_the_picture_drawn_whole() {
        let mut art = Art::new(&Pictures::default());
        let mut comp = Composer::default();
        // Building loops in a second (15 frames): three rounds, the first drawing each frame.
        let mut small = 0;
        let mut frames = 0;
        for i in 0..50 {
            let t = 1000 + i * 67;
            let (d, got, want) =
                composed_and_painted(&mut art, &mut comp, State::Working, 64, 15, t);
            assert_eq!(got, want, "frame {i}");
            if i > 20
                && let Some(d) = d
            {
                // Replayed: only what moved is told, not the whole square.
                frames += 1;
                if d.2 * d.3 < 81 * 64 {
                    small += 1;
                }
            }
        }
        assert!(frames > 20 && small == frames, "{small} of {frames}");
    }

    #[test]
    fn frames_that_come_late_or_twice_are_still_the_right_ones() {
        let mut art = Art::new(&Pictures::default());
        let mut comp = Composer::default();
        let mut t = 500;
        // Uneven steps: a frame skipped, one repeated, the loop's end passed (and the loop
        // seen more than once, so that it is played from what it kept).
        for step in [
            67, 67, 130, 5, 67, 400, 67, 67, 70, 1000, 66, 201, 67, 67, 67, 67, 134, 67,
        ]
        .iter()
        .cycle()
        .take(90)
        {
            t += step;
            let (_, got, want) =
                composed_and_painted(&mut art, &mut comp, State::Working, 64, 15, t);
            assert_eq!(got, want, "at {t}");
        }
    }

    #[test]
    fn a_long_loop_is_kept_by_its_changes_within_the_cache() {
        // Sleeping: 18 s at 10 frames a second, drawn twice over.
        let mut art = Art::new(&Pictures::default());
        let mut comp = Composer::default();
        let mut wrong = 0;
        for i in 0..400 {
            let t = i * 100 + 3;
            let (_, got, want) = composed_and_painted(&mut art, &mut comp, State::Idle, 48, 10, t);
            wrong += (got != want) as u32;
            assert!(art.cache_bytes <= CACHE_MAX, "{}", art.cache_bytes);
        }
        assert_eq!(wrong, 0);
        assert!(art.too_big.is_empty());
        // The second round came from what the first kept: no picture is drawn for it.
        let key = *art.cache.keys().next().expect("a loop");
        let lc = &art.cache[&key];
        assert!(lc.deltas.iter().filter(|d| d.is_some()).count() as u32 >= lc.frames - 1);
    }

    #[test]
    fn beside_a_big_frame_less_is_kept() {
        assert_eq!(cache_beside(200 << 10), CACHE_MAX);
        assert_eq!(cache_beside(1 << 20), 5 << 20);
        assert_eq!(cache_beside(2 << 20), 1 << 20);
        assert_eq!(cache_beside(5 << 20), 1 << 20);
        let mut art = Art::new(&Pictures::default());
        let (pic, _) = (art.moment(Role::Session(State::Working), 0, 200, 200, 15, 1500)).unwrap();
        for f in 0..20 {
            art.loop_pix((pic, 200, 200, 15), f);
        }
        assert!(art.cache_bytes > 0);
        art.cache_bytes = 2 << 20;
        art.beside(5 << 20);
        assert_eq!(
            (art.cache_bytes, art.cache.len(), art.cache_max),
            (0, 0, 1 << 20)
        );
        art.beside(0);
        assert_eq!(art.cache_max, CACHE_MAX);
    }

    #[test]
    fn a_loop_too_big_for_the_cache_is_drawn_live() {
        let mut art = Art::new(&Pictures::default());
        let work = Role::Session(State::Working);
        // One picture over half the cache: never kept.
        let (w, h) = (1200, 1000);
        let (pic, Moment::Loop(frame, fps)) = art.moment(work, 0, w, h, 15, 1500).unwrap() else {
            panic!("a loop");
        };
        assert!(art.loop_pix((pic, w, h, fps), frame).is_none());
        assert!(art.too_big.contains(&(pic, w, h, fps)));
        // Then it is a live picture from then on, and still draws.
        assert!(matches!(
            art.moment(work, 0, w, h, 15, 1500),
            Some((_, Moment::Live(_)))
        ));
        let mut drawn = false;
        art.sprite(work, 0, w, h, 15, 1500, |p| {
            drawn = p.data().iter().any(|b| *b != 0)
        });
        assert!(drawn);
        // And a loop whose changes outgrow the cache stops being kept, not the overlay.
        let mut art = Art::new(&Pictures::default());
        let (w, h) = (300, 240);
        let (pic, Moment::Loop(_, fps)) = art.moment(work, 0, w, h, 15, 1500).unwrap() else {
            panic!("a loop");
        };
        let key = (pic, w, h, fps);
        assert!(art.loop_pix(key, 0).is_some());
        // Another loop fills the cache: it makes way when this one grows.
        let other = (pic, 10, 10, fps);
        let held = CACHE_MAX - art.cache_bytes - 100;
        art.cache.insert(
            other,
            Loop {
                used: 0,
                frames: 1,
                bytes: held,
                seen: 0,
                content: None,
                at: None,
                pix: Pixmap::new(10, 10).unwrap(),
                deltas: vec![None],
            },
        );
        art.cache_bytes += held;
        // (Left the screen some frames ago: one still on screen keeps its room.)
        art.drawn = 5;
        assert!(art.loop_pix(key, 1).is_some());
        assert!(!art.cache.contains_key(&other) && !art.too_big.contains(&key));
        assert_eq!(
            art.cache_bytes,
            art.cache.values().map(|l| l.bytes).sum::<usize>()
        );
        // One that outgrows the cache by itself is no longer kept.
        art.cache_bytes = CACHE_MAX - 10;
        if let Some(l) = art.cache.get_mut(&key) {
            l.bytes = CACHE_MAX - 10;
        }
        assert!(art.loop_pix(key, 2).is_none());
        assert!(art.too_big.contains(&key) && !art.cache.contains_key(&key));
        assert!(art.cache_bytes <= CACHE_MAX);
    }

    #[test]
    fn a_picture_too_long_to_keep_is_drawn_as_two_layers_that_add_up() {
        // The beacon at the user's size: whole it does not fit, so its waves (2 s) and its body
        // (24 s) are kept apart, and drawn one over the other.
        let mut art = Art::new(&Pictures::default());
        let mut comp = Composer::default();
        let g = Geometry::new(136, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        let scale = 1.7;
        let (bw, bh) = (
            (w as f32 * scale).ceil() as u32,
            (h as f32 * scale).ceil() as u32,
        );
        let c = cell(State::Waiting);
        let cells = std::slice::from_ref(&c);
        let (mut layered, mut worst) = (0, 0);
        for i in 0..120 {
            let t = 2000 + i * 100;
            art.compose(
                &mut comp,
                (bw, bh),
                scale,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                15,
                t,
            );
            let mut p = Pixmap::new(bw, bh).unwrap();
            Art::new(&Pictures::default()).paint(
                &mut p.as_mut(),
                scale,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                15,
                t,
            );
            if matches!(
                art.moment(Role::Session(State::Waiting), 0, 291, 231, 15, t),
                Some((_, Moment::Parts(..)))
            ) {
                layered += 1;
                // (A ring's edge pixel may take another one of the sixteen coverage steps when
                // the time it is drawn for comes by another way, a lap earlier.)
                let off = comp
                    .bytes()
                    .iter()
                    .zip(p.data())
                    .filter(|(a, b)| a.abs_diff(**b) > 2)
                    .count();
                worst = worst.max(off);
                assert!(diff(comp.bytes(), p.data()) <= 24, "at {t}");
            }
        }
        assert!(layered > 80, "{layered}");
        assert!(worst <= 40, "{worst} bytes off by more than a rounding");
        assert!(art.cache_bytes + art.ahead_bytes <= CACHE_MAX);
        // Memory: the two layers, not the whole loop.
        assert!(art.cache_bytes < 4 << 20, "{}", art.cache_bytes);
    }

    #[test]
    fn a_loop_that_will_not_fit_is_given_up_early() {
        // The beacon's waves (24 s at 10 frames a second) need more than the cache: found out
        // within a dozen frames, not after the cache is full.
        let pictures = Pictures {
            waiting: "working-beacon".into(),
            ..Pictures::default()
        };
        let mut art = Art::new(&pictures);
        let mut comp = Composer::default();
        let g = Geometry::new(136, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        let c = cell(State::Waiting);
        let mut first_live = None;
        for i in 0..80 {
            art.compose(
                &mut comp,
                (w, h),
                1.7,
                &g,
                std::slice::from_ref(&c),
                &[],
                None,
                Labels::Never,
                15,
                2000 + i * 100,
            );
            if first_live.is_none() && !art.too_big.is_empty() {
                first_live = Some(i);
            }
        }
        let i = first_live.expect("given up");
        assert!(i <= 2 * SAMPLE_FRAMES as i64 + 2, "after {i} frames");
        assert!(art.cache_bytes <= CACHE_MAX);
    }

    #[test]
    fn pictures_drawn_live_come_in_batches_and_are_the_same_frames() {
        let mut art = Art::new(&Pictures::default());
        let mut comp = Composer::default();
        // The celebration never repeats within the cap: live, six frames drawn at once.
        for i in 0..40 {
            let t = 3000 + i * 67;
            let (_, got, want) = composed_and_painted(&mut art, &mut comp, State::Done, 64, 15, t);
            assert_eq!(got, want, "frame {i}");
        }
        assert!(!art.ahead.is_empty());
        assert!(art.cache_bytes + art.ahead_bytes <= CACHE_MAX);
        let window = art.ahead.values().next().unwrap();
        assert_eq!(window.pix.len(), AHEAD_FRAMES);
    }

    #[test]
    fn what_a_frame_changes_is_found_and_put_back_exactly() {
        let (w, h) = (7usize, 5usize);
        let a: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        // Nothing changed: nothing to put.
        let d = Delta::between(&a, &a, w);
        assert!(d.runs.is_empty() && d.rect == (0, 0, 0, 0) && d.bytes() == 0);
        // A pixel here, two there (one row on, another further), and a run across a row's end.
        let mut b = a.clone();
        for px in [8usize, 9, 10, 30, 33, 34] {
            b[px * 4] ^= 0xff;
        }
        let d = Delta::between(&a, &b, w);
        assert_eq!(d.rect, (1, 1, 6, 4));
        let mut p = Pixmap::new(w as u32, h as u32).unwrap();
        p.data_mut().copy_from_slice(&a);
        let r = d.put(&mut p, 0, 0).unwrap();
        assert_eq!(r, d.rect);
        assert_eq!(p.data(), &b[..]);
        // Pixels gone transparent are a run with no pixels of its own.
        let mut e = a.clone();
        e[16..28].fill(0);
        let d = Delta::between(&a, &e, w);
        assert_eq!(d.runs, vec![(4, 3 | CLEARED)]);
        assert!(d.data.is_empty());
        let mut p = Pixmap::new(w as u32, h as u32).unwrap();
        p.data_mut().copy_from_slice(&a);
        d.put(&mut p, 0, 0);
        assert_eq!(p.data(), &e[..]);
        // Far apart pixels are different runs; near ones are one.
        let mut c = a.clone();
        c[0] ^= 1;
        c[4 * 20] ^= 1;
        c[4 * 22] ^= 1;
        let d = Delta::between(&a, &c, w);
        assert_eq!(d.runs, vec![(0, 1), (20, 3)]);
        // Put into a bigger pixmap at an offset (and half off its edge): only what is there.
        let mut big = Pixmap::new(20, 20).unwrap();
        let d = Delta::between(&vec![0; w * h * 4], &a, w);
        let r = d.put(&mut big, 15, 17).unwrap();
        assert_eq!(r, (15, 17, 5, 3));
        let first = big.pixel(15, 17).unwrap();
        assert_eq!(
            [first.red(), first.green(), first.blue(), first.alpha()],
            [a[0], a[1], a[2], a[3]]
        );
        assert_eq!(big.pixel(14, 17).unwrap().alpha(), 0);
        // Wholly outside: nothing, and nothing breaks.
        assert_eq!(d.put(&mut big, 40, 40), None);
        assert_eq!(d.put(&mut big, -40, -40), None);
    }

    #[test]
    fn every_state_draws_and_loops_come_from_the_cache() {
        let mut art = Art::new(&Pictures::default());
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        for state in [State::Idle, State::Working, State::Waiting, State::Done] {
            let mut p = Pixmap::new(w, h).unwrap();
            art.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                &[cell(state)],
                &[],
                Some((0, Part::Clawd)),
                Labels::Never,
                30,
                400,
            );
            assert!(
                p.data().chunks(4).any(|px| px[3] > 0),
                "{state:?} drew nothing"
            );
        }
        // Building loops every second: the same moment a second later is a cached frame.
        let before = art.cache.len();
        let mut p = Pixmap::new(w, h).unwrap();
        art.paint(
            &mut p.as_mut(),
            1.0,
            &g,
            &[cell(State::Working)],
            &[],
            None,
            Labels::Never,
            30,
            1400,
        );
        assert_eq!(art.cache.len(), before);
    }

    /// The whole overlay with subagents at a few moments, as raw RGBA at scale 2:
    /// AT_FRAMES=/tmp/frames cargo test render_overlay -- --ignored
    #[test]
    #[ignore]
    fn render_overlay() {
        let dir = std::path::PathBuf::from(std::env::var("AT_FRAMES").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let mut art = Art::new(&Pictures::default());
        let working = |n: usize| {
            (0..n)
                .map(|i| agent(&format!("{i}"), 0, None))
                .collect::<Vec<_>>()
        };
        let mut celebrating = working(2);
        celebrating.push(agent("x", 0, Some((End::Finished, 1_500))));
        #[allow(clippy::type_complexity)]
        let moments: Vec<(&str, Vec<Agent>, Labels, Option<(usize, Part)>, bool, i64)> = vec![
            (
                "spawn",
                vec![agent("a", 0, None)],
                Labels::Never,
                None,
                false,
                180,
            ),
            ("two", working(2), Labels::Never, None, false, 2_000),
            ("celebrate", celebrating, Labels::Never, None, false, 2_000),
            ("more", working(6), Labels::Never, None, false, 3_000),
            (
                "hover-agent",
                working(2),
                Labels::Hover,
                Some((0, Part::Agent(1))),
                false,
                9_000,
            ),
            (
                "hover-clawd",
                working(3),
                Labels::Hover,
                Some((0, Part::Clawd)),
                false,
                9_000,
            ),
            ("bottom", working(2), Labels::Never, None, true, 2_000),
        ];
        for (name, minis, labels, hover, up, now) in moments {
            let mut c = cell(State::Working);
            c.count = 2;
            c.minis = minis;
            let g = Geometry::new(64, &[c.minis.len()], labels, true, up);
            let (w, h) = g.size();
            let mut p = Pixmap::new(w * 2, h * 2).unwrap();
            art.paint(
                &mut p.as_mut(),
                2.0,
                &g,
                std::slice::from_ref(&c),
                &[],
                hover,
                labels,
                30,
                now,
            );
            std::fs::write(
                dir.join(format!("{name}-{}x{}.rgba", w * 2, h * 2)),
                p.data(),
            )
            .unwrap();
        }
    }

    /// What it costs to find frames to keep, and to draw them:
    /// cargo test --release bench_reel -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_reel() {
        use super::super::reel::{Reel, Scene, room};
        let mut art = Art::new(&Pictures::default());
        for (state, minis, count) in [
            (State::Working, 0, 1),
            (State::Working, 0, 2),
            (State::Waiting, 0, 2),
            (State::Waiting, 0, 3),
            (State::Done, 0, 2),
            (State::Working, 2, 1),
            (State::Working, 2, 2),
        ] {
            let g = Geometry::new(116, &[minis], Labels::Never, true, false);
            let size = {
                let (w, h) = g.size();
                (
                    (w as f32 * 1.7).round() as u32,
                    (h as f32 * 1.7).round() as u32,
                )
            };
            let mut c = cell(state);
            c.count = count;
            c.minis = (0..minis)
                .map(|i| agent(&format!("{i}"), 0, None))
                .collect();
            let cells = [c];
            let t = std::time::Instant::now();
            let beat = art.beat(1.7, &g, &cells, 15, room(size), 60_000).unwrap();
            let found = t.elapsed();
            let sc = Scene {
                scale: 1.7,
                geo: &g,
                cells: &cells,
                labels: Labels::Never,
                fps: 15,
            };
            let mut sheet = vec![0u8; (size.0 * size.1 * 4) as usize * beat.frames];
            let one = (size.0 * size.1 * 4) as usize;
            let t = std::time::Instant::now();
            Reel::draw(1, beat, size, &mut art, &sc, &mut |k, b| {
                sheet[k * one..][..one].copy_from_slice(b)
            });
            println!(
                "{state:?} +{minis} {size:?}: found in {found:?}, {} frames of {} ms drawn in {:?}, loops {} KB",
                beat.frames,
                beat.step,
                t.elapsed(),
                art.cache_bytes / 1024
            );
        }
    }

    /// How long a frame takes to paint, per state:
    /// cargo test --release bench_paint -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_paint() {
        let mut art = Art::new(&Pictures::default());
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        let mut p = Pixmap::new(w, h).unwrap();
        for state in [State::Working, State::Waiting, State::Idle, State::Done] {
            // Warm the cache with one full loop first.
            for i in 0..60 {
                art.paint(
                    &mut p.as_mut(),
                    1.0,
                    &g,
                    &[cell(state)],
                    &[],
                    None,
                    Labels::Never,
                    30,
                    i * 33,
                );
            }
            let t = std::time::Instant::now();
            let n = 600;
            for i in 0..n {
                p.fill(tiny_skia::Color::TRANSPARENT);
                art.paint(
                    &mut p.as_mut(),
                    1.0,
                    &g,
                    &[cell(state)],
                    &[],
                    None,
                    Labels::Never,
                    30,
                    2000 + i * 33,
                );
            }
            let per = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            println!("{state:?}: {per:.1} µs per frame");
        }
        // Building with three agents building below him.
        let mut c = cell(State::Working);
        c.minis = (0..3).map(|i| agent(&i.to_string(), 0, None)).collect();
        let g = Geometry::new(64, &[3], Labels::Never, false, false);
        let (w, h) = g.size();
        let mut p = Pixmap::new(w, h).unwrap();
        let cells = std::slice::from_ref(&c);
        for i in 0..60 {
            art.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                30,
                1000 + i * 33,
            );
        }
        let t = std::time::Instant::now();
        let n = 600;
        for i in 0..n {
            p.fill(tiny_skia::Color::TRANSPARENT);
            art.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                30,
                3000 + i * 33,
            );
        }
        let per = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        println!("Working + 3 agents: {per:.1} µs per frame");
    }

    #[test]
    fn composing_stays_right_through_changes_of_size_scale_state_and_time() {
        for seed0 in [12345u64, 7] {
            let mut art = Art::new(&Pictures::default());
            let mut comp = Composer::default();
            let mut seed = seed0;
            let mut rnd = move |n: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % n
            };
            let states = [
                State::Working,
                State::Idle,
                State::Waiting,
                State::Done,
                State::Limit,
            ];
            let (mut size, mut scale, mut state, mut fps, mut t) =
                (64u32, 1.0f32, State::Working, 15u32, 1000i64);
            for i in 0..400 {
                if rnd(25) == 0 {
                    size = [48, 64, 136][rnd(3) as usize];
                }
                if rnd(25) == 0 {
                    scale = [1.0, 1.7, 2.0][rnd(3) as usize];
                }
                if rnd(25) == 0 {
                    state = states[rnd(5) as usize];
                }
                if rnd(40) == 0 {
                    fps = [10, 15, 25][rnd(3) as usize];
                }
                t += [67, 67, 67, 100, 5, 0, 1000, 25_000, 400][rnd(9) as usize];
                let g = Geometry::new(size, &[0], Labels::Never, false, false);
                let (w, h) = g.size();
                let (bw, bh) = (
                    (w as f32 * scale).ceil() as u32,
                    (h as f32 * scale).ceil() as u32,
                );
                let c = cell(state);
                let cells = std::slice::from_ref(&c);
                art.compose(
                    &mut comp,
                    (bw, bh),
                    scale,
                    &g,
                    cells,
                    &[],
                    None,
                    Labels::Never,
                    fps,
                    t,
                );
                let mut p = Pixmap::new(bw, bh).unwrap();
                Art::new(&Pictures::default()).paint(
                    &mut p.as_mut(),
                    scale,
                    &g,
                    cells,
                    &[],
                    None,
                    Labels::Never,
                    fps,
                    t,
                );
                assert_eq!(comp.bytes().len(), p.data().len());
                let d = diff(comp.bytes(), p.data());
                assert!(
                    d <= 24,
                    "step {i}: {state:?} size {size} scale {scale} fps {fps} t {t}: diff {d}"
                );
                assert!(art.cache_bytes <= CACHE_MAX, "{}", art.cache_bytes);
                // (A live picture's one frame may sit beside a full cache.)
                assert!(art.cache_bytes + art.ahead_bytes <= CACHE_MAX + (bw * bh * 4) as usize);
            }
        }
    }

    /// The user's own pictures, several Clawds (one list row each), subagents, and states that
    /// begin at their own time: each frame composed from the one before is the frame painted whole.
    #[test]
    fn composing_stays_right_for_many_cells_with_states_that_begin_when_they_change() {
        let pics = Pictures {
            limit: "429".into(),
            agent: "working-typing".into(),
            waiting: "working-beacon".into(),
            ..Pictures::default()
        };
        for seed0 in [1u64] {
            let mut art = Art::new(&pics);
            let mut comp = Composer::default();
            let mut seed = seed0;
            let mut rnd = move |n: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % n
            };
            let states = [
                State::Working,
                State::Idle,
                State::Waiting,
                State::Done,
                State::Limit,
            ];
            let mut t = 1000i64;
            let mut cells = vec![cell(State::Working), cell(State::Done)];
            cells[1].pid = 2;
            let (mut scale, mut list) = (1.7f32, false);
            for i in 0..150 {
                t += [67, 67, 67, 100, 5, 1000, 400][rnd(7) as usize];
                for c in cells.iter_mut() {
                    if rnd(18) == 0 {
                        c.state = states[rnd(5) as usize];
                        c.since = t;
                    }
                    if c.pid == 2 && rnd(30) == 0 {
                        let n = c.minis.len();
                        if n < 3 && rnd(2) == 0 {
                            c.minis.push(agent(&format!("a{i}"), t, None));
                        } else if let Some(a) = c.minis.iter_mut().find(|a| a.end.is_none()) {
                            a.end = Some((End::Finished, t));
                        }
                    }
                    c.minis.retain(|a| a.gone_at().is_none_or(|g| g > t));
                }
                if rnd(40) == 0 {
                    scale = [1.0, 1.7][rnd(2) as usize];
                }
                if rnd(20) == 0 {
                    list = !list;
                }
                let minis: Vec<usize> = cells.iter().map(|c| c.minis.len()).collect();
                let mut g = Geometry::new(64, &minis, Labels::Never, true, false);
                let rows: Vec<Cell> = if list { cells.clone() } else { vec![] };
                if list {
                    g = g.with_list(rows.len(), (rows.len(), 2), 0);
                }
                let (w, h) = g.size();
                let (bw, bh) = (
                    (w as f32 * scale).ceil() as u32,
                    (h as f32 * scale).ceil() as u32,
                );
                art.compose(
                    &mut comp,
                    (bw, bh),
                    scale,
                    &g,
                    &cells,
                    &rows,
                    None,
                    Labels::Never,
                    15,
                    t,
                );
                let mut p = Pixmap::new(bw, bh).unwrap();
                Art::new(&pics).paint(
                    &mut p.as_mut(),
                    scale,
                    &g,
                    &cells,
                    &rows,
                    None,
                    Labels::Never,
                    15,
                    t,
                );
                let d = diff(comp.bytes(), p.data());
                assert!(d <= 24, "seed {seed0} step {i} t {t}: diff {d}");
            }
        }
    }

    #[test]
    fn a_change_put_anywhere_touches_only_its_place_inside_the_target() {
        let mut seed = 99u64;
        let mut rnd = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..400 {
            let (w, h) = (1 + rnd(9) as usize, 1 + rnd(9) as usize);
            let a: Vec<u8> = (0..w * h * 4).map(|_| rnd(3) as u8 * 80).collect();
            let b: Vec<u8> = (0..w * h * 4).map(|_| rnd(3) as u8 * 80).collect();
            let d = Delta::between(&a, &b, w);
            let (dw, dh) = (1 + rnd(14) as u32, 1 + rnd(14) as u32);
            let (x, y) = (rnd(24) as i32 - 12, rnd(24) as i32 - 12);
            let mut p = Pixmap::new(dw, dh).unwrap();
            let before: Vec<u8> = (0..dw * dh * 4).map(|_| rnd(251) as u8).collect();
            let mut before = before;
            // Where the picture lies, the target holds the picture the change starts from.
            for py in 0..h as i32 {
                for px in 0..w as i32 {
                    let (cx, cy) = (x + px, y + py);
                    if cx >= 0 && cy >= 0 && cx < dw as i32 && cy < dh as i32 {
                        let (s, o) = (
                            (py as usize * w + px as usize) * 4,
                            (cy as usize * dw as usize + cx as usize) * 4,
                        );
                        before[o..o + 4].copy_from_slice(&a[s..s + 4]);
                    }
                }
            }
            p.data_mut().copy_from_slice(&before);
            let r = d.put(&mut p, x, y);
            // What the same change makes of every pixel the picture's place covers.
            let mut want = before.clone();
            for py in 0..h as i32 {
                for px in 0..w as i32 {
                    let (cx, cy) = (x + px, y + py);
                    if cx < 0 || cy < 0 || cx >= dw as i32 || cy >= dh as i32 {
                        continue;
                    }
                    let (s, o) = (
                        (py as usize * w + px as usize) * 4,
                        (cy as usize * dw as usize + cx as usize) * 4,
                    );
                    if a[s..s + 4] != b[s..s + 4] {
                        want[o..o + 4].copy_from_slice(&b[s..s + 4]);
                    }
                }
            }
            assert_eq!(p.data(), &want[..]);
            if let Some((rx, ry, rw, rh)) = r {
                assert!(rx >= 0 && ry >= 0 && rx + rw <= dw as i32 && ry + rh <= dh as i32);
            }
            for (i, (u, v)) in before.iter().zip(p.data()).enumerate() {
                if u != v {
                    let (px, py) = ((i / 4) as i32 % dw as i32, (i / 4) as i32 / dw as i32);
                    let (rx, ry, rw, rh) = r.expect("changed but not told");
                    assert!(px >= rx && px < rx + rw && py >= ry && py < ry + rh);
                }
            }
        }
    }

    #[test]
    fn a_new_set_of_pictures_is_shown_at_once() {
        let g = Geometry::new(64, &[0], Labels::Never, false, false);
        let (w, h) = g.size();
        let c = cell(State::Working);
        let cells = std::slice::from_ref(&c);
        // A picture that stands still, for the very moment the old one shows its first frame
        // (the frame number is the same, so is the picture's number in the list).
        let other = Pictures {
            working: "static-base".into(),
            ..Pictures::default()
        };
        for i in 0..16 {
            let mut art = Art::new(&Pictures::default());
            let mut comp = Composer::default();
            let t = 3000 + i * 67;
            for k in -10..=0 {
                art.compose(
                    &mut comp,
                    (w, h),
                    1.0,
                    &g,
                    cells,
                    &[],
                    None,
                    Labels::Never,
                    15,
                    t + k * 67,
                );
            }
            art.set_pictures(&other);
            art.compose(
                &mut comp,
                (w, h),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                15,
                t,
            );
            let mut p = Pixmap::new(w, h).unwrap();
            Art::new(&other).paint(
                &mut p.as_mut(),
                1.0,
                &g,
                cells,
                &[],
                None,
                Labels::Never,
                15,
                t,
            );
            assert!(diff(comp.bytes(), p.data()) <= 2, "at {i}");
        }
    }

    #[test]
    fn a_new_set_of_pictures_is_shown_in_every_clawd_of_the_stack() {
        let g = Geometry::new(64, &[0, 0], Labels::Never, false, false);
        let (w, h) = g.size();
        let cells = [cell(State::Working), cell(State::Working)];
        let other = Pictures {
            working: "static-base".into(),
            ..Pictures::default()
        };
        for i in 0..16 {
            let mut art = Art::new(&Pictures::default());
            let mut comp = Composer::default();
            let t = 3000 + i * 67;
            let mut run = |art: &mut Art, t: i64| {
                art.compose(
                    &mut comp,
                    (w, h),
                    1.0,
                    &g,
                    &cells,
                    &[],
                    None,
                    Labels::Never,
                    15,
                    t,
                );
            };
            for k in -10..=0 {
                run(&mut art, t + k * 67);
            }
            art.set_pictures(&other);
            run(&mut art, t);
            let mut p = Pixmap::new(w, h).unwrap();
            Art::new(&other).paint(
                &mut p.as_mut(),
                1.0,
                &g,
                &cells,
                &[],
                None,
                Labels::Never,
                15,
                t,
            );
            assert!(diff(comp.bytes(), p.data()) <= 2, "at {i}");
        }
    }

    #[test]
    fn a_change_holds_no_more_memory_than_it_is_counted_for() {
        let (w, h) = (64usize, 64usize);
        let a = vec![0u8; w * h * 4];
        let mut b = a.clone();
        for (i, px) in b.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if i % 3 != 0 {
                *px = [1, 2, 3, 255];
            }
        }
        let d = Delta::between(&a, &b, w);
        assert!(d.data.len() > 1000);
        assert_eq!(d.data.capacity(), d.data.len());
        assert_eq!(d.runs.capacity(), d.runs.len());
    }
}
