//! One frame of the overlay: each session's Clawd with the subagents it sent out below him, the
//! count badge, and on hover a label and the × that hides the overlay.

use super::agents::{Agent, CELEBRATE_MS, End, FADE_MS};
use super::anim::{Area, Doc, Scratch};
use super::font::Font;
use super::pets::{Mood, Pet};
use super::sessions::{Need, State};
use crate::config::Pictures;
use std::collections::HashMap;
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
pub const LIST_MAX: usize = 8;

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
    /// The moment (ms into the picture) of a picture drawn live.
    Live(f64),
}

/// The frame on screen, kept so that the next one redraws only the pictures that moved: what
/// lies under them (the list's panel) and over them (badges, labels, the list's words) is drawn
/// once, and again only when it changes.
#[derive(Default)]
pub struct Composer {
    back: Option<Pixmap>,
    under: Option<Pixmap>,
    over: Option<Pixmap>,
    key: u64,
    /// The pictures drawn: where, and which of their frames.
    slots: Vec<(Rect, u64)>,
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
fn list_head(rows: &[Cell]) -> String {
    let want = rows
        .iter()
        .filter(|c| matches!(c.state, State::Waiting | State::Done))
        .count();
    match want {
        0 => format!("{} open", rows.len()),
        n => format!("{} open · {n} want you", rows.len()),
    }
}

fn agents_at_work(c: &Cell) -> usize {
    c.minis.iter().filter(|a| a.end.is_none()).count()
}

/// Whether a cell shows its label (the list of sessions takes its place).
fn shows_label(geo: &Geometry, labels: Labels, part: Option<Part>) -> bool {
    geo.list == 0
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

/// Copies `r` of `src` into `dst` (the same size).
fn copy_rect(dst: &mut Pixmap, src: &Pixmap, r: Rect) {
    let stride = dst.width() as usize * 4;
    let (x, y, w, h) = (r.0 as usize, r.1 as usize, r.2 as usize, r.3 as usize);
    let (s, d) = (src.data(), dst.data_mut());
    for row in y..y + h {
        let at = row * stride + x * 4;
        d[at..at + w * 4].copy_from_slice(&s[at..at + w * 4]);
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

/// Puts `r` of `src` over `dst` (premultiplied, the same size).
fn blend_rect(dst: &mut Pixmap, src: &Pixmap, r: Rect) {
    let stride = dst.width() as usize * 4;
    let (x, y, w, h) = (r.0 as usize, r.1 as usize, r.2 as usize, r.3 as usize);
    let (s, d) = (src.data(), dst.data_mut());
    for row in y..y + h {
        let at = row * stride + x * 4;
        for (dp, sp) in d[at..at + w * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(s[at..at + w * 4].as_chunks::<4>().0)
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
    /// Its turn stopped on an error (Codex).
    pub failed: bool,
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
        }
    }

    /// With the list of sessions (`rows` of them, at most LIST_MAX) in the label area.
    pub fn with_list(mut self, rows: usize) -> Geometry {
        self.list = rows.min(LIST_MAX);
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
        parts.push("Codex".into());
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
        format!("{s}s")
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
    /// Per picture: its loop's length when it fits LOOP_CAP_MS, and its warm-up. Worked out once
    /// (walking the picture's nodes for them every frame cost more than drawing it).
    timing: Vec<(Option<u64>, u64)>,
    index: HashMap<String, usize>,
    pictures: Pictures,
    /// (picture, width, height, frame) -> pixels, for pictures that loop within a second or two.
    cache: HashMap<(usize, u32, u32, u32, u32), Pixmap>,
    cache_bytes: usize,
    scratch: Scratch,
    sprite: Option<Pixmap>,
    font: Option<Option<Font>>,
    /// The Codex pet to play (its folder name; empty: none), as loaded, and the load that
    /// failed (not tried again until something changes).
    pet_name: String,
    pet: Option<Pet>,
    pet_failed: Option<(String, Vec<u32>)>,
}

const CACHE_MAX: usize = 4 << 20;

/// Pictures whose animations all repeat within this many ms have their frames cached.
const LOOP_CAP_MS: u64 = 2000;

impl Art {
    pub fn new(pictures: &Pictures) -> Art {
        Art {
            docs: vec![],
            timing: vec![],
            index: HashMap::new(),
            pictures: pictures.clone(),
            cache: HashMap::new(),
            cache_bytes: 0,
            scratch: Scratch::default(),
            sprite: None,
            font: None,
            pet_name: String::new(),
            pet: None,
            pet_failed: None,
        }
    }

    /// Plays this Codex pet from now on (empty: Clawd with Codex's mark).
    pub fn set_pet(&mut self, name: &str) {
        if name != self.pet_name {
            self.pet_name = name.to_string();
            self.pet = None;
            self.pet_failed = None;
        }
    }

    /// Whether the pet can play at these heights: loaded (once) when first needed.
    fn ready_pet(&mut self, heights: &[u32]) -> bool {
        if self.pet_name.is_empty() {
            return false;
        }
        if self
            .pet
            .as_ref()
            .is_some_and(|p| heights.iter().all(|h| p.has(*h)))
        {
            return true;
        }
        let key = (self.pet_name.clone(), heights.to_vec());
        if self.pet_failed.as_ref() == Some(&key) {
            return false;
        }
        match Pet::load(&self.pet_name, heights) {
            Ok(p) => {
                self.pet = Some(p);
                true
            }
            Err(e) => {
                tracing::warn!("codex pet {}: {e:#}", self.pet_name);
                self.pet = None;
                self.pet_failed = Some(key);
                false
            }
        }
    }

    /// The heights pets are shown at (Clawd's, the list's), when a Codex session is on screen.
    fn pet_ok(&mut self, scale: f32, geo: &Geometry, cells: &[Cell], rows: &[Cell]) -> bool {
        let shown = cells.iter().take(geo.n()).any(|c| c.codex)
            || rows.iter().take(geo.list).any(|c| c.codex);
        if !shown {
            return false;
        }
        let main = (geo.cell.1 as f32 * scale).round() as u32;
        let small = ((LIST_ROW as f32 - 4.0) * scale).round() as u32;
        self.ready_pet(&[main, small])
    }

    /// Plays these pictures from now on.
    pub fn set_pictures(&mut self, p: &Pictures) {
        if *p != self.pictures {
            self.pictures = p.clone();
            self.docs.clear();
            self.timing.clear();
            self.index.clear();
            self.cache.clear();
            self.cache_bytes = 0;
        }
    }

    /// The picture a role plays, parsed the first time (the usual one if it can't be).
    fn doc(&mut self, role: Role) -> Option<usize> {
        let want = role.picture(&self.pictures).to_string();
        let usual = role.picture(&Pictures::default()).to_string();
        for name in [want, usual] {
            if let Some(i) = self.index.get(&name) {
                return Some(*i);
            }
            if let Some(d) = super::pictures::svg(&name).and_then(|s| Doc::parse(&s).ok()) {
                self.timing.push((d.period_ms(LOOP_CAP_MS), d.warmup_ms()));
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
        let pet = self.pet_ok(scale, geo, cells, rows);
        self.paint_under(pm, scale, geo, hover);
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
        let pet = self.pet_ok(scale, geo, cells, rows);
        let jobs = self.jobs(scale, geo, cells, rows, pet, now);
        let ids: Vec<u64> = jobs.iter().map(|j| self.frame_id(j, fps, now)).collect();
        let key = self.static_key((bw, bh), scale, geo, cells, rows, hover, labels, pet, now);
        let whole = comp
            .back
            .as_ref()
            .is_none_or(|b| (b.width(), b.height()) != (bw, bh))
            || comp.key != key
            || jobs.iter().any(Job::passing)
            || comp.slots.len() != jobs.len()
            || comp.slots.iter().zip(&jobs).any(|(s, j)| s.0 != j.rect);
        if whole {
            let mut back = match comp.back.take() {
                Some(mut b) if (b.width(), b.height()) == (bw, bh) => {
                    b.fill(tiny_skia::Color::TRANSPARENT);
                    b
                }
                _ => Pixmap::new(bw, bh)?,
            };
            comp.under = None;
            comp.over = None;
            if geo.list > 0 {
                let mut u = Pixmap::new(bw, bh)?;
                self.paint_under(&mut u.as_mut(), scale, geo, hover);
                back.data_mut().copy_from_slice(u.data());
                comp.under = Some(u);
            }
            for j in &jobs {
                self.draw_job(&mut back.as_mut(), j, fps, now, false);
            }
            let mut o = Pixmap::new(bw, bh)?;
            if self.paint_over(
                &mut o.as_mut(),
                scale,
                geo,
                cells,
                rows,
                hover,
                labels,
                pet,
                now,
            ) {
                blend_rect(&mut back, &o, (0, 0, bw as i32, bh as i32));
                comp.over = Some(o);
            }
            comp.back = Some(back);
            comp.key = key;
            comp.slots = jobs.iter().zip(ids).map(|(j, id)| (j.rect, id)).collect();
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
            match &comp.under {
                Some(u) => copy_rect(back, u, r),
                None => clear_rect(back, r),
            }
            // Nothing under him: his frame's pixels go in as they are.
            self.draw_job(&mut back.as_mut(), j, fps, now, comp.under.is_none());
            if let Some(o) = &comp.over {
                blend_rect(back, o, r);
            }
            dirty = Some(dirty.map_or(r, |d| union(d, r)));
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
        pet: bool,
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
                let pet = (pet && c.codex).then(|| mood_of(c.state, c.failed));
                v.push(Job {
                    rect: if pet.is_some() { pet_rect(rect) } else { rect },
                    role: Role::Session(c.state),
                    since: c.since,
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
            let pet = (pet && c.codex).then(|| mood_of(c.state, c.failed));
            v.push(Job {
                rect: if pet.is_some() { pet_rect(rect) } else { rect },
                role: Role::Session(c.state),
                since: c.since,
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
    fn draw_job(&mut self, pm: &mut PixmapMut, j: &Job, fps: u32, now: i64, copy: bool) {
        let (x, y, w, h) = j.rect;
        if w <= 0 || h <= 0 {
            return;
        }
        let paint = PixmapPaint {
            opacity: j.alpha,
            quality: FilterQuality::Nearest,
            ..Default::default()
        };
        if let Some(mood) = j.pet {
            let k = mood.frame_at(now - j.since);
            if let Some(sp) = self.pet.as_ref().and_then(|p| p.frame(mood, k, h as u32)) {
                if copy {
                    copy_pixmap(pm, sp, x, y);
                } else {
                    pm.draw_pixmap(x, y, sp.as_ref(), &paint, Transform::identity(), None);
                }
            }
            return;
        }
        self.sprite(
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
    }

    /// Which frame a picture shows now (equal ids: the same pixels).
    fn frame_id(&mut self, j: &Job, fps: u32, now: i64) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let (w, ht) = (j.rect.2.max(0) as u32, j.rect.3.max(0) as u32);
        if let Some(mood) = j.pet {
            (3u8, mood, mood.frame_at(now - j.since), w, ht).hash(&mut h);
            return h.finish();
        }
        match self.moment(j.role, j.since, w, ht, fps, now) {
            Some((pic, Moment::Loop(frame, f))) => (pic, 0u8, frame, f).hash(&mut h),
            Some((pic, Moment::Live(t))) => (pic, 1u8, t.to_bits()).hash(&mut h),
            None => 2u8.hash(&mut h),
        }
        (w, ht, j.alpha.to_bits()).hash(&mut h);
        h.finish()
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
        pet: bool,
        now: i64,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (size, scale.to_bits(), geo, hover, labels, pet).hash(&mut h);
        if geo.list > 0 {
            list_head(rows).hash(&mut h);
            for c in rows.iter().take(geo.list) {
                (
                    &c.project,
                    what(c, now),
                    c.state,
                    agents_at_work(c),
                    c.codex,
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
            if labels != Labels::Never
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

    /// What lies under the pictures: the list's panel and the row under the pointer.
    fn paint_under(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        hover: Option<(usize, Part)>,
    ) {
        let Some((bx, bw)) = list_box(geo) else {
            return;
        };
        let Some((_, ly, _, lh)) = geo.list_rect() else {
            return;
        };
        let s = |v: f32| v * scale;
        pill(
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
        if let Some((_, Part::Row(k))) = hover
            && k < geo.list
        {
            let (_, ry, _, rh) = geo.row_rect(k);
            pill(
                pm,
                s(bx + 4.0),
                s(ry as f32 + 1.0),
                s(bw - 8.0),
                s(rh as f32 - 2.0),
                s(8.0),
                [32, 32, 32, 255],
                [32, 32, 32, 255],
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
        pet: bool,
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
            if c.codex && !pet {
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
            if labels != Labels::Never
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
            f.draw(
                pm,
                &text,
                cx - tw / 2.0,
                cy + asc * 0.36,
                px,
                [236, 236, 236, 255],
            );
        }
    }

    /// The frame of a role's picture at `now`: a frame of its loop (kept once drawn) when the
    /// whole loop fits in half the cache, else the moment, quantised to the frame rate.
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
        let (period, warmup) = *self.timing.get(pic)?;
        let t = (now - since).max(0) as f64 + warmup as f64;
        let fps = Art::fps(role.pace(), fps).max(1);
        if let Some(period) = period {
            let frames = (period * fps as u64 / 1000).max(1);
            if frames as usize * (w as usize * h as usize * 4) <= CACHE_MAX / 2 {
                let frame = ((t as u64 % period) * fps as u64 / 1000) as u32 % frames as u32;
                return Some((pic, Moment::Loop(frame, fps)));
            }
        }
        // Live: quantised to the frame rate so equal moments look equal.
        let step = 1000.0 / fps as f64;
        Some((pic, Moment::Live((t / step).floor() * step)))
    }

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
    ) {
        let Some((pic, moment)) = self.moment(role, since, w, h, fps, now) else {
            return;
        };
        let doc = &self.docs[pic];
        match moment {
            Moment::Loop(frame, fps) => {
                let key = (pic, w, h, frame, fps);
                if let Some(p) = self.cache.get(&key) {
                    use_it(p);
                    return;
                }
                let Some(mut p) = Pixmap::new(w, h) else {
                    return;
                };
                let ft = doc.warmup_ms() as f64 + frame as f64 * 1000.0 / fps as f64;
                doc.draw(ft, &mut p.as_mut(), AREA, 1.0, true, &mut self.scratch);
                use_it(&p);
                if self.cache_bytes + p.data().len() > CACHE_MAX {
                    self.cache.clear();
                    self.cache_bytes = 0;
                }
                self.cache_bytes += p.data().len();
                self.cache.insert(key, p);
            }
            Moment::Live(t) => {
                let sprite = match &mut self.sprite {
                    Some(p) if p.width() == w && p.height() == h => {
                        p.fill(tiny_skia::Color::TRANSPARENT);
                        p
                    }
                    slot => match Pixmap::new(w, h) {
                        Some(p) => slot.insert(p),
                        None => return,
                    },
                };
                doc.draw(t, &mut sprite.as_mut(), AREA, 1.0, true, &mut self.scratch);
                use_it(sprite);
            }
        }
    }

    /// Frees cached frames (the overlay hid, or its size changed).
    pub fn trim(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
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
        let head = list_head(rows);
        let px = s(11.5);
        if let Some(f) = self.font() {
            let y = s(ly as f32 + LIST_PAD as f32 + 17.0);
            f.draw(pm, &head, s(bx + 12.0), y, px, [150, 150, 150, 255]);
        }
        for (k, c) in rows.iter().take(geo.list).enumerate() {
            let (_, ry, _, rh) = geo.row_rect(k);
            let sh = rh as f32 - 4.0;
            let sw = sh * AREA.w / AREA.h;
            let tx = bx + 8.0 + sw + 8.0;
            let max = s(bx + bw - 10.0 - tx);
            let base = s(ry as f32 + rh as f32 / 2.0 + 4.5);
            let px = s(12.5);
            let agents = agents_at_work(c);
            let mut doing = if c.codex {
                format!("Codex · {}", what(c, now))
            } else {
                what(c, now)
            };
            if agents > 0 {
                doing += &format!(" · {agents} agent{}", if agents == 1 { "" } else { "s" });
            }
            let Some(f) = self.font() else { continue };
            let name = if c.project.is_empty() {
                "Claude".to_string()
            } else {
                c.project.clone()
            };
            let name = f.fit(&name, px, max * 0.55);
            let nw = f.width(&name, px);
            f.draw(pm, &name, s(tx), base, px, [236, 236, 236, 255]);
            let rest = f.fit(&format!("  {doing}"), px, (max - nw).max(0.0));
            let warm = matches!(c.state, State::Waiting | State::Done);
            let tone = if warm {
                [232, 160, 130, 255]
            } else {
                [150, 150, 150, 255]
            };
            f.draw(pm, &rest, s(tx) + nw, base, px, tone);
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
            f.draw(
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
            f.draw(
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
        f.draw(
            pm,
            &text,
            bx + pad,
            cy + asc * 0.36,
            px,
            [232, 232, 232, 255],
        );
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
mod tests {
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

    fn cell(state: State) -> Cell {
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
            failed: false,
        }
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
        let g = Geometry::new(64, &[0], Labels::Hover, false, false).with_list(rows.len());
        let (w, h) = g.size();
        let cells = std::slice::from_ref(&top);
        let hover = Some((0, Part::Row(1)));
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
        let g = Geometry::new(64, &[0], Labels::Never, true, false).with_list(3);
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
        let g = Geometry::new(64, &[0], Labels::Never, false, true).with_list(5);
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
            assert_eq!(place(&plain), place(&plain.clone().with_list(6)));
        }
        assert_eq!(
            Geometry::new(64, &[0], Labels::Never, false, false)
                .with_list(20)
                .list,
            LIST_MAX
        );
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
            let g = Geometry::new(64, &[0], Labels::Hover, left, false).with_list(rows.len());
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
        assert_eq!(agent_label(&a, 13_000), "Task a · working 12s");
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
        // Building loops within the cap (its frames are cached); sleeping takes 18 s to repeat,
        // so it is drawn live.
        let work = Role::Session(State::Working);
        let sleep = Role::Session(State::Idle);
        let (w, h) = (64, 64);
        assert!(matches!(
            art.moment(work, 0, w, h, 15, 1500),
            Some((_, Moment::Loop(..)))
        ));
        assert!(matches!(
            art.moment(sleep, 0, w, h, 10, 1500),
            Some((_, Moment::Live(_)))
        ));
        // One entry per picture, kept as the picture reports it.
        assert_eq!(art.timing.len(), art.docs.len());
        for (d, t) in art.docs.iter().zip(&art.timing) {
            assert_eq!(*t, (d.period_ms(LOOP_CAP_MS), d.warmup_ms()));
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
            assert_eq!(*t, (d.period_ms(LOOP_CAP_MS), d.warmup_ms()));
        }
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
}
