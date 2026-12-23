//! The overlay's window: a wlr-layer-shell surface on the overlay layer (above every window,
//! hidden while a fullscreen one is in front), never focused, drawn into shared memory. Clicks only land on Clawd:
//! the rest of the surface lets them through.

use super::draw::{Rect, clip, union};
use anyhow::{Context, Result, bail};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat,
    wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// Scroll distance (surface units) that counts as one wheel notch.
const NOTCH: f64 = 10.0;
/// A press that moves less than this (logical px) is a click, not a drag.
const DRAG_SLOP: f64 = 4.0;

/// Which corner the overlay hangs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    fn anchor(self) -> Anchor {
        match self {
            Corner::TopLeft => Anchor::Top | Anchor::Left,
            Corner::TopRight => Anchor::Top | Anchor::Right,
            Corner::BottomLeft => Anchor::Bottom | Anchor::Left,
            Corner::BottomRight => Anchor::Bottom | Anchor::Right,
        }
    }
    pub fn right(self) -> bool {
        matches!(self, Corner::TopRight | Corner::BottomRight)
    }
    pub fn bottom(self) -> bool {
        matches!(self, Corner::BottomLeft | Corner::BottomRight)
    }

    /// The corner nearest to the middle of the rectangle (x, y, w, h) on an output of size
    /// (ow, oh).
    pub fn nearest((x, y, w, h): (i32, i32, i32, i32), (ow, oh): (i32, i32)) -> Corner {
        match (2 * x + w > ow, 2 * y + h > oh) {
            (false, false) => Corner::TopLeft,
            (true, false) => Corner::TopRight,
            (false, true) => Corner::BottomLeft,
            (true, true) => Corner::BottomRight,
        }
    }
}

/// Where the overlay is: a corner and the distance from its two edges (logical px).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    pub corner: Corner,
    pub x: i32,
    pub y: i32,
}

impl Default for Place {
    /// Top right, below a maximized window's title bar and its close button.
    fn default() -> Self {
        Place {
            corner: Corner::TopRight,
            x: 16,
            y: 48,
        }
    }
}

impl Place {
    /// The top-left point on an output of size (w, h), for a surface of size (sw, sh).
    pub fn top_left(self, (w, h): (i32, i32), (sw, sh): (i32, i32)) -> (i32, i32) {
        let x = if self.corner.right() {
            w - sw - self.x
        } else {
            self.x
        };
        let y = if self.corner.bottom() {
            h - sh - self.y
        } else {
            self.y
        };
        (x, y)
    }

    /// The place that puts the point `inner` of a surface of size (sw, sh) (Clawd's top-left in
    /// it) at `at` on an output of size (w, h), hung from `corner`.
    pub fn keeping(
        at: (i32, i32),
        inner: (i32, i32),
        corner: Corner,
        (w, h): (i32, i32),
        (sw, sh): (i32, i32),
    ) -> Place {
        let (x, y) = (at.0 - inner.0, at.1 - inner.1);
        Place {
            corner,
            x: if corner.right() { w - sw - x } else { x },
            y: if corner.bottom() { h - sh - y } else { y },
        }
    }
}

/// What the pointer did on the overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiEvent {
    /// The pointer is at (x, y) on the surface, or left it.
    Hover(Option<(f64, f64)>),
    /// The left button went down at (x, y); a Click (or a drag) follows.
    Press(f64, f64),
    Click(f64, f64),
    DragStart,
    /// The overlay should move by (dx, dy) logical px.
    DragBy(f64, f64),
    DragEnd,
    /// The screen (or which one, or its scale) is another than before: placed and drawn anew.
    Screen,
    /// The surface was closed by the compositor (output gone): make a new one.
    Closed,
    /// The wheel turned over the overlay: notches, negative = up.
    Scroll(i32),
    /// The right button was pressed on the overlay.
    RightClick,
}

/// Of frames bigger than this (bytes), only two buffers are kept.
const BIG_BUFFER: u32 = 3 << 19;

struct Buffer {
    wl: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    abgr: bool,
    busy: Arc<AtomicBool>,
    /// What this buffer still lacks of the frame as composed (it held an older one meanwhile).
    pending: Option<Rect>,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        self.pool.destroy();
        self.unmap();
    }
}

