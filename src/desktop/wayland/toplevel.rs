//! Which window has the keyboard, where it is, and what covers it. Wayland
//! hides this from ordinary clients, so it comes from COSMIC's own protocols.

use std::os::fd::FromRawFd;

use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_pointer::WlPointer,
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::WlSeat,
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::cosmic::{
    overlap_notify::{
        zcosmic_overlap_notification_v1::{self, ZcosmicOverlapNotificationV1},
        zcosmic_overlap_notify_v1::ZcosmicOverlapNotifyV1,
    },
    toplevel_info::{
        zcosmic_toplevel_handle_v1::{self, State as Flag, ZcosmicToplevelHandleV1},
        zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1,
    },
    toplevel_management::zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1,
};
use super::*;
use crate::overlay::wayland::layer_shell::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

const WHAT: &str = "COSMIC window list";
const TIMEOUT: Duration = Duration::from_secs(2);
/// DeskDive's drawing layer spans the screen but lets every click through.
/// The shield below a confirmation card goes away before DeskDive acts.
const HARMLESS: [&str; 2] = ["deskdive-canvas", "deskdive-shield"];
const SENSOR: &str = "deskdive-sensor";
/// They reserve no space while set to hide.
const BARS: [&str; 2] = ["Panel", "Dock"];
const NOTIFICATIONS: &str = "notifications";
/// DeskDive's own overlays. They never take the keyboard.
const OWN: [&str; 3] = ["deskdive-pill", "deskdive-companion", "deskdive-panel"];

/// Its own connection, so a slow capture never delays a focus check.
pub(super) struct Windows {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
}

#[derive(Default)]
struct State {
    globals: Option<Globals>,
    offered: Vec<(u32, String, u32)>,
    outputs: Vec<Output>,
    windows: Vec<Window>,
    synced: bool,
}

struct Globals {
    info: ZcosmicToplevelInfoV1,
    manager: ZcosmicToplevelManagerV1,
    overlap: ZcosmicOverlapNotifyV1,
    seat: WlSeat,
    pointer: WlPointer,
    sources: ExtOutputImageCaptureSourceManagerV1,
    capture: ExtImageCopyCaptureManagerV1,
    compositor: WlCompositor,
    shell: ZwlrLayerShellV1,
    viewporter: WpViewporter,
    /// One transparent pixel, stretched over an output.
    pixel: WlBuffer,
}

struct Output {
    global: u32,
    proxy: WlOutput,
    name: Option<String>,
    /// COSMIC reports what lies over the sensor, which is the only way to
    /// learn where panels, notifications and launchers are.
    sensor: Option<Sensor>,
    /// Lies over the sensor, so its report proves that a report came.
    marker: Option<Sensor>,
    report: Option<ZcosmicOverlapNotificationV1>,
    reported: bool,
    covers: Vec<Cover>,
    /// Never captures anything. It only reports where the pointer is.
    cursor: Option<ExtImageCopyCaptureCursorSessionV1>,
    /// In the pixels of a screenshot, while the pointer is on this output.
    pointer: Option<(i32, i32)>,
}

/// An invisible, click-through surface below every window.
struct Sensor {
    surface: WlSurface,
    viewport: WpViewport,
    layer: ZwlrLayerSurfaceV1,
    mapped: bool,
}

impl Drop for Sensor {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.layer.destroy();
        self.surface.destroy();
    }
}

/// An overlay above the windows, in the output's logical coordinates.
#[derive(Clone, Debug, PartialEq)]
struct Cover {
    id: String,
    above_fullscreen: bool,
    /// Launchers and the like. Windows still look focused while they are up.
    takes_keyboard: bool,
    /// A bar hidden down to a line, or DeskDive's own surface while it
    /// redraws, is only as large as it says.
    exact: bool,
    area: Rect,
}

