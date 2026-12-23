//! Screenshots over `ext-image-copy-capture-v1`, the only capture protocol
//! COSMIC offers to ordinary clients. No helper binary or consent dialog is
//! involved, and outputs arrive at their native pixel size.

use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;

use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::{self, WlCallback},
    wl_output::{self, Transform, WlOutput},
    wl_registry::{self, WlRegistry},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use super::*;

const WHAT: &str = "Wayland screen capture";

/// Shares the output watcher's connection, with its own queue and globals.
pub(super) struct ImageCopy {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    shm: WlShm,
    sources: ExtOutputImageCaptureSourceManagerV1,
    manager: ExtImageCopyCaptureManagerV1,
}

#[derive(Default)]
struct State {
    globals: Vec<(u32, String, u32)>,
    outputs: Vec<Output>,
    synced: bool,
    /// Tags every session, so late events of an abandoned one are ignored.
    serial: u64,
    shot: Shot,
}

struct Output {
    global: u32,
    proxy: WlOutput,
    name: Option<String>,
}

/// Progress of the one capture in flight.
#[derive(Default)]
struct Shot {
    size: (u32, u32),
    formats: Vec<Format>,
    constrained: bool,
    transform: Option<Transform>,
    ready: bool,
    failed: Option<DesktopError>,
}

impl ImageCopy {
    pub(super) fn new(connection: Connection) -> Result<Self, DesktopError> {
        let mut queue = connection.new_event_queue::<State>();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut state = State::default();
        let deadline = Instant::now() + CaptureTool::ImageCopy.timeout();
        sync(&connection, &mut queue, &mut state, deadline)?;
        let qh = queue.handle();
        Ok(Self {
            shm: bind(&state, &registry, &qh)?,
            sources: bind(&state, &registry, &qh)?,
            manager: bind(&state, &registry, &qh)?,
            connection,
            queue,
            state,
        })
    }

    /// Copies one output by its `wl_output` name, upright and opaque.
    pub(super) fn capture(&mut self, name: &str) -> Result<RgbaImage, DesktopError> {
        let deadline = Instant::now() + CaptureTool::ImageCopy.timeout();
        // Outputs are bound as they are announced, so sync for hotplug first.
        sync(&self.connection, &mut self.queue, &mut self.state, deadline)?;
        let output = self
            .state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(name))
            .ok_or_else(|| DesktopError::Backend(format!("Wayland output {name} is gone")))?
            .proxy
            .clone();
        self.state.serial += 1;
        self.state.shot = Shot::default();
        let (qh, serial) = (self.queue.handle(), self.state.serial);
        let source = self.sources.create_source(&output, &qh, ());
        // A new session per shot: only its first frame is copied at once. Later
        // ones wait for the screen to change. The pointer is not painted.
        let session = self
            .manager
            .create_session(&source, Options::empty(), &qh, serial);
        let image = self.copy(&session, deadline);
        session.destroy();
        source.destroy();
        let _ = self.connection.flush();
        image
    }

    fn copy(
        &mut self,
        session: &ExtImageCopyCaptureSessionV1,
        deadline: Instant,
    ) -> Result<RgbaImage, DesktopError> {
        self.wait(deadline, |shot| shot.constrained)?;
        let (width, height) = self.state.shot.size;
        let format = pick_format(&self.state.shot.formats)?;
        let bytes = u64::from(width) * u64::from(height) * 4;
        if bytes == 0 || bytes > 1 << 30 {
            return Err(DesktopError::Backend(format!(
                "compositor offered an unusable {width}x{height} capture"
            )));
        }
        // SAFETY: a valid nul-terminated name is passed, and a non-negative
        // result is a fresh descriptor owned exclusively by this File.
        let file = unsafe {
            let fd = libc::memfd_create(c"deskdive-capture".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(shm_error(std::io::Error::last_os_error()));
            }
            File::from_raw_fd(fd)
        };
        file.set_len(bytes).map_err(shm_error)?;

        let (qh, serial) = (self.queue.handle(), self.state.serial);
        // Every value is at most 1 << 30, so none of these casts can wrap.
        let (w, h) = (width as i32, height as i32);
        let pool = self.shm.create_pool(file.as_fd(), bytes as i32, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, format, &qh, ());
        pool.destroy();
        let frame = session.create_frame(&qh, serial);
        frame.attach_buffer(&buffer);
        frame.damage_buffer(0, 0, w, h);
        frame.capture();
        let done = self.wait(deadline, |shot| shot.ready);
        frame.destroy();
        buffer.destroy();
        done?;

        let mut data = vec![0; bytes as usize];
        file.read_exact_at(&mut data, 0).map_err(shm_error)?;
        to_opaque_rgba(&mut data, format);
        let image = RgbaImage::from_raw(width, height, data)
            .ok_or_else(|| DesktopError::Backend("capture buffer size".into()))?;
        let transform = self.state.shot.transform.unwrap_or(Transform::Normal);
        Ok(upright(image, transform))
    }

    fn wait(
        &mut self,
        deadline: Instant,
        done: impl Fn(&Shot) -> bool,
    ) -> Result<(), DesktopError> {
        let answered = kwin::dispatch_until(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            deadline,
            WHAT,
            |s| s.shot.failed.is_some() || done(&s.shot),
        )?;
        match self.state.shot.failed.take() {
            Some(error) => Err(error),
            None if answered => Ok(()),
            None => Err(timed_out()),
        }
    }
}

