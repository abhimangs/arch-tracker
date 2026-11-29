//! One frame of the overlay: each session's Clawd, the count badge, and on hover a label and
//! the × that hides the overlay.

use super::anim::{Area, Doc, Scratch};
use super::font::Font;
use super::sessions::{Need, State};
use std::collections::HashMap;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform};

/// The part of Clawd's pictures each cell shows (picture units): his body with room for the
/// hammer, the anvil, the beacon's light and the Zzz.
pub const AREA: Area = Area {
    x: -4.0,
    y: -6.0,
    w: 29.0,
    h: 23.0,
};

const PICTURES: [&str; 4] = [
    include_str!("../../assets/clawd/clawd-sleeping.svg"),
    include_str!("../../assets/clawd/clawd-celebrating.svg"),
    include_str!("../../assets/clawd/clawd-working-building.svg"),
    include_str!("../../assets/clawd/clawd-working-beacon.svg"),
];

fn picture(state: State) -> usize {
    match state {
        State::Idle => 0,
        State::Done => 1,
        State::Working => 2,
        State::Waiting => 3,
    }
}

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
}

/// The layout, in logical px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub cell: (u32, u32),
    pub n: usize,
    pub gap: u32,
    pub label_w: u32,
    pub labels_left: bool,
    /// Cells stack upwards (the overlay hangs from a bottom corner).
    pub upwards: bool,
}

impl Geometry {
    pub fn new(size: u32, n: usize, labels: Labels, labels_left: bool, upwards: bool) -> Geometry {
        let h = size.clamp(24, 256);
        let w = (h as f32 * AREA.w / AREA.h).round() as u32;
        Geometry {
            cell: (w, h),
            n: n.max(1),
            gap: 2,
            label_w: if labels == Labels::Never { 0 } else { 240 },
            labels_left,
            upwards,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        let h = self.cell.1 * self.n as u32 + self.gap * (self.n as u32 - 1);
        (self.cell.0 + self.label_w, h)
    }

    /// Cell i: (x, y, w, h).
    pub fn cell_rect(&self, i: usize) -> (i32, i32, i32, i32) {
        let x = if self.labels_left { self.label_w } else { 0 } as i32;
        let slot = if self.upwards { self.n - 1 - i } else { i };
        let y = (slot as u32 * (self.cell.1 + self.gap)) as i32;
        (x, y, self.cell.0 as i32, self.cell.1 as i32)
    }

    /// The × on cell i.
    pub fn close_rect(&self, i: usize) -> (i32, i32, i32, i32) {
        let (x, y, w, _) = self.cell_rect(i);
        let d = close_size(self.cell.1) as i32;
        (x + w - d - 1, y + 1, d, d)
    }

    /// The cell at (x, y), and whether the point is on its ×.
    pub fn hit(&self, x: f64, y: f64) -> Option<(usize, bool)> {
        let inside = |(rx, ry, rw, rh): (i32, i32, i32, i32)| {
            x >= rx as f64 && x < (rx + rw) as f64 && y >= ry as f64 && y < (ry + rh) as f64
        };
        (0..self.n)
            .find(|i| inside(self.cell_rect(*i)))
            .map(|i| (i, inside(self.close_rect(i))))
    }
}

fn close_size(cell_h: u32) -> u32 {
    (cell_h / 4).clamp(12, 22)
}

/// "arch-tracker · working 4m"
pub fn label(c: &Cell, now: i64) -> String {
    let what = match (c.state, c.need) {
        (State::Idle, _) => "idle".to_string(),
        (State::Done, _) => format!("done {}", ago(now - c.since)),
        (State::Working, _) => format!("working {}", ago(now - c.turn_since.unwrap_or(c.since))),
        (State::Waiting, Some(Need::Permission)) => "needs your permission".into(),
        (State::Waiting, Some(Need::Question)) => "has a question".into(),
        (State::Waiting, Some(Need::Plan)) => "has a plan for you".into(),
        (State::Waiting, Some(Need::Error)) => "stopped on an error".into(),
        (State::Waiting, _) => "needs you".into(),
    };
    let what = what.trim_end().to_string();
    if c.project.is_empty() {
        what
    } else {
        format!("{} · {what}", c.project)
    }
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
    docs: Vec<Doc>,
    /// (picture, width, height, frame) -> pixels, for pictures that loop within a second or two.
    cache: HashMap<(usize, u32, u32, u32), Pixmap>,
    cache_bytes: usize,
    scratch: Scratch,
    sprite: Option<Pixmap>,
    font: Option<Option<Font>>,
}

const CACHE_MAX: usize = 4 << 20;

impl Art {
    pub fn new() -> Art {
        let docs = PICTURES
            .iter()
            .map(|s| Doc::parse(s).expect("the built-in pictures parse"))
            .collect();
        Art {
            docs,
            cache: HashMap::new(),
            cache_bytes: 0,
            scratch: Scratch::default(),
            sprite: None,
            font: None,
        }
    }