impl Cover {
    fn new(id: String, name: &str, exclusive: u32, layer: Layer, area: Rect) -> Option<Self> {
        if matches!(layer, Layer::Background | Layer::Bottom) || HARMLESS.contains(&name) {
            return None;
        }
        let bar = exclusive != 0 || BARS.contains(&name);
        let own = OWN.contains(&name);
        Some(Self {
            id,
            above_fullscreen: layer != Layer::Top,
            takes_keyboard: !bar && !own && name != NOTIFICATIONS,
            exact: bar || own,
            area,
        })
    }

    /// COSMIC draws notifications as a popup of a 1 px line and reports only
    /// the line. The popup can lie on either side, so rule out both.
    fn hides(&self, monitor: &WaylandMonitor, x: i32, y: i32) -> bool {
        let screen = monitor.logical;
        let mut area = self.area;
        if area.height <= 1 && !self.exact {
            (area.y, area.height) = (0, screen.height);
        }
        if area.width <= 1 && !self.exact {
            (area.x, area.width) = (0, screen.width);
        }
        to_pixels(area, monitor).contains(x, y)
    }
}

struct Window {
    handle: ExtForeignToplevelHandleV1,
    details: Option<ZcosmicToplevelHandleV1>,
    facts: Facts,
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(details) = &self.details {
            details.destroy();
        }
        self.handle.destroy();
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
    id: String,
    title: String,
    app: String,
    flags: Vec<u32>,
    /// Logical position on each output that shows the window.
    places: Vec<(WlOutput, Rect)>,
}

impl Facts {
    fn is(&self, flag: Flag) -> bool {
        self.flags.contains(&(flag as u32))
    }
}

/// The focused window in the desktop pixels of its largest visible part.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Focused {
    pub info: WindowInfo,
    pub identity: WindowIdentity,
}

impl Windows {
    pub(super) fn connect() -> Result<Self, DesktopError> {
        Self::new(Connection::connect_to_env().map_err(failed)?)
    }

    fn new(connection: Connection) -> Result<Self, DesktopError> {
        let mut windows = Self {
            queue: connection.new_event_queue(),
            state: State::default(),
            connection,
        };
        let qh = windows.queue.handle();
        let registry = windows.connection.display().get_registry(&qh, ());
        windows.sync()?;
        let state = &windows.state;
        let shm: WlShm = bind(state, &registry, &qh)?;
        let _: ExtForeignToplevelListV1 = bind(state, &registry, &qh)?;
        let seat: WlSeat = bind(state, &registry, &qh)?;
        let globals = Globals {
            pointer: seat.get_pointer(&qh, ()),
            sources: bind(state, &registry, &qh)?,
            capture: bind(state, &registry, &qh)?,
            info: bind(state, &registry, &qh)?,
            manager: bind(state, &registry, &qh)?,
            overlap: bind(state, &registry, &qh)?,
            seat,
            compositor: bind(state, &registry, &qh)?,
            shell: bind(state, &registry, &qh)?,
            viewporter: bind(state, &registry, &qh)?,
            pixel: transparent_pixel(&shm, &qh)?,
        };
        windows.state.globals = Some(globals);
        windows.refresh()?;
        Ok(windows)
    }

    /// Brings every window and cover up to date.
    pub(super) fn refresh(&mut self) -> Result<(), DesktopError> {
        // Outputs come and go. Each needs its own sensor on screen first.
        self.sync()?;
        let qh = self.queue.handle();
        self.state.watch(&qh);
        self.wait(|s| s.outputs.iter().all(Output::ready))?;
        // COSMIC does not repeat itself, so ask anew for a complete report.
        self.state.request_reports(&qh);
        self.wait(|s| s.outputs.iter().all(|o| o.reported))?;
        // Collects the rest of the report, and details of new windows.
        self.sync()
    }

    fn sync(&mut self) -> Result<(), DesktopError> {
        self.state.synced = false;
        self.connection.display().sync(&self.queue.handle(), ());
        self.wait(|s| s.synced)
    }

    fn wait(&mut self, done: impl Fn(&State) -> bool) -> Result<(), DesktopError> {
        let (connection, queue) = (&self.connection, &mut self.queue);
        let deadline = Instant::now() + TIMEOUT;
        if kwin::dispatch_until(connection, queue, &mut self.state, deadline, WHAT, done)? {
            return Ok(());
        }
        Err(DesktopError::Unavailable(format!("{WHAT} did not answer")))
    }

