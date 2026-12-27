//! Mouse and keyboard input through the RemoteDesktop portal, which asks the
//! user first, and the libei connection it hands out. COSMIC also has a private
//! interface that skips the question. DeskDive never uses it.

use std::os::fd::OwnedFd;
use std::sync::Condvar;

use futures::StreamExt;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability as Capability, EiEvent};
use zbus::MessageStream;

use super::keymap::{Keymap, Layout};
use super::portal::{self, token::TokenStore};
use super::*;

const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
/// Lock is the second of the eight core modifiers.
const CAPS_LOCK: u32 = 1 << 1;
/// One wheel notch in libei units. Positive scrolls down.
const NOTCH: i32 = 120;

fn failed(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(format!("COSMIC input: {error}"))
}

/// The permission to control the desktop, and the devices that came with it.
pub(super) struct Remote {
    shared: Arc<Shared>,
    stop: CancellationToken,
}

#[derive(Default)]
struct Shared {
    status: Mutex<Status>,
    changed: Condvar,
}

#[derive(Default)]
enum Status {
    #[default]
    Asking,
    Live(Live),
    Off,
}

struct Live {
    connection: Connection,
    /// Only those COSMIC currently accepts events from.
    devices: Vec<Device>,
    keymap: Option<Arc<Keymap>>,
    layout: Layout,
}

impl Live {
    fn device(&self, capability: Capability) -> Option<&Device> {
        self.devices.iter().find(|d| d.has_capability(capability))
    }

    fn ready(&self) -> bool {
        use Capability::{Button, Keyboard, PointerAbsolute, Scroll};
        self.keymap.is_some()
            && [PointerAbsolute, Button, Scroll, Keyboard]
                .iter()
                .all(|c| self.device(*c).is_some())
    }
}

impl Remote {
    /// Asks for permission, and waits up to `patience` for the answer. A later
    /// answer still counts.
    pub(super) fn start(patience: Duration) -> Result<Self, DesktopError> {
        let remote = Self {
            shared: Arc::default(),
            stop: CancellationToken::new(),
        };
        let (shared, stop) = (remote.shared.clone(), remote.stop.clone());
        std::thread::Builder::new()
            .name("deskdive-cosmic-input".into())
            .spawn(move || {
                let result = capture_runtime().and_then(|rt| rt.block_on(run(&shared, &stop)));
                *shared.status.lock().unwrap() = Status::Off;
                shared.changed.notify_all();
                match result {
                    Ok(()) => {}
                    Err(DesktopError::Cancelled) => {
                        tracing::warn!("COSMIC input was declined. DeskDive cannot click or type.");
                    }
                    Err(error) => tracing::warn!("{error}. DeskDive cannot click or type."),
                }
            })
            .map_err(failed)?;
        let status = remote.shared.status.lock().unwrap();
        let waiting = |status: &mut Status| match status {
            Status::Asking => true,
            Status::Live(live) => !live.ready(),
            Status::Off => false,
        };
        let _ = remote
            .shared
            .changed
            .wait_timeout_while(status, patience, waiting);
        Ok(remote)
    }

    pub(super) fn ready(&self) -> bool {
        matches!(&*self.shared.status.lock().unwrap(), Status::Live(live) if live.ready())
    }

    fn with<T>(
        &self,
        act: impl FnOnce(&Live) -> Result<T, DesktopError>,
    ) -> Result<T, DesktopError> {
        match &*self.shared.status.lock().unwrap() {
            Status::Live(live) => act(live),
            Status::Asking => Err(DesktopError::Unavailable(
                "COSMIC input is waiting for permission. Answer the dialog on the desktop".into(),
            )),
            Status::Off => Err(DesktopError::Unavailable("COSMIC input is off".into())),
        }
    }

    fn send(
        &self,
        capability: Capability,
        act: impl FnOnce(&Device) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        self.with(|live| {
            let device = live.device(capability).ok_or_else(|| {
                DesktopError::Unavailable("COSMIC paused this input device".into())
            })?;
            act(device)?;
            device
                .device()
                .frame(live.connection.serial(), monotonic_micros());
            live.connection.flush().map_err(|error| {
                // Part of the event may be on its way. COSMIC lets go of every
                // key and button once the connection ends.
                self.stop.cancel();
                failed(error)
            })
        })
    }

    /// Undoes a press. A lost or paused device has already let go.
    fn release(
        &self,
        capability: Capability,
        act: impl FnOnce(&Device) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        match self.send(capability, act) {
            Err(DesktopError::Unavailable(_)) => Ok(()),
            result => result,
        }
    }

