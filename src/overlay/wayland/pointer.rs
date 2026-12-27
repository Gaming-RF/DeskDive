//! Local Pill, companion and panel input. Wayland pointer events alone cannot
//! establish the physical origin required for trusted confirmation. On COSMIC,
//! `desktop::wayland::approval` supplies it for the confirmation card.
use super::{InputShape, Rect, UiInput, display::State, surface::Role};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    protocol::{wl_callback, wl_pointer, wl_seat},
};

#[derive(Clone, Copy, Default)]
pub(super) struct Position {
    pub local: (f64, f64),
    pub pixels: Option<Rect>,
    /// When the compositor says the last button event happened.
    pub time: u32,
}

#[derive(Default)]
pub(super) struct Pointer {
    device: Option<wl_pointer::WlPointer>,
    focus: Option<ObjectId>,
    position: Position,
    origin: Option<Rect>,
    held: bool,
    pub pending: Vec<(ObjectId, Position, Action)>,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Motion,
    Drag,
    Scroll(i32),
    Press,
    Release,
    Leave,
}

impl Pointer {
    pub fn held_surface(&self) -> Option<&ObjectId> {
        self.focus.as_ref().filter(|_| self.held)
    }

    /// The surface under the pointer, and where on it.
    pub fn location(&self) -> Option<(&ObjectId, Position)> {
        Some((self.focus.as_ref()?, self.position))
    }

    pub fn before_move(&mut self, pixels: Rect) {
        // Sway keeps reporting motion from the grab's initial origin. A button
        // release has no coordinates, so keep the last sample's own origin too.
        self.origin.get_or_insert(pixels);
        self.position.pixels.get_or_insert(pixels);
    }

    fn push(&mut self, action: Action) {
        if let Some(id) = &self.focus {
            self.pending.push((id.clone(), self.position, action));
        }
    }

    pub fn enter(&mut self, id: ObjectId, local: (f64, f64)) {
        self.focus = Some(id);
        self.position = Position {
            local,
            pixels: None,
            time: 0,
        };
        self.push(Action::Motion);
    }

    pub fn motion(&mut self, local: (f64, f64)) {
        self.position = Position {
            local,
            pixels: self.origin,
            time: 0,
        };
        self.push(if self.held {
            Action::Drag
        } else {
            Action::Motion
        });
    }

    pub fn button(&mut self, pressed: bool) {
        self.held = pressed;
        if pressed {
            self.push(Action::Press);
        } else {
            self.push(Action::Release);
            self.origin = None;
            self.position.pixels = None;
        }
    }

    fn leave(&mut self) {
        self.push(Action::Leave);
        self.focus = None;
        self.held = false;
        self.origin = None;
    }
}

impl Dispatch<wl_callback::WlCallback, (ObjectId, Rect)> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        (id, pixels): &(ObjectId, Rect),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // KWin rebases motion on commit. Only samples after the sync use
        // the new origin, even when both frames arrive in one dispatch.
        if state.pointer.held_surface() == Some(id) {
            state.pointer.origin = Some(*pixels);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            let pointer = &mut state.pointer;
            if caps.contains(wl_seat::Capability::Pointer) {
                pointer
                    .device
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(device) = pointer.device.take() {
                pointer.leave();
                if device.version() >= 3 {
                    device.release();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        device: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::Event::*;
        let p = &mut state.pointer;
        if p.device.as_ref() != Some(device) {
            return;
        }
        match event {
            Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => p.enter(surface.id(), (surface_x, surface_y)),
            Motion {
                surface_x,
                surface_y,
                ..
            } => p.motion((surface_x, surface_y)),
            Leave { surface, .. } if p.focus.as_ref() == Some(&surface.id()) => p.leave(),
            Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if value != 0. => p.push(Action::Scroll(value.signum() as i32)),
            Button {
                button: 0x110, // Linux BTN_LEFT
                state: WEnum::Value(button),
                time,
                ..
            } => {
                p.position.time = time;
                p.button(button == wl_pointer::ButtonState::Pressed);
            }
            _ => {}
        }
    }
}

/// Where a point of a surface lies in its bitmap.
pub(super) fn to_pixels(bounds: Rect, logical: Rect, (x, y): (f64, f64)) -> (i32, i32) {
    let scale = |at: f64, pixels: u32, size: u32| (at * pixels as f64 / size as f64).floor() as i32;
    (
        scale(x, bounds.width, logical.width),
        scale(y, bounds.height, logical.height),
    )
}

pub(super) fn translate(
    role: Role,
    bounds: Rect,
    logical: Rect,
    input: InputShape,
    local: (f64, f64),
    action: Action,
) -> Option<UiInput> {
    let (x, y) = to_pixels(bounds, logical, local);
    let inside = input.contains(x, y);
    if !inside && matches!(action, Action::Press | Action::Scroll(_)) {
        return None;
    }
    match role {
        Role::Canvas | Role::Shield => None,
        Role::Panel => Some(match action {
            Action::Press => UiInput::PanelClick(x, y),
            Action::Scroll(rows) => UiInput::PanelScroll(rows),
            Action::Motion => UiInput::PanelHover(inside.then_some((x, y))),
            Action::Leave => UiInput::PanelHover(None),
            Action::Drag => UiInput::PanelDrag(x, y, false),
            Action::Release => UiInput::PanelDrag(x, y, true),
        }),
        Role::Pill | Role::Companion => {
            let (x, y) = (bounds.x + x, bounds.y + y);
            Some(match action {
                Action::Motion | Action::Drag => UiInput::Motion(x, y),
                Action::Scroll(_) => return None,
                Action::Press if role == Role::Pill => UiInput::PillPress(x, y),
                Action::Press => UiInput::Press(x, y),
                Action::Release => UiInput::Release(x, y),
                Action::Leave => UiInput::Leave,
            })
        }
    }
}