    /// The window that receives input, or None if that is not certain.
    pub(super) fn focused(&self, monitors: &[WaylandMonitor]) -> Option<Focused> {
        self.state.focused(monitors)
    }

    /// Whether a click at `point` reaches the focused window.
    pub(super) fn reaches(&self, monitors: &[WaylandMonitor], point: (i32, i32)) -> bool {
        self.state.reaches(monitors, point)
    }

    /// Where the pointer really is, in desktop pixels.
    pub(super) fn pointer(&mut self, monitors: &[WaylandMonitor]) -> Option<(i32, i32)> {
        self.sync().ok()?;
        self.state.outputs.iter().find_map(|output| {
            let (x, y) = output.pointer?;
            let name = output.name.as_deref()?;
            let screen = monitors.iter().find(|m| m.info.id == name)?.info.bounds;
            Some((screen.x + x, screen.y + y)).filter(|(x, y)| screen.contains(*x, *y))
        })
    }

    pub(super) fn list(&self) -> Vec<FocusCandidate> {
        self.state
            .windows
            .iter()
            .map(|w| &w.facts)
            .filter(|w| !w.id.is_empty() && !w.title.trim().is_empty())
            .map(|w| FocusCandidate {
                id: w.id.clone(),
                title: w.title.clone(),
                app: Some(w.app.clone()).filter(|app| !app.is_empty()),
                class: None,
            })
            .collect()
    }

    /// Raises and focuses a window from `list`.
    pub(super) fn activate(&mut self, id: &str) -> Result<(), DesktopError> {
        self.refresh()?;
        let globals = self.state.globals.as_ref().expect("bound in new");
        let window = self.state.windows.iter().find(|w| w.facts.id == id);
        let handle = window
            .and_then(|w| w.details.as_ref())
            .ok_or_else(|| DesktopError::Unavailable("that window is gone".into()))?;
        globals.manager.activate(handle, &globals.seat);
        self.refresh()
    }
}

impl Globals {
    fn sensor(&self, output: &Output, layer: Layer, qh: &QueueHandle<State>) -> Sensor {
        let surface = self.compositor.create_surface(qh, ());
        let region = self.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let name = SENSOR.to_owned();
        let layer = self.shell.get_layer_surface(
            &surface,
            Some(&output.proxy),
            layer,
            name,
            qh,
            output.global,
        );
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        Sensor {
            viewport: self.viewporter.get_viewport(&surface, qh, ()),
            layer,
            surface,
            mapped: false,
        }
    }
}

impl Output {
    fn sensors(&mut self) -> [&mut Option<Sensor>; 2] {
        [&mut self.sensor, &mut self.marker]
    }

    fn ready(&self) -> bool {
        [&self.sensor, &self.marker]
            .iter()
            .all(|sensor| sensor.as_ref().is_some_and(|s| s.mapped))
    }
}

impl State {
    fn watch(&mut self, qh: &QueueHandle<Self>) {
        let Some(globals) = &self.globals else { return };
        for output in &mut self.outputs {
            if output.sensor.is_none() {
                output.sensor = Some(globals.sensor(output, Layer::Background, qh));
            }
            if output.marker.is_none() {
                output.marker = Some(globals.sensor(output, Layer::Bottom, qh));
            }
            output.cursor.get_or_insert_with(|| {
                let source = globals.sources.create_source(&output.proxy, qh, ());
                let capture = &globals.capture;
                let cursor = capture.create_pointer_cursor_session(
                    &source,
                    &globals.pointer,
                    qh,
                    output.global,
                );
                source.destroy();
                cursor
            });
        }
    }

    fn request_reports(&mut self, qh: &QueueHandle<Self>) {
        let Some(globals) = &self.globals else { return };
        for output in &mut self.outputs {
            output.reported = false;
            output.covers.clear();
            if let Some(old) = output.report.take() {
                old.destroy();
            }
            // COSMIC ignores a request for a surface that is not mapped yet.
            output.report = output
                .sensor
                .as_ref()
                .filter(|sensor| sensor.mapped)
                .map(|s| {
                    globals
                        .overlap
                        .notify_on_overlap(&s.layer, qh, output.global)
                });
        }
    }

