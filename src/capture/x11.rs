//! Linux desktop capture on an X11 session: the window and monitor lists (EWMH and
//! RandR) and the recording source (MIT-SHM, Composite and XFixes). The protocol is
//! spoken in Rust, without libX11 or libxcb, so the static release binary has it too.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::ErrorKind;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, Drawable, ImageFormat, ImageOrder, MapState, Window,
};
use x11rb::rust_connection::RustConnection;

use super::record_ext::ClickRecord;
use super::shm::SharedMemory;
use super::{CaptureSource, to_event};
use crate::error::{Error, Result};
use crate::model::{
    CaptureEvent, Frame, MonitorInfo, Rect, ResolvedKind, ResolvedTarget, WindowInfo,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _GTK_FRAME_EXTENTS,
        UTF8_STRING,
    }
}

fn failed(e: impl std::fmt::Display) -> Error {
    Error::CaptureFailed(format!("X11: {e}"))
}

/// What a request on a window that may have closed meanwhile came to: None when the
/// server answered with an error, which says the window is gone or unmapped.
fn alive<T>(reply: std::result::Result<T, ReplyError>) -> Result<Option<T>> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

struct Display {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
}

impl Display {
    /// `unsupported_platform` without an X server, and on Xwayland, which shows an X11
    /// program only the other X11 programs and a black screen.
    fn open() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).map_err(|_| Error::UnsupportedPlatform)?;
        let setup = conn.setup();
        let root = setup.roots[screen].root;
        if setup.image_byte_order != ImageOrder::LSB_FIRST {
            return Err(failed("the server's pixels are big-endian"));
        }
        for name in [
            randr::X11_EXTENSION_NAME,
            xfixes::X11_EXTENSION_NAME,
            composite::X11_EXTENSION_NAME,
        ] {
            if conn.extension_information(name).map_err(failed)?.is_none() {
                return Err(failed(format!("the server has no {name} extension")));
            }
        }
        // The server refuses an extension's requests until its version was asked for.
        let version = conn.randr_query_version(1, 5).map_err(failed)?;
        let version = version.reply().map_err(failed)?;
        if (version.major_version, version.minor_version) < (1, 5) {
            return Err(failed("the server's RANDR is older than 1.5"));
        }
        let version = conn.xfixes_query_version(5, 0).map_err(failed)?;
        version.reply().map_err(failed)?;
        let version = conn.composite_query_version(0, 4).map_err(failed)?;
        version.reply().map_err(failed)?;
        if is_xwayland(&conn, root)? {
            return Err(Error::UnsupportedPlatform);
        }
        let atoms = Atoms::new(&conn).map_err(failed)?.reply().map_err(failed)?;
        Ok(Self { conn, root, atoms })
    }

    /// A property of 32-bit values; empty when it is not set or the window is gone.
    fn values(&self, window: Window, property: Atom) -> Result<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, u32::MAX / 4)
            .map_err(failed)?
            .reply();
        Ok(alive(reply)?
            .and_then(|p| p.value32().map(Iterator::collect))
            .unwrap_or_default())
    }

    fn text(&self, window: Window, property: impl Into<Atom>) -> Result<String> {
        let reply = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, u32::MAX / 4)
            .map_err(failed)?
            .reply();
        Ok(alive(reply)?.map_or_else(String::new, |p| {
            if p.type_ == Atom::from(AtomEnum::STRING) {
                // STRING is Latin-1, whose bytes are the first 256 code points.
                p.value.iter().map(|&b| char::from(b)).collect()
            } else {
                String::from_utf8_lossy(&p.value).into_owned()
            }
        }))
    }

    /// Left, right, top, bottom; zero when the property is not set.
    fn extents(&self, window: Window, property: Atom) -> Result<[i32; 4]> {
        let values = self.values(window, property)?;
        Ok(match values[..] {
            [l, r, t, b, ..] => [l as i32, r as i32, t as i32, b as i32],
            _ => [0; 4],
        })
    }

    /// The window's ancestor just under the root: the window manager's frame, or the
    /// window itself. None when it is gone.
    fn top(&self, window: Window) -> Result<Option<Window>> {
        let mut top = window;
        loop {
            let Some(tree) = alive(self.conn.query_tree(top).map_err(failed)?.reply())? else {
                return Ok(None);
            };
            if tree.parent == self.root || tree.parent == x11rb::NONE {
                return Ok(Some(top));
            }
            top = tree.parent;
        }
    }

    /// Where the window is, on the screen and in its frame's pixmap. None when it is gone.
    fn place(&self, window: Window) -> Result<Option<Place>> {
        let Some(top) = self.top(window)? else {
            return Ok(None);
        };
        let size = self.conn.get_geometry(window).map_err(failed)?;
        let at = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(failed)?;
        let outer = self.conn.get_geometry(top).map_err(failed)?;
        let (Some(size), Some(at), Some(outer)) = (
            alive(size.reply())?,
            alive(at.reply())?,
            alive(outer.reply())?,
        ) else {
            return Ok(None);
        };
        let client = Rect {
            x: at.dst_x.into(),
            y: at.dst_y.into(),
            width: size.width.into(),
            height: size.height.into(),
        };
        // The pixmap holds the border too, and (x, y) is the border's corner.
        let border = 2 * u32::from(outer.border_width);
        let frame = Rect {
            x: outer.x.into(),
            y: outer.y.into(),
            width: u32::from(outer.width) + border,
            height: u32::from(outer.height) + border,
        };
        let shadow = self.extents(window, self.atoms._GTK_FRAME_EXTENTS)?;
        let Some(visible) = overlap(&visible(&client, shadow), &frame) else {
            return Ok(None);
        };
        Ok(Some(Place {
            top,
            frame,
            visible,
        }))
    }

    fn is_hidden(&self, window: Window, top: Window) -> Result<bool> {
        let state = self.values(window, self.atoms._NET_WM_STATE)?;
        if state.contains(&self.atoms._NET_WM_STATE_HIDDEN) {
            return Ok(true);
        }
        for window in [window, top] {
            let attributes = self.conn.get_window_attributes(window).map_err(failed)?;
            if alive(attributes.reply())?.is_none_or(|a| a.map_state != MapState::VIEWABLE) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Newer Xwayland announces itself with an extension, older ones by their outputs' names.
fn is_xwayland(conn: &RustConnection, root: Window) -> Result<bool> {
    let extension = conn.query_extension(b"XWAYLAND").map_err(failed)?;
    if extension.reply().map_err(failed)?.present {
        return Ok(true);
    }
    let resources = conn
        .randr_get_screen_resources_current(root)
        .map_err(failed)?
        .reply()
        .map_err(failed)?;
    for output in resources.outputs {
        let info = conn
            .randr_get_output_info(output, resources.config_timestamp)
            .map_err(failed)?;
        if alive(info.reply())?.is_some_and(|i| i.name.starts_with(b"XWAYLAND")) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A window's place: its ancestor under the root, that ancestor's rectangle on the
/// screen, and the part of it that is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    top: Window,
    frame: Rect,
    visible: Rect,
}

/// The client area without the shadow a program that decorates itself draws inside its
/// own window. The window manager's decoration is left out: a compositor such as KWin
/// draws it on the screen only, and in the frame's pixmap its place holds leftovers of
/// the windows below.
fn visible(client: &Rect, [l, r, t, b]: [i32; 4]) -> Rect {
    let shrunk = |side: u32, by: i32| side.saturating_add_signed(-by);
    Rect {
        x: client.x + l,
        y: client.y + t,
        width: shrunk(client.width, l + r),
        height: shrunk(client.height, t + b),
    }
}

/// The part of `a` inside `b`; None when there is none.
fn overlap(a: &Rect, b: &Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.width as i32).min(b.x + b.width as i32);
    let bottom = (a.y + a.height as i32).min(b.y + b.height as i32);
    (right > left && bottom > top).then_some(Rect {
        x: left,
        y: top,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

/// The executable's name, as the other systems list it. `exe` is unreadable for another
/// user's process; `comm` is readable, but cut at 15 bytes.
fn process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = path.file_name()
    {
        let name = name.to_string_lossy();
        // What the kernel adds once the file was replaced, as an upgrade does.
        return name.strip_suffix(" (deleted)").unwrap_or(&name).to_owned();
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|name| name.trim_end().to_owned())
        .unwrap_or_default()
}

/// The windows the window manager lists, topmost first, without panels and the desktop.
/// One that closes meanwhile is left out.
pub fn list_windows() -> Result<Vec<WindowInfo>> {
    let display = Display::open()?;
    let atoms = &display.atoms;
    let mut ids = display.values(display.root, atoms._NET_CLIENT_LIST_STACKING)?;
    if ids.is_empty() {
        ids = display.values(display.root, atoms._NET_CLIENT_LIST)?;
    }
    let mut out = Vec::new();
    for id in ids.into_iter().rev() {
        let kinds = display.values(id, atoms._NET_WM_WINDOW_TYPE)?;
        if kinds.contains(&atoms._NET_WM_WINDOW_TYPE_DOCK)
            || kinds.contains(&atoms._NET_WM_WINDOW_TYPE_DESKTOP)
        {
            continue;
        }
        let mut title = display.text(id, atoms._NET_WM_NAME)?;
        if title.is_empty() {
            title = display.text(id, AtomEnum::WM_NAME)?;
        }
        if title.is_empty() {
            continue;
        }
        let Some(place) = display.place(id)? else {
            continue;
        };
        let pid = display.values(id, atoms._NET_WM_PID)?;
        let pid = pid.first().copied().unwrap_or(0);
        out.push(WindowInfo {
            id: id.into(),
            title,
            process: process_name(pid),
            pid,
            bounds: place.visible,
            minimized: display.is_hidden(id, place.top)?,
        });
    }
    Ok(out)
}

pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    let display = Display::open()?;
    monitors(&display)
}

fn monitors(display: &Display) -> Result<Vec<MonitorInfo>> {
    let reply = display
        .conn
        .randr_get_monitors(display.root, true)
        .map_err(failed)?
        .reply()
        .map_err(failed)?;
    // Without a primary set, as in a virtual machine, the first one stands in.
    let primary = reply.monitors.iter().position(|m| m.primary).unwrap_or(0);
    Ok(reply
        .monitors
        .iter()
        .enumerate()
        .map(|(index, m)| MonitorInfo {
            index,
            bounds: Rect {
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
            },
            primary: index == primary,
        })
        .collect())
}

/// What to grab: a rectangle of the screen, or a window's own picture.
enum Subject {
    Screen(Rect),
    Window(Window),
}

/// Grabs at the requested rate and hands out the pictures that differ.
pub struct X11Source {
    display: Display,
    grabber: Grabber,
    subject: Subject,
    /// The window's frame asked to be drawn off screen, so that it has a whole picture
    /// while other windows cover it.
    redirected: Option<Window>,
    cursor: bool,
    clicks: Option<ClickRecord>,
    interval: Duration,
    next: Instant,
    hold: bool,
    /// The captured area on the screen at the last grab, and the first frame's size.
    area: Rect,
    size: Option<(u32, u32)>,
    last: Vec<u8>,
    dropped: u64,
}

impl X11Source {
    pub fn open(resolved: &ResolvedTarget, fps: u32, cursor: bool, clicks: bool) -> Result<Self> {
        let display = Display::open()?;
        let (subject, area) = match &resolved.kind {
            ResolvedKind::Monitor { index, crop } => {
                let bounds = monitors(&display)?
                    .get(*index)
                    .ok_or_else(|| Error::TargetNotFound(format!("monitor {index}")))?
                    .bounds;
                let area = crop.map_or(bounds, |crop| Rect {
                    x: bounds.x + crop.x,
                    y: bounds.y + crop.y,
                    ..crop
                });
                (Subject::Screen(area), area)
            }
            ResolvedKind::Window(id) => {
                let not_found = || Error::TargetNotFound(format!("window id {id}"));
                let window = Window::try_from(*id).map_err(|_| not_found())?;
                let place = display.place(window)?.ok_or_else(not_found)?;
                (Subject::Window(window), place.visible)
            }
            ResolvedKind::Fake(_) | ResolvedKind::Tab(_) => {
                return Err(Error::CaptureFailed("this target has no X11 source".into()));
            }
        };
        let grabber = Grabber::new(&display)?;
        Ok(Self {
            display,
            grabber,
            subject,
            redirected: None,
            cursor,
            clicks: if clicks { ClickRecord::start() } else { None },
            interval: Duration::from_secs(1) / fps,
            next: Instant::now(),
            hold: false,
            area,
            size: None,
            last: Vec::new(),
            dropped: 0,
        })
    }

    /// The next press inside the captured area, in pixels of the first frame's size.
    fn next_click(&self) -> Option<CaptureEvent> {
        let size = self.size?;
        loop {
            let press = self.clicks.as_ref()?.try_next()?;
            let corner = (f64::from(self.area.x), f64::from(self.area.y));
            let click = to_event(press, corner, (self.area.width, self.area.height), 1.0);
            if let Some(CaptureEvent::Click {
                unix_ms,
                x,
                y,
                button,
            }) = click
            {
                let (x, y) = letterboxed((x, y), (self.area.width, self.area.height), size);
                return Some(CaptureEvent::Click {
                    unix_ms,
                    x,
                    y,
                    button,
                });
            }
        }
    }

    /// One picture of the subject as BGRX, in `grabber.pixels`.
    fn grab(&mut self) -> Result<Grabbed> {
        match self.subject {
            Subject::Screen(area) => {
                let root = self.display.root;
                if !self.grabber.grab(&self.display.conn, root, &area)? {
                    return Err(failed(
                        "the screen changed size and no longer holds the recorded area",
                    ));
                }
                Ok(Grabbed::Picture { top: None })
            }
            Subject::Window(window) => {
                let Some(place) = self.display.place(window)? else {
                    return Ok(Grabbed::Closed);
                };
                let conn = &self.display.conn;
                if self.redirected != Some(place.top) {
                    let automatic = composite::Redirect::AUTOMATIC;
                    let redirect = conn
                        .composite_redirect_window(place.top, automatic)
                        .map_err(failed)?;
                    if alive(redirect.check())?.is_none() {
                        return Ok(Grabbed::Nothing);
                    }
                    self.redirected = Some(place.top);
                }
                // Named anew for every picture: a resize or a remap gives the window
                // another pixmap, and the old name keeps the old picture.
                let pixmap = conn.generate_id().map_err(failed)?;
                let named = conn
                    .composite_name_window_pixmap(place.top, pixmap)
                    .map_err(failed)?;
                if alive(named.check())?.is_none() {
                    // Not on screen now; the recording runs on.
                    return Ok(Grabbed::Nothing);
                }
                let part = Rect {
                    x: place.visible.x - place.frame.x,
                    y: place.visible.y - place.frame.y,
                    ..place.visible
                };
                let grabbed = self.grabber.grab(conn, pixmap, &part);
                conn.free_pixmap(pixmap).map_err(failed)?;
                if !grabbed? {
                    // Resized between the two requests; the next picture is right.
                    return Ok(Grabbed::Nothing);
                }
                self.area = place.visible;
                Ok(Grabbed::Picture {
                    top: Some(place.top),
                })
            }
        }
    }

    /// Draws the pointer into the picture when it is over the captured area, and for a
    /// window, over that window and not one that covers it.
    fn draw_cursor(&mut self, top: Option<Window>) -> Result<()> {
        let conn = &self.display.conn;
        if let Some(top) = top {
            let pointer = conn.query_pointer(self.display.root).map_err(failed)?;
            if alive(pointer.reply())?.is_none_or(|p| p.child != top) {
                return Ok(());
            }
        }
        let image = conn.xfixes_get_cursor_image().map_err(failed)?;
        let Some(image) = alive(image.reply())? else {
            return Ok(());
        };
        let corner = (
            i32::from(image.x) - i32::from(image.xhot) - self.area.x,
            i32::from(image.y) - i32::from(image.yhot) - self.area.y,
        );
        blend(
            &mut self.grabber.pixels,
            (self.area.width, self.area.height),
            &image.cursor_image,
            usize::from(image.width),
            corner,
        );
        Ok(())
    }
}

enum Grabbed {
    /// `top` is a window subject's ancestor under the root.
    Picture {
        top: Option<Window>,
    },
    Nothing,
    Closed,
}

impl CaptureSource for X11Source {
    fn next_event(&mut self, timeout: Duration) -> Result<Option<CaptureEvent>> {
        if let Some(click) = self.next_click() {
            return Ok(Some(click));
        }
        let now = Instant::now();
        if self.hold || self.next > now + timeout {
            std::thread::sleep(timeout);
            return Ok(None);
        }
        std::thread::sleep(self.next.saturating_duration_since(now));
        let late = Instant::now().saturating_duration_since(self.next);
        let missed = (late.as_nanos() / self.interval.as_nanos()) as u32;
        self.next += self.interval * (missed + 1);
        match self.grab()? {
            Grabbed::Closed => return Ok(Some(CaptureEvent::Closed)),
            Grabbed::Nothing => return Ok(None),
            Grabbed::Picture { top } => {
                if self.cursor {
                    self.draw_cursor(top)?;
                }
            }
        }
        let size = (self.area.width, self.area.height);
        if self.grabber.pixels == self.last {
            return Ok(None);
        }
        // The intervals the grabs could not keep up with count as lost only when the
        // screen changed over them.
        if self.size.is_some() {
            self.dropped += u64::from(missed);
        }
        std::mem::swap(&mut self.grabber.pixels, &mut self.last);
        self.size.get_or_insert(size);
        Ok(Some(CaptureEvent::Frame(Frame {
            width: size.0,
            height: size.1,
            rgba: to_rgba(&self.last),
        })))
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Every picture handed out must be stored: one that is thrown away may be the last
    /// change before the screen stands still, and would not be handed out again.
    fn paced(&self) -> bool {
        true
    }

    fn hold_frames(&mut self, hold: bool) {
        self.hold = hold;
    }
}

/// Where a point of a picture is after `store::letterbox` fitted it into `to`.
fn letterboxed(point: (i32, i32), from: (u32, u32), to: (u32, u32)) -> (i32, i32) {
    if from == to {
        return point;
    }
    let (fw, fh) = (f64::from(from.0), f64::from(from.1));
    let (tw, th) = (f64::from(to.0), f64::from(to.1));
    let scale = (tw / fw).min(th / fh);
    (
        (f64::from(point.0) * scale + (tw - fw * scale) / 2.0) as i32,
        (f64::from(point.1) * scale + (th - fh * scale) / 2.0) as i32,
    )
}

/// BGRX to RGBA. The fourth byte is unused, or the alpha of a window drawn on nothing.
fn to_rgba(bgrx: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgrx.len());
    for [b, g, r, _] in bgrx.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[*r, *g, *b, 255]);
    }
    rgba
}

/// Draws a cursor (premultiplied ARGB, `width` wide) over a BGRX picture.
fn blend(picture: &mut [u8], size: (u32, u32), cursor: &[u32], width: usize, corner: (i32, i32)) {
    if width == 0 {
        return;
    }
    for (i, argb) in cursor.iter().enumerate() {
        let x = corner.0 + (i % width) as i32;
        let y = corner.1 + (i / width) as i32;
        if !(0..size.0 as i32).contains(&x) || !(0..size.1 as i32).contains(&y) {
            continue;
        }
        let at = (y as usize * size.0 as usize + x as usize) * 4;
        let [b, g, r, a] = argb.to_le_bytes();
        for (under, over) in picture[at..at + 3].iter_mut().zip([b, g, r]) {
            let kept = u32::from(*under) * (255 - u32::from(a)) / 255;
            *under = (u32::from(over) + kept).min(255) as u8;
        }
    }
}

/// Copies pixels from the server, through shared memory when the server is on this
/// machine and through the connection otherwise.
struct Grabber {
    segment: Option<Segment>,
    shared: bool,
    pixels: Vec<u8>,
}

impl Grabber {
    fn new(display: &Display) -> Result<Self> {
        let conn = &display.conn;
        let shared = conn
            .extension_information(shm::X11_EXTENSION_NAME)
            .map_err(failed)?
            .is_some()
            && alive(conn.shm_query_version().map_err(failed)?.reply())?.is_some();
        Ok(Self {
            segment: None,
            shared,
            pixels: Vec::new(),
        })
    }

    /// Reads `area` of the drawable into `pixels`. False when the drawable does not hold
    /// the area.
    fn grab(&mut self, conn: &RustConnection, from: Drawable, area: &Rect) -> Result<bool> {
        let length = area.width as usize * area.height as usize * 4;
        if self.shared
            && self
                .segment
                .as_ref()
                .is_none_or(|s| s.memory.len() < length)
        {
            if let Some(old) = self.segment.take() {
                conn.shm_detach(old.id).map_err(failed)?;
            }
            self.segment = Segment::new(conn, length)?;
            // A server in another container or on another machine cannot attach it.
            self.shared = self.segment.is_some();
        }
        let (x, y) = (area.x as i16, area.y as i16);
        let (width, height) = (area.width as u16, area.height as u16);
        let depth = if let Some(segment) = &self.segment {
            let reply = conn
                .shm_get_image(
                    from,
                    x,
                    y,
                    width,
                    height,
                    u32::MAX,
                    ImageFormat::Z_PIXMAP.into(),
                    segment.id,
                    0,
                )
                .map_err(failed)?
                .reply();
            let Some(reply) = found(reply)? else {
                return Ok(false);
            };
            check_format(conn, reply.depth)?;
            segment.memory.copy_to(length, &mut self.pixels);
            reply.depth
        } else {
            let reply = conn
                .get_image(ImageFormat::Z_PIXMAP, from, x, y, width, height, u32::MAX)
                .map_err(failed)?
                .reply();
            let Some(reply) = found(reply)? else {
                return Ok(false);
            };
            check_format(conn, reply.depth)?;
            self.pixels = reply.data;
            reply.depth
        };
        if self.pixels.len() < length {
            return Err(failed(format!("a short picture of depth {depth}")));
        }
        self.pixels.truncate(length);
        Ok(true)
    }
}

/// None for the errors that say the drawable is gone or does not hold the area.
fn found<T>(reply: std::result::Result<T, ReplyError>) -> Result<Option<T>> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(e))
            if matches!(
                e.error_kind,
                ErrorKind::Match | ErrorKind::Drawable | ErrorKind::Window | ErrorKind::Pixmap
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(failed(e)),
    }
}

