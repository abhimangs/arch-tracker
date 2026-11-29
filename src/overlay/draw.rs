//! One frame of the overlay: each session's Clawd with the subagents it sent out below him, the
//! count badge, and on hover a label and the × that hides the overlay.

use super::agents::{Agent, CELEBRATE_MS, End, FADE_MS};
use super::anim::{Area, Doc, Scratch};
use super::font::Font;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Labels {
    Hover,
    Always,
    Never,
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
}

/// What is under the pointer in a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq)]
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
    index: HashMap<String, usize>,
    pictures: Pictures,
    /// (picture, width, height, frame) -> pixels, for pictures that loop within a second or two.
    cache: HashMap<(usize, u32, u32, u32), Pixmap>,
    cache_bytes: usize,
    scratch: Scratch,
    sprite: Option<Pixmap>,
    font: Option<Option<Font>>,
}

const CACHE_MAX: usize = 4 << 20;

impl Art {
    pub fn new(pictures: &Pictures) -> Art {
        Art {
            docs: vec![],
            index: HashMap::new(),
            pictures: pictures.clone(),
            cache: HashMap::new(),
            cache_bytes: 0,
            scratch: Scratch::default(),
            sprite: None,
            font: None,
        }
    }

    /// Plays these pictures from now on.
    pub fn set_pictures(&mut self, p: &Pictures) {
        if *p != self.pictures {
            self.pictures = p.clone();
            self.docs.clear();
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
    /// beacon gently (two thirds); building and celebrating get the full rate.
    pub fn fps(state: State, fps: u32) -> u32 {
        let fps = fps.clamp(5, 60);
        match state {
            State::Idle | State::Limit => (fps / 3).max(5),
            State::Waiting => (fps * 2 / 3).max(5),
            _ => fps,
        }
    }

    /// Draws a whole frame.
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
        if geo.list > 0 {
            let lit = match hover {
                Some((_, Part::Row(k))) => Some(k),
                _ => None,
            };
            self.list(pm, scale, geo, rows, lit, fps, now);
        }
        for (i, c) in cells.iter().enumerate().take(geo.n()) {
            let (x, y, w, h) = geo.cell_rect(i);
            let (pw, ph) = (
                ((w as f32) * scale).round() as u32,
                ((h as f32) * scale).round() as u32,
            );
            let px = (x as f32 * scale).round() as i32;
            let py = (y as f32 * scale).round() as i32;
            self.sprite(
                Role::Session(c.state),
                c.since,
                pw,
                ph,
                fps,
                now,
                |sprite| {
                    pm.draw_pixmap(
                        px,
                        py,
                        sprite.as_ref(),
                        &PixmapPaint::default(),
                        Transform::identity(),
                        None,
                    );
                },
            );
            self.minis(pm, scale, geo, i, c, fps, now);
            let part = hover.filter(|(hi, _)| *hi == i).map(|(_, p)| p);
            let on_him = matches!(part, Some(Part::Clawd | Part::Close));
            // Grey: sessions open. Orange: those that want you (the × takes its place on hover).
            if c.count > 1 {
                self.badge(pm, scale, (x, y, w, h), c.count, false);
                if c.wanting > 0 && !on_him {
                    self.badge(pm, scale, (x, y, w, h), c.wanting, true);
                }
            }
            if on_him {
                draw_close(pm, scale, geo.close_rect(i), part == Some(Part::Close));
            }
            // The list of sessions takes the label's place.
            if geo.list == 0 && (labels == Labels::Always || (labels == Labels::Hover && on_him)) {
                self.label(pm, scale, geo, (x, y, w, h), &label(c, now));
            }
            if labels != Labels::Never
                && let Some(Part::Agent(j)) = part
                && let Some(a) = shown_agent(c, j)
            {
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
    }

    /// Cell i's subagents: each comes out of Clawd and drops to its place, builds while it
    /// works, celebrates when done and fades away (a stopped one only fades).
    #[allow(clippy::too_many_arguments)]
    fn minis(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        i: usize,
        c: &Cell,
        fps: u32,
        now: i64,
    ) {
        let (cx, cy, cw, ch) = geo.cell_rect(i);
        for j in 0..geo.rows[i] {
            let (sx, sy, sw, sh) = geo.mini_rect(i, j);
            let Some(a) = shown_agent(c, j) else {
                // More than fit: the last place counts the rest.
                let more = c.minis.len() + 1 - MINIS_MAX;
                self.more(pm, scale, (sx, sy, sw, sh), more);
                continue;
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
                Some((End::Finished, at)) => (Role::AgentDone, at, fade(now - at - CELEBRATE_MS)),
                Some((End::Stopped, at)) => (Role::Agent, a.since, fade(now - at)),
                None => (Role::Agent, a.since, 1.0),
            };
            let alpha = alpha * (0.2 + 0.8 * e);
            if alpha <= 0.0 {
                continue;
            }
            let (pw, ph) = (
                ((sw as f32) * scale).round() as u32,
                ((sh as f32) * scale).round() as u32,
            );
            let paint = PixmapPaint {
                opacity: alpha,
                quality: FilterQuality::Nearest,
                ..Default::default()
            };
            let (tx, ty) = ((x * scale).round(), (y * scale).round());
            self.sprite(role, since, pw, ph, fps, now, |sprite| {
                if e < 1.0 {
                    let at = Transform::from_row(grow, 0.0, 0.0, grow, tx, ty);
                    pm.draw_pixmap(0, 0, sprite.as_ref(), &paint, at, None);
                } else {
                    // In its place: a plain copy, like Clawd's own.
                    let at = Transform::identity();
                    pm.draw_pixmap(tx as i32, ty as i32, sprite.as_ref(), &paint, at, None);
                }
            });
        }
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
        let Some(pic) = self.doc(role) else {
            return;
        };
        let state = role.pace();
        let doc = &self.docs[pic];
        let t = (now - since).max(0) as f64 + doc.warmup_ms() as f64;
        let fps = Art::fps(state, fps).max(1);
        if let Some(period) = doc.period_ms(2000) {
            let frames = (period * fps as u64 / 1000).max(1);
            let frame = ((t as u64 % period) * fps as u64 / 1000) as u32 % frames as u32;
            let key = (pic, w, h, frame);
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
            return;
        }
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
        // Live: quantised to the frame rate so equal moments look equal.
        let step = 1000.0 / fps as f64;
        let t = (t / step).floor() * step;
        doc.draw(t, &mut sprite.as_mut(), AREA, 1.0, true, &mut self.scratch);
        use_it(sprite);
    }

    /// Frees cached frames (the overlay hid, or its size changed).
    pub fn trim(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
        self.sprite = None;
    }

    /// The list of sessions on hover: a small Clawd in each one's state, its project and what it
    /// does, the one that wants you most first; the row under the pointer lit.
    #[allow(clippy::too_many_arguments)]
    fn list(
        &mut self,
        pm: &mut PixmapMut,
        scale: f32,
        geo: &Geometry,
        rows: &[Cell],
        lit: Option<usize>,
        fps: u32,
        now: i64,
    ) {
        let Some((lx, ly, lw, lh)) = geo.list_rect() else {
            return;
        };
        let s = |v: f32| v * scale;
        // Kept clear of the column by the label's gap.
        let gap = 6.0;
        let bx = if geo.labels_left {
            lx as f32
        } else {
            lx as f32 + gap
        };
        let bw = lw as f32 - gap;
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
        let want = rows
            .iter()
            .filter(|c| matches!(c.state, State::Waiting | State::Done))
            .count();
        let head = match want {
            0 => format!("{} open", rows.len()),
            n => format!("{} open · {n} want you", rows.len()),
        };
        let px = s(11.5);
        if let Some(f) = self.font() {
            let y = s(ly as f32 + LIST_PAD as f32 + 17.0);
            f.draw(pm, &head, s(bx + 12.0), y, px, [150, 150, 150, 255]);
        }
        for (k, c) in rows.iter().take(geo.list).enumerate() {
            let (_, ry, _, rh) = geo.row_rect(k);
            if lit == Some(k) {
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
            // His picture for that state, at the row's height.
            let sh = rh as f32 - 4.0;
            let sw = sh * AREA.w / AREA.h;
            let (pw, ph) = (s(sw).round() as u32, s(sh).round() as u32);
            let (px0, py0) = (
                s(bx + 8.0).round() as i32,
                s(ry as f32 + 2.0).round() as i32,
            );
            self.sprite(Role::Session(c.state), c.since, pw, ph, fps, now, |sp| {
                pm.draw_pixmap(
                    px0,
                    py0,
                    sp.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            });
            let tx = bx + 8.0 + sw + 8.0;
            let max = s(bx + bw - 10.0 - tx);
            let base = s(ry as f32 + rh as f32 / 2.0 + 4.5);
            let px = s(12.5);
            let agents = c.minis.iter().filter(|a| a.end.is_none()).count();
            let mut doing = what(c, now);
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