    fn output(&mut self, global: u32) -> Option<&mut Output> {
        self.outputs.iter_mut().find(|o| o.global == global)
    }

    fn active(&self) -> Option<&Facts> {
        let mut active = self
            .windows
            .iter()
            .map(|w| &w.facts)
            .filter(|w| w.is(Flag::Activated) && !w.is(Flag::Minimized));
        // Each seat has its own focus. Two mean DeskDive cannot tell which.
        active.next().filter(|_| {
            let mut covers = self.outputs.iter().flat_map(|o| &o.covers);
            active.next().is_none() && !covers.any(|cover| cover.takes_keyboard)
        })
    }

    fn name(&self, output: &WlOutput) -> Option<&str> {
        self.outputs
            .iter()
            .find(|o| o.proxy == *output)?
            .name
            .as_deref()
    }

    fn focused(&self, monitors: &[WaylandMonitor]) -> Option<Focused> {
        let window = self.active()?;
        let bounds = window
            .places
            .iter()
            .filter_map(|(output, place)| {
                let name = self.name(output)?;
                let monitor = monitors.iter().find(|m| m.info.id == name)?;
                let screen = monitor.logical;
                Some((
                    overlap(place.x, place.width, screen.width)
                        * overlap(place.y, place.height, screen.height),
                    to_pixels(*place, monitor),
                ))
            })
            .max_by_key(|(area, _)| *area)
            .filter(|(area, _)| *area > 0)
            .map(|(_, bounds)| bounds)?;
        let app = Some(window.app.clone()).filter(|app| !app.is_empty());
        Some(Focused {
            identity: WindowIdentity {
                id: window.id.clone(),
                app: app.clone(),
                process_id: None,
                lifetime: None,
            },
            info: WindowInfo {
                id: window.id.clone(),
                title: window.title.clone(),
                app,
                editable: None,
                bounds: Some(bounds),
            },
        })
    }

    fn reaches(&self, monitors: &[WaylandMonitor], (x, y): (i32, i32)) -> bool {
        let Some(window) = self.active() else {
            return false;
        };
        let Some(monitor) = monitors.iter().find(|m| m.info.bounds.contains(x, y)) else {
            return false;
        };
        let Some(output) = self
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(monitor.info.id.as_str()))
        else {
            return false;
        };
        let on_window = |facts: &Facts| {
            facts.places.iter().any(|(shown, place)| {
                *shown == output.proxy && to_pixels(*place, monitor).contains(x, y)
            })
        };
        let fullscreen = window.is(Flag::Fullscreen);
        on_window(window)
            && !output.covers.iter().any(|cover| {
                (cover.above_fullscreen || !fullscreen) && cover.hides(monitor, x, y)
            })
            // Sticky windows float above the others, focused or not.
            && !self.windows.iter().any(|other| {
                other.facts.id != window.id
                    && other.facts.is(Flag::Sticky)
                    && !other.facts.is(Flag::Minimized)
                    && on_window(&other.facts)
            })
    }
}

/// How much of a span lies on a screen that starts at zero.
fn overlap(start: i32, length: u32, screen: u32) -> i64 {
    let end = (i64::from(start) + i64::from(length)).min(screen.into());
    (end - i64::from(start.max(0))).max(0)
}

/// From an output's logical coordinates to desktop pixels.
fn to_pixels(area: Rect, monitor: &WaylandMonitor) -> Rect {
    let axis = |start: i32, length: u32, pixels: u32, logical: u32, origin: i32| {
        let edge = |n: f64| (n * f64::from(pixels) / f64::from(logical.max(1))).round() as i32;
        let near = edge(f64::from(start));
        let far = edge(f64::from(start) + f64::from(length));
        (near.saturating_add(origin), far.abs_diff(near))
    };
    let (screen, logical) = (monitor.info.bounds, monitor.logical);
    let (x, width) = axis(area.x, area.width, screen.width, logical.width, screen.x);
    let (y, height) = axis(area.y, area.height, screen.height, logical.height, screen.y);
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width: width.max(0) as u32,
        height: height.max(0) as u32,
    }
}