/// Depths 24 and 32 in 32 bits are BGRX on every server in use; a 30-bit screen is not.
fn check_format(conn: &RustConnection, depth: u8) -> Result<()> {
    let bits = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|f| f.depth == depth)
        .map(|f| f.bits_per_pixel);
    if matches!(depth, 24 | 32) && bits == Some(32) {
        return Ok(());
    }
    Err(failed(format!(
        "a screen of depth {depth} cannot be recorded; 24 and 32 can"
    )))
}

/// Shared memory attached here and in the server.
struct Segment {
    id: shm::Seg,
    memory: SharedMemory,
}

impl Segment {
    /// None when the system or the server refuses it.
    fn new(conn: &RustConnection, length: usize) -> Result<Option<Self>> {
        let Some(memory) = SharedMemory::new(length) else {
            return Ok(None);
        };
        let attached = attach(conn, memory.key());
        memory.remove_when_unused();
        Ok(attached?.map(|id| Self { id, memory }))
    }
}

fn attach(conn: &RustConnection, key: u32) -> Result<Option<shm::Seg>> {
    let id = conn.generate_id().map_err(failed)?;
    let attached = conn.shm_attach(id, key, false).map_err(failed)?.check();
    Ok(alive(attached)?.map(|()| id))
}

/// The pointer's place on the screen. The connection is kept, as a drag asks many times a
/// second.
pub fn pointer() -> Option<(i32, i32)> {
    static CONNECTION: OnceLock<Option<(RustConnection, Window)>> = OnceLock::new();
    let (conn, root) = CONNECTION
        .get_or_init(|| {
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots[screen].root;
            Some((conn, root))
        })
        .as_ref()?;
    let reply = conn.query_pointer(*root).ok()?.reply().ok()?;
    Some((reply.root_x.into(), reply.root_y.into()))
}

