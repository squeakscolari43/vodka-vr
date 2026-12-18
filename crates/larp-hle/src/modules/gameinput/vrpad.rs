//! The headset's hand controllers as a host pad (our fork, not upstream
//! VODKA): `LARP_VR_CONTROLLERS=1` with `LARP_VR=1`. `larp_gpu::vr_input`
//! reads them through OpenXR and publishes one virtual gamepad; here it
//! sits in the last host pad slot, so it is joined into the title's pad
//! like any other ([`super::merged`]) and the title's rumble reaches the
//! controllers. With the variable unset the host's source is handed back
//! untouched.

use super::{KeyState, PADS, PadState, Rumbler, Source};

/// The host slot the controllers take: the last, the least likely to hold a real pad.
const SLOT: usize = PADS - 1;
/// The connection ID of the virtual pad (SDL's and XInput's are small numbers).
const ID: u32 = 0x5652_0001;

struct WithVr {
    host: Box<dyn Source>,
}

fn convert(pad: larp_gpu::vr_input::Pad) -> PadState {
    // The buttons' bits are the same on both sides (asserted below).
    PadState {
        buttons: pad.buttons,
        left_trigger: pad.left_trigger,
        right_trigger: pad.right_trigger,
        left_x: pad.left_x,
        left_y: pad.left_y,
        right_x: pad.right_x,
        right_y: pad.right_y,
    }
}

const _: () = {
    use larp_gpu::vr_input as vr;
    assert!(vr::MENU == super::MENU && vr::VIEW == super::VIEW);
    assert!(vr::A == super::A && vr::B == super::B && vr::X == super::X && vr::Y == super::Y);
    assert!(vr::UP == super::UP && vr::DOWN == super::DOWN && vr::LEFT == super::LEFT && vr::RIGHT == super::RIGHT);
    assert!(vr::LEFT_SHOULDER == super::LEFT_SHOULDER && vr::RIGHT_SHOULDER == super::RIGHT_SHOULDER);
    assert!(vr::LEFT_STICK == super::LEFT_STICK && vr::RIGHT_STICK == super::RIGHT_STICK);
};

impl Source for WithVr {
    fn pad(&mut self, slot: usize) -> Option<(PadState, u32)> {
        let host = self.host.pad(slot);
        if slot != SLOT {
            return host;
        }
        match (host, larp_gpu::vr_input::pad().map(convert)) {
            // A real pad sits in the slot too: the two as one.
            (Some((pad, id)), Some(vr)) => Some((super::merged(&[Some(pad), Some(vr)]), id)),
            (None, Some(vr)) => Some((vr, ID)),
            (host, None) => host,
        }
    }
    fn pad_is_playstation(&self, slot: usize) -> bool {
        self.host.pad_is_playstation(slot)
    }
    fn apply_script(&mut self, slot_zero: &mut Option<PadState>) -> bool {
        self.host.apply_script(slot_zero)
    }
    fn keys(&mut self) -> Vec<KeyState> {
        self.host.keys()
    }
    fn rumbler(&self) -> Rumbler {
        let mut host = self.host.rumbler();
        Box::new(move |slot, request| {
            if slot == SLOT {
                let (low, high) = request.speeds();
                larp_gpu::vr_input::rumble(low, high);
            }
            host(slot, request);
        })
    }
}

/// The host's source with the headset's controllers in its last slot, when asked for.
pub(super) fn wrap(host: Box<dyn Source>) -> Box<dyn Source> {
    if !larp_gpu::vr_input::enabled() {
        return host;
    }
    tracing::info!(slot = SLOT, "host pads: the headset's controllers join as a pad (LARP_VR_CONTROLLERS)");
    Box::new(WithVr { host })
}
