//! The overlay's window: a wlr-layer-shell surface on the overlay layer (above every window,
//! fullscreen ones too), never focused, drawn into shared memory. Clicks only land on Clawd:
//! the rest of the surface lets them through.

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

    /// The place of a surface whose top-left is (x, y), hung from the nearest corner.
    pub fn from_top_left((x, y): (i32, i32), (w, h): (i32, i32), (sw, sh): (i32, i32)) -> Place {
        let right = x + sw / 2 > w / 2;
        let bottom = y + sh / 2 > h / 2;
        let corner = match (right, bottom) {
            (false, false) => Corner::TopLeft,
            (true, false) => Corner::TopRight,
            (false, true) => Corner::BottomLeft,
            (true, true) => Corner::BottomRight,
        };
        Place {
            corner,
            x: if right { w - sw - x } else { x }.max(0),
            y: if bottom { h - sh - y } else { y }.max(0),
        }
    }
}

/// What the pointer did on the overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiEvent {
    /// The pointer is at (x, y) on the surface, or left it.
    Hover(Option<(f64, f64)>),
    Click(f64, f64),
    DragStart,
    /// The overlay should move by (dx, dy) logical px.
    DragBy(f64, f64),
    DragEnd,
    /// The surface was closed by the compositor (output gone): make a new one.
    Closed,
    /// The wheel turned over the overlay: notches, negative = up.
    Scroll(i32),
    /// The right button was pressed on the overlay.
    RightClick,
}

struct Buffer {
    wl: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    _fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    busy: Arc<AtomicBool>,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        self.pool.destroy();
        // SAFETY: ptr/len come from the mmap in Buffer::new and are unmapped once.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

impl Buffer {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<Wl>,
        w: u32,
        h: u32,
        format: wl_shm::Format,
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
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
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
            _fd: fd,
            ptr: ptr as *mut u8,
            len,
            w,
            h,
            busy,
        })
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the mapping lives as long as self, and the compositor only reads it while
        // busy, which callers check first.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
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
    frame_pending: bool,
    output: Option<wl_output::WlOutput>,
}

impl Drop for Surf {
    fn drop(&mut self) {
        self.buffers.clear();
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
            let o: wl_output::WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, ());
            let xdg = wl
                .xdg_out_mgr
                .as_ref()
                .map(|m| m.get_xdg_output(&o, &qh, o.clone()));
            wl.outputs.push(Output {
                wl: o,
                _xdg: xdg,
                logical: None,
                mode: (0, 0),
                scale: 1,
            });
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
            self.wl.press = None;
            return;
        };
        let wl = &mut self.wl;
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
                frame_pending: false,
                output: None,
            });
        }
        let s = wl.surf.as_mut().expect("made above");
        let resized = s.size != size;
        s.size = size;
        s.layer.set_anchor(place.corner.anchor());
        let (top, right, bottom, left) = match place.corner {
            Corner::TopLeft => (place.y, 0, 0, place.x),
            Corner::TopRight => (place.y, place.x, 0, 0),
            Corner::BottomLeft => (0, 0, place.y, place.x),
            Corner::BottomRight => (0, place.x, place.y, 0),
        };
        s.layer.set_margin(top, right, bottom, left);
        if resized || !s.configured {
            s.layer.set_size(size.0, size.1);
        }
        if !s.configured || resized {
            s.wl.commit();
        }
    }

    /// Moves the shown surface (a drag) without waiting for a frame.
    pub fn place(&mut self, place: Place) {
        if let Some(s) = &mut self.wl.surf {
            let size = s.size;
            self.show(Some((size, place)));
            if let Some(s) = &self.wl.surf
                && s.configured
            {
                s.wl.commit();
            }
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

    /// Draws a frame: `paint` fills a premultiplied RGBA pixmap of the surface's size in
    /// device pixels (cleared), told the scale.
    pub fn draw(&mut self, paint: impl FnOnce(&mut tiny_skia::PixmapMut, f32)) -> Result<bool> {
        let wl = &mut self.wl;
        let Some(s) = wl.surf.as_mut() else {
            return Ok(false);
        };
        if !s.configured || s.frame_pending || s.size.0 == 0 {
            return Ok(false);
        }
        let scale = s.scale120 as f32 / 120.0;
        let bw = ((s.size.0 as f32 * scale).round() as u32).max(1);
        let bh = ((s.size.1 as f32 * scale).round() as u32).max(1);
        s.buffers
            .retain(|b| b.busy.load(Ordering::Acquire) || (b.w == bw && b.h == bh));
        let idx = match s
            .buffers
            .iter()
            .position(|b| !b.busy.load(Ordering::Acquire) && b.w == bw && b.h == bh)
        {
            Some(i) => i,
            None if s.buffers.len() < 3 => {
                let format = if wl.abgr {
                    wl_shm::Format::Abgr8888
                } else {
                    wl_shm::Format::Argb8888
                };
                s.buffers
                    .push(Buffer::new(&wl.shm, &wl.qh, bw, bh, format)?);
                s.buffers.len() - 1
            }
            None => return Ok(false),
        };
        let abgr = wl.abgr;
        let buf = &mut s.buffers[idx];
        let bytes = buf.bytes();
        bytes.fill(0);
        {
            let mut pm = tiny_skia::PixmapMut::from_bytes(bytes, bw, bh)
                .context("pixmap over the buffer")?;
            paint(&mut pm, scale);
        }
        if !abgr {
            // ARGB8888 is B, G, R, A in memory.
            for px in buf.bytes().as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        buf.busy.store(true, Ordering::Release);
        s.wl.attach(Some(&buf.wl), 0, 0);
        s.wl.damage_buffer(0, 0, bw as i32, bh as i32);
        match &s.viewport {
            Some(v) => v.set_destination(s.size.0 as i32, s.size.1 as i32),
            None => s.wl.set_buffer_scale((s.scale120 / 120).max(1) as i32),
        }
        s.wl.frame(&wl.qh, ());
        s.frame_pending = true;
        s.wl.commit();
        Ok(true)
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

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wl {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
            wl_surface::Event::Enter { output } => s.output = Some(output),
            wl_surface::Event::PreferredBufferScale { factor } if s.frac.is_none() => {
                s.scale120 = (factor.max(1) as u32) * 120;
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
            s.scale120 = scale.max(30);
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
                    if width > 0 && height > 0 {
                        s.size = (width, height);
                    }
                    s.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                st.surf = None;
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
        {
            out.logical = Some((width, height));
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
                if st.rel_pointer.is_none()
                    && let (Some(p), Some(_)) = (&st.press, prev)
                {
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
                        });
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
            st.drag(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_hang_from_the_nearest_corner() {
        let screen = (1920, 1200);
        let size = (80, 64);
        let p = Place::default();
        assert_eq!(p.top_left(screen, size), (1920 - 80 - 16, 48));
        assert_eq!(Place::from_top_left((1824, 48), screen, size), p);
        let bl = Place::from_top_left((10, 1100), screen, size);
        assert_eq!(
            bl,
            Place {
                corner: Corner::BottomLeft,
                x: 10,
                y: 1200 - 64 - 1100
            }
        );
        assert_eq!(bl.top_left(screen, size), (10, 1100));
        // Dragged past an edge: clamped to it.
        assert_eq!(
            Place::from_top_left((-50, -9), screen, size),
            Place {
                corner: Corner::TopLeft,
                x: 0,
                y: 0
            }
        );
    }
}
