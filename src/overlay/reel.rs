//! Clawd's motion, drawn once: the frames of what is on screen go into one buffer (a sheet, cell
//! below cell) that the compositor holds, and each frame shown is only another cell of it.
//! Waking up to draw a frame costs several times what showing one that is there does. Loops too
//! long to keep are cut to a stretch whose end meets its start (see Art::beat).

use super::draw::{Art, Beat, Cell, Composer, Geometry, Labels, Rect, middle, timeless};
use std::time::Instant;

/// What all sheets kept take together, and so the most one may.
pub const ALL_BYTES: usize = 13 << 19;
/// A sheet is no taller than this (device px): what any graphics card takes.
const TALLEST: u32 = 8192;

/// How many frames of this size (device px) a sheet can keep.
pub fn room(size: (u32, u32)) -> usize {
    let one = size.0 as usize * size.1 as usize * 4;
    (ALL_BYTES / one.max(1)).min((TALLEST / size.1.max(1)) as usize)
}

/// A frame: its cell, and what it changed from the one before it (None: not known).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shot {
    cell: usize,
    dirty: Option<Rect>,
}

/// What to show now: a cell, and what of it is new after the one before.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Turn {
    pub cell: usize,
    pub dirty: Rect,
}

/// What the frames are drawn from.
pub struct Scene<'a> {
    pub scale: f32,
    pub geo: &'a Geometry,
    pub cells: &'a [Cell],
    pub labels: Labels,
    pub fps: u32,
}

pub struct Reel {
    /// Which sheet of the window's holds it.
    pub id: u32,
    beat: Beat,
    size: (u32, u32),
    shots: Vec<Shot>,
    /// When its first frame was shown (ms).
    start: i64,
    shown: Option<usize>,
    /// When the next frame is due, as it asked for: any other time means something happened.
    pub due: Option<Instant>,
}

impl Reel {
    /// Draws the frames of `beat`, `size` device px each; `put` takes each into its cell.
    pub fn draw(
        id: u32,
        beat: Beat,
        size: (u32, u32),
        art: &mut Art,
        sc: &Scene,
        put: &mut dyn FnMut(usize, &[u8]),
    ) -> Reel {
        let cells = timeless(sc.cells);
        let mut comp = Composer::default();
        let mut shots: Vec<Shot> = Vec::with_capacity(beat.frames);
        for k in 0..beat.frames {
            let dirty = art.compose(
                &mut comp,
                size,
                sc.scale,
                sc.geo,
                &cells,
                &[],
                None,
                sc.labels,
                sc.fps,
                middle(beat.first + k as i64, beat.step),
            );
            match shots.last() {
                // The same as the one before.
                Some(&s) if dirty.is_none() => shots.push(s),
                _ => {
                    put(k, comp.bytes());
                    // (Of the first, what changed from the last isn't known.)
                    let dirty = dirty.filter(|_| k > 0);
                    shots.push(Shot { cell: k, dirty });
                }
            }
        }
        Reel {
            id,
            beat,
            size,
            shots,
            start: 0,
            shown: None,
            due: None,
        }
    }

    /// Whether this is what is to be shown.
    pub fn plays(&self, beat: &Beat, size: (u32, u32)) -> bool {
        self.size == size && self.beat == *beat
    }

    pub fn bytes(&self) -> usize {
        self.size.0 as usize * self.size.1 as usize * 4 * self.shots.len()
    }

    /// From its first frame on, as the surface shows something else now.
    pub fn begin(&mut self, now: i64) {
        self.start = now;
        self.shown = None;
        self.due = None;
    }