    fn font(&mut self) -> Option<&Font> {
        self.font.get_or_insert_with(Font::system).as_ref()
    }

    /// Frames per second worth drawing for a state: sleeping moves slowly (a third), the
    /// beacon gently (two thirds); building and celebrating get the full rate.
    pub fn fps(state: State, fps: u32) -> u32 {
        let fps = fps.clamp(5, 60);
        match state {
            State::Idle => (fps / 3).max(5),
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
        hover: Option<(usize, bool)>,
        labels: Labels,
        fps: u32,
        now: i64,
    ) {
        for (i, c) in cells.iter().enumerate().take(geo.n) {
            let (x, y, w, h) = geo.cell_rect(i);
            let (pw, ph) = (
                ((w as f32) * scale).round() as u32,
                ((h as f32) * scale).round() as u32,
            );
            let px = (x as f32 * scale).round() as i32;
            let py = (y as f32 * scale).round() as i32;
            self.sprite(c, pw, ph, fps, now, |sprite| {
                pm.draw_pixmap(
                    px,
                    py,
                    sprite.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            });
            if c.count > 1 {
                self.badge(pm, scale, (x, y), h, c.count);
            }
            let hovered = hover.map(|(hi, _)| hi) == Some(i);
            if hovered {
                let on_close = hover.is_some_and(|(_, close)| close);
                draw_close(pm, scale, geo.close_rect(i), on_close);
            }
            if labels == Labels::Always || (labels == Labels::Hover && hovered) {
                self.label(pm, scale, geo, (x, y, w, h), &label(c, now));
            }
        }
    }

    fn sprite(
        &mut self,
        c: &Cell,
        w: u32,
        h: u32,
        fps: u32,
        now: i64,
        use_it: impl FnOnce(&Pixmap),
    ) {
        let pic = picture(c.state);
        let doc = &self.docs[pic];
        let t = (now - c.since).max(0) as f64 + doc.warmup_ms() as f64;
        let fps = Art::fps(c.state, fps).max(1);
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

    fn badge(&mut self, pm: &mut PixmapMut, scale: f32, (x, y): (i32, i32), cell_h: i32, n: usize) {
        let r = (cell_h as f32 / 7.0).clamp(7.0, 12.0) * scale;
        let (cx, cy) = (x as f32 * scale + r + 1.0, y as f32 * scale + r + 1.0);
        pill(
            pm,
            cx - r,
            cy - r,
            r * 2.0,
            r * 2.0,
            r,
            [22, 22, 22, 240],
            [70, 70, 70, 255],
            scale,
        );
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
        }
    }

    #[test]
    fn geometry_hits_cells_and_their_close_button() {
        let g = Geometry::new(64, 3, Labels::Hover, true, false);
        assert_eq!(g.cell, (81, 64));
        assert_eq!(g.size(), (81 + 240, 64 * 3 + 4));
        assert_eq!(g.cell_rect(0), (240, 0, 81, 64));
        assert_eq!(g.cell_rect(2), (240, 132, 81, 64));
        assert_eq!(g.hit(250.0, 140.0), Some((2, false)));
        let (cx, cy, cw, _) = g.close_rect(1);
        assert_eq!(
            g.hit((cx + cw / 2) as f64, (cy + 2) as f64),
            Some((1, true))
        );
        assert_eq!(
            g.hit(10.0, 10.0),
            None,
            "the label area lets clicks through"
        );
        // Hung from a bottom corner, the first cell sits at the bottom.
        let up = Geometry::new(64, 3, Labels::Never, false, true);
        assert_eq!(up.cell_rect(0), (0, 132, 81, 64));
        assert_eq!(up.size().0, 81);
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
    }

    #[test]
    fn every_state_draws_and_loops_come_from_the_cache() {
        let mut art = Art::new();
        let g = Geometry::new(64, 1, Labels::Never, false, false);
        let (w, h) = g.size();
        for state in [State::Idle, State::Working, State::Waiting, State::Done] {
            let mut p = Pixmap::new(w, h).unwrap();
            art.paint(
                &mut p.as_mut(),
                1.0,
                &g,
                &[cell(state)],
                Some((0, false)),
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
            None,
            Labels::Never,
            30,
            1400,
        );
        assert_eq!(art.cache.len(), before);
    }

    /// How long a frame takes to paint, per state:
    /// cargo test --release bench_paint -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_paint() {
        let mut art = Art::new();
        let g = Geometry::new(64, 1, Labels::Never, false, false);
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
                    None,
                    Labels::Never,
                    30,
                    2000 + i * 33,
                );
            }
            let per = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            println!("{state:?}: {per:.1} µs per frame");
        }
    }
}
