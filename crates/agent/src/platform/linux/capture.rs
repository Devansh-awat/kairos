//! A picture of the window in front, for frames. Wayland through ext-image-copy-capture of the window's own toplevel
//! (no cursor, nothing on top of it), X11 through GetImage.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_callback, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::backend::WaylandError;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1};
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, KeyButMask};

use super::session::{self, SessionEnv};
use super::{hyprland, x11};
use crate::frames::{shrink, Image, Spot};

const TIMEOUT: Duration = Duration::from_secs(3);
const ENV_FOR: Duration = Duration::from_secs(300);
// No real window is this big, and a buffer the compositor asks for beyond it is refused rather than allocated.
const MAX_SIDE: u32 = 16384;

fn env() -> Result<SessionEnv> {
    static FOUND: Mutex<Option<(Instant, SessionEnv)>> = Mutex::new(None);
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, env)) = &*found {
        if at.elapsed() < ENV_FOR {
            return Ok(env.clone());
        }
    }
    let env = session::discover().ok_or_else(|| anyhow!("no graphical session"))?;
    *found = Some((Instant::now(), env.clone()));
    Ok(env)
}

/// The window `window` of process `pid` if it is still the one in front, None when another one is.
pub fn capture(backend: &str, window: u64, pid: u32) -> Result<Option<Image>> {
    let env = env()?;
    match backend {
        hyprland::NAME => {
            let dir = env.hyprland_dir().ok_or_else(|| anyhow!("no Hyprland socket"))?;
            let Some((fg, id)) = hyprland::front(&dir) else { return Ok(None) };
            if fg.pid != pid || fg.window != window {
                return Ok(None);
            }
            toplevel(&env, &id)
        }
        x11::NAME => x11_window(&env, window),
        other => bail!("frames don't work with the {other} focus backend yet"),
    }
}

/// How often to look where the pointer is while a frame's window is in front: X11 tells whether a button is down, so
/// often enough to see most clicks; Hyprland only tells where it is.
pub fn pointer_every(backend: &str) -> Option<Duration> {
    match backend {
        hyprland::NAME => Some(Duration::from_secs(1)),
        x11::NAME => Some(Duration::from_millis(100)),
        _ => None,
    }
}

/// Where the pointer is over the window `window` of process `pid`, None when that window isn't the one in front.
pub fn pointer(backend: &str, window: u64, pid: u32) -> Option<Spot> {
    let env = env().ok()?;
    match backend {
        hyprland::NAME => {
            let dir = env.hyprland_dir()?;
            let (fg, at, size) = hyprland::placed(&dir)?;
            if fg.pid != pid || fg.window != window {
                return None;
            }
            let (x, y) = hyprland::cursor(&dir)?;
            Some(Spot { x: x - at.0, y: y - at.1, w: size.0, h: size.1, down: None })
        }
        x11::NAME => x11_pointer(&env, window),
        _ => None,
    }
}

fn x11_pointer(env: &SessionEnv, window: u64) -> Option<Spot> {
    // One connection for the samples, made again when the display changes or a request fails.
    static CONN: Mutex<Option<(SessionEnv, x11::X11)>> = Mutex::new(None);
    let mut held = CONN.lock().unwrap_or_else(|e| e.into_inner());
    if held.as_ref().is_none_or(|(e, _)| e != env) {
        *held = Some((env.clone(), x11::connect(env).ok()?));
    }
    let x = &held.as_ref()?.1;
    let win = u32::try_from(window).ok()?;
    let spot = (|| {
        if x.active_window() != Some(win) {
            return Ok(None);
        }
        let geo = x.conn.get_geometry(win)?.reply()?;
        let p = x.conn.query_pointer(win)?.reply()?;
        let buttons = u16::from(p.mask) & (u16::from(KeyButMask::BUTTON1) | u16::from(KeyButMask::BUTTON2) | u16::from(KeyButMask::BUTTON3));
        anyhow::Ok(Some(Spot { x: f64::from(p.win_x), y: f64::from(p.win_y), w: f64::from(geo.width), h: f64::from(geo.height), down: Some(buttons != 0) }))
    })();
    match spot {
        Ok(s) => s,
        Err(_) => {
            *held = None;
            None
        }
    }
}