    /// What to show at `now` (None: what is on screen), and how many ms until the next frame
    /// that looks different.
    pub fn turn(&mut self, now: i64) -> (Option<Turn>, u64) {
        let n = self.shots.len() as i64;
        let step = ((now - self.start) as f64 / self.beat.step).floor() as i64;
        let at = |s: i64| s.rem_euclid(n.max(1)) as usize;
        let Some(&shot) = self.shots.get(at(step)) else {
            return (None, 60_000);
        };
        let turn = (self.shown != Some(shot.cell)).then(|| {
            // Straight from the frame before: only what that one changed.
            let next = self.shown == Some(self.shots[at(step - 1)].cell);
            Turn {
                cell: shot.cell,
                dirty: (shot.dirty.filter(|_| next)).unwrap_or((
                    0,
                    0,
                    self.size.0 as i32,
                    self.size.1 as i32,
                )),
            }
        });
        self.shown = Some(shot.cell);
        // Frames that look the same are slept through.
        let mut next = step + 1;
        while next - step < n && self.shots[at(next)].cell == shot.cell {
            next += 1;
        }
        if self.shots[at(next)].cell == shot.cell {
            // A picture that doesn't move.
            return (turn, 60_000);
        }
        let at = self.start as f64 + next as f64 * self.beat.step;
        (turn, (at - now as f64).ceil().max(1.0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::super::agents::Agent;
    use super::super::draw::tests::cell;
    use super::super::sessions::State;
    use super::*;
    use crate::config::Pictures;

    const FPS: u32 = 15;

    fn agent(id: &str) -> Agent {
        Agent {
            id: id.into(),
            kind: "Explore".into(),
            what: "looks".into(),
            depth: 1,
            since: 0,
            end: None,
        }
    }

    /// Plays 10 s of these cells: every frame on screen must be the one drawn afresh. How many
    /// were drawn, and shown.
    fn play(cells: &[Cell], room: usize) -> (Beat, usize, usize) {
        let mut art = Art::new(&Pictures::default());
        let minis: Vec<usize> = cells.iter().map(|c| c.minis.len()).collect();
        let geo = Geometry::new(40, &minis, Labels::Never, true, false);
        let size = geo.size();
        let beat = art.beat(1.0, &geo, cells, FPS, room, 60_000).unwrap();
        assert!(beat.frames <= room, "{beat:?}");
        assert_eq!(art.beat(1.0, &geo, cells, FPS, room, 99_000), Some(beat));
        let sc = Scene {
            scale: 1.0,
            geo: &geo,
            cells,
            labels: Labels::Never,
            fps: FPS,
        };
        let one = (size.0 * size.1 * 4) as usize;
        let mut sheet = vec![0u8; one * beat.frames];
        let mut screen = vec![0u8; one];
        let mut drawn = 0;
        let mut r = Reel::draw(1, beat, size, &mut art, &sc, &mut |c, b| {
            sheet[c * one..][..one].copy_from_slice(b);
            drawn += 1;
        });
        let start = 1_000_000;
        r.begin(start);
        let (mut now, mut turns) = (start, 0);
        let mut other = Art::new(&Pictures::default());
        while now < start + 10_000 {
            let (t, wait) = r.turn(now);
            if let Some(t) = t {
                turns += 1;
                // Only what is said to be new reaches the screen.
                let (x, y, w, h) = t.dirty;
                for row in y..y + h {
                    let at = ((row as u32 * size.0) as usize + x as usize) * 4;
                    let n = w as usize * 4;
                    let from = &sheet[t.cell * one..][..one];
                    screen[at..at + n].copy_from_slice(&from[at..at + n]);
                }
            }
            let k = ((now - start) as f64 / beat.step) as i64 % beat.frames as i64;
            let mut comp = Composer::default();
            let at = middle(beat.first + k, beat.step);
            let still = timeless(cells);
            other.compose(
                &mut comp,
                size,
                1.0,
                &geo,
                &still,
                &[],
                None,
                Labels::Never,
                FPS,
                at,
            );
            assert!(screen == comp.bytes(), "frame {k} of {beat:?}");
            now += wait as i64;
        }
        (beat, drawn, turns)
    }

    #[test]
    fn frames_are_drawn_once_and_shown_at_the_full_rate() {
        let (b, drawn, turns) = play(&[cell(State::Working)], 33);
        assert_eq!((b.frames, drawn), (15, 15));
        assert!((148..=151).contains(&turns), "{turns}");
        for (state, fps) in [(State::Waiting, 10), (State::Limit, 10), (State::Done, 15)] {
            let (b, drawn, turns) = play(&[cell(state)], 26);
            assert!(drawn <= 26, "{state:?}: {drawn}");
            assert!(b.frames as f64 * b.step >= 1_400.0, "{state:?}: {b:?}");
            // (He stands still between two jumps.)
            assert!(turns >= 6 * fps, "{state:?}: {turns} {b:?}");
        }
    }

    #[test]
    fn a_sleeping_clawd_moves_and_a_still_picture_costs_nothing() {
        let (_, drawn, turns) = play(&[cell(State::Idle)], 34);
        assert!(drawn > 10 && turns > 50, "{drawn} {turns}");
        let mut art = Art::new(&Pictures {
            idle: "static-base".into(),
            ..Pictures::default()
        });
        let geo = Geometry::new(40, &[0], Labels::Never, true, false);
        let cells = [cell(State::Idle)];
        let beat = art.beat(1.0, &geo, &cells, FPS, 34, 60_000).unwrap();
        let sc = Scene {
            scale: 1.0,
            geo: &geo,
            cells: &cells,
            labels: Labels::Never,
            fps: FPS,
        };
        let mut r = Reel::draw(1, beat, geo.size(), &mut art, &sc, &mut |_, _| ());
        r.begin(0);
        assert!(r.turn(0).0.is_some());
        assert_eq!(r.turn(5_000), (None, 60_000));
    }

    #[test]
    fn subagents_move_with_him() {
        let mut c = cell(State::Working);
        c.minis = vec![agent("a"), agent("b")];
        let (b, drawn, turns) = play(&[c], 20);
        assert!(drawn <= 20 && turns >= 95, "{drawn} {turns} {b:?}");
    }

    #[test]
    fn what_moves_by_the_clock_is_not_kept() {
        let mut art = Art::new(&Pictures::default());
        let mut c = cell(State::Working);
        c.minis = vec![agent("a")];
        let geo = Geometry::new(40, &[1], Labels::Never, true, false);
        let mut beat = |c: &Cell, now| art.beat(1.0, &geo, std::slice::from_ref(c), FPS, 26, now);
        // Coming out of him; there; ended (it celebrates and fades).
        assert_eq!(beat(&c, 100), None);
        let there = beat(&c, 5_000).unwrap();
        // Another turn, another agent in its place: the same frames.
        c.since = 77;
        c.minis = vec![agent("z")];
        assert_eq!(beat(&c, 9_000), Some(there));
        c.count = 3;
        assert_ne!(beat(&c, 9_000).unwrap().key, there.key);
        c.minis[0].end = Some((super::super::agents::End::Finished, 9_000));
        assert_eq!(beat(&c, 9_100), None);
        assert_eq!(room((4000, 4000)), 0);
        assert_eq!(room((250, 197)), 34);
    }

    /// Every picture finds frames to keep at the usual size (a while, unoptimised).
    #[test]
    #[ignore]
    fn every_picture_can_be_kept() {
        let geo = Geometry::new(116, &[0], Labels::Never, true, false);
        let mut slow = 0;
        for name in super::super::pictures::names() {
            let p = Pictures {
                working: name.clone(),
                ..Pictures::default()
            };
            let mut art = Art::new(&p);
            let b = art.beat(1.7, &geo, &[cell(State::Working)], FPS, 34, 60_000);
            let b = b.unwrap_or_else(|| panic!("{name}"));
            slow += (b.step > 99.0) as usize;
        }
        assert!(slow < 60, "{slow}");
    }
}
