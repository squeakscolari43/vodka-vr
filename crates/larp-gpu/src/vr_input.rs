//! VR controllers (our fork, not upstream VODKA): the headset's hand
//! controllers, read through OpenXR actions and published as one virtual
//! gamepad that `larp_hle`'s `gameinput` joins into the title's pad
//! (`gameinput/vrpad.rs`), so the title, its menus and the F10 menu see it
//! like any host pad.
//!
//! Off unless `LARP_VR_CONTROLLERS=1` (and `LARP_VR=1`, which makes the
//! session). The headset's frame loop (`vr.rs`, `frames`) makes an [`Input`]
//! over its session, tells it each session state and calls [`Input::sync`]
//! once a headset frame; that is all `vr.rs` knows of it.
//!
//! Bindings are suggested for the Touch controllers
//! (`/interaction_profiles/oculus/touch_controller`); a runtime may remap
//! others onto them. The layout, as an Xbox pad:
//! - sticks as sticks, stick clicks L3 / R3
//! - A, B (right hand), X, Y (left hand) as labelled
//! - triggers LT / RT (analogue), grips LB / RB
//! - left menu button: Menu (Start)
//! - both grips held is a shift: then the menu button is View (Back) and the
//!   left stick is the d-pad; LB and RB are not sent while both are held.
//!
//! The title's rumble goes to the controllers' haptics ([`rumble`]).
//!
//! Not here: aiming with a controller's pose and hand tracking. Those need
//! pose actions (`.../input/aim/pose`), an action space located each frame
//! against the room like the head is, and a second turn input into
//! `larp_hle::mouselook` (or the title's free-aim) beside the head's.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use openxr as xr;

/// The virtual pad's buttons ([`Pad::buttons`]).
pub const MENU: u32 = 0x1;
pub const VIEW: u32 = 0x2;
pub const A: u32 = 0x4;
pub const B: u32 = 0x8;
pub const X: u32 = 0x10;
pub const Y: u32 = 0x20;
pub const UP: u32 = 0x40;
pub const DOWN: u32 = 0x80;
pub const LEFT: u32 = 0x100;
pub const RIGHT: u32 = 0x200;
pub const LEFT_SHOULDER: u32 = 0x400;
pub const RIGHT_SHOULDER: u32 = 0x800;
pub const LEFT_STICK: u32 = 0x1000;
pub const RIGHT_STICK: u32 = 0x2000;

/// The controllers as a gamepad: triggers 0 to 1, sticks -1 to 1 (up positive).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pad {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
}

/// Whether the controllers are asked for (`LARP_VR_CONTROLLERS=1` with `LARP_VR=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::vr::enabled()
            && std::env::var("LARP_VR_CONTROLLERS")
                .ok()
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
    })
}

static PAD: Mutex<Option<(Pad, Instant)>> = Mutex::new(None);

/// The virtual pad as of the last headset frame; `None` when the
/// controllers are off, the session has no focus, or no controller is held
/// (the pad is then disconnected to the title).
pub fn pad() -> Option<Pad> {
    if !enabled() {
        return None;
    }
    (*PAD.lock().unwrap_or_else(|e| e.into_inner())).filter(|(_, at)| at.elapsed().as_millis() < 300).map(|(pad, _)| pad)
}

/// Motor speeds wanted (low << 16 | high), and whether they changed since applied.
static RUMBLE: AtomicU64 = AtomicU64::new(0);
static RUMBLE_NEW: AtomicBool = AtomicBool::new(false);

/// The title's rumble for the controllers: the low-frequency (left) and
/// high-frequency (right) motors' speeds. Kept up until the next call.
pub fn rumble(low: u16, high: u16) {
    let wanted = u64::from(low) << 16 | u64::from(high);
    if RUMBLE.swap(wanted, Ordering::AcqRel) != wanted {
        RUMBLE_NEW.store(true, Ordering::Release);
    }
}

/// The action set over one session.
pub(crate) struct Input {
    set: xr::ActionSet,
    sticks: [xr::Action<xr::Vector2f>; 2],
    stick_clicks: [xr::Action<bool>; 2],
    triggers: [xr::Action<f32>; 2],
    grips: [xr::Action<f32>; 2],
    a: xr::Action<bool>,
    b: xr::Action<bool>,
    x: xr::Action<bool>,
    y: xr::Action<bool>,
    menu: xr::Action<bool>,
    haptics: [xr::Action<xr::Haptic>; 2],
    hands: [xr::Path; 2],
    focused: bool,
    /// Grips held, with hysteresis.
    gripped: [bool; 2],
    last: Option<Pad>,
    active: bool,
    said: u32,
    said_at: Option<Instant>,
    profile_at: Option<Instant>,
    profiles: [xr::Path; 2],
    buzzed: Option<Instant>,
    buzzing: bool,
    failed: bool,
}