fn x11_window(env: &SessionEnv, window: u64) -> Result<Option<Image>> {
    let x = x11::connect(env)?;
    let win = u32::try_from(window)?;
    if x.active_window() != Some(win) {
        return Ok(None);
    }
    let geo = x.conn.get_geometry(win)?.reply()?;
    let screen = x.conn.get_geometry(x.root)?.reply()?;
    let at = x.conn.translate_coordinates(win, x.root, 0, 0)?.reply()?;
    // GetImage refuses a rectangle that isn't all on the screen.
    let (ax, ay) = (i32::from(at.dst_x), i32::from(at.dst_y));
    let (x0, y0) = ((-ax).max(0), (-ay).max(0));
    let x1 = i32::from(geo.width).min(i32::from(screen.width) - ax);
    let y1 = i32::from(geo.height).min(i32::from(screen.height) - ay);
    if x1 <= x0 || y1 <= y0 {
        return Ok(None);
    }
    let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let img = x.conn.get_image(ImageFormat::Z_PIXMAP, win, x0 as i16, y0 as i16, w as u16, h as u16, !0)?.reply()?;
    if img.depth != 24 && img.depth != 32 {
        bail!("windows of depth {} aren't supported", img.depth);
    }
    let stride = img.data.len() / h as usize;
    if stride < w as usize * 4 {
        bail!("unexpected X11 image layout");
    }
    Ok(Some(shrink(&img.data, w, h, stride, true)))
}

#[derive(Default)]
struct State {
    ids: Vec<(ExtForeignToplevelHandleV1, String)>,
    synced: bool,
    size: Option<(u32, u32)>,
    formats: Vec<wl_shm::Format>,
    constraints: bool,
    stopped: bool,
    ready: bool,
    failed: Option<String>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        s.synced = true;
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(_: &mut Self, _: &ExtForeignToplevelListV1, _: ext_foreign_toplevel_list_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    event_created_child!(State, ExtForeignToplevelListV1, [ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())]);
}

// Titles arrive here too and are dropped unread.
impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(s: &mut Self, h: &ExtForeignToplevelHandleV1, e: ext_foreign_toplevel_handle_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } = e {
            s.ids.push((h.clone(), identifier));
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(s: &mut Self, _: &ExtImageCopyCaptureSessionV1, e: ext_image_copy_capture_session_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => s.size = Some((width, height)),
            ext_image_copy_capture_session_v1::Event::ShmFormat { format: WEnum::Value(f) } => s.formats.push(f),
            ext_image_copy_capture_session_v1::Event::Done => s.constraints = true,
            ext_image_copy_capture_session_v1::Event::Stopped => s.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(s: &mut Self, _: &ExtImageCopyCaptureFrameV1, e: ext_image_copy_capture_frame_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            ext_image_copy_capture_frame_v1::Event::Ready => s.ready = true,
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => s.failed = Some(format!("{reason:?}")),
            _ => {}
        }
    }
}

macro_rules! ignore {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore!(wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, ExtForeignToplevelImageCaptureSourceManagerV1, ExtImageCaptureSourceV1, ExtImageCopyCaptureManagerV1);

/// Dispatches until `done`, giving up at `deadline` so a compositor that never answers can't hold frames forever.
fn wait(queue: &mut EventQueue<State>, s: &mut State, deadline: Instant, done: impl Fn(&State) -> bool) -> Result<()> {
    loop {
        queue.dispatch_pending(s)?;
        if done(s) {
            return Ok(());
        }
        queue.flush()?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("the compositor didn't answer");
        }
        let Some(guard) = queue.prepare_read() else { continue };
        let mut fd = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd for the duration of the call.
        let n = unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, 1000) as i32) };
        if n > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        } else if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            bail!("poll failed: {}", std::io::Error::last_os_error());
        }
    }
}

fn sync(conn: &Connection, queue: &mut EventQueue<State>, s: &mut State, deadline: Instant) -> Result<()> {
    s.synced = false;
    conn.display().sync(&queue.handle(), ());
    wait(queue, s, deadline, |s| s.synced)
}

