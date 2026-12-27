//! Proves that a person clicked the confirmation card. Wayland says that the
//! card was clicked, but not by which device. The kernel says that a real
//! device was pressed, but not where. A click counts only when both report the
//! same moment, so input that DeskDive or another program sends cannot confirm.

use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use crate::desktop::{InputEvent, InputKind, InputSource, MouseButton, Rect};
use tokio::time::Instant;

/// COSMIC stamps a click with the kernel's time of the press, or of the touch
/// that became a tap. Allow for drivers that hold a press back briefly.
const SAME_PRESS_MS: u32 = 50;
const LIFT: Duration = Duration::from_millis(500);

type Ready = dyn Fn() -> bool + Send + Sync;
type Wake = dyn Fn() + Send + Sync;

/// The overlay and the input monitor run on different threads and Wayland
/// connections. A process shows one card at a time.
pub(crate) static CARD: Card = Card::new();

pub(crate) struct Card(Mutex<State>, Condvar);

struct State {
    ready: Option<Weak<Ready>>,
    wake: Option<Arc<Wake>>,
    /// In the card's own pixels, while the pointer is on it.
    pointer: Option<(i32, i32)>,
    /// The review whose details can scroll, and where.
    scroll: Option<(u64, Rect)>,
    /// The last physical press on the card that no click has used yet.
    press: Option<(u32, Instant)>,
    /// An invisible surface keeps the pointer from the windows below.
    shield: Shield,
}

#[derive(Clone, Copy, PartialEq)]
enum Shield {
    Down,
    Up,
    Unwanted,
}

impl Card {
    const fn new() -> Self {
        let state = Mutex::new(State {
            ready: None,
            wake: None,
            pointer: None,
            scroll: None,
            press: None,
            shield: Shield::Down,
        });
        Self(state, Condvar::new())
    }

    /// Cards are available while the result lives and `ready` agrees.
    pub(super) fn back(&self, ready: impl Fn() -> bool + Send + Sync + 'static) -> Arc<Ready> {
        let ready: Arc<Ready> = Arc::new(ready);
        self.0.lock().unwrap().ready = Some(Arc::downgrade(&ready));
        ready
    }

    pub(crate) fn available(&self) -> bool {
        let ready = self.0.lock().unwrap().ready.clone();
        ready
            .and_then(|ready| ready.upgrade())
            .is_some_and(|ready| ready())
    }

    /// `wake` runs when a press arrives, which can be after its click.
    pub(crate) fn attach(&self, wake: Arc<Wake>) {
        self.0.lock().unwrap().wake = Some(wake);
    }

    pub(crate) fn point_at(&self, pointer: Option<(i32, i32)>) {
        self.0.lock().unwrap().pointer = pointer;
    }

    pub(crate) fn scroll_hit(&self, hit: Option<(u64, Rect)>) {
        self.0.lock().unwrap().scroll = hit;
    }

    /// When the click at `time` was physically made. Each press counts once.
    pub(crate) fn claim(&self, time: u32) -> Option<Instant> {
        let press = &mut self.0.lock().unwrap().press;
        let apart = |at: u32| at.wrapping_sub(time).min(time.wrapping_sub(at));
        press
            .take_if(|(at, _)| apart(*at) <= SAME_PRESS_MS)
            .map(|(_, at)| at)
    }

    pub(crate) fn shielded(&self, up: bool) {
        let mut state = self.0.lock().unwrap();
        match (up, state.shield) {
            (true, Shield::Unwanted) => {}
            (true, _) => state.shield = Shield::Up,
            (false, _) => state.shield = Shield::Down,
        }
        self.1.notify_all();
    }

    /// The overlay should take the shield down now.
    pub(crate) fn shield_unwanted(&self) -> bool {
        self.0.lock().unwrap().shield == Shield::Unwanted
    }

    /// Clears the way for input. False if the shield may still be there.
    pub(super) fn lift_shield(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.shield == Shield::Down {
            return true;
        }
        state.shield = Shield::Unwanted;
        if let Some(wake) = state.wake.clone() {
            drop(state);
            wake();
            state = self.0.lock().unwrap();
        }
        let up = |state: &mut State| state.shield != Shield::Down;
        let (state, _) = self.1.wait_timeout_while(state, LIFT, up).unwrap();
        state.shield == Shield::Down
    }

