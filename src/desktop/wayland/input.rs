//! Clicking and typing in native COSMIC windows. `toplevel` proves what an
//! action would reach, and `remote` performs it.

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

use super::approval::CARD;
use super::remote::Remote;
use super::toplevel::{Focused, Windows};
use super::*;
use crate::desktop::semantic::{SemanticCoordinator, SemanticProvider};
use crate::desktop::x11::keyboard::symbol;

/// How long the first start waits for the permission dialog.
const PATIENCE: Duration = Duration::from_secs(15);
/// Input and pointer reports travel separately, so give the report time.
const SETTLE: Duration = Duration::from_millis(150);
/// Leaves room for a physical takeover between characters.
const KEY_GAP: Duration = Duration::from_millis(4);
const SHIFT: u32 = 0xffe1;

pub(super) struct Input {
    windows: Mutex<Windows>,
    remote: Remote,
    semantics: Option<Arc<SemanticCoordinator>>,
    pressed: Mutex<PressedKeys<u32>>,
    aim: Mutex<Option<(i32, i32)>>,
}

impl Input {
    /// Asks the user for permission. None leaves the session view-only.
    pub(super) fn start() -> Option<Arc<Self>> {
        // Without it, touching the mouse or keyboard could not stop DeskDive.
        if let Err(error) = physical::probe() {
            tracing::warn!(
                "COSMIC input needs a readable physical keyboard in /dev/input ({error}). \
                 DeskDive cannot click or type. Run `deskdive doctor` for the fix."
            );
            return None;
        }
        tracing::warn!("COSMIC may now ask whether DeskDive can control this device.");
        let input = Windows::connect().and_then(|windows| {
            Ok(Arc::new(Self {
                windows: Mutex::new(windows),
                remote: Remote::start(PATIENCE)?,
                semantics: semantic::platform(tokio::time::Instant::now()).map(Arc::new),
                pressed: Mutex::default(),
                aim: Mutex::default(),
            }))
        });
        input
            .inspect_err(|error| tracing::warn!("{error}. DeskDive cannot click or type."))
            .ok()
    }

    pub(super) fn evidence(&self) -> WaylandEvidence {
        let ready = self.remote.ready();
        WaylandEvidence {
            live_takeover: Some(InterventionCapability {
                source: InterventionSource::Evdev,
                relinquishment_bound: Duration::from_millis(100),
            }),
            compositor_authorized: ready,
            // Every press compares the reported pointer with its target.
            pointer_verified: ready,
            // COSMIC lets go of everything when the connection ends.
            release_verified: ready,
            // The overlay leaves the screen before each capture.
            clean_exclusion: ready,
            // COSMIC delivers a click only to the surface it lands on, and
            // `approval` accepts it only with a matching physical press.
            trusted_presentation: ready,
            focus_and_hit_ownership: ready,
            physical_approval: ready,
            // Not tried on COSMIC.
            hold_verified: false,
        }
    }

