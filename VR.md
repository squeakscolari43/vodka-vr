# VODKA VR (experimental)

This is a modified version of [VODKA](https://github.com/skuza-oss/vodka) by skuza, under the same licence (GPL v3, see `LICENSE`). Everything after upstream commit `8ae22b0` (v0.7.3) is the VR work. It is not affiliated with or endorsed by the VODKA project. No game files are included; supply your own copy as upstream describes.

It shows the game in a VR headset through OpenXR, with head-look, arm aiming, depth-made stereo and the headset's controllers. It has only been run on one setup: Windows 11, RTX 3090, Meta Quest over Virtual Desktop (VDXR), headset at 72 Hz. Expect rough edges.

## Status

Works in part: head-look independent of aim, arm aiming with the right controller, Quest Touch controllers as a gamepad, stereo from the depth buffer, FSR frame generation to the headset, wide first-person field of view. About 45 to 60 pictures a second at 2560x1440 with frame generation.

Known problems: uneven pacing (60 pictures into 72 Hz), the whole HUD moves with the crosshair correction, stereo edges around the weapon, pacing and the projection layer have never been run.

## Build

As upstream (Rust, `cargo build --release -p larp`). The VR code is in `crates/larp-gpu/src/vr.rs`, `crates/larp-gpu/src/vr_input.rs`, `apps/larp/src/first_person_fov.rs` and `crates/larp-gpu/src/dlssfg.rs`.

## Switches (environment variables)

| Variable | Values | What it does |
|---|---|---|
| `LARP_VR` | `1` | Show the game in the headset (OpenXR) |
| `LARP_VR_HEADLOOK` | `free`, `aim` | `free`: the head turns the view, not the aim. `aim`: the head turns the aim |
| `LARP_VR_CONTROLLERS` | `1` | Headset controllers as a gamepad |
| `LARP_VR_HAND_AIM` | `1`, `lt` | Right controller aims the gun; `lt` only while the left trigger is held |
| `LARP_VR_HAND_PITCH_PULL` | `0` | Turn off the correction that keeps the gun's height on the arm |
| `LARP_VR_STEREO` | `1` | Two eye pictures made from depth |
| `LARP_VR_STEREO_LAYER` | `screen`, `projection` | How the eyes are shown (`projection` untested) |
| `LARP_VR_HUD_FOLLOWS_AIM` | `0` | Turn off the crosshair shift |
| `LARP_VR_PACE` | `1` | Pace pictures to headset refreshes (untested) |
| `LARP_FRAME_GENERATION` | `2x` | FSR frame generation |
| `LARP_FIRST_PERSON_FOV` | `70` to `150` | Field of view across at 16:9 |
| `LARP_FRAME_RATE` | `20` to `120` | Frame cap |
| `LARP_RESOLUTION` | e.g. `2560x1440` | Output size (the crosshair shift needs something other than 3840x2160) |

Controls: triggers are LT/RT, grips are LB/RB, left menu is Start, both grips with menu is View, both grips with the left stick is the d-pad. Weapon wheel: hold the left grip and push the right stick.

Branches: `vr` is the combined version; `vr-fg`, `vr-stereo`, `vr-controllers` and `vr-perf` are the parts.