impl Input {
    /// The actions, bound and attached to `session`. `None` when the
    /// controllers are off or the runtime refuses (said in the log).
    pub(crate) fn new<G: xr::Graphics>(instance: &xr::Instance, session: &xr::Session<G>) -> Option<Input> {
        if !enabled() {
            return None;
        }
        match Self::make(instance, session) {
            Ok(input) => {
                tracing::info!("vr input: action set attached (Touch controllers as a gamepad; both grips + menu = View, both grips + left stick = d-pad)");
                Some(input)
            }
            Err(e) => {
                tracing::warn!(error = %e, "vr input: no controller actions, the controllers do nothing");
                None
            }
        }
    }

    fn make<G: xr::Graphics>(instance: &xr::Instance, session: &xr::Session<G>) -> xr::Result<Input> {
        let set = instance.create_action_set("gamepad", "Gamepad", 0)?;
        let sticks = [
            set.create_action::<xr::Vector2f>("left_stick", "Left stick", &[])?,
            set.create_action::<xr::Vector2f>("right_stick", "Right stick", &[])?,
        ];
        let stick_clicks = [
            set.create_action::<bool>("left_stick_click", "Left stick click (L3)", &[])?,
            set.create_action::<bool>("right_stick_click", "Right stick click (R3)", &[])?,
        ];
        let triggers = [
            set.create_action::<f32>("left_trigger", "Left trigger (LT)", &[])?,
            set.create_action::<f32>("right_trigger", "Right trigger (RT)", &[])?,
        ];
        let grips = [
            set.create_action::<f32>("left_grip", "Left grip (LB)", &[])?,
            set.create_action::<f32>("right_grip", "Right grip (RB)", &[])?,
        ];
        let a = set.create_action::<bool>("a", "A", &[])?;
        let b = set.create_action::<bool>("b", "B", &[])?;
        let x = set.create_action::<bool>("x", "X", &[])?;
        let y = set.create_action::<bool>("y", "Y", &[])?;
        let menu = set.create_action::<bool>("menu", "Menu (Start)", &[])?;
        let haptics = [
            set.create_action::<xr::Haptic>("left_rumble", "Left rumble", &[])?,
            set.create_action::<xr::Haptic>("right_rumble", "Right rumble", &[])?,
        ];
        let path = |s: &str| instance.string_to_path(s);
        instance.suggest_interaction_profile_bindings(
            path("/interaction_profiles/oculus/touch_controller")?,
            &[
                xr::Binding::new(&sticks[0], path("/user/hand/left/input/thumbstick")?),
                xr::Binding::new(&sticks[1], path("/user/hand/right/input/thumbstick")?),
                xr::Binding::new(&stick_clicks[0], path("/user/hand/left/input/thumbstick/click")?),
                xr::Binding::new(&stick_clicks[1], path("/user/hand/right/input/thumbstick/click")?),
                xr::Binding::new(&triggers[0], path("/user/hand/left/input/trigger/value")?),
                xr::Binding::new(&triggers[1], path("/user/hand/right/input/trigger/value")?),
                xr::Binding::new(&grips[0], path("/user/hand/left/input/squeeze/value")?),
                xr::Binding::new(&grips[1], path("/user/hand/right/input/squeeze/value")?),
                xr::Binding::new(&a, path("/user/hand/right/input/a/click")?),
                xr::Binding::new(&b, path("/user/hand/right/input/b/click")?),
                xr::Binding::new(&x, path("/user/hand/left/input/x/click")?),
                xr::Binding::new(&y, path("/user/hand/left/input/y/click")?),
                xr::Binding::new(&menu, path("/user/hand/left/input/menu/click")?),
                xr::Binding::new(&haptics[0], path("/user/hand/left/output/haptic")?),
                xr::Binding::new(&haptics[1], path("/user/hand/right/output/haptic")?),
            ],
        )?;
        session.attach_action_sets(&[&set])?;
        Ok(Input {
            set,
            sticks,
            stick_clicks,
            triggers,
            grips,
            a,
            b,
            x,
            y,
            menu,
            haptics,
            hands: [path("/user/hand/left")?, path("/user/hand/right")?],
            focused: false,
            gripped: [false; 2],
            last: None,
            active: false,
            said: 0,
            said_at: None,
            profile_at: None,
            profiles: [xr::Path::NULL; 2],
            buzzed: None,
            buzzing: false,
            failed: false,
        })
    }

