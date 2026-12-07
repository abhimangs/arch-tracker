//! A small player for animated SVG pictures: the subset Clawd's pictures (clawd-pet) use, with
//! CSS keyframe animations evaluated at any moment and drawn with tiny-skia.
//!
//! Elements: svg (viewBox), g, defs, use, rect, circle, ellipse, line, polygon, polyline, path
//! (arcs drawn as straight lines), one-line text and clip-path (its shapes). Styles: <style> rules
//! with type, class and id selectors (compound selectors and lists), inline style and presentation
//! attributes. Animated, with any timing function, delay, iteration count, direction and fill mode:
//! transform (with transform-origin, in the viewBox or the element's own box), opacity, fill,
//! stroke, fill-opacity, stroke-opacity, stroke-width, r, width and height.
//! Anything else is ignored, never an error.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform};

// ---------- values ----------

/// A colour, straight alpha, 0..1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fill {
    None,
    Color(Rgba),
    /// The element's `color` (currentColor).
    Current,
}

/// A paint with currentColor replaced by the element's color.
fn resolved(f: Fill, color: Rgba) -> Fill {
    match f {
        Fill::Current => Fill::Color(color),
        f => f,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TFn {
    Translate(f32, f32),
    Scale(f32, f32),
    Rotate(f32),
    SkewX(f32),
    SkewY(f32),
    Matrix([f32; 6]),
}

impl TFn {
    fn matrix(self) -> Transform {
        match self {
            TFn::Translate(x, y) => Transform::from_translate(x, y),
            TFn::Scale(x, y) => Transform::from_scale(x, y),
            TFn::Rotate(a) => Transform::from_rotate(a),
            TFn::SkewX(a) => Transform::from_row(1.0, 0.0, a.to_radians().tan(), 1.0, 0.0, 0.0),
            TFn::SkewY(a) => Transform::from_row(1.0, a.to_radians().tan(), 0.0, 1.0, 0.0, 0.0),
            TFn::Matrix(m) => Transform::from_row(m[0], m[1], m[2], m[3], m[4], m[5]),
        }
    }
    fn identity_like(self) -> TFn {
        match self {
            TFn::Translate(..) => TFn::Translate(0.0, 0.0),
            TFn::Scale(..) => TFn::Scale(1.0, 1.0),
            TFn::Rotate(_) => TFn::Rotate(0.0),
            TFn::SkewX(_) => TFn::SkewX(0.0),
            TFn::SkewY(_) => TFn::SkewY(0.0),
            TFn::Matrix(_) => TFn::Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        }
    }
    fn same_kind(self, o: TFn) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&o)
    }
    fn lerp(self, o: TFn, k: f32) -> TFn {
        let l = |a: f32, b: f32| a + (b - a) * k;
        match (self, o) {
            (TFn::Translate(a, b), TFn::Translate(c, d)) => TFn::Translate(l(a, c), l(b, d)),
            (TFn::Scale(a, b), TFn::Scale(c, d)) => TFn::Scale(l(a, c), l(b, d)),
            (TFn::Rotate(a), TFn::Rotate(b)) => TFn::Rotate(l(a, b)),
            (TFn::SkewX(a), TFn::SkewX(b)) => TFn::SkewX(l(a, b)),
            (TFn::SkewY(a), TFn::SkewY(b)) => TFn::SkewY(l(a, b)),
            (TFn::Matrix(a), TFn::Matrix(b)) => {
                let mut m = [0.0; 6];
                for i in 0..6 {
                    m[i] = l(a[i], b[i]);
                }
                TFn::Matrix(m)
            }
            _ => {
                if k < 0.5 {
                    self
                } else {
                    o
                }
            }
        }
    }
}

fn list_matrix(list: &[TFn]) -> Transform {
    list.iter()
        .fold(Transform::identity(), |m, f| m.pre_concat(f.matrix()))
}

#[derive(Clone, Debug, PartialEq)]
enum Val {
    Num(f32),
    Paint(Fill),
    Tf(Vec<TFn>),
}

fn lerp_val(a: &Val, b: &Val, k: f32) -> Val {
    match (a, b) {
        (Val::Num(x), Val::Num(y)) => Val::Num(x + (y - x) * k),
        (Val::Paint(Fill::Color(x)), Val::Paint(Fill::Color(y))) => {
            let l = |a: f32, b: f32| a + (b - a) * k;
            Val::Paint(Fill::Color(Rgba {
                r: l(x.r, y.r),
                g: l(x.g, y.g),
                b: l(x.b, y.b),
                a: l(x.a, y.a),
            }))
        }
        (Val::Tf(x), Val::Tf(y)) => {
            // "none" interpolates as the identity of the other list's functions.
            let (mut x, mut y): (Vec<TFn>, Vec<TFn>) = match (x.is_empty(), y.is_empty()) {
                (true, false) => (y.iter().map(|f| f.identity_like()).collect(), y.clone()),
                (false, true) => (x.clone(), x.iter().map(|f| f.identity_like()).collect()),
                _ => (x.clone(), y.clone()),
            };
            // A shorter list goes on with the identities of the longer one's functions.
            while x.len() < y.len() {
                x.push(y[x.len()].identity_like());
            }
            while y.len() < x.len() {
                y.push(x[y.len()].identity_like());
            }
            if x.len() == y.len() && x.iter().zip(&y).all(|(a, b)| a.same_kind(*b)) {
                Val::Tf(x.iter().zip(&y).map(|(a, b)| a.lerp(*b, k)).collect())
            } else if k < 0.5 {
                Val::Tf(x)
            } else {
                Val::Tf(y)
            }
        }
        _ => {
            if k < 0.5 {
                a.clone()
            } else {
                b.clone()
            }
        }
    }
}

// ---------- parsing values ----------

fn num(s: &str) -> Option<f32> {
    let s = s.trim();
    let s = s.strip_suffix("px").unwrap_or(s);
    s.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Seconds from "1s", ".8s", "500ms".
fn time(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.parse::<f32>().ok().map(|v| v / 1000.0);
    }
    s.strip_suffix('s')?.parse::<f32>().ok()
}

fn angle(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("deg") {
        return v.parse().ok();
    }
    if let Some(v) = s.strip_suffix("grad") {
        return v.parse::<f32>().ok().map(|g| g * 0.9);
    }
    if let Some(v) = s.strip_suffix("rad") {
        return v.parse::<f32>().ok().map(|r| r.to_degrees());
    }
    if let Some(v) = s.strip_suffix("turn") {
        return v.parse::<f32>().ok().map(|t| t * 360.0);
    }
    s.parse().ok()
}

fn hex(s: &str) -> Option<Rgba> {
    let d: Vec<u8> = s
        .chars()
        .map(|c| c.to_digit(16).map(|v| v as u8))
        .collect::<Option<_>>()?;
    let (r, g, b, a) = match d.len() {
        3 => (d[0] * 17, d[1] * 17, d[2] * 17, 255),
        4 => (d[0] * 17, d[1] * 17, d[2] * 17, d[3] * 17),
        6 => (d[0] * 16 + d[1], d[2] * 16 + d[3], d[4] * 16 + d[5], 255),
        8 => (
            d[0] * 16 + d[1],
            d[2] * 16 + d[3],
            d[4] * 16 + d[5],
            d[6] * 16 + d[7],
        ),
        _ => return None,
    };
    Some(Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a as f32 / 255.0,
    })
}

fn paint(s: &str) -> Option<Fill> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    if lower == "none" || lower == "transparent" {
        return Some(Fill::None);
    }
    if lower == "currentcolor" {
        return Some(Fill::Current);
    }
    if let Some(h) = s.strip_prefix('#') {
        return hex(h).map(Fill::Color);
    }
    if let Some(args) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
    {
        let v: Vec<f32> = args
            .trim_end_matches(')')
            .split([',', ' ', '/'])
            .filter(|p| !p.is_empty())
            .filter_map(|p| match p.strip_suffix('%') {
                Some(pc) => pc.parse::<f32>().ok().map(|x| x * 2.55),
                None => p.parse::<f32>().ok(),
            })
            .collect();
        if v.len() >= 3 {
            let a = v.get(3).copied().unwrap_or(1.0);
            let a = if a > 1.0 { a / 255.0 } else { a };
            return Some(Fill::Color(Rgba {
                r: v[0] / 255.0,
                g: v[1] / 255.0,
                b: v[2] / 255.0,
                a,
            }));
        }
        return None;
    }
    let named = match lower.as_str() {
        "black" => "000000",
        "white" => "ffffff",
        "red" => "ff0000",
        "green" => "008000",
        "lime" => "00ff00",
        "blue" => "0000ff",
        "yellow" => "ffff00",
        "orange" => "ffa500",
        "gray" | "grey" => "808080",
        "silver" => "c0c0c0",
        "gold" => "ffd700",
        "pink" => "ffc0cb",
        "purple" => "800080",
        "cyan" | "aqua" => "00ffff",
        "magenta" | "fuchsia" => "ff00ff",
        _ => return None,
    };
    hex(named).map(Fill::Color)
}

/// "name(args) name(args)" -> [(name, [args])].
fn functions(s: &str) -> Vec<(String, Vec<String>)> {
    let mut out = vec![];
    let mut rest = s.trim();
    while let Some(open) = rest.find('(') {
        let name = rest[..open]
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        let Some(close) = rest[open..].find(')') else {
            break;
        };
        let args = rest[open + 1..open + close]
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .collect();
        out.push((name, args));
        rest = &rest[open + close + 1..];
    }
    out
}

/// A CSS transform or an SVG transform attribute (rotate(a cx cy) included).
fn transform_list(s: &str) -> Vec<TFn> {
    if s.trim() == "none" {
        return vec![];
    }
    let mut out = vec![];
    for (name, args) in functions(s) {
        let n = |i: usize| args.get(i).and_then(|a| num(a));
        let a = |i: usize| args.get(i).and_then(|v| angle(v));
        match name.as_str() {
            "translate" => out.push(TFn::Translate(n(0).unwrap_or(0.0), n(1).unwrap_or(0.0))),
            "translatex" => out.push(TFn::Translate(n(0).unwrap_or(0.0), 0.0)),
            "translatey" => out.push(TFn::Translate(0.0, n(0).unwrap_or(0.0))),
            "scale" => {
                let x = n(0).unwrap_or(1.0);
                out.push(TFn::Scale(x, n(1).unwrap_or(x)))
            }
            "scalex" => out.push(TFn::Scale(n(0).unwrap_or(1.0), 1.0)),
            "scaley" => out.push(TFn::Scale(1.0, n(0).unwrap_or(1.0))),
            "rotate" => {
                let deg = a(0).unwrap_or(0.0);
                match (n(1), n(2)) {
                    (Some(cx), Some(cy)) => {
                        out.push(TFn::Translate(cx, cy));
                        out.push(TFn::Rotate(deg));
                        out.push(TFn::Translate(-cx, -cy));
                    }
                    _ => out.push(TFn::Rotate(deg)),
                }
            }
            "skewx" => out.push(TFn::SkewX(a(0).unwrap_or(0.0))),
            "skewy" => out.push(TFn::SkewY(a(0).unwrap_or(0.0))),
            "matrix" if args.len() == 6 => {
                let mut m = [0.0; 6];
                for (i, v) in m.iter_mut().enumerate() {
                    *v = n(i).unwrap_or(0.0);
                }
                out.push(TFn::Matrix(m));
            }
            _ => {}
        }
    }
    out
}

