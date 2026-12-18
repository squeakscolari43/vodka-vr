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
//! - both grips squeezed together (within 150 ms of each other) is a shift:
//!   then the menu button is View (Back) and the left stick is the d-pad,
//!   and LB and RB are not sent until both grips are let go. A grip
//!   squeezed alone is LB or RB from 150 ms on (a shorter squeeze is a
//!   tap), and stays so whatever the other grip does: a held LB (the
//!   weapon wheel) is never cut short by the right hand's grip.
//!
//! The title's rumble goes to the controllers' haptics ([`rumble`]).
//!
//! Aiming with the arm (`LARP_VR_HAND_AIM=1`, off by default): the right
//! controller's aim pose is located each headset frame against the room,
//! and its turns go into the title's look ([`hand_turn`], asked by
//! `larp_hle::mouselook` through `vr::hand_turn` at each run of the look),
//! 1:1, with the right stick on top. `LARP_VR_HAND_AIM=lt` gives them only
//! while the left trigger (the title's aim) is held past a fifth.
//!
//! Not here: hand tracking (`XR_EXT_hand_tracking`), and a gun that follows
//! the hand's position; the title aims along the camera only.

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

/// How the arm aims: off, always, or only while the left trigger is held.
#[derive(Clone, Copy, PartialEq)]
enum HandAim {
    Off,
    Always,
    Trigger,
}

fn hand_aim() -> HandAim {
    static MODE: OnceLock<HandAim> = OnceLock::new();
    *MODE.get_or_init(|| {
        if !enabled() {
            return HandAim::Off;
        }
        match std::env::var("LARP_VR_HAND_AIM").ok().map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("1" | "on" | "true" | "yes" | "always") => HandAim::Always,
            Some("lt" | "aim" | "trigger") => HandAim::Trigger,
            _ => HandAim::Off,
        }
    })
}

/// The right hand's aim in the room: heading (left positive) and pitch (up positive).
#[derive(Clone, Copy)]
struct Hand {
    yaw: f32,
    pitch: f32,
    at: Instant,
}

/// The hand as last located, and the hand at the last run of the title's look.
static HAND: Mutex<Option<Hand>> = Mutex::new(None);
static HAND_LAST: Mutex<Option<Hand>> = Mutex::new(None);
/// The turn given to the look so far (heading, pitch; f32 bits), for a
/// camera that is to stay with the head while the arm turns the aim.
static HAND_GIVEN: Mutex<[f32; 2]> = Mutex::new([0.0, 0.0]);

fn wrap(a: f32) -> f32 {
    let t = std::f32::consts::TAU;
    let a = a % t;
    if a > t * 0.5 { a - t } else if a < -t * 0.5 { a + t } else { a }
}

/// The right hand's turn since the last run of the title's look, as
/// (heading, pitch) in radians to add to the look's own (heading up is to
/// the left, pitch up is up), once for each run. `None` when arm aiming is
/// off, the controller is not tracked, or (`LARP_VR_HAND_AIM=lt`) the left
/// trigger is not held; after a gap of 300 ms the first turn is nothing.
///
/// `aim_pitch`: the pitch the title's aim has now (the camera's, before
/// free look turns it), for `LARP_VR_HAND_PITCH_PULL=1`.
pub fn hand_turn(forward: f32, aim_pitch: f32) -> Option<[f32; 2]> {
    if hand_aim() == HandAim::Off {
        return None;
    }
    let hand = (*HAND.lock().unwrap_or_else(|e| e.into_inner())).filter(|h| h.at.elapsed().as_millis() < 250);
    let Some(hand) = hand else {
        // `lt` mode with the trigger up: the aim goes back to along the body (slowly; the view
        // does not move, the turn given is taken off it), so walking is where the head set out
        // facing and not where the arm last aimed. Not when tracking is lost: then it waits.
        if HAND_RESTING.load(Ordering::Acquire) {
            let mut given = HAND_GIVEN.lock().unwrap_or_else(|e| e.into_inner());
            let turn = (-given[0]).clamp(-0.04, 0.04);
            if turn.abs() < 1e-4 {
                return None;
            }
            given[0] = wrap(given[0] + turn);
            return Some([turn, 0.0]);
        }
        return None;
    };
    // Lead's change: the aim goes to where the arm points, not by the arm's turns alone.
    // What the look has been given so far is brought to the arm's own heading (from
    // `forward`, the room heading that looks along the body) and pitch, a quarter of a
    // radian a run at most: a turn missed (the wheel open, tracking lost) is made up.
    let mut given = HAND_GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    let want = [wrap(hand.yaw - forward), hand.pitch.clamp(-1.3, 1.3)];
    let turn = [wrap(want[0] - given[0]).clamp(-0.25, 0.25), (want[1] - given[1]).clamp(-0.25, 0.25)];
    *given = [wrap(given[0] + turn[0]), given[1] + turn[1]];
    // What was given is not always what the title took: it limits the pitch, recoil and the
    // stick's own up and down move it too, and the gun then sits above or below the arm for
    // good. With LARP_VR_HAND_PITCH_PULL=1 the aim's real pitch is pulled to the arm's, slowly
    // and only while the arm is nearly still (the pitch seen is a tick old). Off until a run
    // has shown that `aim_pitch` is up-positive from the horizon like the arm's.
    let pull = if pitch_pull() && turn[1].abs() < 0.005 && aim_pitch.is_finite() {
        ((hand.pitch - aim_pitch) * 0.05).clamp(-0.01, 0.01)
    } else {
        0.0
    };
    Some([turn[0], turn[1] + pull])
}