fn sync(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
) -> Result<(), DesktopError> {
    // A newly announced output is bound during the first pass, and its name
    // arrives in the next.
    loop {
        state.synced = false;
        connection.display().sync(&queue.handle(), ());
        if !kwin::dispatch_until(connection, queue, state, deadline, WHAT, |s| s.synced)? {
            return Err(timed_out());
        }
        if state
            .outputs
            .iter()
            .all(|o| o.name.is_some() || o.proxy.version() < 4)
        {
            return Ok(());
        }
    }
}

fn timed_out() -> DesktopError {
    launch_error(CaptureTool::ImageCopy, std::io::ErrorKind::TimedOut.into())
}

fn shm_error(error: std::io::Error) -> DesktopError {
    DesktopError::Backend(format!("{WHAT} buffer: {error}"))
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
        .globals
        .iter()
        .find(|(_, offered, _)| offered == interface.name)
        .ok_or_else(|| {
            DesktopError::Unavailable(format!(
                "this compositor does not offer {} to DeskDive. Update COSMIC, and run DeskDive \
                 outside Flatpak or any other sandbox",
                interface.name
            ))
        })?;
    Ok(registry.bind(*name, (*version).min(interface.version), qh, ()))
}

/// Compositors advertise what their renderer can read back. These four cover
/// every 8-bit layout without a conversion that loses precision.
fn pick_format(offered: &[Format]) -> Result<Format, DesktopError> {
    [
        Format::Xbgr8888,
        Format::Abgr8888,
        Format::Xrgb8888,
        Format::Argb8888,
    ]
    .into_iter()
    .find(|format| offered.contains(format))
    .ok_or_else(|| {
        DesktopError::Backend(format!(
            "compositor offers no 8-bit capture format, only {offered:?}"
        ))
    })
}

/// wl_shm names formats as native-endian words, so read them that way. A screen
/// has no transparency, and the X layouts leave that byte undefined.
fn to_opaque_rgba(data: &mut [u8], format: Format) {
    let red_low = matches!(format, Format::Xbgr8888 | Format::Abgr8888);
    for pixel in data.as_chunks_mut::<4>().0 {
        let [_, high, green, low] = u32::from_ne_bytes(*pixel).to_be_bytes();
        *pixel = if red_low {
            [low, green, high, 255]
        } else {
            [high, green, low, 255]
        };
    }
}