// ---------- timing ----------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Timing {
    Linear,
    Cubic(f32, f32, f32, f32),
    Steps(u32, bool),
}

impl Timing {
    fn parse(s: &str) -> Option<Timing> {
        let s = s.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "linear" => Timing::Linear,
            "ease" => Timing::Cubic(0.25, 0.1, 0.25, 1.0),
            "ease-in" => Timing::Cubic(0.42, 0.0, 1.0, 1.0),
            "ease-out" => Timing::Cubic(0.0, 0.0, 0.58, 1.0),
            "ease-in-out" => Timing::Cubic(0.42, 0.0, 0.58, 1.0),
            "step-start" => Timing::Steps(1, true),
            "step-end" => Timing::Steps(1, false),
            _ => {
                let (name, args) = functions(&s).into_iter().next()?;
                match name.as_str() {
                    "cubic-bezier" if args.len() == 4 => {
                        let v: Vec<f32> = args.iter().filter_map(|a| a.parse().ok()).collect();
                        if v.len() != 4 {
                            return None;
                        }
                        Timing::Cubic(v[0].clamp(0.0, 1.0), v[1], v[2].clamp(0.0, 1.0), v[3])
                    }
                    "steps" => {
                        let n = args.first()?.parse::<u32>().ok()?.max(1);
                        let start = matches!(
                            args.get(1).map(String::as_str),
                            Some("start" | "jump-start")
                        );
                        Timing::Steps(n, start)
                    }
                    _ => return None,
                }
            }
        })
    }

    fn ease(self, x: f32) -> f32 {
        match self {
            Timing::Linear => x,
            Timing::Steps(n, start) => {
                let n = n as f32;
                let step = if start {
                    (x * n).floor() + 1.0
                } else {
                    (x * n).floor()
                };
                (step / n).clamp(0.0, 1.0)
            }
            Timing::Cubic(x1, y1, x2, y2) => {
                let bez = |t: f32, a: f32, b: f32| {
                    let u = 1.0 - t;
                    3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
                };
                let dbez = |t: f32, a: f32, b: f32| {
                    let u = 1.0 - t;
                    3.0 * u * u * a + 6.0 * u * t * (b - a) + 3.0 * t * t * (1.0 - b)
                };
                // Newton steps, then bisection if they stall.
                let mut t = x;
                for _ in 0..8 {
                    let e = bez(t, x1, x2) - x;
                    if e.abs() < 1e-5 {
                        return bez(t, y1, y2);
                    }
                    let d = dbez(t, x1, x2);
                    if d.abs() < 1e-6 {
                        break;
                    }
                    t = (t - e / d).clamp(0.0, 1.0);
                }
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                t = x;
                for _ in 0..30 {
                    let v = bez(t, x1, x2);
                    if (v - x).abs() < 1e-5 {
                        break;
                    }
                    if v < x {
                        lo = t;
                    } else {
                        hi = t;
                    }
                    t = (lo + hi) / 2.0;
                }
                bez(t, y1, y2)
            }
        }
    }
}

// ---------- animations ----------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Dir {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Clone, Debug, PartialEq)]
struct Anim {
    name: String,
    dur: f32,
    delay: f32,
    iters: f32,
    dir: Dir,
    forwards: bool,
    backwards: bool,
    timing: Timing,
}

impl Default for Anim {
    fn default() -> Self {
        Anim {
            name: String::new(),
            dur: 0.0,
            delay: 0.0,
            iters: 1.0,
            dir: Dir::Normal,
            forwards: false,
            backwards: false,
            timing: Timing::Cubic(0.25, 0.1, 0.25, 1.0),
        }
    }
}