fn failed(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Unavailable(format!("{WHAT}: {error}"))
}

fn bind<P: Proxy + 'static>(
    state: &State,
    registry: &WlRegistry,
    qh: &QueueHandle<State>,
) -> Result<P, DesktopError>
where
    State: Dispatch<P, ()>,
{
    let interface = P::interface();
    let (name, _, version) = state
        .offered
        .iter()
        .find(|(_, offered, _)| offered == interface.name)
        .ok_or_else(|| {
            failed(format!(
                "this compositor does not offer {}. Update COSMIC, and run DeskDive outside \
                 Flatpak or any other sandbox",
                interface.name
            ))
        })?;
    Ok(registry.bind(*name, (*version).min(interface.version), qh, ()))
}

fn transparent_pixel(shm: &WlShm, qh: &QueueHandle<State>) -> Result<WlBuffer, DesktopError> {
    // SAFETY: a valid nul-terminated name is passed, and a non-negative
    // result is a fresh descriptor owned exclusively by this File.
    let file = unsafe {
        let fd = libc::memfd_create(c"deskdive-sensor".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(failed(std::io::Error::last_os_error()));
        }
        std::fs::File::from_raw_fd(fd)
    };
    file.set_len(4).map_err(failed)?;
    let pool = shm.create_pool(file.as_fd(), 4, qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlPointer);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ignore ZcosmicToplevelManagerV1);
delegate_noop!(State: ZcosmicOverlapNotifyV1);
delegate_noop!(State: ignore ZcosmicToplevelInfoV1);

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                state.outputs.push(Output {
                    global: name,
                    proxy: registry.bind(name, version.min(4), qh, name),
                    name: None,
                    sensor: None,
                    marker: None,
                    report: None,
                    reported: false,
                    covers: Vec::new(),
                    cursor: None,
                    pointer: None,
                });
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.offered.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => state.outputs.retain(|output| {
                let keep = output.global != name;
                if !keep && output.proxy.version() >= 3 {
                    output.proxy.release();
                }
                keep
            }),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.output(*global)
        {
            output.name = Some(name);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let pixel = state.globals.as_ref().map(|g| g.pixel.clone());
        let Some(output) = state.output(*global) else {
            return;
        };
        let mine = |s: &&mut Option<Sensor>| s.as_ref().is_some_and(|s| s.layer == *layer);
        let Some(slot) = output.sensors().into_iter().find(mine) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(sensor) = slot
                    && width > 0
                    && height > 0
                {
                    let (width, height) = (width as i32, height as i32);
                    sensor.viewport.set_destination(width, height);
                    sensor.surface.attach(pixel.as_ref(), 0, 0);
                    sensor.surface.damage(0, 0, width, height);
                    sensor.surface.commit();
                    sensor.mapped = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => *slot = None,
        }
    }
}