    pub(super) fn move_to(
        &self,
        monitors: &[WaylandMonitor],
        point: (i32, i32),
    ) -> Result<(), DesktopError> {
        self.send(Capability::PointerAbsolute, |device| {
            let regions = device.regions().iter().map(|r| Region {
                output: r.mapping_id.as_deref(),
                origin: (r.x, r.y),
                size: (r.width, r.height),
            });
            let (x, y) = locate(monitors, regions, point).ok_or_else(|| {
                DesktopError::InvalidInput("Target outside the displays COSMIC shared".into())
            })?;
            interface::<ei::PointerAbsolute>(device)?.motion_absolute(x, y);
            Ok(())
        })
    }

    pub(super) fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        use ei::button::ButtonState::{Press, Released};
        // linux/input-event-codes.h
        let code = match button {
            MouseButton::Left => 0x110,
            MouseButton::Right => 0x111,
            MouseButton::Middle => 0x112,
        };
        let state = if pressed { Press } else { Released };
        let act = |device: &Device| {
            interface::<ei::Button>(device)?.button(code, state);
            Ok(())
        };
        if pressed {
            self.send(Capability::Button, act)
        } else {
            self.release(Capability::Button, act)
        }
    }

    /// Positive scrolls up.
    pub(super) fn wheel(&self, notches: i32) -> Result<(), DesktopError> {
        self.send(Capability::Scroll, |device| {
            interface::<ei::Scroll>(device)?
                .scroll_discrete(0, notches.saturating_neg().saturating_mul(NOTCH));
            Ok(())
        })
    }

    /// `code` is a kernel key code, from `keymap`.
    pub(super) fn key(&self, code: u32, pressed: bool) -> Result<(), DesktopError> {
        use ei::keyboard::KeyState::{Press, Released};
        let state = if pressed { Press } else { Released };
        let act = |device: &Device| {
            interface::<ei::Keyboard>(device)?.key(code, state);
            Ok(())
        };
        if pressed {
            self.send(Capability::Keyboard, act)
        } else {
            self.release(Capability::Keyboard, act)
        }
    }

    pub(super) fn keymap(&self) -> Result<(Arc<Keymap>, Layout), DesktopError> {
        self.with(|live| {
            let keymap = live
                .keymap
                .clone()
                .ok_or_else(|| failed("no keyboard layout"))?;
            Ok((keymap, live.layout))
        })
    }

    /// Sends characters without keys. X11 windows misread them as other keys,
    /// and COSMIC drops the whole connection when `text` is long.
    pub(super) fn characters(&self, text: &str) -> Result<(), DesktopError> {
        self.send(Capability::Text, |device| {
            interface::<ei::Text>(device)?.utf8(text);
            Ok(())
        })
    }

    pub(super) fn has_characters(&self) -> bool {
        self.with(|live| Ok(live.device(Capability::Text).is_some()))
            .unwrap_or(false)
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn interface<T: ei::Interface>(device: &Device) -> Result<T, DesktopError> {
    device
        .interface()
        .ok_or_else(|| failed(format!("no {} on this device", T::NAME)))
}

fn monotonic_micros() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer is valid for the call, and this clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000
}

struct Region<'a> {
    output: Option<&'a str>,
    origin: (u32, u32),
    size: (u32, u32),
}

/// From desktop pixels to the position libei expects.
fn locate<'a>(
    monitors: &[WaylandMonitor],
    regions: impl Iterator<Item = Region<'a>>,
    (x, y): (i32, i32),
) -> Option<(f32, f32)> {
    let monitor = monitors.iter().find(|m| m.info.bounds.contains(x, y))?;
    let (screen, logical) = (monitor.info.bounds, monitor.logical);
    // COSMIC names the output. The size guards against a layout that changed.
    let region = regions
        .filter(|r| r.size == (logical.width, logical.height))
        .find(|r| match r.output {
            Some(name) => name == monitor.info.id,
            None => {
                (i64::from(r.origin.0), i64::from(r.origin.1))
                    == (logical.x.into(), logical.y.into())
            }
        })?;
    // Aim inside the pixel, so that rounding cannot reach the one before.
    let axis = |pixel: i32, start: i32, pixels: u32, size: u32, origin: u32| {
        let inside = f64::from(pixel) - f64::from(start) + 0.25;
        (inside * f64::from(size) / f64::from(pixels) + f64::from(origin)) as f32
    };
    Some((
        axis(x, screen.x, screen.width, logical.width, region.origin.0),
        axis(y, screen.y, screen.height, logical.height, region.origin.1),
    ))
}

