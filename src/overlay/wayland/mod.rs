mod display;
pub mod layer_shell;
mod output;
mod pointer;
mod shm;
mod surface;
#[cfg(test)]
mod tests;

use super::{
    FaceKind, InputShape, OverlayError, ResultOf,
    native::{DrawUpdate, Surfaces, UiInput},
};
use crate::desktop::{InputSource, Rect, wayland::approval::CARD};
use display::Display;
use output::Screen;
use pointer::{Action, Position};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::Arc,
    time::{Duration, Instant},
};
use surface::{Plane, Role, Shell};
use tiny_skia::Pixmap;
use tokio::time::Instant as Clock;
use wayland_client::{Connection, backend::ObjectId};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;

const TIMEOUT: Duration = Duration::from_secs(2);
/// Long enough to recheck an approved action after its card is gone.
const LINGER: Duration = Duration::from_secs(1);

fn backend(e: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(format!("Wayland HUD: {e}"))
}

pub(crate) fn has_layer_shell() -> Option<bool> {
    let display = Display::open(
        Connection::connect_to_env().ok()?,
        Duration::from_millis(300),
    )
    .ok()?;
    Some(display.has_layer_shell())
}

/// On the card, in its own pixels.
struct Click {
    surface: ObjectId,
    point: (i32, i32),
    time: u32,
}