    fn windows(&self) -> Result<std::sync::MutexGuard<'_, Windows>, DesktopError> {
        let mut windows = self.windows.lock().unwrap();
        windows.refresh()?;
        Ok(windows)
    }

    pub(super) fn focused(
        &self,
        monitors: &[WaylandMonitor],
    ) -> Result<Option<Focused>, DesktopError> {
        Ok(self.windows()?.focused(monitors))
    }

    pub(super) fn reaches(&self, monitors: &[WaylandMonitor], point: (i32, i32)) -> bool {
        self.windows()
            .is_ok_and(|windows| windows.reaches(monitors, point))
    }

    pub(super) fn list(&self) -> Result<Vec<FocusCandidate>, DesktopError> {
        Ok(self.windows()?.list())
    }

    pub(super) fn activate(&self, id: &str) -> Result<(), DesktopError> {
        self.windows.lock().unwrap().activate(id)
    }

    /// The focused window as it is now, and whether `target` still reaches it.
    pub(super) fn check(
        &self,
        target: &TargetBinding,
        monitors: &[WaylandMonitor],
        binding: crate::surface::SurfaceBinding,
        source_revision: u64,
    ) -> CheckResult {
        let Ok(windows) = self.windows() else {
            return CheckResult::Unavailable;
        };
        let Some(focused) = windows.focused(monitors) else {
            return CheckResult::Changed;
        };
        if let Some(point) = target.anchor
            && !windows.reaches(monitors, point)
        {
            return CheckResult::Changed;
        }
        let pin = &target.evidence;
        let live = SurfaceEvidence {
            binding: binding.reference,
            topology_revision: pin.topology_revision,
            layout_revision: pin.layout_revision,
            source_revision,
            geometry: focused.info.bounds.map(|outer_bounds| WindowGeometry {
                outer_bounds,
                visible_frame_bounds: None,
            }),
            hit: target.anchor.map(|_| focused.identity.clone()),
            foreground: Some(focused.identity),
        };
        let sample = target.anchor.map(|anchor| viewport::ResolvedPoint {
            anchor,
            region: None,
        });
        target.check(binding.kind, None, &live, sample.as_ref())
    }

    pub(super) fn pointer(&self, monitors: &[WaylandMonitor]) -> Option<(i32, i32)> {
        self.windows.lock().unwrap().pointer(monitors)
    }

    pub(super) fn move_to(
        &self,
        monitors: &[WaylandMonitor],
        point: (i32, i32),
    ) -> Result<(), DesktopError> {
        unshielded()?;
        self.remote.move_to(monitors, point)?;
        *self.aim.lock().unwrap() = Some(point);
        Ok(())
    }

    /// Waits until COSMIC reports the pointer where the last move put it.
    fn arrived(&self, monitors: &[WaylandMonitor]) -> Result<(), DesktopError> {
        let Some((x, y)) = *self.aim.lock().unwrap() else {
            return Ok(());
        };
        let deadline = Instant::now() + SETTLE;
        loop {
            let near = |(a, b): (i32, i32)| a.abs_diff(x) <= 2 && b.abs_diff(y) <= 2;
            if self.pointer(monitors).is_some_and(near) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                // Something else moved it. A click would land elsewhere.
                return Err(DesktopError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn button(
        &self,
        monitors: &[WaylandMonitor],
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), DesktopError> {
        if pressed {
            self.arrived(monitors)?;
        }
        self.remote.button(button, pressed)
    }

    pub(super) fn wheel(
        &self,
        monitors: &[WaylandMonitor],
        notches: i32,
    ) -> Result<(), DesktopError> {
        self.arrived(monitors)?;
        self.remote.wheel(notches)
    }

    pub(super) fn holds(&self, key: &str) -> bool {
        self.pressed.lock().unwrap().held(key)
    }

    pub(super) fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let mut held = self.pressed.lock().unwrap();
        if !pressed {
            return held.release(key, |code| self.remote.key(code, false));
        }
        unshielded()?;
        let unknown = || DesktopError::InvalidInput(format!("no key for {key} in this layout"));
        let wanted = symbol(key).ok_or_else(unknown)?;
        let (keymap, layout) = self.remote.keymap()?;
        let shift = keymap.shortcut(SHIFT, layout, false).unwrap_or_default();
        let modified = held.strokes().any(|code| !shift.contains(code));
        let mut strokes = keymap
            .shortcut(wanted, layout, modified)
            .ok_or_else(unknown)?;
        let last = strokes.last().copied();
        if held.held(key) || held.strokes().any(|code| Some(*code) == last) {
            return Err(DesktopError::InvalidInput(format!("duplicate key {key}")));
        }
        strokes.retain(|code| !held.strokes().any(|h| h == code));
        held.press(key, strokes, |code, down| self.remote.key(code, down))
    }

    pub(super) async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        unshielded()?;
        let (keymap, layout) = self.remote.keymap()?;
        let typed: Vec<_> = text
            .chars()
            .map(|ch| match ch {
                '\r' | '\n' => (ch, keymap.shortcut(0xff0d, layout, false)),
                '\t' => (ch, keymap.shortcut(0xff09, layout, false)),
                '\u{8}' => (ch, keymap.shortcut(0xff08, layout, false)),
                _ => (ch, keymap.typed(ch, layout)),
            })
            .collect();
        // Decide before the first key, so a refusal leaves nothing half typed.
        if let Some((ch, _)) = typed.iter().find(|(_, strokes)| strokes.is_none()) {
            let refused = |why: &str| {
                Err(DesktopError::InvalidInput(format!(
                    "the keyboard layout cannot type {ch:?}, and {why}"
                )))
            };
            if ch.is_control() || !self.remote.has_characters() {
                return refused("COSMIC offers no other way");
            }
            let x11 = tokio::task::spawn_blocking(x11_focused).await;
            if x11.unwrap_or(true) {
                return refused("X11 windows accept only keys on COSMIC");
            }
        }
        for (ch, strokes) in typed {
            match strokes {
                Some(strokes) => self.tap(&strokes)?,
                None => self.remote.characters(ch.encode_utf8(&mut [0; 4]))?,
            }
            tokio::time::sleep(KEY_GAP).await;
        }
        Ok(())
    }

    fn tap(&self, strokes: &[u32]) -> Result<(), DesktopError> {
        let mut result = Ok(());
        let mut down = 0;
        for code in strokes {
            result = self.remote.key(*code, true);
            if result.is_err() {
                break;
            }
            down += 1;
        }
        for code in strokes[..down].iter().rev() {
            let released = self.remote.key(*code, false);
            result = result.and(released);
        }
        result
    }

    pub(super) async fn text_entry(&self, focused: Option<WindowIdentity>) -> TextEntryEvidence {
        let Some(provider) = &self.semantics else {
            return TextEntryEvidence::Unavailable.sampled_in(focused);
        };
        let probe = provider.focused_entry();
        match tokio::time::timeout(crate::subprocess::STATELESS_TIMEOUT, probe).await {
            Ok(Ok(entry)) if entry.sample.state == EntryState::Protected => {
                TextEntryEvidence::Protected.sampled_in(focused)
            }
            // Accessibility names no Wayland window, so nothing proves that a
            // field reported as harmless is the one with the keyboard.
            _ => TextEntryEvidence::Unavailable.sampled_in(focused),
        }
    }
}

/// The confirmation card shields the windows below it until DeskDive acts.
fn unshielded() -> Result<(), DesktopError> {
    CARD.lift_shield()
        .then_some(())
        .ok_or(DesktopError::Cancelled)
}

/// Whether XWayland has the keyboard. Assumes so if it cannot tell.
fn x11_focused() -> bool {
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        return false;
    }
    let active = || {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let atom = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").ok()?;
        let atom = atom.reply().ok()?.atom;
        let reply = conn
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply.value32()?.next()
    };
    active() != Some(0)
}