struct Grant {
    /// The portal ends the session when this closes.
    _bus: zbus::Connection,
    path: zbus::OwnedObjectPath,
    closed: MessageStream,
    socket: OwnedFd,
}

async fn authorize(store: &TokenStore<'_>) -> Result<Grant, DesktopError> {
    let bus = zbus::Connection::session().await.map_err(failed)?;
    let mut responses = portal::signals(&bus, "org.freedesktop.portal.Request", "Response")
        .await
        .map_err(failed)?;
    let closed = portal::signals(&bus, portal::SESSION, "Closed")
        .await
        .map_err(failed)?;
    let path = portal::create_session(&bus, &mut responses, REMOTE).await?;
    let mut options = HashMap::from([
        ("handle_token", portal::handle_token()),
        ("types", Variant::from(3u32)), // keyboard and pointer
    ]);
    // Tokens are single-use, so forget this one before it is sent.
    if store.select_sources(&mut options).unwrap_or(false) {
        store
            .replace(None)
            .map_err(|_| failed("cannot retire the stored permission"))?;
    }
    let select = (&path, options);
    portal::request(&bus, &mut responses, REMOTE, "SelectDevices", &select).await?;
    let options = HashMap::from([("handle_token", portal::handle_token())]);
    let start = (&path, "", options);
    let mut result = portal::request(&bus, &mut responses, REMOTE, "Start", &start).await?;
    let token = result
        .remove("restore_token")
        .and_then(|value| String::try_from(value).ok());
    if store.replace(token).is_err() {
        tracing::warn!("Could not store the COSMIC input permission");
    }
    let reply = bus
        .call_method(
            Some(portal::SERVICE),
            portal::ROOT,
            Some(REMOTE),
            "ConnectToEIS",
            &(&path, portal::Properties::new()),
        )
        .await
        .map_err(failed)?;
    let socket: zbus::OwnedFd = reply.body().deserialize().map_err(failed)?;
    Ok(Grant {
        _bus: bus,
        path,
        closed,
        socket: socket.into(),
    })
}