pub(in crate::overlay) struct Windows {
    canvases: Vec<Plane>,
    face: Option<Plane>,
    panel: Option<Plane>,
    visible: bool,
    canvas_reset: bool,
    shell: Shell,
    display: Display,
    xdg: Option<ZxdgOutputManagerV1>,
    screens: Vec<Screen>,
    usable: Option<(String, Rect)>,
    relayout: bool,
    /// The face is a confirmation card, which decides only physical clicks.
    card: bool,
    /// Without it, the window below would see the pointer and could light up
    /// while the card makes way for a capture. That would pass for a change
    /// since the review.
    shield: Option<Plane>,
    /// When to give up the shield of a card that is gone.
    linger: Option<Instant>,
    /// A click on the card whose physical press has not been reported yet.
    unproven: Option<Click>,
    receiver: UnixStream,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Self::from_connection(
            wayland_client::Connection::connect_to_env()
                .map_err(|e| OverlayError::Unavailable(e.to_string()))?,
        )
    }

    fn from_connection(connection: Connection) -> Result<Self, OverlayError> {
        let mut display = Display::open(connection, TIMEOUT)?;
        let shell = Shell::bind(&display)?;
        let _seat = display.bind::<wayland_client::protocol::wl_seat::WlSeat>();
        let xdg = display.bind();
        let screens = display.screens(xdg.as_ref())?;
        let (receiver, sender) = UnixStream::pair().map_err(backend)?;
        receiver.set_nonblocking(true).map_err(backend)?;
        sender.set_nonblocking(true).map_err(backend)?;
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = (&sender).write(&[1]);
        });
        CARD.attach(wake.clone());
        Ok(Self {
            display,
            xdg,
            screens,
            usable: None,
            relayout: false,
            receiver,
            wake,
            shell,
            canvases: Vec::new(),
            face: None,
            panel: None,
            visible: false,
            canvas_reset: false,
            card: false,
            shield: None,
            linger: None,
            unproven: None,
        })
    }

    fn present(&mut self) -> ResultOf<bool> {
        if self.visible
            && let Some((id, area)) = self
                .face
                .as_ref()
                .or(self.panel.as_ref())
                .and_then(Plane::usable_size)
        {
            let previous = self
                .usable
                .as_ref()
                .filter(|(old, _)| *old == id)
                .map(|(_, r)| *r);
            if previous != Some(area) {
                self.relayout |= self
                    .screens
                    .iter()
                    .any(|s| s.id == id && previous.unwrap_or(s.bounds) != area);
                self.usable = Some((id, area));
            }
        }
        // The shadow lives on the Canvas. Do not upload it ahead of the
        // corresponding Pill while the compositor configures a new layout.
        let mut mapped = true;
        for plane in self
            .canvases
            .iter_mut()
            .chain(self.shield.as_mut().filter(|_| self.visible))
            .chain(&mut self.face)
            .chain(&mut self.panel)
        {
            if self.visible {
                mapped &= plane.prepare(
                    &self.shell,
                    self.usable.as_ref().map(|(_, r)| *r),
                    &mut self.display.state.pointer,
                );
            } else {
                plane.hide();
            }
        }
        if self.visible {
            for plane in self
                .canvases
                .iter_mut()
                .chain(&mut self.shield)
                .chain(&mut self.face)
                .chain(&mut self.panel)
            {
                plane.show(&self.shell, mapped)?;
                mapped &= plane.mapped();
            }
        }
        self.display.conn.flush().map_err(backend)?;
        Ok(mapped)
    }

    fn sync_layers(&mut self, wait_for_pill: bool) -> ResultOf<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !self.present()?
            || (wait_for_pill && !self.face.as_ref().is_some_and(Plane::frame_ready))
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.display.state.closed {
                return Err(OverlayError::Unavailable(
                    "Wayland layer did not map".into(),
                ));
            }
            self.display.read(-1, Some(remaining))?;
            self.display
                .queue
                .dispatch_pending(&mut self.display.state)
                .map_err(backend)?;
        }
        self.display.sync(TIMEOUT)?;
        if wait_for_pill && (self.display.state.closed || self.display.state.outputs_changed) {
            return Err(OverlayError::Unavailable("Wayland layer changed".into()));
        }
        Ok(())
    }

    fn stage_canvas(
        &mut self,
        image: &Pixmap,
        workspace: Rect,
        damage: Option<&[Rect]>,
    ) -> ResultOf<()> {
        if self.canvases.is_empty() {
            for screen in &self.screens {
                self.canvases.push(Plane::new(
                    &self.shell,
                    screen,
                    Role::Canvas,
                    screen.bounds,
                )?);
            }
        }
        for (plane, screen) in self.canvases.iter_mut().zip(&self.screens) {
            plane.update(&self.shell, image, workspace, screen.bounds, damage)?;
        }
        self.canvas_reset = false;
        Ok(())
    }

    /// Reads clicks and scrolling on a confirmation card. It has no other input.
    fn card_input(
        &mut self,
        surface: &ObjectId,
        position: Position,
        action: Action,
    ) -> Option<UiInput> {
        let point = self.card_point(surface, position)?;
        match action {
            Action::Scroll(rows) => Some(UiInput::CardScroll(rows)),
            Action::Press => {
                // Nobody can approve what they do not see.
                self.unproven = self.visible.then(|| Click {
                    surface: surface.clone(),
                    point,
                    time: position.time,
                });
                // Stop works at once and for anyone. A decision needs proof.
                self.proven().or(Some(UiInput::Click(
                    point.0,
                    point.1,
                    InputSource::Synthetic,
                    Clock::now(),
                )))
            }
            _ => None,
        }
    }

    /// The last click on the card, once its physical press is known.
    fn proven(&mut self) -> Option<UiInput> {
        let click = self.unproven.as_ref()?;
        if !self.on_card(&click.surface) {
            self.unproven = None;
            return None;
        }
        let at = CARD.claim(click.time)?;
        let (x, y) = self.unproven.take()?.point;
        Some(UiInput::Click(x, y, InputSource::Physical, at))
    }

    /// The shield has the shape and place of the card, so it stands in for it.
    fn on_card(&self, surface: &ObjectId) -> bool {
        self.card && (self.face.iter().chain(&self.shield)).any(|plane| plane.is(surface))
    }

    fn card_point(&self, surface: &ObjectId, position: Position) -> Option<(i32, i32)> {
        (self.face.iter().chain(&self.shield)).find_map(|plane| plane.touched(surface, position))
    }

    /// Tells the input monitor whether the pointer is on the card.
    fn follow_pointer(&self) {
        let pointer = self.display.state.pointer.location();
        CARD.point_at(
            pointer
                .filter(|_| self.card)
                .and_then(|(surface, position)| self.card_point(surface, position)),
        );
    }

    fn stage_shield(
        &mut self,
        screen: &Screen,
        bounds: Rect,
        input: Option<InputShape>,
    ) -> ResultOf<()> {
        self.linger = None;
        if (self.shield.as_ref()).is_some_and(|shield| shield.fits(screen, bounds, input)) {
            return Ok(());
        }
        let clear = Pixmap::new(bounds.width, bounds.height)
            .ok_or_else(|| backend("the confirmation card is empty"))?;
        Plane::stage(
            &mut self.shield,
            &self.shell,
            screen,
            Role::Shield,
            (&clear, bounds, None),
            input,
            true,
        )?;
        CARD.shielded(true);
        Ok(())
    }

    fn drop_shield(&mut self) -> ResultOf<()> {
        self.linger = None;
        if self.shield.take().is_some() {
            // Input travels on another connection, so wait for COSMIC.
            self.display.sync(TIMEOUT)?;
        }
        CARD.shielded(false);
        Ok(())
    }

    fn change_outputs(&mut self, screens: Vec<Screen>) {
        // The renderer retains the Canvas when only the display scale or
        // identity changed. Keep its pixels across the new configure cycle.
        if self
            .screens
            .iter()
            .map(|s| s.bounds)
            .eq(screens.iter().map(|s| s.bounds))
        {
            for (canvas, screen) in self.canvases.iter_mut().zip(&screens) {
                canvas.rebind(screen);
            }
        } else {
            self.canvases.clear();
            self.canvas_reset = true;
        }
        // A removed wl_output invalidates its role and every pointer ID.
        // The next layout resolves the saved monitor (or its fallback).
        self.face = None;
        self.panel = None;
        self.shield = None;
        CARD.shielded(false);
        self.display.state.closed = false;
        self.screens = screens;
        self.usable = None;
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        // A press must not pass for one on a card that is gone.
        CARD.point_at(None);
        CARD.shielded(false);
    }
}