/// The toplevel ext-foreign-toplevel-list calls `id`, None when it is gone.
fn toplevel(env: &SessionEnv, id: &str) -> Result<Option<Image>> {
    let deadline = Instant::now() + TIMEOUT;
    let socket = env.wayland_socket().ok_or_else(|| anyhow!("no Wayland socket"))?;
    let conn = Connection::from_socket(UnixStream::connect(socket)?)?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let missing = |what: &str| anyhow!("the compositor has no {what}");
    let list: ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).map_err(|_| missing("ext_foreign_toplevel_list_v1"))?;
    let sources: ExtForeignToplevelImageCaptureSourceManagerV1 = globals.bind(&qh, 1..=1, ()).map_err(|_| missing("toplevel capture source"))?;
    let manager: ExtImageCopyCaptureManagerV1 = globals.bind(&qh, 1..=1, ()).map_err(|_| missing("ext_image_copy_capture_manager_v1"))?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|_| missing("wl_shm"))?;
    let mut s = State::default();
    sync(&conn, &mut queue, &mut s, deadline)?;
    sync(&conn, &mut queue, &mut s, deadline)?;
    list.stop();
    let Some(handle) = s.ids.iter().find(|(_, i)| i == id).map(|(h, _)| h.clone()) else { return Ok(None) };
    let source = sources.create_source(&handle, &qh, ());
    let session = manager.create_session(&source, Options::empty(), &qh, ());
    wait(&mut queue, &mut s, deadline, |s| s.constraints || s.stopped)?;
    if s.stopped {
        return Ok(None);
    }
    let (w, h) = s.size.filter(|&(w, h)| (1..=MAX_SIDE).contains(&w) && (1..=MAX_SIDE).contains(&h)).ok_or_else(|| anyhow!("the compositor gave no usable size"))?;
    let format = [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888, wl_shm::Format::Xbgr8888, wl_shm::Format::Abgr8888]
        .into_iter()
        .find(|f| s.formats.contains(f))
        .ok_or_else(|| anyhow!("the compositor offers no 32-bit format"))?;
    let stride = w as usize * 4;
    let len = stride * h as usize;
    // SAFETY: memfd_create with a static name; the fd is owned by the File from here on.
    let fd = unsafe { libc::memfd_create(c"kairos-frame".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd_create failed: {}", std::io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor nothing else owns.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.set_len(len as u64)?;
    let pool = shm.create_pool(file.as_fd(), i32::try_from(len)?, &qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, &qh, ());
    let frame = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, w as i32, h as i32);
    frame.capture();
    wait(&mut queue, &mut s, deadline, |s| s.ready || s.failed.is_some() || s.stopped)?;
    if let Some(why) = s.failed {
        // The window went away or changed size between the two steps.
        if why.contains("BufferConstraints") || why.contains("Stopped") {
            return Ok(None);
        }
        bail!("the compositor could not capture the window: {why}");
    }
    if !s.ready {
        return Ok(None);
    }
    let mut px = vec![0u8; len];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut px)?;
    let bgr = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
    Ok(Some(shrink(&px, w, h, stride, bgr)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a Hyprland session, KAIROS_FRAME_OUT=<file.jpg> keeps the picture"]
    fn hyprland_captures_the_window_in_front_and_nothing_else() {
        let env = env().unwrap();
        let (fg, _) = hyprland::front(&env.hyprland_dir().unwrap()).expect("a window in front");
        let started = Instant::now();
        let img = capture(hyprland::NAME, fg.window, fg.pid).unwrap().expect("the window in front");
        let took = started.elapsed();
        let again = capture(hyprland::NAME, fg.window, fg.pid).unwrap().unwrap();
        println!("{}x{} in {took:?}, change {:?}", img.w, img.h, crate::frames::change(&img, &again));
        assert!(img.w > 0 && img.h > 0 && img.rgb.iter().any(|&v| v != 0));
        assert_eq!(capture(hyprland::NAME, fg.window, fg.pid + 1).unwrap(), None, "another process");
        assert_eq!(capture(hyprland::NAME, fg.window + 1, fg.pid).unwrap(), None, "another window");
        keep(&img);
    }

    #[test]
    #[ignore = "needs an X server whose active window is an X11 one, KAIROS_FRAME_OUT=<file.jpg> keeps the picture"]
    fn x11_captures_the_active_window_and_nothing_else() {
        let env = env().unwrap();
        let active = x11::connect(&env).unwrap().active_window().expect("an active window");
        let img = capture(x11::NAME, u64::from(active), 0).unwrap().expect("the active window");
        println!("{}x{}", img.w, img.h);
        assert!(img.rgb.iter().any(|&v| v != 0));
        assert_eq!(capture(x11::NAME, u64::from(active) + 1, 0).unwrap(), None, "another window");
        keep(&img);
    }

    fn keep(img: &Image) {
        if let Ok(out) = std::env::var("KAIROS_FRAME_OUT") {
            let mut jpg = Vec::new();
            jpeg_encoder::Encoder::new(&mut jpg, 70).encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
            std::fs::write(out, jpg).unwrap();
        }
    }
}