async fn run(shared: &Shared, stop: &CancellationToken) -> Result<(), DesktopError> {
    let dir = crate::config::default_config_dir().map(|dir| dir.join("remote-desktop"));
    let store = TokenStore::remote_desktop(dir.as_deref());
    // The user may take as long as they like. Nothing works before they answer.
    let mut grant = tokio::select! {
        biased;
        _ = stop.cancelled() => return Ok(()),
        grant = authorize(&store) => grant?,
    };
    let path = grant.path;
    let closed = async {
        while let Some(Ok(message)) = grant.closed.next().await {
            if message.header().path() == Some(&path) {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        _ = closed => Err(failed("the permission was withdrawn")),
        result = serve(shared, UnixStream::from(grant.socket)) => result,
    }
}

/// Keeps track of the devices until the connection ends.
async fn serve(shared: &Shared, socket: UnixStream) -> Result<(), DesktopError> {
    let context = ei::Context::new(socket).map_err(failed)?;
    let (connection, mut events) = context
        .handshake_tokio("DeskDive", ei::handshake::ContextType::Sender)
        .await
        .map_err(failed)?;
    *shared.status.lock().unwrap() = Status::Live(Live {
        connection: connection.clone(),
        devices: Vec::new(),
        keymap: None,
        layout: Layout::default(),
    });
    let mut sequence = 0;
    while let Some(event) = events.next().await {
        let mut status = shared.status.lock().unwrap();
        let Status::Live(live) = &mut *status else {
            return Ok(());
        };
        match event.map_err(failed)? {
            EiEvent::SeatAdded(event) => event.seat.bind_capabilities(
                Capability::PointerAbsolute
                    | Capability::Button
                    | Capability::Scroll
                    | Capability::Keyboard
                    | Capability::Text,
            ),
            EiEvent::DeviceAdded(event) if event.device.keymap().is_some() => {
                live.keymap = event.device.keymap().and_then(read_keymap).map(Arc::new);
            }
            EiEvent::DeviceResumed(event) => {
                sequence += 1;
                event
                    .device
                    .device()
                    .start_emulating(sequence, event.serial);
                live.devices.push(event.device);
            }
            EiEvent::DevicePaused(event) => live.devices.retain(|d| *d != event.device),
            EiEvent::DeviceRemoved(event) => live.devices.retain(|d| *d != event.device),
            EiEvent::KeyboardModifiers(event) => {
                live.layout = Layout {
                    group: event.group,
                    caps_lock: event.locked & CAPS_LOCK != 0,
                };
            }
            EiEvent::Disconnected(event) => {
                return Err(failed(
                    event.explanation.as_deref().unwrap_or("disconnected"),
                ));
            }
            _ => {}
        }
        connection.flush().map_err(failed)?;
        shared.changed.notify_all();
    }
    Err(failed("COSMIC closed the connection"))
}

fn read_keymap(source: &reis::event::Keymap) -> Option<Keymap> {
    use std::os::unix::fs::FileExt;
    if source.type_ != ei::keyboard::KeymapType::Xkb || source.size > 1 << 24 {
        return None;
    }
    let file = std::fs::File::from(source.fd.try_clone().ok()?);
    let mut text = vec![0; source.size as usize];
    file.read_exact_at(&mut text, 0).ok()?;
    Keymap::parse(std::str::from_utf8(&text).ok()?.trim_end_matches('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reis::eis;
    use reis::request::EisRequest;

    fn monitor(id: &str, screen: Rect, logical: Rect) -> WaylandMonitor {
        WaylandMonitor {
            info: MonitorInfo {
                id: id.into(),
                bounds: screen,
                scale_factor: 1.0,
                primary: false,
                work_area: None,
            },
            logical,
        }
    }

    fn area(x: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn points_map_into_the_region_of_their_own_output() {
        let monitors = [
            monitor("HDMI-A-1", area(0, 1920, 1080), area(0, 1920, 1080)),
            monitor("DP-1", area(1920, 3840, 2160), area(1920, 2560, 1440)),
        ];
        let regions = |names: [Option<&'static str>; 2]| {
            [(0, (1920, 1080)), (1920, (2560, 1440))]
                .into_iter()
                .zip(names)
                .map(|((x, size), output)| Region {
                    output,
                    origin: (x, 0),
                    size,
                })
        };
        for names in [[Some("HDMI-A-1"), Some("DP-1")], [None, None]] {
            let at = |point| locate(&monitors, regions(names), point);
            assert_eq!(at((10, 20)), Some((10.25, 20.25)));
            let (x, y) = at((1920 + 3839, 2159)).unwrap();
            assert!((x - 4479.5).abs() < 0.01 && (y - 1439.5).abs() < 0.01);
            assert_eq!(at((-1, 0)), None);
            assert_eq!(at((5760, 0)), None);
        }
        // An output COSMIC did not share, or one that changed its size since.
        let unknown = regions([Some("HDMI-A-1"), Some("DP-2")]);
        assert_eq!(locate(&monitors, unknown, (2000, 5)), None);
        let resized = [Region {
            output: Some("DP-1"),
            origin: (1920, 0),
            size: (1920, 1080),
        }];
        assert_eq!(locate(&monitors, resized.into_iter(), (2000, 5)), None);
    }

    #[test]
    fn nothing_is_sent_before_permission_or_after_losing_it() {
        let remote = Remote {
            shared: Arc::default(),
            stop: CancellationToken::new(),
        };
        let refused = |remote: &Remote| {
            assert!(!remote.ready() && !remote.has_characters());
            assert!(remote.key(30, true).is_err());
            assert!(remote.button(MouseButton::Left, true).is_err());
            assert!(remote.wheel(1).is_err());
            assert!(remote.characters("x").is_err());
            assert!(remote.keymap().is_err());
            // COSMIC has let go already, so cleanup must not keep failing.
            remote.key(30, false).unwrap();
            remote.button(MouseButton::Left, false).unwrap();
        };
        refused(&remote);
        *remote.shared.status.lock().unwrap() = Status::Off;
        refused(&remote);
    }

    const ALL: [Capability; 5] = [
        Capability::Keyboard,
        Capability::Text,
        Capability::PointerAbsolute,
        Capability::Button,
        Capability::Scroll,
    ];
    const KEYMAP: &str = "xkb_keymap {
xkb_keycodes \"(unnamed)\" {
	<AC01> = 38;
	<LFSH> = 50;
};
xkb_symbols \"(unnamed)\" {
	key <AC01> { [ a, A ] };
	key <LFSH> { [ Shift_L ] };
};
};
";

    /// Plays COSMIC: accepts the client, offers every device, and passes on
    /// what it receives. Hangs up on Escape.
    fn compositor(socket: UnixStream, seen: mpsc::Sender<EisRequest>) {
        use reis::PendingRequestResult::Request;
        use reis::handshake::EisHandshaker;
        use reis::request::EisRequestConverter;

        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let context = eis::Context::new(socket).unwrap();
        let mut handshaker = EisHandshaker::new(&context, 1);
        let mut session: Option<EisRequestConverter> = None;
        let mut devices = Vec::new();
        let mut keymap = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut keymap, KEYMAP.as_bytes()).unwrap();
        loop {
            match context.read() {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return,
            }
            while let Some(Request(request)) = context.pending_request() {
                let Some(converter) = &mut session else {
                    if let Some(accepted) = handshaker.handle_request(request).unwrap() {
                        let converter = EisRequestConverter::new(&context, accepted, 1);
                        let _ = converter
                            .handle()
                            .add_seat(Some("seat"), ALL.into_iter().collect());
                        converter.handle().flush().unwrap();
                        session = Some(converter);
                    }
                    continue;
                };
                converter.handle_request(request).unwrap();
                while let Some(request) = converter.next_request() {
                    if let EisRequest::Bind(bind) = &request {
                        for wanted in [
                            Capability::Keyboard.into(),
                            Capability::Text.into(),
                            Capability::PointerAbsolute | Capability::Button | Capability::Scroll,
                        ] {
                            let kind = eis::device::DeviceType::Virtual;
                            let device = bind.seat.add_device(None, kind, wanted, |device| {
                                if let Some(keyboard) = device.interface::<eis::Keyboard>() {
                                    let size = KEYMAP.len() as u32;
                                    let xkb = eis::keyboard::KeymapType::Xkb;
                                    keyboard.keymap(xkb, size, std::os::fd::AsFd::as_fd(&keymap));
                                }
                                if device.has_capability(Capability::PointerAbsolute) {
                                    device.device().region_mapping_id("DP-1");
                                    device.device().region(100, 0, 1920, 1080, 1.0);
                                }
                            });
                            device.resumed();
                            devices.push(device);
                        }
                    }
                    let escape = matches!(&request, EisRequest::KeyboardKey(key) if key.key == 1);
                    let _ = seen.send(request);
                    if escape {
                        return;
                    }
                }
                converter.handle().flush().unwrap();
            }
        }
    }

    #[test]
    fn events_reach_the_compositor_until_it_hangs_up() {
        let (client, server) = UnixStream::pair().unwrap();
        let (sender, seen) = mpsc::channel();
        std::thread::spawn(move || compositor(server, sender));
        let remote = Remote {
            shared: Arc::default(),
            stop: CancellationToken::new(),
        };
        let shared = remote.shared.clone();
        let session =
            std::thread::spawn(move || capture_runtime().unwrap().block_on(serve(&shared, client)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(remote.ready() && remote.has_characters()) {
            assert!(Instant::now() < deadline, "no devices");
            std::thread::sleep(Duration::from_millis(1));
        }

        let (keymap, layout) = remote.keymap().unwrap();
        assert_eq!(keymap.typed('A', layout), Some(vec![42, 30]));
        let monitors = [monitor("DP-1", area(0, 3840, 2160), area(100, 1920, 1080))];
        remote.move_to(&monitors, (200, 400)).unwrap();
        assert!(remote.move_to(&monitors, (4000, 0)).is_err());
        remote.button(MouseButton::Right, true).unwrap();
        remote.button(MouseButton::Right, false).unwrap();
        remote.wheel(2).unwrap();
        remote.characters("é").unwrap();
        remote.key(30, true).unwrap();
        remote.key(1, true).unwrap();
        assert!(session.join().unwrap().is_err());

        let got: Vec<_> = seen
            .iter()
            .filter_map(|request| {
                Some(match request {
                    EisRequest::PointerMotionAbsolute(to) => {
                        format!("move {} {}", to.dx_absolute, to.dy_absolute)
                    }
                    EisRequest::Button(b) => format!("button {:#x} {:?}", b.button, b.state),
                    EisRequest::ScrollDiscrete(s) => {
                        format!("scroll {} {}", s.discrete_dx, s.discrete_dy)
                    }
                    EisRequest::TextUtf8(text) => format!("text {}", text.text),
                    EisRequest::KeyboardKey(k) => format!("key {} {:?}", k.key, k.state),
                    _ => return None,
                })
            })
            .collect();
        let expected = [
            "move 200.125 200.125",
            "button 0x111 Press",
            "button 0x111 Released",
            // libei scrolls down for positive values, DeskDive up.
            "scroll 0 -240",
            "text é",
            "key 30 Press",
            "key 1 Press",
        ];
        assert_eq!(got, expected);
    }
}