    /// A physical press or touch at the kernel's `time`.
    pub(super) fn pressed(&self, time: u32, at: Instant) {
        let mut state = self.0.lock().unwrap();
        if state.pointer.is_none() {
            return;
        }
        state.press = Some((time, at));
        let wake = state.wake.clone();
        drop(state);
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Marks presses on the card, which must not count as taking over.
    pub(super) fn observe(&self, event: &mut InputEvent) {
        let InputKind::Button {
            button,
            pressed,
            on_overlay,
        } = &mut event.kind
        else {
            return;
        };
        *on_overlay = self.0.lock().unwrap().pointer.is_some();
        if *button == MouseButton::Left
            && *pressed
            && event.source == InputSource::Physical
            && let Some(time) = event.server_time_ms
        {
            self.pressed(time, event.at);
        }
    }

    pub(super) fn scroll_owner(&self) -> Option<u64> {
        let state = self.0.lock().unwrap();
        let (x, y) = state.pointer?;
        state
            .scroll
            .filter(|(_, area)| area.contains(x, y))
            .map(|(review, _)| review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn press(time: u32, button: MouseButton, source: InputSource) -> InputEvent {
        InputEvent {
            source,
            at: Instant::now(),
            server_time_ms: Some(time),
            kind: InputKind::Button {
                button,
                pressed: true,
                on_overlay: false,
            },
        }
    }

    fn on_overlay(event: &InputEvent) -> bool {
        matches!(
            event.kind,
            InputKind::Button {
                on_overlay: true,
                ..
            }
        )
    }

    #[test]
    fn a_click_counts_only_with_its_own_physical_press_on_the_card() {
        let card = Card::new();
        card.point_at(Some((5, 5)));
        assert_eq!(card.claim(1000), None, "nothing was pressed");

        let mut event = press(1000, MouseButton::Left, InputSource::Physical);
        card.observe(&mut event);
        assert!(on_overlay(&event));
        assert_eq!(card.claim(1000 + SAME_PRESS_MS + 1), None);
        assert_eq!(card.claim(1000 - SAME_PRESS_MS - 1), None);
        assert_eq!(card.claim(1000), Some(event.at));
        assert_eq!(card.claim(1000), None, "a press counts once");

        for (button, source) in [
            (MouseButton::Right, InputSource::Physical),
            (MouseButton::Left, InputSource::Synthetic),
        ] {
            card.observe(&mut press(2000, button, source));
            assert_eq!(card.claim(2000), None);
        }
    }

    #[test]
    fn a_press_elsewhere_takes_over_and_proves_nothing() {
        let card = Card::new();
        let mut event = press(1000, MouseButton::Left, InputSource::Physical);
        card.observe(&mut event);
        card.pressed(1000, event.at);
        assert!(!on_overlay(&event));
        // The pointer reaching the card later does not change that.
        card.point_at(Some((5, 5)));
        assert_eq!(card.claim(1000), None);
    }

    #[test]
    fn taps_count_and_wake_the_overlay_across_the_clock_wrap() {
        let card = Card::new();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        card.attach(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let at = Instant::now();
        card.pressed(u32::MAX - 3, at);
        assert_eq!(woken.load(Ordering::Relaxed), 0);
        card.point_at(Some((5, 5)));
        card.pressed(u32::MAX - 3, at);
        assert_eq!(woken.load(Ordering::Relaxed), 1);
        assert_eq!(card.claim(4), Some(at));
    }

    #[test]
    fn availability_follows_the_live_monitor_and_its_evidence() {
        let card = Card::new();
        assert!(!card.available());
        let allowed = Arc::new(AtomicBool::new(false));
        let ready = allowed.clone();
        let old = card.back(move || ready.load(Ordering::Relaxed));
        assert!(!card.available());
        allowed.store(true, Ordering::Relaxed);
        assert!(card.available());
        // Resuming starts a new monitor before the old one is dropped.
        let new = card.back(|| true);
        drop(old);
        assert!(card.available());
        drop(new);
        assert!(!card.available());
    }

    #[test]
    fn input_waits_until_the_overlay_has_taken_the_shield_down() {
        static CARD: Card = Card::new();
        assert!(CARD.lift_shield(), "there is none");
        CARD.shielded(true);
        assert!(!CARD.shield_unwanted());
        let (wake, woken) = std::sync::mpsc::channel();
        CARD.attach(Arc::new(move || wake.send(()).unwrap()));
        let overlay = std::thread::spawn(move || {
            woken.recv().unwrap();
            assert!(CARD.shield_unwanted());
            // A repaint in between does not bring it back.
            CARD.shielded(true);
            assert!(CARD.shield_unwanted());
            CARD.shielded(false);
        });
        assert!(CARD.lift_shield());
        overlay.join().unwrap();
        // An overlay that does not answer must not let a click go astray.
        CARD.attach(Arc::new(|| {}));
        CARD.shielded(true);
        assert!(!CARD.lift_shield());
    }

    #[test]
    fn only_a_wheel_over_the_details_belongs_to_the_review() {
        let card = Card::new();
        let area = Rect {
            x: 0,
            y: 20,
            width: 100,
            height: 50,
        };
        card.scroll_hit(Some((7, area)));
        assert_eq!(card.scroll_owner(), None);
        card.point_at(Some((10, 10)));
        assert_eq!(card.scroll_owner(), None);
        card.point_at(Some((10, 30)));
        assert_eq!(card.scroll_owner(), Some(7));
        card.scroll_hit(None);
        assert_eq!(card.scroll_owner(), None);
    }
}