impl Dispatch<ZcosmicOverlapNotificationV1, u32> for State {
    fn event(
        state: &mut Self,
        report: &ZcosmicOverlapNotificationV1,
        event: zcosmic_overlap_notification_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zcosmic_overlap_notification_v1::Event;
        let Some(output) = state.output(*global) else {
            return;
        };
        if output.report.as_ref() != Some(report) {
            return;
        }
        match event {
            Event::LayerEnter {
                identifier,
                namespace,
                exclusive,
                layer,
                x,
                y,
                width,
                height,
            } => {
                output.reported |= namespace == SENSOR;
                output.covers.retain(|c| c.id != identifier);
                let layer = layer.into_result().unwrap_or(Layer::Overlay);
                let area = rect(x, y, width, height);
                let cover = Cover::new(identifier, &namespace, exclusive, layer, area);
                output.covers.extend(cover);
            }
            Event::LayerLeave { identifier } => output.covers.retain(|c| c.id != identifier),
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        let Some(output) = state.output(*global) else {
            return;
        };
        match event {
            Event::Position { x, y } => output.pointer = Some((x, y)),
            Event::Leave => output.pointer = None,
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            let info = state.globals.as_ref().map(|g| &g.info);
            state.windows.push(Window {
                details: info.map(|i| i.get_cosmic_toplevel(&toplevel, qh, toplevel.clone())),
                handle: toplevel,
                facts: Facts::default(),
            });
        }
    }
    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_foreign_toplevel_handle_v1::Event;
        let Some(index) = state.windows.iter().position(|w| w.handle == *handle) else {
            return;
        };
        let facts = &mut state.windows[index].facts;
        match event {
            Event::Closed => drop(state.windows.remove(index)),
            Event::Title { title } => facts.title = title,
            Event::AppId { app_id } => facts.app = app_id,
            Event::Identifier { identifier } => facts.id = identifier,
            _ => {}
        }
    }
}