    /// The session's state changed: actions are read only while it has focus.
    pub(crate) fn state(&mut self, state: xr::SessionState) {
        let focused = state == xr::SessionState::FOCUSED;
        if focused != self.focused {
            self.focused = focused;
            tracing::info!(focused, "vr input: controllers {}", if focused { "read" } else { "not read (the session has no focus)" });
            if !focused {
                *PAD.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.last = None;
                self.active = false;
                self.buzzing = false;
            }
        }
    }

    /// Once a headset frame: reads the controllers, publishes the pad, sends the rumble.
    pub(crate) fn sync<G: xr::Graphics>(&mut self, instance: &xr::Instance, session: &xr::Session<G>) {
        if !self.focused {
            return;
        }
        if let Err(e) = self.read(instance, session) {
            if !self.failed {
                self.failed = true;
                tracing::warn!(error = %e, "vr input: controllers not read (said once)");
            }
        } else {
            self.failed = false;
        }
    }

    fn read<G: xr::Graphics>(&mut self, instance: &xr::Instance, session: &xr::Session<G>) -> xr::Result<()> {
        session.sync_actions(&[xr::ActiveActionSet::new(&self.set)])?;
        let none = xr::Path::NULL;
        let stick = |a: &xr::Action<xr::Vector2f>| -> xr::Result<(bool, [f32; 2])> {
            let s = a.state(session, none)?;
            Ok((s.is_active, dead([s.current_state.x, s.current_state.y])))
        };
        let on = |a: &xr::Action<bool>| -> xr::Result<bool> {
            let s = a.state(session, none)?;
            Ok(s.is_active && s.current_state)
        };
        let level = |a: &xr::Action<f32>| -> xr::Result<f32> {
            let s = a.state(session, none)?;
            Ok(if s.is_active && s.current_state.is_finite() { s.current_state.clamp(0.0, 1.0) } else { 0.0 })
        };
        let (left_there, left) = stick(&self.sticks[0])?;
        let (right_there, right) = stick(&self.sticks[1])?;
        let active = left_there || right_there;
        if active != self.active {
            self.active = active;
            tracing::info!(left = left_there, right = right_there, "vr input: controllers {}", if active { "found" } else { "gone" });
        }
        self.profile(instance, session);
        if !active {
            *PAD.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.last = None;
            return Ok(());
        }
        for hand in 0..2 {
            let v = level(&self.grips[hand])?;
            // Held past 0.6, let go under 0.4.
            self.gripped[hand] = v > if self.gripped[hand] { 0.4 } else { 0.6 };
        }
        let shift = self.gripped[0] && self.gripped[1];
        let mut buttons = 0;
        let mut put = |held: bool, bit: u32| {
            if held {
                buttons |= bit;
            }
        };
        put(on(&self.a)?, A);
        put(on(&self.b)?, B);
        put(on(&self.x)?, X);
        put(on(&self.y)?, Y);
        put(on(&self.stick_clicks[0])?, LEFT_STICK);
        put(on(&self.stick_clicks[1])?, RIGHT_STICK);
        put(on(&self.menu)?, if shift { VIEW } else { MENU });
        let mut left = left;
        if shift {
            // The left stick is the d-pad: past half way, the nearer of its axes (both near a diagonal).
            let (x, y) = (left[0], left[1]);
            if x.hypot(y) > 0.5 {
                put(x > 0.35, RIGHT);
                put(x < -0.35, LEFT);
                put(y > 0.35, UP);
                put(y < -0.35, DOWN);
            }
            left = [0.0, 0.0];
        } else {
            put(self.gripped[0], LEFT_SHOULDER);
            put(self.gripped[1], RIGHT_SHOULDER);
        }
        let pad = Pad {
            buttons,
            left_trigger: level(&self.triggers[0])?,
            right_trigger: level(&self.triggers[1])?,
            left_x: left[0],
            left_y: left[1],
            right_x: right[0],
            right_y: right[1],
        };
        *PAD.lock().unwrap_or_else(|e| e.into_inner()) = Some((pad, Instant::now()));
        self.say(pad);
        self.buzz(session);
        Ok(())
    }

    /// Logs the pad when it changes: the first 40 changes (four a second at
    /// most), then one every 10 seconds.
    fn say(&mut self, pad: Pad) {
        let coarse = |p: Pad| {
            let q = |v: f32| (v * 4.0).round() as i32;
            (p.buttons, q(p.left_trigger), q(p.right_trigger), q(p.left_x), q(p.left_y), q(p.right_x), q(p.right_y))
        };
        if self.last.is_some_and(|l| coarse(l) == coarse(pad)) {
            return;
        }
        let wait = if self.said < 40 { 250 } else { 10_000 };
        if self.said_at.is_some_and(|t| t.elapsed().as_millis() < wait) {
            return;
        }
        self.last = Some(pad);
        self.said += 1;
        self.said_at = Some(Instant::now());
        tracing::info!(
            "vr input: pad buttons={} lt={:.2} rt={:.2} left=({:.2},{:.2}) right=({:.2},{:.2})",
            names(pad.buttons),
            pad.left_trigger,
            pad.right_trigger,
            pad.left_x,
            pad.left_y,
            pad.right_x,
            pad.right_y
        );
    }