/// Whether an X server takes connections on `display`.
pub fn display_ready(display: &str) -> bool {
    x11rb::connect(Some(display)).is_ok()
}

/// A connection of the click recorder's own.
pub(super) fn connect() -> std::result::Result<RustConnection, ConnectionError> {
    x11rb::connect(None)
        .map(|(conn, _)| conn)
        .map_err(|_| ConnectionError::UnknownError)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn visible_leaves_out_the_shadow() {
        let client = rect(100, 100, 200, 100);
        assert_eq!(visible(&client, [0; 4]), client);
        assert_eq!(visible(&client, [20, 20, 10, 30]), rect(120, 110, 160, 60));
    }

    #[test]
    fn overlap_is_the_shared_part() {
        let a = rect(0, 0, 100, 100);
        assert_eq!(
            overlap(&a, &rect(50, -10, 100, 50)),
            Some(rect(50, 0, 50, 40))
        );
        assert_eq!(overlap(&a, &rect(100, 0, 10, 10)), None);
    }

    #[test]
    fn pixels_become_opaque_rgba() {
        assert_eq!(
            to_rgba(&[1, 2, 3, 0, 4, 5, 6, 9]),
            [3, 2, 1, 255, 6, 5, 4, 255]
        );
    }

    #[test]
    fn a_cursor_is_blended_and_clipped() {
        // A 2 by 1 cursor, opaque red and half transparent white, over a black 2 by 2
        // picture.
        let cursor = [0xffff_0000, 0x8080_8080];
        let mut picture = vec![0; 16];
        blend(&mut picture, (2, 2), &cursor, 2, (0, 1));
        assert_eq!(picture[8..], [0, 0, 255, 0, 128, 128, 128, 0]);
        assert_eq!(picture[..8], [0; 8]);
        let mut clipped = vec![0; 16];
        blend(&mut clipped, (2, 2), &cursor, 2, (-1, -1));
        blend(&mut clipped, (2, 2), &cursor, 2, (2, 0));
        assert_eq!(clipped, [0; 16]);
        blend(&mut clipped, (2, 2), &[], 0, (0, 0));
    }

    #[test]
    fn clicks_follow_the_letterbox() {
        assert_eq!(letterboxed((10, 20), (100, 100), (100, 100)), (10, 20));
        // 200 by 100 fits 100 by 100 at half size, 25 pixels down.
        assert_eq!(letterboxed((100, 50), (200, 100), (100, 100)), (50, 50));
        assert_eq!(letterboxed((0, 0), (200, 100), (100, 100)), (0, 25));
    }

    #[test]
    fn a_process_is_named_by_its_executable() {
        let own = std::env::current_exe().unwrap();
        assert_eq!(
            process_name(std::process::id()),
            own.file_name().unwrap().to_str().unwrap()
        );
        assert_eq!(process_name(0), "");
    }
}