/// Undoes the output transform already applied to the buffer. wl_output counts
/// rotations counter-clockwise and mirrors first.
fn upright(image: RgbaImage, transform: Transform) -> RgbaImage {
    use image::imageops::{flip_horizontal, rotate90, rotate180, rotate270};
    match transform {
        Transform::_90 => rotate90(&image),
        Transform::_180 => rotate180(&image),
        Transform::_270 => rotate270(&image),
        Transform::Flipped => flip_horizontal(&image),
        Transform::Flipped90 => flip_horizontal(&rotate90(&image)),
        Transform::Flipped180 => flip_horizontal(&rotate180(&image)),
        Transform::Flipped270 => flip_horizontal(&rotate270(&image)),
        _ => image,
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);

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
            } if interface == WlOutput::interface().name => state.outputs.push(Output {
                global: name,
                proxy: registry.bind(name, version.min(4), qh, ()),
                name: None,
            }),
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|(global, ..)| *global != name);
                state.outputs.retain(|output| {
                    let keep = output.global != name;
                    if !keep && output.proxy.version() >= 3 {
                        output.proxy.release();
                    }
                    keep
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.iter_mut().find(|o| o.proxy == *proxy)
        {
            output.name = Some(name);
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        // A second batch only announces a resize. Keep the constraints the
        // buffer was made from, and let the frame report the mismatch.
        if *serial != state.serial {
            return;
        }
        let shot = &mut state.shot;
        match event {
            Event::Stopped => {
                shot.failed.get_or_insert_with(stopped);
            }
            _ if shot.constrained => {}
            Event::BufferSize { width, height } => shot.size = (width, height),
            Event::ShmFormat {
                format: WEnum::Value(format),
            } => shot.formats.push(format),
            Event::Done => shot.constrained = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        if *serial != state.serial {
            return;
        }
        let shot = &mut state.shot;
        match event {
            Event::Transform {
                transform: WEnum::Value(transform),
            } => shot.transform = Some(transform),
            Event::Ready => shot.ready = true,
            Event::Failed { reason } => {
                shot.failed.get_or_insert_with(|| match reason {
                    WEnum::Value(FailureReason::Stopped) => stopped(),
                    WEnum::Value(FailureReason::BufferConstraints) => {
                        DesktopError::Backend("the output changed during capture".into())
                    }
                    _ => DesktopError::Backend("the compositor could not copy the output".into()),
                });
            }
            _ => {}
        }
    }
}

fn stopped() -> DesktopError {
    DesktopError::Backend("the compositor stopped the screen capture".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const TRIO: [&str; 3] = [
        "wl_shm",
        "ext_output_image_capture_source_manager_v1",
        "ext_image_copy_capture_manager_v1",
    ];

    /// How the fake compositor answers a capture request.
    #[derive(Clone, Copy)]
    enum Reply {
        Rotated,
        Failed(u32),
        Silent,
    }

    /// Speaks just enough of the wire protocol for one client. Buffer fds are
    /// dropped, so a successful copy is black. Ids are never recycled.
    fn compositor(mut stream: UnixStream, globals: Vec<&'static str>, reply: Reply) {
        fn event(out: &mut Vec<u8>, id: u32, opcode: u32, args: &[u32]) {
            let size = 8 + args.len() as u32 * 4;
            for word in [id, size << 16 | opcode].iter().chain(args) {
                out.extend(word.to_ne_bytes());
            }
        }
        fn string(text: &str) -> Vec<u32> {
            let mut bytes = text.as_bytes().to_vec();
            bytes.resize(text.len() / 4 * 4 + 4, 0);
            let words = bytes.as_chunks::<4>().0.iter();
            std::iter::once(text.len() as u32 + 1)
                .chain(words.map(|w| u32::from_ne_bytes(*w)))
                .collect()
        }
        let mut objects = HashMap::from([(1u32, "wl_display")]);
        loop {
            let mut header = [0; 8];
            if stream.read_exact(&mut header).is_err() {
                return;
            }
            let [id, word] =
                [0, 4].map(|i| u32::from_ne_bytes(header[i..i + 4].try_into().unwrap()));
            let mut body = vec![0; (word >> 16) as usize - 8];
            stream.read_exact(&mut body).unwrap();
            let args: Vec<u32> = body
                .as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_ne_bytes(*w))
                .collect();
            let mut out = Vec::new();
            match (objects[&id], word & 0xffff) {
                ("wl_display", 0) => event(&mut out, args[0], 0, &[0]),
                ("wl_display", 1) => {
                    objects.insert(args[0], "wl_registry");
                    for (index, name) in globals.iter().enumerate() {
                        let mut global = vec![index as u32];
                        global.extend(string(name));
                        global.push(4);
                        event(&mut out, args[0], 0, &global);
                    }
                }
                ("wl_registry", 0) => {
                    let (name, new) = (globals[args[0] as usize], *args.last().unwrap());
                    objects.insert(new, name);
                    if name == "wl_output" {
                        event(&mut out, new, 4, &string("DP-1"));
                    }
                }
                ("ext_output_image_capture_source_manager_v1", 0) => {
                    objects.insert(args[0], "source");
                }
                ("ext_image_copy_capture_manager_v1", 0) => {
                    assert_eq!(objects[&args[1]], "source");
                    assert_eq!(args[2], 0, "the pointer must not be painted");
                    objects.insert(args[0], "session");
                    event(&mut out, args[0], 1, &[Format::Xbgr8888.into()]);
                    event(&mut out, args[0], 0, &[3, 2]);
                    event(&mut out, args[0], 4, &[]);
                }
                ("wl_shm", 0) => {
                    objects.insert(args[0], "pool");
                }
                ("pool", 0) => {
                    assert_eq!(args[1..5], [0, 3, 2, 12]);
                    objects.insert(args[0], "buffer");
                }
                ("session", 0) => {
                    objects.insert(args[0], "frame");
                }
                ("frame", 1) => assert_eq!(objects[&args[0]], "buffer"),
                ("frame", 2) => assert_eq!(args, [0, 0, 3, 2]),
                ("frame", 3) => match reply {
                    Reply::Rotated => {
                        event(&mut out, id, 0, &[Transform::_90.into()]);
                        event(&mut out, id, 3, &[]);
                    }
                    Reply::Failed(reason) => event(&mut out, id, 4, &[reason]),
                    Reply::Silent => {}
                },
                _ => {}
            }
            stream.write_all(&out).unwrap();
        }
    }

    fn connect(globals: &[&'static str], reply: Reply) -> Result<ImageCopy, DesktopError> {
        let (client, server) = UnixStream::pair().unwrap();
        let globals = globals.to_vec();
        std::thread::spawn(move || compositor(server, globals, reply));
        ImageCopy::new(Connection::from_socket(client).unwrap())
    }

    fn with_output() -> Vec<&'static str> {
        TRIO.into_iter().chain(["wl_output"]).collect()
    }

    #[test]
    fn a_named_output_is_copied_upright_and_repeatedly() {
        let mut source = connect(&with_output(), Reply::Rotated).unwrap();
        for _ in 0..2 {
            let image = source.capture("DP-1").unwrap();
            assert_eq!(image.dimensions(), (2, 3));
            assert!(image.pixels().all(|p| p.0 == [0, 0, 0, 255]));
        }
        let gone = source.capture("DP-2").unwrap_err();
        assert!(gone.to_string().contains("DP-2 is gone"), "{gone}");
    }

    #[test]
    fn compositor_failures_are_errors_and_leave_the_client_usable() {
        for (reason, text) in [
            (0, "could not copy"),
            (1, "changed during capture"),
            (2, "stopped"),
        ] {
            let mut source = connect(&with_output(), Reply::Failed(reason)).unwrap();
            for _ in 0..2 {
                let error = source.capture("DP-1").unwrap_err();
                assert!(matches!(error, DesktopError::Backend(_)));
                assert!(error.to_string().contains(text), "{error}");
            }
        }
    }

    #[test]
    fn a_silent_compositor_is_bounded() {
        let mut source = connect(&with_output(), Reply::Silent).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(50);
        let error = source.wait(deadline, |shot| shot.ready).unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn every_missing_protocol_is_named() {
        for missing in TRIO {
            let offered: Vec<_> = TRIO.into_iter().filter(|name| *name != missing).collect();
            let Err(DesktopError::Unavailable(reason)) = connect(&offered, Reply::Silent) else {
                panic!("{missing} is required");
            };
            assert!(reason.contains(missing), "{reason}");
        }
    }

    #[test]
    fn pixels_become_opaque_rgba_from_every_accepted_format() {
        for (format, word) in [
            (Format::Xbgr8888, 0x00_33_22_11u32),
            (Format::Abgr8888, 0x80_33_22_11),
            (Format::Xrgb8888, 0x00_11_22_33),
            (Format::Argb8888, 0x80_11_22_33),
        ] {
            let mut pixel = word.to_ne_bytes();
            to_opaque_rgba(&mut pixel, format);
            assert_eq!(pixel, [0x11, 0x22, 0x33, 255], "{format:?}");
            assert_eq!(pick_format(&[Format::Rgb565, format]).unwrap(), format);
        }
        assert!(pick_format(&[Format::Rgb565]).is_err());
    }
}