impl Buffer {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<Wl>,
        w: u32,
        h: u32,
        format: wl_shm::Format,
        mapped: bool,
    ) -> Result<Buffer> {
        let stride = w * 4;
        let len = (stride * h) as usize;
        // SAFETY: plain syscalls; the fd is owned right away and the mapping checked.
        let fd = unsafe { libc::memfd_create(c"arch-tracker-overlay".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            bail!("ftruncate: {}", std::io::Error::last_os_error());
        }
        let (all, len) = (len, if mapped { len } else { 0 });
        let ptr = if !mapped {
            std::ptr::null_mut()
        } else {
            unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    // (Its pages at once: a new buffer is filled whole.)
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    fd.as_raw_fd(),
                    0,
                )
            }
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), all as i32, qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let wl = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            stride as i32,
            format,
            qh,
            busy.clone(),
        );
        Ok(Buffer {
            wl,
            pool,
            fd,
            ptr: ptr as *mut u8,
            len,
            w,
            h,
            abgr: format == wl_shm::Format::Abgr8888,
            busy,
            pending: Some((0, 0, w as i32, h as i32)),
        })
    }

    /// Nothing more is drawn into it: its pages no longer count as this process's.
    fn unmap(&mut self) {
        if self.len > 0 {
            // SAFETY: ptr/len come from the mmap in Buffer::new and are unmapped once.
            unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
            self.len = 0;
        }
    }

    fn bytes(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: the mapping lives until unmap() (len is 0 then), and the compositor only reads
        // it while busy, which callers check first (of a sheet: it reads another part).
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

struct Sheet {
    id: u32,
    buf: Buffer,
    /// How high a frame of it is.
    h: u32,
}

struct Surf {
    wl: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    frac: Option<WpFractionalScaleV1>,
    configured: bool,
    /// Logical size asked for.
    size: (u32, u32),
    /// Preferred scale in 120ths (fractional scale), else the integer buffer scale * 120.
    scale120: u32,
    buffers: Vec<Buffer>,
    /// Frames drawn ahead, one below the other (see reel.rs), and which of them the surface shows.
    sheets: Vec<Sheet>,
    on_sheet: Option<u32>,
    frame_pending: bool,
    output: Option<wl_output::WlOutput>,
    /// Where the surface should hang, and where it hangs as committed. A new size or corner
    /// changes together with the first frame drawn for it (so what is on screen never jumps
    /// in between); a new distance from the same corner applies at once.
    want: Option<Place>,
    placed: Option<Place>,
    /// The size last asked of the compositor.
    sized: (u32, u32),
    /// The logical size of the frame on screen.
    drawn: (u32, u32),
    /// What frames that found no free buffer changed (and the size they were drawn at): never
    /// told to the compositor, so the next frame shown damages it as well.
    unshown: Option<(Rect, (u32, u32))>,
}

impl Surf {
    /// Sends `want` (with the next commit).
    fn apply_place(&mut self) {
        let Some(p) = self.want else { return };
        if self.placed == Some(p) {
            return;
        }
        self.layer.set_anchor(p.corner.anchor());
        let (top, right, bottom, left) = match p.corner {
            Corner::TopLeft => (p.y, 0, 0, p.x),
            Corner::TopRight => (p.y, p.x, 0, 0),
            Corner::BottomLeft => (0, 0, p.y, p.x),
            Corner::BottomRight => (0, p.x, p.y, 0),
        };
        self.layer.set_margin(top, right, bottom, left);
        self.placed = Some(p);
    }

    /// Whether the frame on screen was drawn for this size and corner, so that `p` can apply
    /// before the next frame.
    fn fits_shown(&self, p: Place) -> bool {
        self.placed.is_some_and(|q| q.corner == p.corner) && self.drawn == self.size
    }
}

impl Drop for Surf {
    fn drop(&mut self) {
        self.buffers.clear();
        self.sheets.clear();
        if let Some(v) = &self.viewport {
            v.destroy();
        }
        if let Some(f) = &self.frac {
            f.destroy();
        }
        self.layer.destroy();
        self.wl.destroy();
    }
}

struct Output {
    /// Its global's number (how its removal is told).
    name: u32,
    wl: wl_output::WlOutput,
    /// Kept so its size events keep coming.
    _xdg: Option<ZxdgOutputV1>,
    /// Logical size, from xdg-output when there is one.
    logical: Option<(i32, i32)>,
    mode: (i32, i32),
    scale: i32,
}

impl Output {
    fn size(&self) -> (i32, i32) {
        self.logical.unwrap_or((
            self.mode.0 / self.scale.max(1),
            self.mode.1 / self.scale.max(1),
        ))
    }
}

struct Press {
    at: (f64, f64),
    moved: (f64, f64),
    dragging: bool,
    /// Motion since the press: how many events came, and whether the relative pointer told of it
    /// too (some devices, a tablet's or a virtual machine's, only say where the pointer is).
    motions: u32,
    relative: bool,
}

pub struct Wl {
    qh: QueueHandle<Wl>,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: ZwlrLayerShellV1,
    viewporter: Option<WpViewporter>,
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    cursor_mgr: Option<WpCursorShapeManagerV1>,
    rel_mgr: Option<ZwpRelativePointerManagerV1>,
    xdg_out_mgr: Option<ZxdgOutputManagerV1>,
    _seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    rel_pointer: Option<ZwpRelativePointerV1>,
    cursor_dev: Option<WpCursorShapeDeviceV1>,
    outputs: Vec<Output>,
    abgr: bool,
    surf: Option<Surf>,
    pointer_at: Option<(f64, f64)>,
    enter_serial: u32,
    press: Option<Press>,
    /// Scrolling not yet worth a notch.
    scrolled: f64,
    events: Vec<UiEvent>,
}

/// The connection and everything on it.
pub struct Window {
    conn: Connection,
    queue: EventQueue<Wl>,
    wl: Wl,
}

impl Window {
    pub fn connect() -> Result<Window> {
        let conn =
            Connection::connect_to_env().context("connecting to Wayland (WAYLAND_DISPLAY)")?;
        let (globals, mut queue) = registry_queue_init::<Wl>(&conn)?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 4..=6, ()).context("no wl_compositor")?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).context("no wl_shm")?;
        let layer_shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ()).context(
            "the compositor has no layer shell (zwlr_layer_shell_v1): GNOME can't show the overlay",
        )?;
        let mut wl = Wl {
            qh: qh.clone(),
            compositor,
            shm,
            layer_shell,
            viewporter: globals.bind(&qh, 1..=1, ()).ok(),
            frac_mgr: globals.bind(&qh, 1..=1, ()).ok(),
            cursor_mgr: globals.bind(&qh, 1..=1, ()).ok(),
            rel_mgr: globals.bind(&qh, 1..=1, ()).ok(),
            xdg_out_mgr: globals.bind(&qh, 2..=3, ()).ok(),
            _seat: globals.bind(&qh, 1..=7, ()).ok(),
            pointer: None,
            rel_pointer: None,
            cursor_dev: None,
            outputs: vec![],
            abgr: false,
            surf: None,
            pointer_at: None,
            enter_serial: 0,
            press: None,
            scrolled: 0.0,
            events: vec![],
        };
        let list = globals.contents().clone_list();
        for g in list.iter().filter(|g| g.interface == "wl_output") {
            wl.add_output(globals.registry(), g.name, g.version);
        }
        // Learn the formats, outputs and the seat's pointer before the first surface.
        queue.roundtrip(&mut wl)?;
        queue.roundtrip(&mut wl)?;
        Ok(Window { conn, queue, wl })
    }

    pub fn fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    /// Sends what is queued and handles what already arrived; then the caller polls fd().
    pub fn flush(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.wl)?;
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Reads and handles events after poll said the fd is readable.
    pub fn read(&mut self) -> Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.wl)?;
        Ok(())
    }

    pub fn events(&mut self) -> Vec<UiEvent> {
        std::mem::take(&mut self.wl.events)
    }

    /// What was drawn but not shown: every buffer was still held.
    pub fn owed(&self) -> Option<Rect> {
        self.wl.surf.as_ref()?.unshown.map(|(r, _)| r)
    }

    /// Lets go of the buffers the compositor isn't showing.
    pub fn drop_free_buffers(&mut self) {
        if let Some(s) = &mut self.wl.surf {
            s.buffers.retain(|b| b.busy.load(Ordering::Acquire));
        }
    }

    /// The size of the output the overlay is on (or the first one), logical px.
    pub fn output_size(&self) -> (i32, i32) {
        let on = self.wl.surf.as_ref().and_then(|s| s.output.as_ref());
        self.wl
            .outputs
            .iter()
            .find(|o| Some(&o.wl) == on)
            .or_else(|| self.wl.outputs.first())
            .map(Output::size)
            .filter(|s| s.0 > 0 && s.1 > 0)
            .unwrap_or((1920, 1080))
    }

    pub fn shown(&self) -> bool {
        self.wl.surf.is_some()
    }

    /// Shows the surface at `size` (logical px) hung at `place`, or hides it (None).
    pub fn show(&mut self, want: Option<((u32, u32), Place)>) {
        let Some((size, place)) = want else {
            self.wl.surf = None;
            self.wl.left();
            return;
        };
        let wl = &mut self.wl;
        if wl.surf.is_none() && wl.outputs.is_empty() {
            // No screen to put it on: a new one asks again (UiEvent::Screen).
            return;
        }
        if wl.surf.is_none() {
            let surface = wl.compositor.create_surface(&wl.qh, ());
            let layer = wl.layer_shell.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "arch-tracker-claude".into(),
                &wl.qh,
                (),
            );
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            layer.set_exclusive_zone(-1);
            let viewport = wl
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&surface, &wl.qh, ()));
            let frac = wl
                .frac_mgr
                .as_ref()
                .map(|m| m.get_fractional_scale(&surface, &wl.qh, ()));
            wl.surf = Some(Surf {
                wl: surface,
                layer,
                viewport,
                frac,
                configured: false,
                size: (0, 0),
                scale120: 120,
                buffers: vec![],
                sheets: vec![],
                on_sheet: None,
                frame_pending: false,
                output: None,
                drawn: (0, 0),
                unshown: None,
                want: None,
                placed: None,
                sized: (0, 0),
            });
        }
        let s = wl.surf.as_mut().expect("made above");
        let resized = s.size != size;
        s.size = size;
        s.want = Some(place);
        if !s.configured {
            // Before the first frame: its size and place go with the first commit.
            if s.sized != size {
                s.layer.set_size(size.0, size.1);
                s.sized = size;
            }
            s.apply_place();
            s.wl.commit();
        } else if !resized && s.fits_shown(place) && s.placed != Some(place) {
            s.apply_place();
            s.wl.commit();
        }
        // Else a new size (or corner) goes with the next frame (draw).
    }

    /// Moves the shown surface (a drag) without waiting for a frame.
    pub fn place(&mut self, place: Place) {
        if let Some(s) = &mut self.wl.surf {
            s.want = Some(place);
            if s.configured && s.fits_shown(place) && s.placed != Some(place) {
                s.apply_place();
                s.wl.commit();
            }
        }
    }

    /// The pointer's place on the surface moved by (dx, dy) without the pointer moving (the
    /// layout around Clawd changed while he stayed put).
    pub fn shift_pointer(&mut self, dx: f64, dy: f64) {
        if let Some(p) = &mut self.wl.pointer_at {
            *p = (p.0 + dx, p.1 + dy);
        }
        if let Some(p) = &mut self.wl.press {
            p.at = (p.at.0 + dx, p.at.1 + dy);
        }
    }

    /// The clickable parts of the surface (logical rectangles).
    pub fn set_input(&mut self, rects: &[(i32, i32, i32, i32)]) {
        let Some(s) = &self.wl.surf else { return };
        let region = self.wl.compositor.create_region(&self.wl.qh, ());
        for &(x, y, w, h) in rects {
            region.add(x, y, w, h);
        }
        s.wl.set_input_region(Some(&region));
        region.destroy();
    }

    /// Whether a new frame can be drawn now: configured and the last one shown.
    pub fn ready(&self) -> bool {
        self.wl
            .surf
            .as_ref()
            .is_some_and(|s| s.configured && !s.frame_pending && s.size.0 > 0)
    }

    /// The buffer size (device px) and scale of the next frame, once the compositor is ready
    /// for one.
    pub fn canvas(&self) -> Option<(u32, u32, f32)> {
        let s = self.wl.surf.as_ref()?;
        if !s.configured || s.frame_pending || s.size.0 == 0 {
            return None;
        }
        // Without a viewport the buffer can only be scaled by a whole number (see present).
        let scale = match &s.viewport {
            Some(_) => s.scale120 as f32 / 120.0,
            None => (s.scale120 / 120).max(1) as f32,
        };
        let bw = ((s.size.0 as f32 * scale).round() as u32).max(1);
        let bh = ((s.size.1 as f32 * scale).round() as u32).max(1);
        Some((bw, bh, scale))
    }

    /// Shows `back`, the whole frame (premultiplied RGBA at canvas() size), telling the
    /// compositor that only `dirty` changed since the frame before. A buffer that held an older
    /// frame meanwhile gets what it missed as well; nothing else is copied.
    pub fn present(&mut self, back: &[u8], (bw, bh): (u32, u32), dirty: Rect) -> Result<bool> {
        let wl = &mut self.wl;
        let Some(s) = wl.surf.as_mut() else {
            return Ok(false);
        };
        if !s.configured || s.frame_pending || s.size.0 == 0 || back.len() != (bw * bh * 4) as usize
        {
            return Ok(false);
        }
        // After a sheet, all of it is new on screen.
        let dirty = if s.on_sheet.is_some() {
            (0, 0, bw as i32, bh as i32)
        } else {
            dirty
        };
        let Some(dirty) = clip(dirty, bw, bh) else {
            return Ok(false);
        };
        s.buffers
            .retain(|b| b.busy.load(Ordering::Acquire) || (b.w == bw && b.h == bh));
        let idx = match s
            .buffers
            .iter()
            .position(|b| !b.busy.load(Ordering::Acquire) && b.w == bw && b.h == bh)
        {
            Some(i) => i,
            // (A big one is megabytes: two do, one on screen and one to draw in.)
            None if s.buffers.len() < if bw * bh * 4 > BIG_BUFFER { 2 } else { 3 } => {
                let format = if wl.abgr {
                    wl_shm::Format::Abgr8888
                } else {
                    wl_shm::Format::Argb8888
                };
                s.buffers
                    .push(Buffer::new(&wl.shm, &wl.qh, bw, bh, format, true)?);
                s.buffers.len() - 1
            }
            None => {
                // Every buffer is still held by the compositor: this frame is not shown, but the
                // frame drawn next only carries what changes after it, so each buffer keeps what
                // this one changed (else those pixels would stay stale until a whole redraw).
                for b in s.buffers.iter_mut() {
                    b.pending = Some(missed(b.pending, dirty, (b.w, b.h), (bw, bh)));
                }
                s.unshown = Some(unshown(s.unshown, dirty, (bw, bh)));
                return Ok(false);
            }
        };
        let abgr = wl.abgr;
        let buf = &mut s.buffers[idx];
        // What it missed, never past its own edges (a rectangle from a frame of another size
        // can't reach it: see below).
        let region = clip(buf.pending.map_or(dirty, |p| union(p, dirty)), bw, bh).unwrap_or(dirty);
        copy_region(back, buf.bytes(), bw, region, abgr);
        buf.pending = None;
        buf.busy.store(true, Ordering::Release);
        let wl_buf = buf.wl.clone();
        for (i, b) in s.buffers.iter_mut().enumerate() {
            if i == idx {
                continue;
            }
            // A buffer of another size (still held by the compositor) has missed this whole
            // frame if it is ever used again: all of it is copied then.
            b.pending = Some(missed(b.pending, dirty, (b.w, b.h), (bw, bh)));
        }
        // Size and place change with the frame drawn for them, in one commit: never an old
        // frame at a new size or place.
        if s.sized != s.size {
            s.layer.set_size(s.size.0, s.size.1);
            s.sized = s.size;
        }
        s.drawn = s.size;
        s.apply_place();
        s.wl.attach(Some(&wl_buf), 0, 0);
        // What frames that were never shown changed is new on screen too.
        let damage = damage(s.unshown.take(), dirty, (bw, bh));
        s.wl.damage_buffer(damage.0, damage.1, damage.2, damage.3);
        if s.on_sheet.take().is_some()
            && let Some(v) = &s.viewport
        {
            v.set_source(-1.0, -1.0, -1.0, -1.0);
        }
        match &s.viewport {
            Some(v) => v.set_destination(s.size.0 as i32, s.size.1 as i32),
            None => s.wl.set_buffer_scale((s.scale120 / 120).max(1) as i32),
        }
        s.wl.frame(&wl.qh, ());
        s.frame_pending = true;
        s.wl.commit();
        Ok(true)
    }

    /// Whether a sheet can be shown: the surface is as big and where it should be, and can show
    /// part of a buffer.
    pub fn sheet_fits(&self) -> bool {
        self.wl.surf.as_ref().is_some_and(|s| {
            s.viewport.is_some()
                && s.sized == s.size
                && s.drawn == s.size
                && s.placed == s.want
                && s.unshown.is_none()
        })
    }

    /// Whether the surface shows one of its sheets.
    pub fn on_sheet(&self) -> bool {
        self.wl.surf.as_ref().is_some_and(|s| s.on_sheet.is_some())
    }

    pub fn shows_sheet(&self, id: u32) -> bool {
        (self.wl.surf.as_ref()).is_some_and(|s| s.on_sheet == Some(id))
    }

    pub fn has_sheet(&self, id: u32) -> bool {
        (self.wl.surf.as_ref()).is_some_and(|s| s.sheets.iter().any(|h| h.id == id))
    }

    /// A new sheet of `cells` frames.
    pub fn new_sheet(&mut self, id: u32, (w, h): (u32, u32), cells: usize) -> Result<()> {
        let wl = &mut self.wl;
        let Some(s) = wl.surf.as_mut() else {
            return Ok(());
        };
        s.buffers.retain(|b| b.busy.load(Ordering::Acquire));
        let format = if wl.abgr {
            wl_shm::Format::Abgr8888
        } else {
            wl_shm::Format::Argb8888
        };
        let buf = Buffer::new(&wl.shm, &wl.qh, w, h * cells as u32, format, false)?;
        s.sheets.push(Sheet { id, buf, h });
        Ok(())
    }

    /// Draws a frame into a cell of a sheet. (Written, not mapped: megabytes that are only
    /// passed on never count as this process's.)
    pub fn put_cell(&mut self, id: u32, cell: usize, frame: &[u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let sheets = self.wl.surf.as_ref().map(|s| &s.sheets);
        let Some(s) = sheets.and_then(|v| v.iter().find(|h| h.id == id)) else {
            return Ok(());
        };
        let f = std::fs::File::from(s.buf.fd.try_clone()?);
        let at = cell as u64 * (s.buf.w * s.h * 4) as u64;
        if s.buf.abgr {
            return Ok(f.write_all_at(frame, at)?);
        }
        let mut to = vec![0; frame.len()];
        copy_region(
            frame,
            &mut to,
            s.buf.w,
            (0, 0, s.buf.w as i32, s.h as i32),
            false,
        );
        Ok(f.write_all_at(&to, at)?)
    }

    /// Lets go of a sheet (of the one on screen, once the compositor doesn't need it).
    pub fn drop_sheet(&mut self, id: u32) {
        if let Some(s) = &mut self.wl.surf
            && let Some(k) = s.sheets.iter().position(|h| h.id == id)
        {
            let old = s.sheets.swap_remove(k).buf;
            s.buffers.push(old);
            s.buffers.retain(|b| b.busy.load(Ordering::Acquire));
        }
    }

    /// Lets go of the sheets that aren't wanted.
    pub fn keep_sheets(&mut self, wanted: impl Fn(u32) -> bool) {
        let ids = self
            .wl
            .surf
            .iter()
            .flat_map(|s| s.sheets.iter().map(|h| h.id));
        for id in ids.filter(|id| !wanted(*id)).collect::<Vec<_>>() {
            self.drop_sheet(id);
        }
    }

    /// Shows a cell of a sheet: no pixels are sent, only which part is seen and what of it is
    /// new. (No answer is asked for either: nothing wakes this thread for it.)
    pub fn show_cell(&mut self, id: u32, cell: usize, dirty: Rect) {
        let Some(s) = self.wl.surf.as_mut() else {
            return;
        };
        let Some(sheet) = s.sheets.iter().find(|h| h.id == id) else {
            return;
        };
        let Some(v) = &s.viewport else { return };
        let (w, h, y) = (sheet.buf.w, sheet.h, cell as i32 * sheet.h as i32);
        let new = s.on_sheet != Some(id);
        let r = if new {
            (0, 0, w as i32, h as i32)
        } else {
            dirty
        };
        if new {
            sheet.buf.busy.store(true, Ordering::Release);
            s.wl.attach(Some(&sheet.buf.wl), 0, 0);
        }
        v.set_source(0.0, y as f64, w as f64, h as f64);
        s.wl.damage_buffer(r.0, y + r.1, r.2, r.3);
        s.wl.commit();
        s.on_sheet = Some(id);
    }

    /// The same for a cell that was shown before, straight to the compositor (nothing may be
    /// queued: see flush): these three requests are all that happens many times a second, and
    /// woken from sleep the library takes longer over them than the kernel does. False: it
    /// couldn't be sent.
    pub fn turn_cell(&mut self, id: u32, cell: usize, dirty: Rect) -> bool {
        let fd = self.fd();
        let Some(s) = self.wl.surf.as_ref().filter(|s| s.on_sheet == Some(id)) else {
            return false;
        };
        let (Some(sheet), Some(v)) = (s.sheets.iter().find(|h| h.id == id), &s.viewport) else {
            return false;
        };
        let msg = turn_message(
            (s.wl.id().protocol_id(), v.id().protocol_id()),
            (sheet.buf.w, sheet.h),
            cell,
            dirty,
        );
        // SAFETY: sends from a buffer that outlives the call, on the connection's own socket.
        let n = unsafe {
            libc::send(
                fd,
                msg.as_ptr() as *const libc::c_void,
                std::mem::size_of_val(&msg),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        // (So few bytes go whole or not at all: a stream socket splits only what is bigger.)
        n == std::mem::size_of_val(&msg) as isize
    }

    /// A place still waiting for a frame applies when there is nothing new to draw (the size
    /// it was asked with must not change without one).
    pub fn commit_place(&mut self) {
        if let Some(s) = self.wl.surf.as_mut()
            && s.configured
            && s.placed != s.want
            && s.sized == s.size
            && s.drawn == s.size
        {
            s.apply_place();
            s.wl.commit();
        }
    }

    pub fn set_cursor(&self, grabbing: bool) {
        if let Some(dev) = &self.wl.cursor_dev {
            let shape = if grabbing {
                wp_cursor_shape_device_v1::Shape::Grabbing
            } else {
                wp_cursor_shape_device_v1::Shape::Pointer
            };
            dev.set_shape(self.wl.enter_serial, shape);
        }
    }
}

// ---------- dispatch ----------

impl Wl {
    fn add_output(&mut self, registry: &wl_registry::WlRegistry, name: u32, version: u32) {
        let o: wl_output::WlOutput = registry.bind(name, version.min(4), &self.qh, ());
        let xdg = self
            .xdg_out_mgr
            .as_ref()
            .map(|m| m.get_xdg_output(&o, &self.qh, o.clone()));
        self.outputs.push(Output {
            name,
            wl: o,
            _xdg: xdg,
            logical: None,
            mode: (0, 0),
            scale: 1,
        });
    }
}

/// Screens plugged in or out later.
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wl {
    fn event(
        st: &mut Self,
        registry: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => {
                st.add_output(registry, name, version);
                st.events.push(UiEvent::Screen);
            }
            wl_registry::Event::GlobalRemove { name } => {
                let had = st.outputs.len();
                st.outputs.retain(|o| o.name != name);
                if st.outputs.len() != had {
                    st.events.push(UiEvent::Screen);
                }
            }
            _ => {}
        }
    }
}

macro_rules! ignore {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for Wl {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore!(
    wl_compositor::WlCompositor,
    wl_shm_pool::WlShmPool,
    wl_region::WlRegion,
    ZwlrLayerShellV1,
    WpViewporter,
    WpViewport,
    WpFractionalScaleManagerV1,
    WpCursorShapeManagerV1,
    WpCursorShapeDeviceV1,
    ZwpRelativePointerManagerV1,
    ZxdgOutputManagerV1
);

impl Dispatch<wl_shm::WlShm, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &wl_shm::WlShm,
        ev: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(wl_shm::Format::Abgr8888),
        } = ev
        {
            st.abgr = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        ev: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            busy.store(false, Ordering::Release);
        }
    }
}