fn pitch_pull() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_VR_HAND_PITCH_PULL").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")))
}

/// `lt` mode and the left trigger is up (the arm is not followed by choice, not for lack of tracking).
static HAND_RESTING: AtomicBool = AtomicBool::new(false);

/// One run's turn from `was` to `now`: a quarter of a radian at most (a
/// faster jump is the tracking, not the arm).
#[allow(dead_code)]
fn hand_step(was: Hand, now: Hand) -> [f32; 2] {
    [wrap(now.yaw - was.yaw).clamp(-0.25, 0.25), (now.pitch - was.pitch).clamp(-0.25, 0.25)]
}

/// The title holds the camera at this run of its look: nothing was given,
/// and the next turn starts afresh.
pub fn hand_idle() {
    if hand_aim() != HandAim::Off {
        *HAND_LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Free look begins again (lead's): the aim as it is now is straight ahead,
/// so nothing has been given in heading, and in pitch what the aim holds.
pub fn hand_rebase(aim_pitch: f32) {
    *HAND_GIVEN.lock().unwrap_or_else(|e| e.into_inner()) = [0.0, aim_pitch.clamp(-1.3, 1.3)];
}

/// All the turn the arm has given the look so far (heading, pitch), for
/// whoever draws the camera and wants it to stay with the head.
pub fn hand_given() -> [f32; 2] {
    *HAND_GIVEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A grip as a button: see the module's notes on the shift.
#[derive(Clone, Copy, Default)]
struct Grip {
    /// Squeezed (with hysteresis), and since when.
    down: Option<Instant>,
    /// It is its button (LB / RB) for this squeeze, and since when.
    button: bool,
    button_since: Option<Instant>,
    /// A short squeeze let go: its button until then.
    tap_until: Option<Instant>,
}

/// How long a grip is squeezed alone before it is its button, and how close
/// together two squeezes make the shift.
const GRIP_ALONE: std::time::Duration = std::time::Duration::from_millis(150);
const GRIP_TAP: std::time::Duration = std::time::Duration::from_millis(120);

/// The grips' buttons for this frame: (LB, RB, shift). `squeezed` is each
/// grip's state now.
fn grips(state: &mut [Grip; 2], shift: &mut bool, squeezed: [bool; 2], now: Instant) -> (bool, bool, bool) {
    for hand in 0..2 {
        match (state[hand].down, squeezed[hand]) {
            (None, true) => state[hand].down = Some(now),
            (Some(since), false) => {
                // Let go before it was its button, and not as part of the shift: a tap.
                if !state[hand].button && !*shift && now.duration_since(since) < GRIP_ALONE {
                    state[hand].tap_until = Some(now + GRIP_TAP);
                }
                // Its button for a moment only (let go just past GRIP_ALONE): kept up to a tap's length.
                if let (true, Some(from)) = (state[hand].button, state[hand].button_since)
                    && now.duration_since(from) < GRIP_TAP
                {
                    state[hand].tap_until = Some(from + GRIP_TAP);
                }
                state[hand].button_since = None;
                state[hand].down = None;
                state[hand].button = false;
            }
            _ => {}
        }
    }
    if *shift {
        // Until both are let go, so letting one go first does not press the other's button.
        if state[0].down.is_none() && state[1].down.is_none() {
            *shift = false;
        }
    } else if let (Some(_), Some(_)) = (state[0].down, state[1].down)
        && !state[0].button
        && !state[1].button
    {
        // Both down before either became its button: within GRIP_ALONE of each other.
        *shift = true;
    }
    let mut out = [false; 2];
    for hand in 0..2 {
        if !*shift && let Some(since) = state[hand].down && now.duration_since(since) >= GRIP_ALONE && !state[hand].button {
            state[hand].button = true;
            state[hand].button_since = Some(now);
        }
        if state[hand].tap_until.is_some_and(|until| now >= until) {
            state[hand].tap_until = None;
        }
        out[hand] = !*shift && (state[hand].button || state[hand].tap_until.is_some());
    }
    (out[0], out[1], *shift)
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
    /// The right hand's aim pose and its space (arm aiming only).
    aim: Option<(xr::Action<xr::Posef>, xr::Space)>,
    aim_tracked: bool,
    hands: [xr::Path; 2],
    focused: bool,
    /// Grips held, with hysteresis.
    gripped: [bool; 2],
    grip_buttons: [Grip; 2],
    shift: bool,
    /// Since when LB / RB is sent, for the log.
    shoulder_since: [Option<Instant>; 2],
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
        let aim = if hand_aim() != HandAim::Off { Some(set.create_action::<xr::Posef>("right_aim", "Right hand aim", &[])?) } else { None };
        let mut bindings = Vec::new();
        if let Some(aim) = &aim {
            bindings.push(xr::Binding::new(aim, path("/user/hand/right/input/aim/pose")?));
        }
        bindings.extend(
            [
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
        );
        instance.suggest_interaction_profile_bindings(path("/interaction_profiles/oculus/touch_controller")?, &bindings)?;
        drop(bindings);
        session.attach_action_sets(&[&set])?;
        let aim = match aim {
            Some(action) => {
                let space = action.create_space(session, xr::Path::NULL, xr::Posef::IDENTITY)?;
                tracing::info!("vr input: arm aiming on (LARP_VR_HAND_AIM): the right controller's turns go into the look");
                Some((action, space))
            }
            None => None,
        };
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
            aim,
            aim_tracked: false,
            hands: [path("/user/hand/left")?, path("/user/hand/right")?],
            focused: false,
            gripped: [false; 2],
            grip_buttons: [Grip::default(); 2],
            shift: false,
            shoulder_since: [None; 2],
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
                self.grip_buttons = [Grip::default(); 2];
                self.shift = false;
                *HAND.lock().unwrap_or_else(|e| e.into_inner()) = None;
                HAND_RESTING.store(false, Ordering::Release);
            }
        }
    }

    /// Once a headset frame: reads the controllers, publishes the pad, sends the rumble.
    /// `room` and `time`: the space and the moment the head is located in and at.
    pub(crate) fn sync<G: xr::Graphics>(&mut self, instance: &xr::Instance, session: &xr::Session<G>, room: &xr::Space, time: xr::Time) {
        if !self.focused {
            return;
        }
        if let Err(e) = self.read(instance, session, room, time) {
            if !self.failed {
                self.failed = true;
                tracing::warn!(error = %e, "vr input: controllers not read (said once)");
            }
        } else {
            self.failed = false;
        }
    }

    fn read<G: xr::Graphics>(&mut self, instance: &xr::Instance, session: &xr::Session<G>, room: &xr::Space, time: xr::Time) -> xr::Result<()> {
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
            *HAND.lock().unwrap_or_else(|e| e.into_inner()) = None;
            HAND_RESTING.store(false, Ordering::Release);
            self.last = None;
            return Ok(());
        }
        for hand in 0..2 {
            let v = level(&self.grips[hand])?;
            // Held past 0.6, let go under 0.4.
            self.gripped[hand] = v > if self.gripped[hand] { 0.4 } else { 0.6 };
        }
        let (lb, rb, shift) = grips(&mut self.grip_buttons, &mut self.shift, self.gripped, Instant::now());
        for (hand, (held, name)) in [(lb, "LB"), (rb, "RB")].into_iter().enumerate() {
            match (self.shoulder_since[hand], held) {
                (None, true) => self.shoulder_since[hand] = Some(Instant::now()),
                (Some(since), false) => {
                    self.shoulder_since[hand] = None;
                    tracing::info!("vr input: {name} held {:.2} s", since.elapsed().as_secs_f32());
                }
                _ => {}
            }
        }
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
            put(lb, LEFT_SHOULDER);
            put(rb, RIGHT_SHOULDER);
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
        self.locate(room, time, pad.left_trigger);
        self.say(pad);
        self.buzz(session);
        Ok(())
    }

    /// Arm aiming: where the right hand points, for [`hand_turn`].
    fn locate(&mut self, room: &xr::Space, time: xr::Time, left_trigger: f32) {
        let Some((_, space)) = &self.aim else { return };
        let wanted = hand_aim() == HandAim::Always || left_trigger > 0.2;
        HAND_RESTING.store(!wanted, Ordering::Release);
        let hand = if wanted {
            space.locate(room, time).ok().filter(|at| {
                at.location_flags.contains(xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::ORIENTATION_TRACKED)
            })
        } else {
            None
        }
        .and_then(|at| {
            // Forward is the pose's -Z, as the head's is.
            let q = at.pose.orientation;
            let f = [-2.0 * (q.x * q.z + q.w * q.y), -2.0 * (q.y * q.z - q.w * q.x), -(1.0 - 2.0 * (q.x * q.x + q.y * q.y))];
            f.iter().all(|v| v.is_finite()).then(|| Hand { yaw: (-f[0]).atan2(-f[2]), pitch: f[1].clamp(-1.0, 1.0).asin(), at: Instant::now() })
        });
        if hand.is_some() != self.aim_tracked {
            self.aim_tracked = hand.is_some();
            tracing::info!(aiming = self.aim_tracked, "vr input: arm aim {}", if self.aim_tracked { "followed" } else { "not followed (not tracked, or the left trigger is up)" });
        }
        *HAND.lock().unwrap_or_else(|e| e.into_inner()) = hand;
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

    fn run(steps: &[(u64, [bool; 2])]) -> Vec<(bool, bool, bool)> {
        let start = Instant::now();
        let (mut state, mut shift) = ([Grip::default(); 2], false);
        steps.iter().map(|(ms, squeezed)| grips(&mut state, &mut shift, *squeezed, start + std::time::Duration::from_millis(*ms))).collect()
    }

    #[test]
    fn a_grip_alone_is_its_button_and_the_other_grip_does_not_cut_it() {
        let out = run(&[(0, [true, false]), (100, [true, false]), (160, [true, false]), (500, [true, true]), (700, [true, true]), (1000, [false, true]), (1010, [false, false])]);
        assert_eq!(out[0], (false, false, false));
        assert_eq!(out[1], (false, false, false));
        assert_eq!(out[2], (true, false, false));
        // The right grip comes later: LB stays, RB joins once it has been down 150 ms.
        assert_eq!(out[3], (true, false, false));
        assert_eq!(out[4], (true, true, false));
        assert_eq!(out[5], (false, true, false));
        assert_eq!(out[6], (false, false, false));
    }

    #[test]
    fn both_grips_together_shift_and_send_no_shoulder_until_both_are_up() {
        let out = run(&[(0, [true, false]), (60, [true, true]), (400, [true, true]), (500, [true, false]), (900, [true, false]), (1000, [false, false]), (1100, [true, false]), (1300, [true, false])]);
        assert_eq!(out[1], (false, false, true));
        assert_eq!(out[2], (false, false, true));
        assert_eq!(out[3], (false, false, true));
        assert_eq!(out[4], (false, false, true));
        assert_eq!(out[5], (false, false, false));
        assert_eq!(out[7], (true, false, false));
    }

    #[test]
    fn a_button_let_go_at_once_still_lasts_a_tap() {
        // Down 170 ms: its button from 160 (the first frame past 150), let go at 170.
        let out = run(&[(0, [false, true]), (160, [false, true]), (170, [false, false]), (270, [false, false]), (290, [false, false])]);
        assert_eq!(out[1], (false, true, false));
        assert_eq!(out[2], (false, true, false));
        assert_eq!(out[3], (false, true, false));
        assert_eq!(out[4], (false, false, false));
    }

    #[test]
    fn a_short_squeeze_is_a_tap() {
        let out = run(&[(0, [false, true]), (80, [false, false]), (150, [false, false]), (260, [false, false])]);
        assert_eq!(out[0], (false, false, false));
        assert_eq!(out[1], (false, true, false));
        assert_eq!(out[2], (false, true, false));
        assert_eq!(out[3], (false, false, false));
    }

    #[test]
    fn hand_steps_wrap_and_are_limited() {
        let at = Instant::now();
        let hand = |yaw: f32, pitch: f32| Hand { yaw, pitch, at };
        let step = hand_step(hand(3.1, 0.0), hand(-3.1, 0.05));
        assert!((step[0] - (std::f32::consts::TAU - 6.2)).abs() < 1e-4 && (step[1] - 0.05).abs() < 1e-6);
        assert_eq!(hand_step(hand(0.0, 0.0), hand(1.0, -1.0)), [0.25, -0.25]);
    }

    #[test]
    fn button_names() {
        assert_eq!(names(0), "-");
        assert_eq!(names(A | LEFT_SHOULDER), "A+LB");
    }
}