impl Surfaces for Windows {
    fn poll_interval(&self) -> Option<Duration> {
        None
    }

    fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        Some(self.wake.clone())
    }

    fn take_canvas_reset(&mut self) -> bool {
        std::mem::take(&mut self.canvas_reset)
    }

    fn wait(&mut self, timeout: Option<Duration>) -> ResultOf<()> {
        if !self.relayout
            && !self.display.state.outputs_changed
            && !self.display.state.closed
            && self.display.state.pointer.pending.is_empty()
        {
            let linger = (self.linger).map(|at| at.saturating_duration_since(Instant::now()));
            let timeout = timeout.into_iter().chain(linger).min();
            self.display.read(self.receiver.as_raw_fd(), timeout)?;
        }
        let _ = self.receiver.read(&mut [0; 1024]);
        Ok(())
    }
    fn supports_confirmation(&self) -> bool {
        CARD.available()
    }

    fn confirmation(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(|| CARD.available())
    }

    fn review_scroll_hit(&mut self, hit: Option<(u64, Rect)>) {
        CARD.scroll_hit(hit);
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        crate::desktop::CoordinateMapper::new(self.displays()?)
            .and_then(|map| map.bounds(None))
            .map_err(backend)
    }

    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        Ok(self
            .screens
            .iter()
            .enumerate()
            .map(|(index, screen)| crate::desktop::MonitorInfo {
                id: screen.id.clone(),
                bounds: screen.bounds,
                scale_factor: screen.scale,
                primary: index == 0,
                work_area: self
                    .usable
                    .as_ref()
                    .filter(|(id, _)| *id == screen.id)
                    .map(|(_, r)| *r),
            })
            .collect())
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        let dock = self
            .screens
            .first()
            .ok_or_else(|| backend("wl_output"))?
            .id
            .clone();
        self.draw_update(DrawUpdate {
            canvas,
            pill,
            workspace,
            pill_bounds,
            panel: None,
            panel_dirty: false,
            pill_dirty: true,
            pill_damage: None,
            damage: None,
            dock_id: &dock,
            face: FaceKind::Pill,
            pill_input: None,
            panel_input: None,
        })
    }

    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        if let Some(image) = update.canvas {
            self.stage_canvas(image, update.workspace, update.damage)?;
        }
        let screen = self
            .screens
            .iter()
            .find(|s| s.id == update.dock_id)
            .ok_or_else(|| backend("wl_output"))?
            .clone();
        if self.usable.as_ref().is_some_and(|(id, _)| *id != screen.id) {
            self.usable = None;
        }
        let (role, mask) = match update.face {
            FaceKind::Companion => (Role::Companion, update.pill_input),
            FaceKind::Pill => (Role::Pill, update.pill_input),
            FaceKind::Trusted => (Role::Pill, update.pill_input.filter(|_| CARD.available())),
        };
        if update.face == FaceKind::Trusted {
            self.card = true;
            self.stage_shield(&screen, update.pill_bounds, mask)?;
        } else if std::mem::take(&mut self.card) {
            let pointer = self.display.state.pointer.location();
            if pointer.is_some_and(|(surface, at)| self.card_point(surface, at).is_some()) {
                self.linger = Some(Instant::now() + LINGER);
            } else {
                self.drop_shield()?;
            }
        }
        let screen = &screen;
        if role == Role::Companion && mask.is_none() {
            // Tray-only has no chrome: even a transparent 1px stand-in is
            // invalid with set_buffer_scale(2) and no viewporter.
            self.face = None;
        } else {
            Plane::stage(
                &mut self.face,
                &self.shell,
                screen,
                role,
                (update.pill, update.pill_bounds, update.pill_damage),
                mask,
                update.pill_dirty,
            )?;
        }
        if let Some((image, bounds)) = update.panel {
            Plane::stage(
                &mut self.panel,
                &self.shell,
                screen,
                Role::Panel,
                (image, bounds, None),
                update.panel_input,
                update.panel_dirty,
            )?;
        } else {
            self.panel = None;
        }
        let pending_layout = self.visible
            && (update.panel_dirty
                || self
                    .face
                    .iter()
                    .chain(&self.panel)
                    .any(Plane::layout_pending));
        if !self.present()? && pending_layout {
            // Never acknowledge new controls while their buffer is waiting
            // for configure or release. Animation-only updates stay paced.
            self.set_visible(true)?;
        }
        self.follow_pointer();
        Ok(())
    }

    fn supports_partial_canvas_updates(&self) -> bool {
        true
    }

    fn supports_transient_canvas(&self) -> bool {
        true
    }

    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        if !self.visible || self.face.is_none() {
            return Err(OverlayError::sharing_unavailable());
        }
        // A same-size change can still be waiting for a free wl_shm slot.
        // Wait for the frame callback on the committed Pill buffer too.
        self.sync_layers(true)
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        self.visible = visible;
        if self.card {
            // An overlay that stays hidden must not go on absorbing clicks.
            self.linger = (!visible).then(|| Instant::now() + LINGER);
        }
        self.follow_pointer();
        self.sync_layers(false)
    }

    fn set_editing(&mut self, _editing: bool) -> Result<(), OverlayError> {
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.display.read(-1, Some(Duration::ZERO))?;
        self.display
            .queue
            .dispatch_pending(&mut self.display.state)
            .map_err(backend)?;
        // Translate against the surfaces visible at dispatch. A replacement
        // invalidates their hits, but an already pressed Stop must still stop.
        let mut inputs = Vec::new();
        for (id, pos, action) in std::mem::take(&mut self.display.state.pointer.pending) {
            if !self.card
                && matches!(action, Action::Leave)
                && self.shield.as_ref().is_some_and(|shield| shield.is(&id))
            {
                self.linger = Some(Instant::now());
            } else if self.on_card(&id) {
                inputs.extend(self.card_input(&id, pos, action));
            } else if let Some(input) = self
                .face
                .iter()
                .chain(&self.panel)
                .find_map(|plane| plane.input(&id, pos, action))
            {
                // wl_pointer loses the implicit grab on leave or seat removal.
                if matches!(action, Action::Leave) {
                    inputs.push(UiInput::CancelDrag);
                }
                inputs.push(input);
            }
        }
        inputs.extend(self.proven());
        self.follow_pointer();
        if CARD.shield_unwanted() || self.linger.is_some_and(|until| until <= Instant::now()) {
            self.drop_shield()?;
        }
        if self.display.state.outputs_changed {
            let screens = self.display.screens(self.xdg.as_ref())?;
            if self.screens != screens {
                self.change_outputs(screens);
                inputs.insert(0, UiInput::Redraw);
                return Ok(inputs);
            }
        }
        if self.display.state.closed {
            return Err(OverlayError::Unavailable(
                "Wayland compositor closed HUD".into(),
            ));
        }
        if self.visible {
            self.present()?;
        }
        if std::mem::take(&mut self.relayout) {
            inputs.insert(0, UiInput::Redraw);
        }
        Ok(inputs)
    }
}