    /// Says which interaction profile each hand has, when it changes (looked at every 2 seconds).
    fn profile<G: xr::Graphics>(&mut self, instance: &xr::Instance, session: &xr::Session<G>) {
        if self.profile_at.is_some_and(|t| t.elapsed().as_secs() < 2) {
            return;
        }
        self.profile_at = Some(Instant::now());
        for (hand, name) in ["left", "right"].into_iter().enumerate() {
            let Ok(now) = session.current_interaction_profile(self.hands[hand]) else { continue };
            if now != self.profiles[hand] {
                self.profiles[hand] = now;
                let profile = if now == xr::Path::NULL { "none".to_owned() } else { instance.path_to_string(now).unwrap_or_else(|_| "?".to_owned()) };
                tracing::info!(hand = name, %profile, "vr input: interaction profile");
            }
        }
    }

    /// The title's rumble on the controllers: short buzzes renewed while it lasts.
    fn buzz<G: xr::Graphics>(&mut self, session: &xr::Session<G>) {
        let wanted = RUMBLE.load(Ordering::Acquire);
        let new = RUMBLE_NEW.swap(false, Ordering::AcqRel);
        let (low, high) = ((wanted >> 16) as u16 as f32 / 65535.0, wanted as u16 as f32 / 65535.0);
        if wanted == 0 {
            if self.buzzing {
                self.buzzing = false;
                for action in &self.haptics {
                    let _ = action.stop_feedback(session, xr::Path::NULL);
                }
            }
            return;
        }
        if !new && self.buzzed.is_some_and(|t| t.elapsed().as_millis() < 80) {
            return;
        }
        self.buzzed = Some(Instant::now());
        self.buzzing = true;
        // The heavy motor mostly in the left hand, the light one in the right, each felt a little in the other.
        let strength = [low.max(high * 0.5), high.max(low * 0.5)];
        for (hand, action) in self.haptics.iter().enumerate() {
            let buzz = xr::HapticVibration::new()
                .amplitude(strength[hand].clamp(0.0, 1.0))
                .frequency(xr::FREQUENCY_UNSPECIFIED)
                .duration(xr::Duration::from_nanos(160_000_000));
            let _ = action.apply_feedback(session, xr::Path::NULL, &buzz);
        }
    }
}

/// A stick with its rest taken out (0.12 of its travel), so a worn stick does not drift.
fn dead(v: [f32; 2]) -> [f32; 2] {
    const REST: f32 = 0.12;
    if !v[0].is_finite() || !v[1].is_finite() {
        return [0.0, 0.0];
    }
    let r = v[0].hypot(v[1]);
    if r <= REST {
        return [0.0, 0.0];
    }
    let k = ((r - REST) / (1.0 - REST)).min(1.0) / r;
    [(v[0] * k).clamp(-1.0, 1.0), (v[1] * k).clamp(-1.0, 1.0)]
}

fn names(buttons: u32) -> String {
    const NAMES: [(u32, &str); 14] = [
        (MENU, "MENU"),
        (VIEW, "VIEW"),
        (A, "A"),
        (B, "B"),
        (X, "X"),
        (Y, "Y"),
        (UP, "UP"),
        (DOWN, "DOWN"),
        (LEFT, "LEFT"),
        (RIGHT, "RIGHT"),
        (LEFT_SHOULDER, "LB"),
        (RIGHT_SHOULDER, "RB"),
        (LEFT_STICK, "L3"),
        (RIGHT_STICK, "R3"),
    ];
    let held: Vec<&str> = NAMES.iter().filter(|(bit, _)| buttons & bit != 0).map(|(_, name)| *name).collect();
    if held.is_empty() { "-".to_owned() } else { held.join("+") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_rest_is_removed_and_full_travel_kept() {
        assert_eq!(dead([0.05, -0.05]), [0.0, 0.0]);
        let full = dead([1.0, 0.0]);
        assert!((full[0] - 1.0).abs() < 1e-5 && full[1] == 0.0);
        let half = dead([0.0, -0.56]);
        assert!((half[1] + 0.5).abs() < 1e-3);
        assert_eq!(dead([f32::NAN, 0.0]), [0.0, 0.0]);
    }

    #[test]
    fn button_names() {
        assert_eq!(names(0), "-");
        assert_eq!(names(A | LEFT_SHOULDER), "A+LB");
    }
}