impl Dispatch<ZcosmicToplevelHandleV1, ExtForeignToplevelHandleV1> for State {
    fn event(
        state: &mut Self,
        _: &ZcosmicToplevelHandleV1,
        event: zcosmic_toplevel_handle_v1::Event,
        handle: &ExtForeignToplevelHandleV1,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zcosmic_toplevel_handle_v1::Event;
        let Some(window) = state.windows.iter_mut().find(|w| w.handle == *handle) else {
            return;
        };
        let facts = &mut window.facts;
        match event {
            Event::State { state } => {
                facts.flags = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|flag| u32::from_ne_bytes(*flag))
                    .collect();
            }
            Event::Geometry {
                output,
                x,
                y,
                width,
                height,
            } => {
                facts.places.retain(|(shown, _)| *shown != output);
                facts.places.push((output, rect(x, y, width, height)));
            }
            Event::OutputLeave { output } => facts.places.retain(|(shown, _)| *shown != output),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn monitor() -> WaylandMonitor {
        // A 4K screen at 150 %, to the right of another one.
        let bounds = |x, width, height| Rect {
            x,
            y: 0,
            width,
            height,
        };
        WaylandMonitor {
            info: MonitorInfo {
                id: "DP-1".into(),
                bounds: bounds(1920, 3840, 2160),
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            },
            logical: bounds(1280, 2560, 1440),
        }
    }

    struct Desk {
        connection: Connection,
        _server: UnixStream,
        state: State,
    }

    impl Desk {
        fn new() -> Self {
            let (client, server) = UnixStream::pair().unwrap();
            let connection = Connection::from_socket(client).unwrap();
            let output = Output {
                global: 1,
                proxy: WlOutput::inert(connection.backend().downgrade()),
                name: Some("DP-1".into()),
                sensor: None,
                marker: None,
                report: None,
                reported: true,
                covers: Vec::new(),
                cursor: None,
                pointer: None,
            };
            let state = State {
                outputs: vec![output],
                ..Default::default()
            };
            Self {
                connection,
                _server: server,
                state,
            }
        }

        fn window(&mut self, id: &str, flags: &[Flag], place: Rect) {
            let backend = self.connection.backend().downgrade();
            self.state.windows.push(Window {
                handle: ExtForeignToplevelHandleV1::inert(backend.clone()),
                details: None,
                facts: Facts {
                    id: id.into(),
                    title: id.into(),
                    app: id.into(),
                    flags: flags.iter().map(|f| *f as u32).collect(),
                    places: vec![(WlOutput::inert(backend), place)],
                },
            });
        }

        fn cover(&mut self, name: &str, exclusive: u32, layer: Layer, area: Rect) {
            let cover = Cover::new(name.into(), name, exclusive, layer, area);
            self.state.outputs[0].covers.extend(cover);
        }

        fn focus(&self) -> Option<Focused> {
            self.state.focused(&[monitor()])
        }

        fn reaches(&self, x: i32, y: i32) -> bool {
            self.state.reaches(&[monitor()], (x, y))
        }
    }

    fn editor() -> Desk {
        let mut desk = Desk::new();
        desk.window("editor", &[Flag::Activated], rect(100, 100, 1000, 800));
        desk
    }

    #[test]
    fn window_positions_become_desktop_pixels() {
        let desk = editor();
        let focused = desk.focus().unwrap();
        assert_eq!(focused.identity.id, "editor");
        assert_eq!(focused.info.bounds, Some(rect(2070, 150, 1500, 1200)));
        assert!(desk.reaches(2070, 150) && desk.reaches(3569, 1349));
        assert!(!desk.reaches(2069, 150) && !desk.reaches(3570, 1349));
        // The other screen, and no screen at all.
        assert!(!desk.reaches(200, 200) && !desk.reaches(9000, 200));
        assert!(desk.state.focused(&[]).is_none());
    }

    #[test]
    fn focus_is_unknown_when_ambiguous_hidden_or_taken() {
        assert!(Desk::new().focus().is_none());
        let mut desk = editor();
        desk.window("chat", &[], rect(0, 0, 500, 500));
        assert_eq!(desk.focus().unwrap().identity.id, "editor");
        desk.window("seat 2", &[Flag::Activated], rect(0, 0, 500, 500));
        assert!(desk.focus().is_none() && !desk.reaches(2100, 200));

        let mut desk = Desk::new();
        let hidden = [Flag::Activated, Flag::Minimized];
        desk.window("editor", &hidden, rect(100, 100, 1000, 800));
        assert!(desk.focus().is_none());
        let mut desk = Desk::new();
        desk.window("editor", &[Flag::Activated], rect(-900, 0, 800, 800));
        assert!(desk.focus().is_none());

        // A launcher takes the keyboard while the window still looks focused.
        let mut desk = editor();
        desk.cover("launcher", 0, Layer::Top, rect(0, 0, 10, 10));
        assert!(desk.focus().is_none() && !desk.reaches(2100, 200));
    }

    #[test]
    fn clicks_never_land_on_what_covers_the_window() {
        let mut desk = editor();
        desk.cover("deskdive-canvas", 0, Layer::Overlay, rect(0, 0, 2560, 1440));
        desk.cover("cosmic-bg", 0, Layer::Background, rect(0, 0, 2560, 1440));
        assert!(desk.reaches(2100, 200));
        desk.cover("Panel", 32, Layer::Top, rect(0, 0, 2560, 120));
        assert!(!desk.reaches(2100, 170) && desk.reaches(2100, 190));
        assert!(desk.focus().is_some());

        // Sticky windows stay above, even unfocused.
        desk.window("player", &[Flag::Sticky], rect(200, 200, 100, 100));
        assert!(!desk.reaches(2300, 350) && desk.reaches(2100, 350));
    }

    #[test]
    fn only_notifications_reach_past_their_reported_line() {
        let mut desk = editor();
        desk.cover("notifications", 0, Layer::Overlay, rect(800, 40, 300, 1));
        assert!(desk.focus().is_some());
        assert!(!desk.reaches(3200, 900) && desk.reaches(3000, 900));

        // Bars that hide, and DeskDive's own pill before it is drawn.
        let mut desk = editor();
        desk.cover("Dock", 0, Layer::Top, rect(0, 1439, 2560, 1));
        desk.cover("deskdive-pill", 0, Layer::Overlay, rect(543, 18, 0, 0));
        assert!(desk.reaches(2100, 900) && desk.focus().is_some());
    }

    #[test]
    fn fullscreen_windows_cover_the_panel_but_not_overlays() {
        let mut desk = Desk::new();
        let flags = [Flag::Activated, Flag::Fullscreen];
        desk.window("game", &flags, rect(0, 0, 2560, 1440));
        desk.cover("Panel", 32, Layer::Top, rect(0, 0, 2560, 32));
        assert!(desk.reaches(2000, 10));
        desk.cover("deskdive-pill", 0, Layer::Overlay, rect(0, 0, 2560, 32));
        assert!(!desk.reaches(2000, 10));
    }
}