fn split_top(s: &str, sep: char) -> Vec<&str> {
    let mut out = vec![];
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// One entry of the animation shorthand: name, duration and delay (in that order), timing,
/// iteration count, direction and fill mode, in any order.
fn shorthand(s: &str) -> Anim {
    let mut a = Anim::default();
    let mut times = 0;
    for tok in split_top(s.trim(), ' ')
        .into_iter()
        .filter(|t| !t.is_empty())
    {
        if let Some(t) = time(tok) {
            if times == 0 {
                a.dur = t;
            } else {
                a.delay = t;
            }
            times += 1;
        } else if let Some(t) = Timing::parse(tok) {
            a.timing = t;
        } else if tok == "infinite" {
            a.iters = f32::INFINITY;
        } else if let Ok(n) = tok.parse::<f32>() {
            a.iters = n.max(0.0);
        } else if let Some(d) = direction(tok) {
            a.dir = d;
        } else if fill_mode(tok, &mut a) || matches!(tok, "running" | "paused" | "normal") {
        } else {
            a.name = tok.to_string();
        }
    }
    a
}

fn direction(s: &str) -> Option<Dir> {
    Some(match s.trim() {
        "reverse" => Dir::Reverse,
        "alternate" => Dir::Alternate,
        "alternate-reverse" => Dir::AlternateReverse,
        _ => return None,
    })
}

fn fill_mode(s: &str, a: &mut Anim) -> bool {
    let (f, b) = match s.trim() {
        "forwards" => (true, false),
        "backwards" => (false, true),
        "both" => (true, true),
        "none" => (false, false),
        _ => return false,
    };
    a.forwards = f;
    a.backwards = b;
    true
}

impl Anim {
    /// Progress through the keyframes (0..1) at time t (seconds), None when not in effect.
    fn progress(&self, t: f32) -> Option<f32> {
        let local = t - self.delay;
        if local < 0.0 {
            return self.backwards.then(|| self.directed(0.0, 0));
        }
        if self.dur <= 0.0 {
            return self.forwards.then(|| self.directed(1.0, 0));
        }
        let total = self.dur * self.iters;
        if local >= total {
            if !self.forwards {
                return None;
            }
            let whole = self.iters.floor();
            let frac = self.iters - whole;
            // An iteration count of 0 never runs: it holds the start (and 0 - 1 would overflow).
            let (p, iter) = if self.iters <= 0.0 {
                (0.0, 0)
            } else if frac == 0.0 {
                (1.0, whole as u64 - 1)
            } else {
                (frac, whole as u64)
            };
            return Some(self.directed(p, iter));
        }
        let f = local / self.dur;
        let iter = f.floor();
        Some(self.directed(f - iter, iter as u64))
    }

    fn directed(&self, p: f32, iter: u64) -> f32 {
        let flip = match self.dir {
            Dir::Normal => false,
            Dir::Reverse => true,
            Dir::Alternate => !iter.is_multiple_of(2),
            Dir::AlternateReverse => iter.is_multiple_of(2),
        };
        if flip { 1.0 - p } else { p }
    }

    /// Length of one cycle in ms (two for alternating ones).
    fn cycle_ms(&self) -> u64 {
        let one = (self.dur * 1000.0).round() as u64;
        if matches!(self.dir, Dir::Alternate | Dir::AlternateReverse) {
            one * 2
        } else {
            one
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Prop {
    Transform,
    Opacity,
    Fill,
    Stroke,
    FillOpacity,
    StrokeOpacity,
    StrokeWidth,
    R,
    Width,
    Height,
}

impl Prop {
    fn from_name(n: &str) -> Option<Prop> {
        Some(match n {
            "transform" => Prop::Transform,
            "opacity" => Prop::Opacity,
            "fill" => Prop::Fill,
            "stroke" => Prop::Stroke,
            "fill-opacity" => Prop::FillOpacity,
            "stroke-opacity" => Prop::StrokeOpacity,
            "stroke-width" => Prop::StrokeWidth,
            "r" => Prop::R,
            "width" => Prop::Width,
            "height" => Prop::Height,
            _ => return None,
        })
    }

    fn parse(self, v: &str) -> Option<Val> {
        match self {
            Prop::Transform => Some(Val::Tf(transform_list(v))),
            Prop::Fill | Prop::Stroke => paint(v).map(Val::Paint),
            _ => num(v).map(Val::Num),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Frame {
    at: f32,
    props: Vec<(Prop, Val)>,
    timing: Option<Timing>,
}

// ---------- CSS ----------

#[derive(Clone, Debug, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

impl Compound {
    fn parse(s: &str) -> Option<Compound> {
        let s = s.trim();
        if s.is_empty() || s.contains([' ', '>', '+', '~', ':', '[', '*']) {
            return None; // combinators, pseudo-classes and attribute selectors: not supported
        }
        let mut c = Compound::default();
        let mut cur = String::new();
        let mut kind = 't';
        let flush = |kind: char, cur: &mut String, c: &mut Compound| {
            if !cur.is_empty() {
                match kind {
                    '.' => c.classes.push(std::mem::take(cur)),
                    '#' => c.id = Some(std::mem::take(cur)),
                    _ => c.tag = Some(std::mem::take(cur)),
                }
            }
        };
        for ch in s.chars() {
            if ch == '.' || ch == '#' {
                flush(kind, &mut cur, &mut c);
                kind = ch;
            } else {
                cur.push(ch);
            }
        }
        flush(kind, &mut cur, &mut c);
        Some(c)
    }

    fn specificity(&self) -> (usize, usize, usize) {
        (
            self.id.is_some() as usize,
            self.classes.len(),
            self.tag.is_some() as usize,
        )
    }

    fn matches(&self, tag: &str, id: Option<&str>, classes: &[&str]) -> bool {
        self.tag.as_deref().is_none_or(|t| t == tag)
            && self.id.as_deref().is_none_or(|i| Some(i) == id)
            && self.classes.iter().all(|c| classes.contains(&c.as_str()))
    }
}

#[derive(Clone, Debug)]
struct Rule {
    selectors: Vec<Compound>,
    decls: Vec<(String, String)>,
}

fn decls(s: &str) -> Vec<(String, String)> {
    split_top(s, ';')
        .into_iter()
        .filter_map(|d| {
            let (k, v) = d.split_once(':')?;
            let v = v.trim().trim_end_matches("!important").trim();
            let k = k.trim().to_ascii_lowercase();
            (!k.is_empty() && !v.is_empty()).then(|| (k, v.to_string()))
        })
        .collect()
}

/// The text between the '{' at `open` and its matching '}', and the index after that '}'.
fn block(s: &str, open: usize) -> Option<(&str, usize)> {
    let mut depth = 0;
    for (i, c) in s[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[open + 1..open + i], open + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        match rest[i + 2..].find("*/") {
            Some(j) => rest = &rest[i + 2 + j + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Keyframes that use var() are also kept as text (`raw`), to be read again for each element
/// with its custom properties.
fn parse_css(
    css: &str,
    rules: &mut Vec<Rule>,
    keyframes: &mut HashMap<String, Vec<Frame>>,
    raw: &mut HashMap<String, String>,
) {
    let css = strip_comments(css);
    let mut i = 0;
    while i < css.len() {
        let rest = &css[i..];
        let Some(open) = rest.find('{') else { break };
        let head = rest[..open].trim();
        let Some((body, next)) = block(rest, open) else {
            break;
        };
        i += next;
        if let Some(name) = head
            .strip_prefix("@keyframes")
            .or_else(|| head.strip_prefix("@-webkit-keyframes"))
        {
            if body.contains("var(") {
                raw.insert(name.trim().to_string(), body.to_string());
            }
            keyframes.insert(name.trim().to_string(), parse_keyframes(body));
        } else if head.starts_with('@') {
            continue;
        } else {
            let selectors: Vec<Compound> = head.split(',').filter_map(Compound::parse).collect();
            if !selectors.is_empty() {
                rules.push(Rule {
                    selectors,
                    decls: decls(body),
                });
            }
        }
    }
}

fn parse_keyframes(body: &str) -> Vec<Frame> {
    let mut frames: Vec<Frame> = vec![];
    let mut i = 0;
    while i < body.len() {
        let rest = &body[i..];
        let Some(open) = rest.find('{') else { break };
        let head = rest[..open].trim();
        let Some((inner, next)) = block(rest, open) else {
            break;
        };
        i += next;
        let ds = decls(inner);
        let timing = ds
            .iter()
            .find(|(k, _)| k == "animation-timing-function")
            .and_then(|(_, v)| Timing::parse(v));
        let props: Vec<(Prop, Val)> = ds
            .iter()
            .filter_map(|(k, v)| {
                let p = Prop::from_name(k)?;
                Some((p, p.parse(v)?))
            })
            .collect();
        for sel in head.split(',') {
            let at = match sel.trim() {
                "from" => 0.0,
                "to" => 1.0,
                s => match s
                    .strip_suffix('%')
                    .and_then(|p| p.trim().parse::<f32>().ok())
                {
                    Some(p) => (p / 100.0).clamp(0.0, 1.0),
                    None => continue,
                },
            };
            match frames.iter_mut().find(|f| f.at == at) {
                Some(f) => {
                    for (p, v) in &props {
                        f.props.retain(|(q, _)| q != p);
                        f.props.push((*p, v.clone()));
                    }
                    if timing.is_some() {
                        f.timing = timing;
                    }
                }
                None => frames.push(Frame {
                    at,
                    props: props.clone(),
                    timing,
                }),
            }
        }
    }
    frames.sort_by(|a, b| a.at.total_cmp(&b.at));
    frames
}

// ---------- the scene ----------

#[derive(Clone, Debug)]
enum Shape {
    Group,
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rx: f32,
        ry: f32,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
    },
    Ellipse {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
    },
    Path(tiny_skia::Path),
    /// One line of text, its baseline starting at (x, y).
    Text {
        x: f32,
        y: f32,
        size: f32,
        text: String,
    },
}

/// Specified (not inherited) values: None means "not set here".
#[derive(Clone, Debug, Default)]
struct Specified {
    transform: Option<Vec<TFn>>,
    opacity: Option<f32>,
    fill: Option<Fill>,
    stroke: Option<Fill>,
    fill_opacity: Option<f32>,
    stroke_opacity: Option<f32>,
    stroke_width: Option<f32>,
    r: Option<f32>,
    /// A rectangle's size, when animated.
    width: Option<f32>,
    height: Option<f32>,
    /// What currentColor means here.
    color: Option<Rgba>,
    line_cap: Option<tiny_skia::LineCap>,
    line_join: Option<tiny_skia::LineJoin>,
}

impl Specified {
    fn set(&mut self, prop: Prop, v: &Val) {
        match (prop, v) {
            (Prop::Transform, Val::Tf(t)) => self.transform = Some(t.clone()),
            (Prop::Opacity, Val::Num(n)) => self.opacity = Some(n.clamp(0.0, 1.0)),
            (Prop::Fill, Val::Paint(p)) => self.fill = Some(*p),
            (Prop::Stroke, Val::Paint(p)) => self.stroke = Some(*p),
            (Prop::FillOpacity, Val::Num(n)) => self.fill_opacity = Some(n.clamp(0.0, 1.0)),
            (Prop::StrokeOpacity, Val::Num(n)) => self.stroke_opacity = Some(n.clamp(0.0, 1.0)),
            (Prop::StrokeWidth, Val::Num(n)) => self.stroke_width = Some(n.max(0.0)),
            (Prop::R, Val::Num(n)) => self.r = Some(n.max(0.0)),
            (Prop::Width, Val::Num(n)) => self.width = Some(n.max(0.0)),
            (Prop::Height, Val::Num(n)) => self.height = Some(n.max(0.0)),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
struct Node {
    shape: Shape,
    spec: Specified,
    origin: (f32, f32),
    /// A use element's x/y: applied after its transform.
    offset: (f32, f32),
    anims: Vec<Anim>,
    children: Vec<Node>,
    /// The shapes of its clip-path, in its own units.
    clip: Option<Vec<Node>>,
}

/// The inherited values while drawing.
#[derive(Clone, Copy, Debug)]
struct Ctx {
    fill: Fill,
    stroke: Fill,
    fill_opacity: f32,
    stroke_opacity: f32,
    stroke_width: f32,
    color: Rgba,
    line_cap: tiny_skia::LineCap,
    line_join: tiny_skia::LineJoin,
}

impl Default for Ctx {
    fn default() -> Self {
        Ctx {
            fill: Fill::Color(Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }),
            stroke: Fill::None,
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            stroke_width: 1.0,
            color: Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            line_cap: tiny_skia::LineCap::Butt,
            line_join: tiny_skia::LineJoin::Miter,
        }
    }
}

/// A rectangle in the picture's own units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    fn union(self, o: Area) -> Area {
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Area {
            x,
            y,
            w: (self.x + self.w).max(o.x + o.w) - x,
            h: (self.y + self.h).max(o.y + o.h) - y,
        }
    }
}

/// A parsed picture.
#[derive(Debug)]
pub struct Doc {
    #[cfg_attr(not(test), allow(dead_code))]
    pub view: Area,
    nodes: Vec<Node>,
    keyframes: HashMap<String, Vec<Frame>>,
}

/// Reusable drawing buffers (one per nested see-through group).
#[derive(Default)]
pub struct Scratch {
    layers: Vec<Pixmap>,
    /// For text, loaded the first time a picture has some.
    font: Option<Option<super::font::Font>>,
}

const MAX_DEPTH: usize = 32;

impl Doc {
    pub fn parse(svg: &str) -> Result<Doc> {
        let opts = roxmltree::ParsingOptions {
            allow_dtd: false,
            ..Default::default()
        };
        let xml = roxmltree::Document::parse_with_options(svg, opts).context("reading the SVG")?;
        let root = xml.root_element();
        if root.tag_name().name() != "svg" {
            bail!("not an SVG picture");
        }
        let view = root
            .attribute("viewBox")
            .map(|v| {
                v.split(|c: char| c == ',' || c.is_whitespace())
                    .filter_map(num)
                    .collect::<Vec<_>>()
            })
            .filter(|v| v.len() == 4 && v[2] > 0.0 && v[3] > 0.0)
            .map(|v| Area {
                x: v[0],
                y: v[1],
                w: v[2],
                h: v[3],
            })
            .or_else(|| {
                let w = root.attribute("width").and_then(num)?;
                let h = root.attribute("height").and_then(num)?;
                Some(Area {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h,
                })
            })
            .unwrap_or(Area {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 100.0,
            });
        let mut rules = vec![];
        let mut keyframes = HashMap::new();
        let mut raw_keyframes = HashMap::new();
        for n in root
            .descendants()
            .filter(|n| n.tag_name().name() == "style")
        {
            let text: String = n.children().filter_map(|c| c.text()).collect();
            parse_css(&text, &mut rules, &mut keyframes, &mut raw_keyframes);
        }
        let ids: HashMap<&str, roxmltree::Node> = root
            .descendants()
            .filter_map(|n| Some((n.attribute("id")?, n)))
            .collect();
        let b = Builder {
            rules,
            ids,
            view,
            raw_keyframes,
            own_keyframes: std::cell::RefCell::new(HashMap::new()),
        };
        let vars = HashMap::new();
        let nodes = root
            .children()
            .filter_map(|c| b.node(c, 0, &vars))
            .collect();
        keyframes.extend(b.own_keyframes.into_inner());
        Ok(Doc {
            view,
            nodes,
            keyframes,
        })
    }

    /// When the picture has settled and how it repeats from then on: (ms until the last
    /// animation that ends has ended and the endless ones have all started, their common cycle in
    /// ms; 1 when nothing endless moves, the picture then stands still). None when the cycle is
    /// longer than `cap`.
    pub fn steady(&self, cap: u64) -> Option<(u64, u64)> {
        self.steady_of(0..self.nodes.len(), cap)
    }

    /// How many pictures (top-level shapes and groups) it is made of, bottom first.
    pub fn parts(&self) -> usize {
        self.nodes.len()
    }

    /// `steady` of only some of its parts (a range of them, bottom first).
    pub fn steady_of(&self, parts: std::ops::Range<usize>, cap: u64) -> Option<(u64, u64)> {
        fn gcd(a: u64, b: u64) -> u64 {
            if b == 0 { a } else { gcd(b, a % b) }
        }
        let mut p = 1u64;
        let mut settle = 0.0f32;
        let mut ok = true;
        visit(self.nodes.get(parts)?, &mut |n| {
            for a in &n.anims {
                if !self.keyframes.contains_key(&a.name) {
                    continue;
                }
                if a.dur <= 0.0 {
                    settle = settle.max(a.delay);
                    continue;
                }
                if !a.iters.is_infinite() {
                    let end = a.delay + a.dur * a.iters;
                    settle = settle.max(if end.is_nan() { a.delay } else { end });
                    continue;
                }
                settle = settle.max(a.delay);
                let c = a.cycle_ms().max(1);
                // Saturating: past the cap the length no longer matters, and it must not wrap.
                p = (p / gcd(p, c)).saturating_mul(c);
                if p > cap {
                    ok = false;
                }
            }
        });
        let settle = (settle.max(0.0) * 1000.0).round().min(u64::MAX as f32) as u64;
        ok.then_some((settle, p))
    }

    /// The animations' common cycle in ms (when they all repeat), or None when some never
    /// repeat or the cycle is longer than `cap`.
    #[cfg(test)]
    pub fn period_ms(&self, cap: u64) -> Option<u64> {
        fn gcd(a: u64, b: u64) -> u64 {
            if b == 0 { a } else { gcd(b, a % b) }
        }
        let mut p = 1u64;
        let mut any = false;
        let mut ok = true;
        visit(&self.nodes, &mut |n| {
            for a in &n.anims {
                if !self.keyframes.contains_key(&a.name) || a.dur <= 0.0 {
                    continue;
                }
                if !a.iters.is_infinite() {
                    ok = false;
                    continue;
                }
                any = true;
                let c = a.cycle_ms().max(1);
                // Saturating: past the cap the length no longer matters, and it must not wrap.
                p = (p / gcd(p, c)).saturating_mul(c);
                if p > cap {
                    ok = false;
                }
            }
        });
        (ok && any).then_some(p)
    }

    /// When the animations that wait (a delay) have all started, in ms: from then on the
    /// picture repeats every period.
    pub fn warmup_ms(&self) -> u64 {
        let mut w = 0.0f32;
        visit(&self.nodes, &mut |n| {
            for a in &n.anims {
                w = w.max(a.delay);
            }
        });
        (w.max(0.0) * 1000.0).round() as u64
    }

    /// Whether anything moves at all.
    #[cfg(test)]
    pub fn animated(&self) -> bool {
        let mut any = false;
        visit(&self.nodes, &mut |n| {
            any |= n
                .anims
                .iter()
                .any(|a| self.keyframes.contains_key(&a.name) && a.dur > 0.0)
        });
        any
    }

    /// The area anything visible covers over the first `span_ms`, sampled.
    #[cfg(test)]
    pub fn bounds(&self, span_ms: u64, samples: u32) -> Option<Area> {
        let mut out: Option<Area> = None;
        for i in 0..samples.max(1) {
            let t = span_ms as f32 / 1000.0 * i as f32 / samples.max(1) as f32;
            for n in &self.nodes {
                self.node_bounds(n, t, Transform::identity(), Ctx::default(), &mut out, 0);
            }
        }
        out
    }

    #[cfg(test)]
    fn node_bounds(
        &self,
        n: &Node,
        t: f32,
        ts: Transform,
        ctx: Ctx,
        out: &mut Option<Area>,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let v = self.values(n, t, &ctx);
        if v.opacity <= 0.02 {
            return;
        }
        let ts = ts.pre_concat(v.matrix);
        let ctx = v.ctx;
        match &n.shape {
            Shape::Group => {
                for c in &n.children {
                    self.node_bounds(c, t, ts, ctx, out, depth + 1);
                }
            }
            Shape::Text { x, y, size, text } => {
                if let Some(p) = text_box(*x, *y, *size, text).and_then(|p| p.transform(ts)) {
                    let b = p.bounds();
                    let a = Area {
                        x: b.left(),
                        y: b.top(),
                        w: b.width(),
                        h: b.height(),
                    };
                    *out = Some(out.map_or(a, |o| o.union(a)));
                }
            }
            _ => {
                let Some(path) = shape_path(&n.shape, v.r, v.size) else {
                    return;
                };
                let filled = matches!(resolved(ctx.fill, ctx.color), Fill::Color(c) if c.a * ctx.fill_opacity > 0.02);
                let stroked = matches!(resolved(ctx.stroke, ctx.color), Fill::Color(c) if c.a * ctx.stroke_opacity > 0.02);
                if !filled && !stroked {
                    return;
                }
                let Some(p) = path.transform(ts) else { return };
                let b = p.bounds();
                let pad = if stroked {
                    ctx.stroke_width / 2.0 * ts.sx.abs().max(ts.sy.abs()).max(0.0)
                } else {
                    0.0
                };
                let a = Area {
                    x: b.left() - pad,
                    y: b.top() - pad,
                    w: b.width() + 2.0 * pad,
                    h: b.height() + 2.0 * pad,
                };
                *out = Some(out.map_or(a, |o| o.union(a)));
            }
        }
    }

    /// Draws the picture at `t` ms into `target`, mapping `area` (picture units) onto the
    /// whole target, at `opacity`. `crisp`: axis-aligned rectangles without smoothing.
    pub fn draw(
        &self,
        t_ms: f64,
        target: &mut PixmapMut,
        area: Area,
        opacity: f32,
        crisp: bool,
        s: &mut Scratch,
    ) {
        let (w, h) = (target.width() as f32, target.height() as f32);
        let ts = Transform::from_scale(w / area.w, h / area.h).pre_translate(-area.x, -area.y);
        let t = (t_ms / 1000.0) as f32;
        if opacity >= 0.999 {
            for n in &self.nodes {
                self.draw_node(n, t, ts, Ctx::default(), target, crisp, s, 0);
            }
            return;
        }
        let Some(mut layer) = take_layer(s, target.width(), target.height()) else {
            return;
        };
        for n in &self.nodes {
            self.draw_node(n, t, ts, Ctx::default(), &mut layer.as_mut(), crisp, s, 1);
        }
        let paint = PixmapPaint {
            opacity: opacity.clamp(0.0, 1.0),
            ..Default::default()
        };
        target.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), None);
        s.layers.push(layer);
    }

    /// Draws only some of its parts (a range of them, bottom first) at `t_ms`, as `draw` does at
    /// full opacity: the picture is those parts drawn one range after the other, in order.
    pub fn draw_parts(
        &self,
        parts: std::ops::Range<usize>,
        t_ms: f64,
        target: &mut PixmapMut,
        area: Area,
        crisp: bool,
        s: &mut Scratch,
    ) {
        let (w, h) = (target.width() as f32, target.height() as f32);
        let ts = Transform::from_scale(w / area.w, h / area.h).pre_translate(-area.x, -area.y);
        let t = (t_ms / 1000.0) as f32;
        for n in self.nodes.get(parts).unwrap_or_default() {
            self.draw_node(n, t, ts, Ctx::default(), target, crisp, s, 0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_node(
        &self,
        n: &Node,
        t: f32,
        ts: Transform,
        ctx: Ctx,
        target: &mut PixmapMut,
        crisp: bool,
        s: &mut Scratch,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let v = self.values(n, t, &ctx);
        if v.opacity <= 0.002 {
            return;
        }
        let ts = ts.pre_concat(v.matrix);
        if let Some(clip) = &n.clip {
            let (w, h) = (target.width(), target.height());
            let (Some(mask), Some(mut layer)) =
                (self.clip_mask(clip, t, ts, w, h), take_layer(s, w, h))
            else {
                return;
            };
            self.paint_node(n, &v, t, ts, &mut layer.as_mut(), crisp, s, depth);
            target.draw_pixmap(
                0,
                0,
                layer.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                Some(&mask),
            );
            s.layers.push(layer);
            return;
        }
        self.paint_node(n, &v, t, ts, target, crisp, s, depth);
    }

    /// Draws a node whose values are known, with its transform applied.
    #[allow(clippy::too_many_arguments)]
    fn paint_node(
        &self,
        n: &Node,
        v: &Values,
        t: f32,
        ts: Transform,
        target: &mut PixmapMut,
        crisp: bool,
        s: &mut Scratch,
        depth: usize,
    ) {
        let ctx = v.ctx;
        match &n.shape {
            Shape::Group => {
                if v.opacity >= 0.999 || n.children.len() < 2 {
                    // One child: its own opacity carries the group's.
                    for c in &n.children {
                        let mut cctx = ctx;
                        if v.opacity < 0.999 {
                            cctx.fill_opacity *= v.opacity;
                            cctx.stroke_opacity *= v.opacity;
                        }
                        self.draw_node(c, t, ts, cctx, target, crisp, s, depth + 1);
                    }
                    return;
                }
                let Some(mut layer) = take_layer(s, target.width(), target.height()) else {
                    return;
                };
                for c in &n.children {
                    self.draw_node(c, t, ts, ctx, &mut layer.as_mut(), crisp, s, depth + 1);
                }
                let paint = PixmapPaint {
                    opacity: v.opacity,
                    ..Default::default()
                };
                target.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), None);
                s.layers.push(layer);
            }
            Shape::Text { x, y, size, text } => {
                let Fill::Color(c) = resolved(ctx.fill, ctx.color) else {
                    return;
                };
                let a = c.a * ctx.fill_opacity * v.opacity;
                if a <= 0.002 {
                    return;
                }
                if let Some(f) = s.font.get_or_insert_with(super::font::Font::system) {
                    let dx = ts.sx * x + ts.kx * y + ts.tx;
                    let dy = ts.ky * x + ts.sy * y + ts.ty;
                    let px = size * ts.sx.abs().max(ts.sy.abs());
                    f.draw(
                        target,
                        text,
                        dx,
                        dy,
                        px,
                        [u8c(c.r), u8c(c.g), u8c(c.b), u8c(a)],
                    );
                }
            }
            shape => {
                let Some(path) = shape_path(shape, v.r, v.size) else {
                    return;
                };
                let aligned = crisp
                    && matches!(shape, Shape::Rect { rx, .. } if *rx == 0.0)
                    && ts.is_scale_translate();
                if let Fill::Color(c) = resolved(ctx.fill, ctx.color) {
                    let a = c.a * ctx.fill_opacity * v.opacity;
                    if a > 0.002 {
                        let mut p = Paint {
                            anti_alias: !aligned,
                            ..Default::default()
                        };
                        p.set_color_rgba8(u8c(c.r), u8c(c.g), u8c(c.b), u8c(a));
                        target.fill_path(&path, &p, FillRule::Winding, ts, None);
                    }
                }
                if let Fill::Color(c) = resolved(ctx.stroke, ctx.color) {
                    let a = c.a * ctx.stroke_opacity * v.opacity;
                    if a > 0.002 && ctx.stroke_width > 0.0 {
                        let mut p = Paint::default();
                        p.set_color_rgba8(u8c(c.r), u8c(c.g), u8c(c.b), u8c(a));
                        let stroke = Stroke {
                            width: ctx.stroke_width,
                            line_cap: ctx.line_cap,
                            line_join: ctx.line_join,
                            ..Default::default()
                        };
                        target.stroke_path(&path, &p, &stroke, ts, None);
                    }
                }
            }
        }
    }

    /// A node's values at time t: its own, its animations' and what it inherits.
    fn values(&self, n: &Node, t: f32, parent: &Ctx) -> Values {
        let mut spec = n.spec.clone();
        for a in &n.anims {
            let Some(frames) = self.keyframes.get(&a.name) else {
                continue;
            };
            let Some(p) = a.progress(t) else { continue };
            for prop in [
                Prop::Transform,
                Prop::Opacity,
                Prop::Fill,
                Prop::Stroke,
                Prop::FillOpacity,
                Prop::StrokeOpacity,
                Prop::StrokeWidth,
                Prop::R,
                Prop::Width,
                Prop::Height,
            ] {
                if let Some(v) = sample(frames, prop, p, a.timing, &n.spec, n, parent) {
                    spec.set(prop, &v);
                }
            }
        }
        let ctx = Ctx {
            fill: spec.fill.unwrap_or(parent.fill),
            stroke: spec.stroke.unwrap_or(parent.stroke),
            fill_opacity: spec.fill_opacity.unwrap_or(parent.fill_opacity),
            stroke_opacity: spec.stroke_opacity.unwrap_or(parent.stroke_opacity),
            stroke_width: spec.stroke_width.unwrap_or(parent.stroke_width),
            color: spec.color.unwrap_or(parent.color),
            line_cap: spec.line_cap.unwrap_or(parent.line_cap),
            line_join: spec.line_join.unwrap_or(parent.line_join),
        };
        let (ox, oy) = n.origin;
        let matrix = match &spec.transform {
            Some(list) if !list.is_empty() => Transform::from_translate(ox, oy)
                .pre_concat(list_matrix(list))
                .pre_translate(-ox, -oy),
            _ => Transform::identity(),
        }
        .pre_translate(n.offset.0, n.offset.1);
        Values {
            opacity: spec.opacity.unwrap_or(1.0),
            matrix,
            ctx,
            r: spec.r.unwrap_or(match n.shape {
                Shape::Circle { r, .. } => r,
                _ => 0.0,
            }),
            size: (spec.width, spec.height),
        }
    }

    /// The mask a clip-path's shapes make, in the clipped element's units at its transform.
    fn clip_mask(
        &self,
        clip: &[Node],
        t: f32,
        ts: Transform,
        w: u32,
        h: u32,
    ) -> Option<tiny_skia::Mask> {
        let mut mask = tiny_skia::Mask::new(w, h)?;
        for c in clip {
            let v = self.values(c, t, &Ctx::default());
            if let Some(path) = shape_path(&c.shape, v.r, v.size) {
                mask.fill_path(&path, FillRule::Winding, true, ts.pre_concat(v.matrix));
            }
        }
        Some(mask)
    }
}

struct Values {
    opacity: f32,
    matrix: Transform,
    ctx: Ctx,
    r: f32,
    /// A rectangle's animated width and height.
    size: (Option<f32>, Option<f32>),
}

fn u8c(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn take_layer(s: &mut Scratch, w: u32, h: u32) -> Option<Pixmap> {
    match s
        .layers
        .iter()
        .position(|l| l.width() == w && l.height() == h)
    {
        Some(i) => {
            let mut l = s.layers.swap_remove(i);
            l.fill(tiny_skia::Color::TRANSPARENT);
            Some(l)
        }
        None => Pixmap::new(w, h),
    }
}

fn visit(nodes: &[Node], f: &mut impl FnMut(&Node)) {
    for n in nodes {
        f(n);
        visit(&n.children, f);
    }
}

/// A property's value at progress p, from the keyframes that set it (and the element's own
/// value where the first or last keyframe doesn't).
fn sample(
    frames: &[Frame],
    prop: Prop,
    p: f32,
    timing: Timing,
    spec: &Specified,
    n: &Node,
    parent: &Ctx,
) -> Option<Val> {
    let set: Vec<(f32, &Val, Option<Timing>)> = frames
        .iter()
        .filter_map(|f| {
            f.props
                .iter()
                .find(|(q, _)| *q == prop)
                .map(|(_, v)| (f.at, v, f.timing))
        })
        .collect();
    if set.is_empty() {
        return None;
    }
    let base = || -> Val {
        match prop {
            Prop::Transform => Val::Tf(spec.transform.clone().unwrap_or_default()),
            Prop::Opacity => Val::Num(spec.opacity.unwrap_or(1.0)),
            Prop::Fill => Val::Paint(spec.fill.unwrap_or(parent.fill)),
            Prop::Stroke => Val::Paint(spec.stroke.unwrap_or(parent.stroke)),
            Prop::FillOpacity => Val::Num(spec.fill_opacity.unwrap_or(parent.fill_opacity)),
            Prop::StrokeOpacity => Val::Num(spec.stroke_opacity.unwrap_or(parent.stroke_opacity)),
            Prop::StrokeWidth => Val::Num(spec.stroke_width.unwrap_or(parent.stroke_width)),
            Prop::R => Val::Num(spec.r.unwrap_or(match n.shape {
                Shape::Circle { r, .. } => r,
                _ => 0.0,
            })),
            Prop::Width => Val::Num(spec.width.unwrap_or(match n.shape {
                Shape::Rect { w, .. } => w,
                _ => 0.0,
            })),
            Prop::Height => Val::Num(spec.height.unwrap_or(match n.shape {
                Shape::Rect { h, .. } => h,
                _ => 0.0,
            })),
        }
    };
    let first = set[0];
    let last = set[set.len() - 1];
    let start: (f32, Val, Option<Timing>) = if first.0 > 0.0 {
        (0.0, base(), None)
    } else {
        (first.0, first.1.clone(), first.2)
    };
    let end: (f32, Val, Option<Timing>) = if last.0 < 1.0 {
        (1.0, base(), None)
    } else {
        (last.0, last.1.clone(), last.2)
    };
    let mut pts: Vec<(f32, Val, Option<Timing>)> = vec![start];
    for (at, v, tm) in &set {
        if *at > 0.0 && *at < 1.0 {
            pts.push((*at, (*v).clone(), *tm));
        }
    }
    pts.push(end);
    let i = pts
        .iter()
        .rposition(|x| x.0 <= p)
        .unwrap_or(0)
        .min(pts.len() - 2);
    let (a, b) = (&pts[i], &pts[i + 1]);
    let span = b.0 - a.0;
    let local = if span <= 0.0 {
        1.0
    } else {
        ((p - a.0) / span).clamp(0.0, 1.0)
    };
    let k = a.2.unwrap_or(timing).ease(local);
    Some(lerp_val(&a.1, &b.1, k))
}

fn shape_path(
    shape: &Shape,
    r_now: f32,
    size_now: (Option<f32>, Option<f32>),
) -> Option<tiny_skia::Path> {
    match *shape {
        Shape::Group | Shape::Text { .. } => None,
        Shape::Rect { x, y, w, h, rx, ry } => {
            let (w, h) = (size_now.0.unwrap_or(w), size_now.1.unwrap_or(h));
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            if rx <= 0.0 && ry <= 0.0 {
                return Some(PathBuilder::from_rect(tiny_skia::Rect::from_xywh(
                    x, y, w, h,
                )?));
            }
            let rx = rx.min(w / 2.0);
            let ry = ry.min(h / 2.0);
            let k = 0.552_284_8;
            let mut pb = PathBuilder::new();
            pb.move_to(x + rx, y);
            pb.line_to(x + w - rx, y);
            pb.cubic_to(
                x + w - rx + rx * k,
                y,
                x + w,
                y + ry - ry * k,
                x + w,
                y + ry,
            );
            pb.line_to(x + w, y + h - ry);
            pb.cubic_to(
                x + w,
                y + h - ry + ry * k,
                x + w - rx + rx * k,
                y + h,
                x + w - rx,
                y + h,
            );
            pb.line_to(x + rx, y + h);
            pb.cubic_to(
                x + rx - rx * k,
                y + h,
                x,
                y + h - ry + ry * k,
                x,
                y + h - ry,
            );
            pb.line_to(x, y + ry);
            pb.cubic_to(x, y + ry - ry * k, x + rx - rx * k, y, x + rx, y);
            pb.close();
            pb.finish()
        }
        Shape::Circle { cx, cy, .. } => {
            if r_now <= 0.0 {
                return None;
            }
            PathBuilder::from_circle(cx, cy, r_now)
        }
        Shape::Ellipse { cx, cy, rx, ry } => PathBuilder::from_oval(tiny_skia::Rect::from_xywh(
            cx - rx,
            cy - ry,
            rx * 2.0,
            ry * 2.0,
        )?),
        Shape::Path(ref p) => Some(p.clone()),
    }
}

struct Builder<'a, 'i> {
    rules: Vec<Rule>,
    ids: HashMap<&'a str, roxmltree::Node<'a, 'i>>,
    view: Area,
    /// Keyframes that use var(), as text.
    raw_keyframes: HashMap<String, String>,
    /// Those keyframes read with one element's custom properties, by a name of their own.
    own_keyframes: std::cell::RefCell<HashMap<String, Vec<Frame>>>,
}

impl<'a, 'i> Builder<'a, 'i> {
    /// `vars`: the custom properties the element inherits.
    fn node(
        &self,
        el: roxmltree::Node<'a, 'i>,
        depth: usize,
        vars: &HashMap<String, String>,
    ) -> Option<Node> {
        if !el.is_element() || depth > MAX_DEPTH {
            return None;
        }
        let tag = el.tag_name().name();
        if !matches!(
            tag,
            "g" | "a"
                | "svg"
                | "switch"
                | "use"
                | "rect"
                | "circle"
                | "ellipse"
                | "line"
                | "polygon"
                | "polyline"
                | "path"
                | "text"
        ) {
            return None;
        }
        let f = |k: &str| el.attribute(k).and_then(num);
        // The cascade: presentation attributes, then matching rules by specificity and order,
        // then the style attribute.
        let id = el.attribute("id");
        let classes: Vec<&str> = el
            .attribute("class")
            .map(|c| c.split_whitespace().collect())
            .unwrap_or_default();
        let mut ds: Vec<(String, String)> = vec![];
        for k in [
            "fill",
            "stroke",
            "stroke-width",
            "opacity",
            "fill-opacity",
            "stroke-opacity",
            "transform",
            "transform-origin",
            "transform-box",
            "clip-path",
            "color",
            "stroke-linecap",
            "stroke-linejoin",
            "display",
            "visibility",
        ] {
            if let Some(v) = el.attribute(k) {
                ds.push((k.to_string(), v.to_string()));
            }
        }
        let mut matched: Vec<((usize, usize, usize), usize, &Rule)> = vec![];
        for (i, r) in self.rules.iter().enumerate() {
            if let Some(spec) = r
                .selectors
                .iter()
                .filter(|c| c.matches(tag, id, &classes))
                .map(Compound::specificity)
                .max()
            {
                matched.push((spec, i, r));
            }
        }
        matched.sort_by_key(|m| (m.0, m.1));
        for (_, _, r) in matched {
            ds.extend(r.decls.iter().cloned());
        }
        if let Some(st) = el.attribute("style") {
            ds.extend(decls(st));
        }
        // Custom properties: inherited, then this element's own; var() and calc() in its values
        // are read with them.
        let mut vars = vars.clone();
        for (k, v) in &ds {
            if k.starts_with("--") {
                vars.insert(k.clone(), v.trim().to_string());
            }
        }
        let vars = &vars;
        let mut offset = (0.0, 0.0);
        let mut children = vec![];
        let shape = match tag {
            "g" | "a" | "svg" | "switch" => {
                children = el
                    .children()
                    .filter_map(|c| self.node(c, depth + 1, vars))
                    .collect();
                Shape::Group
            }
            "use" => {
                let href = el
                    .attribute("href")
                    .or_else(|| el.attribute(("http://www.w3.org/1999/xlink", "href")))?;
                let target = self.ids.get(href.strip_prefix('#')?)?;
                children = self.node(*target, depth + 1, vars).into_iter().collect();
                offset = (f("x").unwrap_or(0.0), f("y").unwrap_or(0.0));
                Shape::Group
            }
            "rect" => Shape::Rect {
                x: f("x").unwrap_or(0.0),
                y: f("y").unwrap_or(0.0),
                w: f("width")?,
                h: f("height")?,
                rx: f("rx").or(f("ry")).unwrap_or(0.0),
                ry: f("ry").or(f("rx")).unwrap_or(0.0),
            },
            "circle" => Shape::Circle {
                cx: f("cx").unwrap_or(0.0),
                cy: f("cy").unwrap_or(0.0),
                r: f("r").unwrap_or(0.0),
            },
            "ellipse" => Shape::Ellipse {
                cx: f("cx").unwrap_or(0.0),
                cy: f("cy").unwrap_or(0.0),
                rx: f("rx")?,
                ry: f("ry")?,
            },
            "line" => {
                let mut pb = PathBuilder::new();
                pb.move_to(f("x1").unwrap_or(0.0), f("y1").unwrap_or(0.0));
                pb.line_to(f("x2").unwrap_or(0.0), f("y2").unwrap_or(0.0));
                Shape::Path(pb.finish()?)
            }
            "polygon" | "polyline" => {
                let pts: Vec<f32> = el
                    .attribute("points")?
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter_map(num)
                    .collect();
                let mut pb = PathBuilder::new();
                for (i, p) in pts.as_chunks::<2>().0.iter().enumerate() {
                    if i == 0 {
                        pb.move_to(p[0], p[1]);
                    } else {
                        pb.line_to(p[0], p[1]);
                    }
                }
                if tag == "polygon" {
                    pb.close();
                }
                Shape::Path(pb.finish()?)
            }
            "path" => Shape::Path(path_data(el.attribute("d")?)?),
            "text" => {
                let text = el
                    .descendants()
                    .filter(|c| c.is_text())
                    .filter_map(|c| c.text())
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.is_empty() {
                    return None;
                }
                let size = std::iter::successors(Some(el), |e| e.parent_element())
                    .find_map(|e| e.attribute("font-size").and_then(num))
                    .unwrap_or(16.0);
                Shape::Text {
                    x: f("x").unwrap_or(0.0),
                    y: f("y").unwrap_or(0.0),
                    size,
                    text,
                }
            }
            _ => return None,
        };
        let mut spec = Specified::default();
        let mut origin: Option<String> = None;
        let mut own_box = false;
        let mut clip_ref: Option<String> = None;
        let mut anims: Vec<Anim> = vec![];
        for (k, v) in &ds {
            let v = &with_vars(v, vars);
            match k.as_str() {
                "display" if v == "none" => return None,
                "color" => {
                    if let Some(Fill::Color(c)) = paint(v) {
                        spec.color = Some(c);
                    }
                }
                "stroke-linecap" => {
                    spec.line_cap = match v.trim() {
                        "round" => Some(tiny_skia::LineCap::Round),
                        "square" => Some(tiny_skia::LineCap::Square),
                        "butt" => Some(tiny_skia::LineCap::Butt),
                        _ => spec.line_cap,
                    }
                }
                "stroke-linejoin" => {
                    spec.line_join = match v.trim() {
                        "round" => Some(tiny_skia::LineJoin::Round),
                        "bevel" => Some(tiny_skia::LineJoin::Bevel),
                        "miter" | "miter-clip" | "arcs" => Some(tiny_skia::LineJoin::Miter),
                        _ => spec.line_join,
                    }
                }
                "visibility" if v == "hidden" || v == "collapse" => spec.opacity = Some(0.0),
                "transform-origin" => origin = Some(v.clone()),
                // An element's own box (SVG has no content or border box: its fill box).
                "transform-box" => own_box = v.trim() != "view-box",
                "clip-path" => clip_ref = Some(v.clone()),
                "animation" => anims = split_top(v, ',').into_iter().map(shorthand).collect(),
                "animation-name" => each(&mut anims, v, |a, s| a.name = s.trim().to_string(), true),
                "animation-duration" => each(
                    &mut anims,
                    v,
                    |a, s| a.dur = time(s).unwrap_or(a.dur),
                    false,
                ),
                "animation-delay" => each(
                    &mut anims,
                    v,
                    |a, s| a.delay = time(s).unwrap_or(a.delay),
                    false,
                ),
                "animation-iteration-count" => each(
                    &mut anims,
                    v,
                    |a, s| {
                        a.iters = if s.trim() == "infinite" {
                            f32::INFINITY
                        } else {
                            s.trim().parse().unwrap_or(a.iters)
                        }
                    },
                    false,
                ),
                "animation-direction" => each(
                    &mut anims,
                    v,
                    |a, s| a.dir = direction(s).unwrap_or(Dir::Normal),
                    false,
                ),
                "animation-fill-mode" => each(
                    &mut anims,
                    v,
                    |a, s| {
                        fill_mode(s, a);
                    },
                    false,
                ),
                "animation-timing-function" => each(
                    &mut anims,
                    v,
                    |a, s| a.timing = Timing::parse(s).unwrap_or(a.timing),
                    false,
                ),
                _ => {
                    if let Some(p) = Prop::from_name(k)
                        && let Some(val) = p.parse(v)
                    {
                        spec.set(p, &val);
                    }
                }
            }
        }
        if tag == "rect" || tag == "path" {
            spec.r = None;
        }
        anims.retain(|a| !a.name.is_empty() && a.name != "none");
        let clip = clip_ref.and_then(|r| self.clip(&r, depth, vars));
        // Keyframes that use var(), read with this element's custom properties.
        for a in &mut anims {
            if let Some(raw) = self.raw_keyframes.get(&a.name) {
                let body = with_vars(raw, vars);
                let name = format!("{}\u{1f}{body}", a.name);
                self.own_keyframes
                    .borrow_mut()
                    .entry(name.clone())
                    .or_insert_with(|| parse_keyframes(&body));
                a.name = name;
            }
        }
        let mut node = Node {
            shape,
            spec,
            origin: (0.0, 0.0),
            offset,
            anims,
            children,
            clip,
        };
        // transform-origin is in the viewBox's units, or (transform-box: fill-box) within the
        // element's own box, whose top-left is also the origin when none is given.
        let reference = if own_box { fill_box_of(&node) } else { None };
        node.origin = match (origin, reference) {
            (Some(o), Some(b)) => self.origin(&o, b),
            (None, Some(b)) => (b.x, b.y),
            (Some(o), None) => self.origin(
                &o,
                Area {
                    x: 0.0,
                    y: 0.0,
                    w: self.view.w,
                    h: self.view.h,
                },
            ),
            (None, None) => (0.0, 0.0),
        };
        Some(node)
    }

    /// The shapes of the clipPath a clip-path value names (`url(#id)`).
    fn clip(&self, v: &str, depth: usize, vars: &HashMap<String, String>) -> Option<Vec<Node>> {
        let id = v
            .trim()
            .strip_prefix("url(")?
            .strip_suffix(')')?
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .strip_prefix('#')?;
        let el = self.ids.get(id)?;
        if el.tag_name().name() != "clipPath" {
            return None;
        }
        let shapes: Vec<Node> = el
            .children()
            .filter_map(|c| self.node(c, depth + 1, vars))
            .collect();
        (!shapes.is_empty()).then_some(shapes)
    }

    /// transform-origin: lengths, percentages or keywords within the reference box `b`.
    fn origin(&self, v: &str, b: Area) -> (f32, f32) {
        let parts: Vec<&str> = v.split_whitespace().collect();
        let one = |s: &str, size: f32| -> f32 {
            match s {
                "left" | "top" => 0.0,
                "center" => size / 2.0,
                "right" | "bottom" => size,
                _ => match s.strip_suffix('%') {
                    Some(p) => p.parse::<f32>().unwrap_or(0.0) / 100.0 * size,
                    None => num(s).unwrap_or(0.0),
                },
            }
        };
        let (x, y) = match parts.as_slice() {
            [y @ ("top" | "bottom")] => (b.w / 2.0, one(y, b.h)),
            [x] => (one(x, b.w), b.h / 2.0),
            [x, y, ..] => {
                // "top left" and "left top" both work.
                let (x, y) = if matches!(*x, "top" | "bottom") || matches!(*y, "left" | "right") {
                    (y, x)
                } else {
                    (x, y)
                };
                (one(x, b.w), one(y, b.h))
            }
            _ => (0.0, 0.0),
        };
        (b.x + x, b.y + y)
    }
}

/// `v` with each var(--name, fallback) replaced by the custom property (or the fallback) and
/// each calc() of two numbers worked out.
fn with_vars(v: &str, vars: &HashMap<String, String>) -> String {
    if !v.contains("var(") && !v.contains("calc(") {
        return v.to_string();
    }
    let mut s = v.to_string();
    // Innermost first; a value can name another property (a few levels at most).
    for _ in 0..8 {
        let Some(at) = s.rfind("var(") else { break };
        let Some(len) = s[at + 4..].find(')') else {
            break;
        };
        let inner = &s[at + 4..at + 4 + len];
        let (name, fallback) = match inner.split_once(',') {
            Some((n, f)) => (n.trim(), f.trim()),
            None => (inner.trim(), ""),
        };
        let value = vars.get(name).map_or(fallback, String::as_str).to_string();
        s.replace_range(at..at + 4 + len + 1, &value);
    }
    for _ in 0..8 {
        let Some(at) = s.rfind("calc(") else { break };
        let Some(len) = s[at + 5..].find(')') else {
            break;
        };
        let value = calc(&s[at + 5..at + 5 + len]).unwrap_or_default();
        s.replace_range(at..at + 5 + len + 1, &value);
    }
    s
}

/// One calc() of a number or of two numbers and an operator ("-12px * 0.8" is "-9.6px").
fn calc(e: &str) -> Option<String> {
    let parts: Vec<&str> = e.split_whitespace().collect();
    let px = e.contains("px");
    let v = match parts.as_slice() {
        [a] => num(a)?,
        [a, op, b] => {
            let (a, b) = (num(a)?, num(b)?);
            match *op {
                "+" => a + b,
                "-" => a - b,
                "*" => a * b,
                "/" if b != 0.0 => a / b,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(if px { format!("{v}px") } else { v.to_string() })
}

/// A node's box in its own units as drawn without animations (transform-box: fill-box).
fn fill_box_of(n: &Node) -> Option<Area> {
    let area = |p: tiny_skia::Path| {
        let b = p.bounds();
        Area {
            x: b.left(),
            y: b.top(),
            w: b.width(),
            h: b.height(),
        }
    };
    match &n.shape {
        Shape::Group => n
            .children
            .iter()
            .filter_map(|c| {
                let b = fill_box_of(c)?;
                let r = tiny_skia::Rect::from_xywh(b.x, b.y, b.w.max(1e-3), b.h.max(1e-3))?;
                PathBuilder::from_rect(r)
                    .transform(static_matrix(c))
                    .map(area)
            })
            .reduce(Area::union),
        Shape::Text { x, y, size, text } => text_box(*x, *y, *size, text).map(area),
        shape => {
            let r = n.spec.r.unwrap_or(match shape {
                Shape::Circle { r, .. } => *r,
                _ => 0.0,
            });
            shape_path(shape, r, (n.spec.width, n.spec.height)).map(area)
        }
    }
}

/// A node's own transform without animations: about its origin, then a use element's x/y.
fn static_matrix(n: &Node) -> Transform {
    let (ox, oy) = n.origin;
    match &n.spec.transform {
        Some(list) if !list.is_empty() => Transform::from_translate(ox, oy)
            .pre_concat(list_matrix(list))
            .pre_translate(-ox, -oy),
        _ => Transform::identity(),
    }
    .pre_translate(n.offset.0, n.offset.1)
}

/// The box a line of text takes: 0.6 em a character, an em high around the baseline.
fn text_box(x: f32, y: f32, size: f32, text: &str) -> Option<tiny_skia::Path> {
    let w = size * 0.6 * text.chars().count() as f32;
    Some(PathBuilder::from_rect(tiny_skia::Rect::from_xywh(
        x,
        y - size * 0.8,
        w.max(0.01),
        size.max(0.01),
    )?))
}

/// Applies a comma-separated animation longhand to each animation (cycling the values);
/// `creates`: animation-name makes the list when there is none yet.
fn each(anims: &mut Vec<Anim>, v: &str, mut f: impl FnMut(&mut Anim, &str), creates: bool) {
    let vals = split_top(v, ',');
    if creates && anims.len() < vals.len() {
        anims.resize_with(vals.len(), Anim::default);
    }
    for (i, a) in anims.iter_mut().enumerate() {
        f(a, vals[i % vals.len()]);
    }
}

/// SVG path data: M L H V C S Q T Z (absolute and relative); arcs become straight lines.
fn path_data(d: &str) -> Option<tiny_skia::Path> {
    let mut toks: Vec<String> = vec![];
    let mut cur = String::new();
    for c in d.chars() {
        if c.is_ascii_alphabetic() && c != 'e' && c != 'E' {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
            toks.push(c.to_string());
        } else if c == ',' || c.is_whitespace() {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
        } else if (c == '-' && !cur.is_empty() && !cur.ends_with(['e', 'E']))
            || (c == '.' && cur.contains('.'))
        {
            toks.push(std::mem::take(&mut cur));
            cur.push(c);
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    let mut pb = PathBuilder::new();
    let (mut x, mut y, mut sx, mut sy) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let (mut cx2, mut cy2) = (0.0f32, 0.0f32);
    let mut prev = ' ';
    let mut cmd = ' ';
    let mut i = 0;
    let n = |i: &mut usize| -> Option<f32> {
        let v = toks.get(*i)?.parse::<f32>().ok()?;
        *i += 1;
        Some(v)
    };
    while i < toks.len() {
        if toks[i].len() == 1 && toks[i].chars().next()?.is_ascii_alphabetic() {
            cmd = toks[i].chars().next()?;
            i += 1;
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (x, y) } else { (0.0, 0.0) };
        match cmd.to_ascii_uppercase() {
            'M' => {
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.move_to(x, y);
                sx = x;
                sy = y;
                cmd = if rel { 'l' } else { 'L' };
            }
            'L' => {
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.line_to(x, y);
            }
            'H' => {
                x = ox + n(&mut i)?;
                pb.line_to(x, y);
            }
            'V' => {
                y = oy + n(&mut i)?;
                pb.line_to(x, y);
            }
            'C' => {
                let (x1, y1) = (ox + n(&mut i)?, oy + n(&mut i)?);
                let (x2, y2) = (ox + n(&mut i)?, oy + n(&mut i)?);
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.cubic_to(x1, y1, x2, y2, x, y);
                cx2 = x2;
                cy2 = y2;
            }
            'S' => {
                let (x1, y1) = if matches!(prev, 'C' | 'S') {
                    (2.0 * x - cx2, 2.0 * y - cy2)
                } else {
                    (x, y)
                };
                let (x2, y2) = (ox + n(&mut i)?, oy + n(&mut i)?);
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.cubic_to(x1, y1, x2, y2, x, y);
                cx2 = x2;
                cy2 = y2;
            }
            'Q' => {
                let (x1, y1) = (ox + n(&mut i)?, oy + n(&mut i)?);
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.quad_to(x1, y1, x, y);
                cx2 = x1;
                cy2 = y1;
            }
            'T' => {
                let (x1, y1) = if matches!(prev, 'Q' | 'T') {
                    (2.0 * x - cx2, 2.0 * y - cy2)
                } else {
                    (x, y)
                };
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.quad_to(x1, y1, x, y);
                cx2 = x1;
                cy2 = y1;
            }
            'A' => {
                for _ in 0..5 {
                    n(&mut i)?;
                }
                x = ox + n(&mut i)?;
                y = oy + n(&mut i)?;
                pb.line_to(x, y);
            }
            'Z' => {
                pb.close();
                x = sx;
                y = sy;
            }
            _ => return None,
        }
        prev = cmd.to_ascii_uppercase();
        if prev == 'Z' && i < toks.len() && !toks[i].chars().next()?.is_ascii_alphabetic() {
            return None;
        }
    }
    pb.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10">
      <defs><style>
        /* a comment */
        .bob { transform-origin: 5px 5px; animation: bob 1s infinite ease-in-out; }
        .blink { animation: blink 0.5s 0.25s infinite alternate; }
        #dot.blink { fill: #ff0000; }
        @keyframes bob { 0%, 100% { transform: translateY(0); } 50% { transform: translateY(2px); } }
        @keyframes blink { 0% { opacity: 0.5; } 100% { opacity: 1; } }
      </style><g id="px"><rect x="0" y="0" width="1" height="1"/></g></defs>
      <g class="bob" fill="#00ff00"><rect x="2" y="2" width="6" height="6"/></g>
      <circle id="dot" class="blink" cx="15" cy="5" r="2"/>
      <use href="#px" x="10" y="0" class="bob"/>
    </svg>"##;

    fn px(p: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let c = p.pixel(x, y).unwrap().demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    #[test]
    fn draws_the_cascade_and_moves_with_keyframes() {
        let d = Doc::parse(DEMO).unwrap();
        assert_eq!(
            d.view,
            Area {
                x: 0.0,
                y: 0.0,
                w: 20.0,
                h: 10.0
            }
        );
        assert!(d.animated());
        assert_eq!(d.period_ms(10_000), Some(1000));
        assert_eq!(d.warmup_ms(), 250);
        let mut s = Scratch::default();
        let mut p = Pixmap::new(200, 100).unwrap();
        // t=0: the green square at y 2..8 (x10 scale), the dot red at half opacity... not yet
        // started (delay 0.25s, no fill mode): full opacity.
        d.draw(0.0, &mut p.as_mut(), d.view, 1.0, true, &mut s);
        assert_eq!(px(&p, 50, 25), [0, 255, 0, 255]);
        assert_eq!(px(&p, 50, 85), [0, 0, 0, 0]);
        assert_eq!(px(&p, 150, 50), [255, 0, 0, 255]);
        // t=500ms: bob is at its lowest (+2 units = 20px).
        p.fill(tiny_skia::Color::TRANSPARENT);
        d.draw(500.0, &mut p.as_mut(), d.view, 1.0, true, &mut s);
        assert_eq!(px(&p, 50, 25), [0, 0, 0, 0]);
        assert_eq!(px(&p, 50, 85), [0, 255, 0, 255]);
        // blink: 0.25s into its 0.5s cycle (alternate, first run) = halfway, eased by the
        // default "ease" (0.80): opacity 0.5 + 0.5 * 0.80 = 0.90.
        let a = px(&p, 150, 50)[3];
        assert!((225..=235).contains(&a), "{a}");
        // The used pixel moved down with bob too, after its x/y offset.
        assert_eq!(px(&p, 105, 25)[3], 255);
    }

    #[test]
    fn a_picture_settles_when_its_animations_that_end_have_ended() {
        let svg = |style: &str, body: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><defs><style>{style}
                @keyframes fade {{ 0% {{ opacity: 0; }} 100% {{ opacity: 1; }} }}</style></defs>{body}</svg>"##
            )
        };
        // The endless ones repeat from the last delay on; DEMO: bob 1 s, blink 0.5 s alternating.
        let d = Doc::parse(DEMO).unwrap();
        assert_eq!(d.steady(10_000), Some((250, 1000)));
        // A finite one (1 s, twice, after 0.5 s) settles at 2.5 s; the endless one cycles on.
        let d = Doc::parse(&svg(
            ".a { animation: fade 1s 0.5s 2 forwards } .b { animation: fade 0.4s infinite }",
            r#"<rect class="a" width="2" height="2"/><rect class="b" x="4" width="2" height="2"/>"#,
        ))
        .unwrap();
        assert_eq!(d.steady(10_000), Some((2500, 400)));
        // Only finite ones: it stands still once they end.
        let d = Doc::parse(&svg(
            ".a { animation: fade 1s 2 forwards }",
            r#"<rect class="a" width="2" height="2"/>"#,
        ))
        .unwrap();
        assert_eq!(d.steady(10_000), Some((2000, 1)));
        // Nothing moves: always the same.
        let d = Doc::parse(&svg("", r#"<rect width="2" height="2"/>"#)).unwrap();
        assert_eq!(d.steady(10_000), Some((0, 1)));
        // Cycles that only meet after a long time (7 s and 11 s: 77 s) are no loop.
        let d = Doc::parse(&svg(
            ".a { animation: fade 7s infinite } .b { animation: fade 11s infinite }",
            r#"<rect class="a" width="2" height="2"/><rect class="b" x="4" width="2" height="2"/>"#,
        ))
        .unwrap();
        assert_eq!(d.steady(30_000), None);
        assert_eq!(d.steady(100_000), Some((0, 77_000)));
    }

    #[test]
    fn timing_functions_and_directions() {
        let e = Timing::parse("ease-in-out").unwrap();
        assert!((e.ease(0.5) - 0.5).abs() < 0.01);
        assert!(e.ease(0.25) < 0.25);
        let c = Timing::parse("cubic-bezier(.25,.1,.25,1)").unwrap();
        assert!((c.ease(1.0) - 1.0).abs() < 1e-3 && c.ease(0.0).abs() < 1e-3);
        assert_eq!(Timing::parse("steps(4, end)").unwrap().ease(0.3), 0.25);
        let a = shorthand("wave-expand 2s 0.5s infinite");
        assert_eq!((a.name.as_str(), a.dur, a.delay), ("wave-expand", 2.0, 0.5));
        assert!(a.iters.is_infinite());
        let b = shorthand("ant-blink 0.8s infinite alternate");
        assert_eq!(b.dir, Dir::Alternate);
        assert_eq!(b.cycle_ms(), 1600);
        assert!((b.progress(1.2).unwrap() - 0.5).abs() < 1e-4);
        let f = Anim {
            dur: 1.0,
            iters: 2.0,
            forwards: true,
            ..Anim::default()
        };
        assert_eq!(f.progress(5.0), Some(1.0));
        let g = Anim {
            dur: 1.0,
            iters: 1.0,
            ..Anim::default()
        };
        assert_eq!(g.progress(5.0), None);
        // "animation: x 1s 0 forwards": it never runs, and holds its start.
        let z = shorthand("x 1s 0 forwards");
        assert_eq!(z.iters, 0.0);
        assert_eq!(z.progress(0.0), Some(0.0));
        assert_eq!(z.progress(5.0), Some(0.0));
    }

    #[test]
    fn transform_lists_of_different_lengths_blend() {
        let a = Val::Tf(transform_list("scaleY(1)"));
        let b = Val::Tf(transform_list("scaleY(1.03) translateY(-1px)"));
        let Val::Tf(mid) = lerp_val(&a, &b, 0.5) else {
            panic!("a transform list")
        };
        assert_eq!(mid.len(), 2);
        let m = list_matrix(&mid);
        assert!((m.sy - 1.015).abs() < 1e-4, "{m:?}");
        assert!((m.ty - -0.5 * 1.015).abs() < 1e-4, "{m:?}");
    }

    #[test]
    fn transforms_interpolate_like_css() {
        let a = Val::Tf(transform_list("scale(1, 1) translateY(0)"));
        let b = Val::Tf(transform_list("scale(1.15, 0.85) translateY(2px)"));
        assert_eq!(
            lerp_val(&a, &b, 0.5),
            Val::Tf(vec![TFn::Scale(1.075, 0.925), TFn::Translate(0.0, 1.0)])
        );
        let none = Val::Tf(vec![]);
        let c = Val::Tf(transform_list("translate(4px, -6px) scale(0)"));
        assert_eq!(
            lerp_val(&c, &none, 1.0),
            Val::Tf(vec![TFn::Translate(0.0, 0.0), TFn::Scale(1.0, 1.0)])
        );
        assert_eq!(transform_list("rotate(15 1 10)").len(), 3);
        assert_eq!(
            paint("#DE886D"),
            Some(Fill::Color(Rgba {
                r: 222.0 / 255.0,
                g: 136.0 / 255.0,
                b: 109.0 / 255.0,
                a: 1.0
            }))
        );
        assert_eq!(paint("none"), Some(Fill::None));
    }

    #[test]
    fn odd_pictures_never_fail_the_drawing() {
        assert!(Doc::parse("not svg").is_err());
        assert!(Doc::parse("<html/>").is_err());
        let d = Doc::parse(r##"<svg xmlns="http://www.w3.org/2000/svg"><use href="#loop" id="loop"/><path d="M0 0 L10 10 A 1 1 0 0 1 5 5 Z"/><rect width="-1" height="2"/><style>a b { fill: red } @media x { .q { fill: red } }</style></svg>"##).unwrap();
        let mut p = Pixmap::new(10, 10).unwrap();
        d.draw(
            0.0,
            &mut p.as_mut(),
            d.view,
            0.5,
            false,
            &mut Scratch::default(),
        );
        assert!(!d.animated());
        assert_eq!(d.period_ms(1000), None);
    }

    /// Writes frames of the overlay's pictures as raw RGBA, for a look with ImageMagick:
    /// AT_FRAMES=/tmp/frames cargo test render_frames -- --ignored --nocapture
    #[test]
    #[ignore]
    fn render_frames() {
        let dir = std::path::PathBuf::from(std::env::var("AT_FRAMES").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "clawd-working-building",
            "clawd-celebrating",
            "clawd-working-beacon",
            "clawd-sleeping",
        ] {
            let svg = std::fs::read_to_string(format!("assets/clawd/{name}.svg")).unwrap();
            let d = Doc::parse(&svg).unwrap();
            let b = d.bounds(6000, 120).unwrap();
            println!(
                "{name}: view {:?} bounds {b:?} period {:?} warmup {}",
                d.view,
                d.period_ms(60_000),
                d.warmup_ms()
            );
            let mut s = Scratch::default();
            for (i, t) in [0.0, 150.0, 300.0, 450.0, 600.0, 900.0].iter().enumerate() {
                let mut p = Pixmap::new(256, 256).unwrap();
                d.draw(
                    *t + d.warmup_ms() as f64,
                    &mut p.as_mut(),
                    d.view,
                    1.0,
                    true,
                    &mut s,
                );
                std::fs::write(dir.join(format!("{name}-{i}.rgba")), p.data()).unwrap();
            }
        }
    }

    /// Each picture's extent over its loop (picture units), to choose the overlay's crop:
    /// AT_SVGS=assets/clawd cargo test picture_extents -- --ignored --nocapture
    #[test]
    #[ignore]
    fn picture_extents() {
        let svgs = std::env::var("AT_SVGS").unwrap_or_else(|_| "assets/clawd".into());
        let mut names: Vec<_> = std::fs::read_dir(svgs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "svg"))
            .collect();
        names.sort();
        for p in names {
            let d = Doc::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
            let span = d.period_ms(20_000).unwrap_or(6000).max(1000) + d.warmup_ms();
            if let Some(b) = d.bounds(span, 240) {
                println!(
                    "EXT {} {:.2} {:.2} {:.2} {:.2} {:?}",
                    p.file_stem().unwrap().to_string_lossy(),
                    b.x,
                    b.y,
                    b.x + b.w,
                    b.y + b.h,
                    d.period_ms(20_000)
                );
            }
        }
    }

    /// Every picture in a folder at a few moments, 256 px on black, as raw RGB, to compare with a
    /// browser's drawing: AT_FRAMES=/tmp/f AT_SVGS=assets/clawd cargo test render_all -- --ignored
    #[test]
    #[ignore]
    fn render_all() {
        let dir = std::path::PathBuf::from(std::env::var("AT_FRAMES").unwrap());
        let svgs = std::env::var("AT_SVGS").unwrap_or_else(|_| "assets/clawd".into());
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Scratch::default();
        for e in std::fs::read_dir(svgs).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_none_or(|x| x != "svg") {
                continue;
            }
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            let d = Doc::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
            for (i, t) in [0.0, 250.0, 500.0, 800.0, 1200.0, 1700.0]
                .iter()
                .enumerate()
            {
                let mut pm = Pixmap::new(256, 256).unwrap();
                pm.fill(tiny_skia::Color::BLACK);
                // Letterboxed like a browser (xMidYMid meet) on the square.
                let v = d.view;
                let side = v.w.max(v.h);
                let area = Area {
                    x: v.x - (side - v.w) / 2.0,
                    y: v.y - (side - v.h) / 2.0,
                    w: side,
                    h: side,
                };
                d.draw(*t, &mut pm.as_mut(), area, 1.0, false, &mut s);
                let rgb: Vec<u8> = pm
                    .data()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|c| [c[0], c[1], c[2]])
                    .collect();
                std::fs::write(dir.join(format!("{name}-{i}.rgb")), rgb).unwrap();
            }
        }
    }

    /// The overlay's crop at real size, sharp and smoothed:
    /// AT_FRAMES=/tmp/frames cargo test render_cells -- --ignored
    #[test]
    #[ignore]
    fn render_cells() {
        let dir = std::path::PathBuf::from(std::env::var("AT_FRAMES").unwrap());
        let area = Area {
            x: -4.0,
            y: -6.0,
            w: 29.0,
            h: 23.0,
        };
        let (w, h) = (81u32, 64u32);
        for name in [
            "clawd-sleeping",
            "clawd-working-building",
            "clawd-working-beacon",
            "clawd-celebrating",
        ] {
            let svg = std::fs::read_to_string(format!("assets/clawd/{name}.svg")).unwrap();
            let d = Doc::parse(&svg).unwrap();
            let mut s = Scratch::default();
            for crisp in [true, false] {
                for (i, t) in [0.0, 300.0, 520.0].iter().enumerate() {
                    let mut p = Pixmap::new(w, h).unwrap();
                    d.draw(
                        *t + d.warmup_ms() as f64,
                        &mut p.as_mut(),
                        area,
                        1.0,
                        crisp,
                        &mut s,
                    );
                    std::fs::write(
                        dir.join(format!(
                            "cell-{name}-{}-{i}.rgba",
                            if crisp { "c" } else { "s" }
                        )),
                        p.data(),
                    )
                    .unwrap();
                }
            }
        }
    }
}