/// The requests that show another cell of a sheet, as they go over the wire (each: the object,
/// the size and number of the request, its arguments): wp_viewport.set_source,
/// wl_surface.damage_buffer, wl_surface.commit.
fn turn_message(
    (surface, viewport): (u32, u32),
    (w, h): (u32, u32),
    cell: usize,
    r: Rect,
) -> [u32; 14] {
    let y = cell as u32 * h;
    let fixed = |v: u32| v << 8;
    [
        viewport,
        24 << 16 | 1,
        0,
        fixed(y),
        fixed(w),
        fixed(h),
        surface,
        24 << 16 | 9,
        r.0 as u32,
        y + r.1 as u32,
        r.2 as u32,
        r.3 as u32,
        surface,
        8 << 16 | 6,
    ]
}

/// What a buffer of size `own` has to catch up on after a frame of size `frame` changed `dirty`:
/// that too at the same size, else all of it.
fn missed(pending: Option<Rect>, dirty: Rect, own: (u32, u32), frame: (u32, u32)) -> Rect {
    if own == frame {
        pending.map_or(dirty, |p| union(p, dirty))
    } else {
        (0, 0, own.0 as i32, own.1 as i32)
    }
}

/// Adds a frame that found no free buffer to what earlier such frames changed (at another size:
/// all of the bigger one).
fn unshown(prev: Option<(Rect, (u32, u32))>, dirty: Rect, frame: (u32, u32)) -> (Rect, (u32, u32)) {
    match prev {
        Some((r, size)) if size == frame => (union(r, dirty), frame),
        Some((_, (w, h))) => ((0, 0, w.max(frame.0) as i32, h.max(frame.1) as i32), frame),
        None => (dirty, frame),
    }
}

/// The surface damage of a frame shown with `dirty` changed, after frames that were never shown
/// changed `unshown`: both, or the whole buffer when those were of another size.
fn damage(unshown: Option<(Rect, (u32, u32))>, dirty: Rect, frame: (u32, u32)) -> Rect {
    let whole = (0, 0, frame.0 as i32, frame.1 as i32);
    match unshown {
        Some((r, size)) if size == frame => {
            clip(union(r, dirty), frame.0, frame.1).unwrap_or(whole)
        }
        Some(_) => whole,
        None => dirty,
    }
}

/// Copies `r` of a premultiplied RGBA frame into a buffer of the same size: as it is for
/// ABGR8888 (R, G, B, A in memory), swapping red and blue for ARGB8888 (B, G, R, A).
fn copy_region(src: &[u8], dst: &mut [u8], width: u32, r: Rect, abgr: bool) {
    let stride = width as usize * 4;
    let (x, y, w, h) = (r.0 as usize, r.1 as usize, r.2 as usize, r.3 as usize);
    // Never past either end, whatever asks (a bad rectangle loses a frame, not the overlay).
    let w = w.min((width as usize).saturating_sub(x));
    for row in y..y + h {
        let at = row * stride + x * 4;
        if w == 0 || at + w * 4 > src.len().min(dst.len()) {
            break;
        }
        let (from, to) = (&src[at..at + w * 4], &mut dst[at..at + w * 4]);
        if abgr {
            to.copy_from_slice(from);
        } else {
            for (d, s) in to
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(from.as_chunks::<4>().0)
            {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = ev
            && let Some(s) = &mut st.surf
        {
            s.frame_pending = false;
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &wl_surface::WlSurface,
        ev: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = &mut st.surf else { return };
        match ev {
            wl_surface::Event::Enter { output } => {
                if s.output.replace(output.clone()) != Some(output) {
                    st.events.push(UiEvent::Screen);
                }
            }
            wl_surface::Event::PreferredBufferScale { factor } if s.frac.is_none() => {
                let scale = (factor.max(1) as u32) * 120;
                if std::mem::replace(&mut s.scale120, scale) != scale {
                    st.events.push(UiEvent::Screen);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &WpFractionalScaleV1,
        ev: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = ev
            && let Some(s) = &mut st.surf
        {
            let scale = scale.max(30);
            if std::mem::replace(&mut s.scale120, scale) != scale {
                st.events.push(UiEvent::Screen);
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Wl {
    fn event(
        st: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(s) = &mut st.surf {
                    // The overlay picks its own size (set_size); the compositor decides only
                    // when none was asked.
                    if s.size.0 == 0 && width > 0 && height > 0 {
                        s.size = (width, height);
                    }
                    s.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                st.surf = None;
                st.left();
                st.events.push(UiEvent::Closed);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Wl {
    fn event(
        st: &mut Self,
        o: &wl_output::WlOutput,
        ev: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = st.outputs.iter_mut().find(|x| &x.wl == o) else {
            return;
        };
        let was = (out.mode, out.scale);
        match ev {
            wl_output::Event::Mode {
                flags: WEnum::Value(f),
                width,
                height,
                ..
            } if f.contains(wl_output::Mode::Current) => {
                out.mode = (width, height);
            }
            wl_output::Event::Scale { factor } => out.scale = factor.max(1),
            _ => {}
        }
        if was != (out.mode, out.scale) {
            st.events.push(UiEvent::Screen);
        }
    }
}

impl Dispatch<ZxdgOutputV1, wl_output::WlOutput> for Wl {
    fn event(
        st: &mut Self,
        _: &ZxdgOutputV1,
        ev: zxdg_output_v1::Event,
        o: &wl_output::WlOutput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalSize { width, height } = ev
            && let Some(out) = st.outputs.iter_mut().find(|x| &x.wl == o)
            && out.logical.replace((width, height)) != Some((width, height))
        {
            st.events.push(UiEvent::Screen);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Wl {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            let has = caps.contains(wl_seat::Capability::Pointer);
            if has && st.pointer.is_none() {
                let p = seat.get_pointer(qh, ());
                st.rel_pointer = st
                    .rel_mgr
                    .as_ref()
                    .map(|m| m.get_relative_pointer(&p, qh, ()));
                st.cursor_dev = st.cursor_mgr.as_ref().map(|m| m.get_pointer(&p, qh, ()));
                st.pointer = Some(p);
            } else if !has && let Some(p) = st.pointer.take() {
                if let Some(r) = st.rel_pointer.take() {
                    r.destroy();
                }
                if let Some(c) = st.cursor_dev.take() {
                    c.destroy();
                }
                p.release();
            }
        }
    }
}

impl Wl {
    /// The surface is gone: so is the pointer that was on it.
    fn left(&mut self) {
        self.press = None;
        self.pointer_at = None;
    }

    fn drag(&mut self, dx: f64, dy: f64) {
        let Some(p) = &mut self.press else { return };
        p.moved.0 += dx;
        p.moved.1 += dy;
        if !p.dragging && (p.moved.0.abs() > DRAG_SLOP || p.moved.1.abs() > DRAG_SLOP) {
            p.dragging = true;
            self.events.push(UiEvent::DragStart);
            let (mx, my) = p.moved;
            self.events.push(UiEvent::DragBy(mx, my));
        } else if p.dragging {
            self.events.push(UiEvent::DragBy(dx, dy));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let ours =
            |st: &Self, s: &wl_surface::WlSurface| st.surf.as_ref().is_some_and(|x| &x.wl == s);
        match ev {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } if ours(st, &surface) => {
                st.enter_serial = serial;
                st.pointer_at = Some((surface_x, surface_y));
                if let Some(dev) = &st.cursor_dev {
                    dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::Pointer);
                }
                st.events.push(UiEvent::Hover(st.pointer_at));
            }
            wl_pointer::Event::Leave { surface, .. } if ours(st, &surface) => {
                st.pointer_at = None;
                if st.press.as_ref().is_none_or(|p| !p.dragging) {
                    st.press = None;
                }
                st.events.push(UiEvent::Hover(None));
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if st.pointer_at.is_none() && st.press.is_none() {
                    return;
                }
                let prev = st.pointer_at;
                st.pointer_at = Some((surface_x, surface_y));
                let told = st.rel_pointer.is_some()
                    && st.press.as_mut().is_none_or(|p| {
                        p.motions += 1;
                        p.relative || p.motions < 2
                    });
                if !told && let (Some(p), Some(_)) = (&st.press, prev) {
                    // No relative pointer: while the surface follows the pointer, the pointer
                    // stays where it was pressed on the surface.
                    let (dx, dy) = (surface_x - p.at.0, surface_y - p.at.1);
                    st.drag(dx, dy);
                }
                if st.press.as_ref().is_none_or(|p| !p.dragging) {
                    st.events.push(UiEvent::Hover(st.pointer_at));
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(state),
                ..
            } if button == BTN_LEFT => match state {
                wl_pointer::ButtonState::Pressed => {
                    if let Some(at) = st.pointer_at {
                        st.press = Some(Press {
                            at,
                            moved: (0.0, 0.0),
                            dragging: false,
                            motions: 0,
                            relative: false,
                        });
                        st.events.push(UiEvent::Press(at.0, at.1));
                    }
                }
                wl_pointer::ButtonState::Released => {
                    if let Some(p) = st.press.take() {
                        if p.dragging {
                            st.events.push(UiEvent::DragEnd);
                        } else {
                            st.events.push(UiEvent::Click(p.at.0, p.at.1));
                        }
                    }
                }
                _ => {}
            },
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if button == BTN_RIGHT && st.pointer_at.is_some() => {
                st.events.push(UiEvent::RightClick);
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if st.pointer_at.is_some() && st.press.is_none() => {
                st.scrolled += value;
                let notches = (st.scrolled / NOTCH).trunc();
                if notches != 0.0 {
                    st.scrolled -= notches * NOTCH;
                    st.events.push(UiEvent::Scroll(notches as i32));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for Wl {
    fn event(
        st: &mut Self,
        _: &ZwpRelativePointerV1,
        ev: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = ev {
            if let Some(p) = &mut st.press {
                p.relative = true;
            }
            st.drag(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers of the requests written by hand are the protocol's.
    #[test]
    fn a_turn_on_the_wire_is_what_the_protocol_says() {
        use wayland_client::protocol::wl_surface::{REQ_COMMIT_OPCODE, REQ_DAMAGE_BUFFER_OPCODE};
        use wayland_protocols::wp::viewporter::client::wp_viewport::REQ_SET_SOURCE_OPCODE;
        let m = turn_message((7, 9), (200, 100), 3, (4, 5, 60, 70));
        assert_eq!(
            m[..6],
            [
                9,
                24 << 16 | REQ_SET_SOURCE_OPCODE as u32,
                0,
                300 << 8,
                200 << 8,
                100 << 8
            ]
        );
        assert_eq!(
            m[6..12],
            [
                7,
                24 << 16 | REQ_DAMAGE_BUFFER_OPCODE as u32,
                4,
                305,
                60,
                70
            ]
        );
        assert_eq!(m[12..], [7, 8 << 16 | REQ_COMMIT_OPCODE as u32]);
    }

    #[test]
    fn a_buffer_of_another_size_catches_up_whole() {
        // Clawd grew while a smaller buffer was still on screen, then shrank back: that buffer
        // copies all of itself, never the bigger frame's rectangles (which ran past its end).
        let small = (120, 190);
        let big = missed(None, (0, 0, 249, 190), small, (249, 190));
        assert_eq!(big, (0, 0, 120, 190));
        let back = vec![7u8; 120 * 190 * 4];
        let mut buf = vec![0u8; back.len()];
        let region = clip(missed(Some(big), (10, 10, 5, 5), small, small), 120, 190).unwrap();
        copy_region(&back, &mut buf, 120, region, true);
        assert!(buf.iter().all(|&b| b == 7));
        // At the same size only what changed adds up.
        assert_eq!(
            missed(Some((0, 0, 2, 2)), (5, 5, 1, 1), small, small),
            (0, 0, 6, 6)
        );
    }

    #[test]
    fn a_frame_never_shown_is_damaged_with_the_next() {
        let size = (120, 190);
        // Nothing missed: only what changed.
        assert_eq!(damage(None, (5, 5, 2, 2), size), (5, 5, 2, 2));
        // Two frames found every buffer busy: what they changed adds up, and the next frame
        // shown tells the compositor all of it (else it may keep stale pixels there).
        let u = unshown(None, (0, 0, 4, 4), size);
        let u = unshown(Some(u), (50, 50, 10, 10), size);
        assert_eq!(damage(Some(u), (100, 100, 1, 1), size), (0, 0, 101, 101));
        // Missed at another size: the whole buffer.
        let u = unshown(None, (0, 0, 249, 190), (249, 190));
        assert_eq!(damage(Some(u), (5, 5, 1, 1), size), (0, 0, 120, 190));
        let u = unshown(Some(u), (1, 1, 1, 1), size);
        assert_eq!(damage(Some(u), (5, 5, 1, 1), size), (0, 0, 120, 190));
    }

    #[test]
    fn frames_copy_only_what_changed() {
        let (w, h) = (4u32, 3u32);
        let src: Vec<u8> = (0..w * h * 4).map(|i| i as u8).collect();
        let mut dst = vec![0u8; src.len()];
        copy_region(&src, &mut dst, w, (1, 1, 2, 1), true);
        for (i, (a, b)) in src.iter().zip(&dst).enumerate() {
            let (x, y) = ((i / 4) as u32 % w, (i / 4) as u32 / w);
            let inside = y == 1 && (1..3).contains(&x);
            assert_eq!(*b, if inside { *a } else { 0 }, "byte {i}");
        }
        // ARGB8888: red and blue trade places.
        let mut argb = vec![0u8; src.len()];
        copy_region(&src, &mut argb, w, (0, 0, 1, 1), false);
        assert_eq!(&argb[..4], &[src[2], src[1], src[0], src[3]]);
        assert_eq!(union((0, 0, 2, 2), (3, 1, 1, 4)), (0, 0, 4, 5));
        assert_eq!(clip((-2, 1, 4, 9), w, h), Some((0, 1, 2, 2)));
        assert_eq!(clip((5, 0, 2, 2), w, h), None);
    }

    #[test]
    fn places_keep_clawd_where_he_was_left() {
        let screen = (1920, 1200);
        let p = Place::default();
        assert_eq!(p.top_left(screen, (80, 64)), (1920 - 80 - 16, 48));
        assert_eq!(
            Corner::nearest((1824, 48, 80, 64), screen),
            Corner::TopRight
        );
        assert_eq!(
            Corner::nearest((10, 1100, 80, 64), screen),
            Corner::BottomLeft
        );
        // Just left of the middle with a label area wider than him on his left: his own middle
        // decides.
        assert_eq!(Corner::nearest((900, 100, 81, 64), screen), Corner::TopLeft);
        assert_eq!(
            Corner::nearest((921, 100, 81, 64), screen),
            Corner::TopRight
        );
        for at in [
            (0, 0),
            (900, 500),
            (930, 560),
            (1000, 700),
            (1839, 1136),
            (5, 1100),
        ] {
            let corner = Corner::nearest((at.0, at.1, 81, 64), screen);
            for (inner, size) in [
                ((0, 0), (81, 64)),
                ((300, 0), (381, 64)),
                ((0, 0), (381, 64)),
                ((0, 32), (81, 96)),
            ] {
                let p = Place::keeping(at, inner, corner, screen, size);
                let (sx, sy) = p.top_left(screen, size);
                assert_eq!(
                    (sx + inner.0, sy + inner.1),
                    at,
                    "{at:?} {inner:?} {size:?}"
                );
            }
        }
    }
}
