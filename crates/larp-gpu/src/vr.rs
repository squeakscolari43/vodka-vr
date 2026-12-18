//! VR stage 1, "cinema" (our fork, not upstream VODKA): the finished
//! picture, HUD and menus included, shown on a big flat screen in a headset
//! through OpenXR (Virtual Desktop's VDXR, SteamVR, Meta's runtime...).
//!
//! Off unless `LARP_VR=1`. The window and its swap chain carry on as
//! always; each present also copies its back buffer into an OpenXR
//! swapchain that a quad layer shows in front of the player. A thread of
//! ours runs the OpenXR frame loop at the headset's own rate and keeps
//! showing the last picture the title made, so the screen stays steady when
//! the title makes fewer frames than the headset shows.
//!
//! Options (environment):
//! - `LARP_VR=1` turns it on.
//! - `LARP_VR_DISTANCE` metres from the head to the screen (default 3.0).
//! - `LARP_VR_WIDTH` the screen's width in metres (default 4.0); the height
//!   follows the picture's shape.
//! - `LARP_VR_HEIGHT` metres the screen's centre sits above (+) or below (-)
//!   the eyes (default 0.0).
//!
//! The picture reaches the headset on the presentation paths that come
//! through the layer's own copies: [`crate::host::Host::present`]'s, and with
//! frame generation, FSR's (`crate::dlssfg`, `Presenting::show`), which shows
//! every picture, the generated ones included, and copies each to the
//! headset too. With VR on, FSR is the generator whatever is asked (DLSS and
//! XeSS generate inside their own swap chains, which the headset copy cannot
//! reach): `LARP_FRAME_GENERATION=2x` gives the headset about twice the
//! title's frames.
//!
//! Head-look (stage 2): with `LARP_VR_HEADLOOK=1` the head's turns go into
//! the title's look (`larp_hle::mouselook` asks [`head_turn`] at each run of
//! it), and each picture sits where the head pointed when the title made it,
//! as wide as the title's field of view. Between the title's frames the
//! picture stays put in the room, so looking around is at the headset's
//! rate. F11 switches it off and on; off, or while the title holds the
//! camera (cutscenes, menus), the picture is the flat screen again, in front
//! of where the head points then.
//! - `LARP_VR_HEADLOOK=1` head-look on at the start (F11 toggles either way).
//! - `LARP_VR_WORLD_DISTANCE` metres to the picture with head-look (default 10).
//! - `LARP_VR_FOV_SCALE` the picture's size against the title's field of view (default 1.0).
//! - `LARP_VR_LAG_TICKS` runs of the look between a head sample and its picture
//!   (0 to 4; default measured while the head turns, 1 until then).
//!
//! Needs `openxr_loader.dll` (Khronos' OpenXR loader) beside `vodka.exe`.
//!
//! Stereo (`LARP_VR_STEREO=1`, branch `vr-stereo`): each eye is made from
//! the HUD-less scene and the depth the upscaler gets (`crate::dlssfg`),
//! every pixel moved sideways by its parallax with the title's own camera
//! (depth-image-based rendering; the scene is not drawn twice). The HUD
//! planes go on each eye unshifted. Both eyes share one swapchain twice as
//! wide. Shown as a 3D cinema screen (`LARP_VR_STEREO_LAYER=screen`, the
//! default: two quads, one per eye) or as a projection layer at the game's
//! field of view (`projection`, only with head-look: the picture's own
//! orientation, each eye half an eye distance to its side). With head-look
//! and quads, what is `LARP_VR_WORLD_DISTANCE` away in the game sits on the
//! quad, which makes the depth true to scale. See `DESIGN-stereo-v1.md`.
//! - `LARP_VR_IPD` eye distance in metres (default: the headset's, else 0.064).
//! - `LARP_VR_STEREO_SCALE` game units per metre (default 1.0).
//! - `LARP_VR_STEREO_CONVERGENCE` screen mode: the game distance (metres)
//!   that sits on the screen (default 4.0).
//! - `LARP_VR_STEREO_MAX` the most parallax, a share of the width (default 0.04).
//! - `LARP_VR_STEREO_NEAR` the least distance in metres anything is shown at (default 0.6).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use std::sync::{Arc, Mutex, OnceLock};

use openxr as xr;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

fn env_on(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

fn env_f32(name: &str, default: f32) -> f32 {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(default)
}

/// Whether the headset screen is asked for (`LARP_VR=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("LARP_VR"))
}

/// Whether each eye gets its own picture (`LARP_VR=1` and `LARP_VR_STEREO=1`).
pub(crate) fn stereo() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = enabled() && env_on("LARP_VR_STEREO");
        if on {
            tracing::info!(layer = ?layer(), "vr: stereo on");
        }
        on
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    /// Two quads at the screen's place, one per eye: a 3D cinema.
    Screen,
    /// A projection layer at the game's field of view and the head's pose.
    Projection,
}

fn layer() -> Layer {
    static LAYER: OnceLock<Layer> = OnceLock::new();
    *LAYER.get_or_init(|| match std::env::var("LARP_VR_STEREO_LAYER").map(|v| v.trim().to_ascii_lowercase()) {
        Ok(v) if v == "projection" || v == "proj" => Layer::Projection,
        _ => Layer::Screen,
    })
}

/// Said once when frame generation presents and the headset gets nothing.
pub(crate) fn note_frame_generation() {
    // FSR's presents copy to the headset themselves.
    if !enabled() || crate::dlssfg::running() == Some(crate::dlssfg::Generator::Fsr) {
        return;
    }
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!("vr: a generator other than FSR presents on its own, the headset screen gets no pictures");
    }
}

const SHADER: &str = r#"
Texture2D<float4> picture : register(t0);
cbuffer Params : register(b0) {
    float paper_white_nits;
    uint mode;
    int origin_x;
};
float4 corner(uint i : SV_VertexID) : SV_Position {
    float2 uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    return float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}
float3 srgb_to_linear(float3 c) {
    c = saturate(c);
    return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4);
}
float3 pq_to_nits(float3 e) {
    float3 p = pow(saturate(e), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = 18.8515625 - 18.6875 * p;
    return 10000.0 * pow(num / den, 1.0 / 0.1593017578125);
}
float4 texel(float4 at : SV_Position) : SV_Target {
    float4 col = picture.Load(int3(int2(at.xy) - int2(origin_x, 0), 0));
    float3 lin;
    if (mode == 1u) {
        // HDR10: PQ, BT.2020 primaries; paper white maps to 1.0.
        float3 l2020 = pq_to_nits(col.rgb) / paper_white_nits;
        lin = float3(
             1.6604910 * l2020.r - 0.5876411 * l2020.g - 0.0728499 * l2020.b,
            -0.1245505 * l2020.r + 1.1328999 * l2020.g - 0.0083494 * l2020.b,
            -0.0181508 * l2020.r - 0.1005789 * l2020.g + 1.1187297 * l2020.b);
    } else if (mode == 2u) {
        // scRGB: linear BT.709, 1.0 = 80 nits.
        lin = col.rgb * (80.0 / paper_white_nits);
    } else {
        // SDR: sRGB-encoded.
        lin = srgb_to_linear(col.rgb);
    }
    // The target is an sRGB format: the output merger encodes.
    return float4(saturate(lin), 1.0);
}
"#;

/// The headset's screen: its OpenXR swapchain and what the present path
/// draws into it.
struct Screen {
    chain: Chain,
    /// Which screen this is: an image taken of one is not given back to another ([`Taken`]).
    id: u64,
    /// Shared with each [`Taken`] of this screen until its list has gone to the
    /// queue (or will not): a retired screen waits for them all ([`reap`]).
    out: Arc<()>,
    images: Vec<ID3D12Resource>,
    /// One eye's size; the swapchain is `eyes` times as wide.
    width: u32,
    height: u32,
    eyes: u32,
    /// The back buffer's format (`mirror` has it).
    source: DXGI_FORMAT,
    /// A copy of the back buffer that shaders can read.
    mirror: ID3D12Resource,
    /// Render target views of `images`, one each.
    rtvs: ID3D12DescriptorHeap,
    rtv_step: u32,
    /// One shader-visible view of `mirror`.
    srv: ID3D12DescriptorHeap,
    pipeline: ID3D12PipelineState,
    /// Paced ([`pace`]): images drawn into and not yet released, oldest
    /// first (the order the runtime releases them in), each with where its
    /// picture sits; `None` for one whose drawing never ran. The headset's
    /// loop releases one each refresh.
    waiting: VecDeque<Option<Place>>,
}

/// The most images that wait for the headset's loop: a picture that comes
/// while this many wait is not shown. One: OpenXR lets one image of a
/// swapchain be waited for and not yet released (the `openxr` crate asserts
/// it, VDXR answers XR_ERROR_CALL_ORDER_INVALID).
const WAITING_MOST: usize = 1;

/// `LARP_VR_PACE=1`: pictures go to the headset one a refresh, in step with
/// its own frames. Off unless asked (not yet tried in the headset): each
/// picture goes as soon as it is made, and the runtime shows the newest at
/// each refresh. Either way the log says how many refreshes pictures stayed.
fn pace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("LARP_VR_PACE"))
}

/// Pictures that were not shown: made while [`WAITING_MOST`] waited.
static SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Why pictures were skipped (each also counts in `SKIPPED`): the screen was held too long by
/// the headset's loop, the compositor did not let go of an image in time, a paced picture
/// still waited.
static SKIPPED_LOCK: AtomicU64 = AtomicU64::new(0);
static SKIPPED_IMAGE: AtomicU64 = AtomicU64::new(0);
static SKIPPED_QUEUE: AtomicU64 = AtomicU64::new(0);
/// The longest waits since the last pacing line, in microseconds: a present's for the screen
/// and for an image, the loop's for the screen, and the loop's end of frame.
static LONGEST_PRESENT_LOCK: AtomicU64 = AtomicU64::new(0);
static LONGEST_IMAGE_WAIT: AtomicU64 = AtomicU64::new(0);
static LONGEST_LOOP_LOCK: AtomicU64 = AtomicU64::new(0);
static LONGEST_END: AtomicU64 = AtomicU64::new(0);

fn skipped(why: &AtomicU64) {
    why.fetch_add(1, Ordering::Relaxed);
    SKIPPED.fetch_add(1, Ordering::Relaxed);
}

fn longest(of: &AtomicU64, since: Instant) {
    of.fetch_max(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// How long a present waits for the screen while the headset's loop holds it (it holds it
/// for its end of frame, a few milliseconds under load): longer, the picture is not shown.
const SCREEN_WAIT: std::time::Duration = std::time::Duration::from_millis(20);

/// The screen for a present: waited for, but not without end.
fn screen_for_present(vr: &Vr) -> Option<std::sync::MutexGuard<'_, Option<Screen>>> {
    let from = Instant::now();
    let guard = loop {
        match vr.screen.try_lock() {
            Ok(guard) => break Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => break Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let waited = from.elapsed();
                if waited >= SCREEN_WAIT {
                    break None;
                }
                // (Yielding first: the loop mostly lets go within the millisecond.)
                if waited.as_micros() < 500 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(250));
                }
            }
        }
    };
    longest(&LONGEST_PRESENT_LOCK, from);
    guard
}

impl Screen {
    /// Gives back the image waited for last, which nothing was drawn into.
    /// It is the one the runtime shows from here on, whatever it holds: the
    /// loop shows no layer until a drawn one follows (`vr.shown`).
    fn give_back(&mut self, vr: &Vr) {
        if pace() {
            // Images are released oldest first: this one goes in its turn, unshown.
            self.waiting.push_back(None);
        } else {
            self.chain.release();
            vr.shown.store(false, Ordering::Release);
        }
    }
}

/// The headset's swapchain and which of its images are out. The `openxr`
/// crate's own acquire, wait and release are not used: its `wait_image`
/// answers a timeout (XR_TIMEOUT_EXPIRED, a success code) as if the image
/// were ready, and a failed release leaves it asserting at the next wait.
struct Chain {
    /// (Shared with a present that waits for an image off the screen's lock: not destroyed under it.)
    swapchain: Arc<xr::Swapchain<xr::D3D12>>,
    /// A present waits for the image acquired, off the screen's lock: no other takes one meanwhile.
    waiting: bool,
    /// An image acquired and not yet waited for with success: its index.
    /// It is waited for again before another is acquired (the runtime
    /// waits for and releases images oldest first).
    acquired: Option<u32>,
    /// An image waited for and not yet released: the one drawn into.
    held: bool,
    /// A call failed: nothing more is asked of this swapchain, and the
    /// screen is retired ([`retire`]).
    broken: bool,
}

/// What [`Chain::take`] found.
enum Got {
    /// The image to draw into, waited for.
    Image(usize),
    /// None now (the compositor still reads the image, or all are out): this picture is not shown.
    NotReady,
    /// The swapchain failed.
    Broken,
}

/// How long a present waits for the compositor to let go of an image. The wait is off the
/// screen's lock, so the headset's loop runs on meanwhile; about a refresh is enough for the
/// compositor to move on to a newer image.
const IMAGE_WAIT_NS: i64 = 15_000_000;

impl Chain {
    fn new(swapchain: xr::Swapchain<xr::D3D12>) -> Chain {
        Chain { swapchain: Arc::new(swapchain), waiting: false, acquired: None, held: false, broken: false }
    }

    /// Acquires the next image (unless one acquired before still waits), to be waited for
    /// with [`wait_image`] off the screen's lock and then told to [`Chain::waited`].
    fn begin(&mut self) -> Result<Arc<xr::Swapchain<xr::D3D12>>, Got> {
        if self.broken {
            return Err(Got::Broken);
        }
        if self.held || self.waiting {
            // One image waited for and not released at a time.
            return Err(Got::NotReady);
        }
        if self.acquired.is_none() {
            let mut index = 0u32;
            // SAFETY: a live swapchain; the runtime writes the index.
            let got = unsafe { (self.swapchain.instance().fp().acquire_swapchain_image)(self.swapchain.as_raw(), std::ptr::null(), &mut index) };
            // (None is out here, so even XR_ERROR_CALL_ORDER_INVALID is a failure.)
            if got.into_raw() < 0 {
                tracing::warn!(result = ?got, "vr: no swapchain image acquired");
                self.broken = true;
                return Err(Got::Broken);
            }
            self.acquired = Some(index);
        }
        self.waiting = true;
        Ok(self.swapchain.clone())
    }

    /// The answer of [`wait_image`] for the image acquired in [`Chain::begin`].
    fn waited(&mut self, waited: xr::sys::Result) -> Got {
        self.waiting = false;
        if self.broken {
            return Got::Broken;
        }
        if waited == xr::sys::Result::TIMEOUT_EXPIRED {
            // Still the compositor's: the same image is waited for again at the next picture.
            return Got::NotReady;
        }
        if waited.into_raw() < 0 {
            tracing::warn!(result = ?waited, "vr: swapchain image not waited for");
            self.broken = true;
            return Got::Broken;
        }
        self.held = true;
        Got::Image(self.acquired.take().unwrap_or(0) as usize)
    }

    /// Releases the image waited for. False if there was none or the
    /// runtime refused: the swapchain is broken then.
    fn release(&mut self) -> bool {
        if self.broken || !self.held {
            return false;
        }
        self.held = false;
        // SAFETY: a live swapchain with an image waited for.
        let released = unsafe { (self.swapchain.instance().fp().release_swapchain_image)(self.swapchain.as_raw(), std::ptr::null()) };
        if released.into_raw() < 0 {
            tracing::warn!(result = ?released, "vr: swapchain image not released; the headset screen is made again");
            self.broken = true;
            return false;
        }
        true
    }
}

/// Waits for the image last acquired of `swapchain` (the raw call: a timeout is not a success).
fn wait_image(swapchain: &xr::Swapchain<xr::D3D12>) -> xr::sys::Result {
    let info = xr::sys::SwapchainImageWaitInfo {
        ty: xr::sys::SwapchainImageWaitInfo::TYPE,
        next: std::ptr::null_mut(),
        timeout: xr::Duration::from_nanos(IMAGE_WAIT_NS),
    };
    let from = Instant::now();
    // SAFETY: a live swapchain (shared) with an image acquired and not waited for.
    let waited = unsafe { (swapchain.instance().fp().wait_swapchain_image)(swapchain.as_raw(), &info) };
    longest(&LONGEST_IMAGE_WAIT, from);
    waited
}

/// A screen no longer used, kept until no list can still use it (lists
/// draw into its images and read its mirror, views and pipeline): until
/// every [`Taken`] of it is done, which is when its list has gone to the
/// queue, and then until the graphics queue has passed a fence signalled
/// after that. Never by time alone.
struct Retired {
    screen: Screen,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The fence's value signalled behind the screen's last list; `None` until no [`Taken`] is out.
    value: Option<u64>,
}

// SAFETY: as `Screen`.
unsafe impl Send for Retired {}

static RETIRED: Mutex<Vec<Retired>> = Mutex::new(Vec::new());
static RETIRE_VALUE: AtomicU64 = AtomicU64::new(0);

/// Takes `screen` out of use: destroyed by [`reap`] once nothing uses it.
fn retire(vr: &Vr, screen: Screen) {
    vr.shown.store(false, Ordering::Release);
    let Some(fence) = vr.fence.clone() else {
        // No fence to know by when the queue is done with it: it is kept for the run.
        std::mem::forget(screen);
        return;
    };
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push(Retired { screen, queue: vr.queue.clone(), fence, value: None });
}

/// Destroys the retired screens nothing uses any more.
fn reap() {
    let done: Vec<Retired> = {
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        if retired.is_empty() {
            return;
        }
        for r in retired.iter_mut() {
            // Its last list is on the queue (no `Taken` holds a share): the fence goes behind it.
            if r.value.is_none() && Arc::strong_count(&r.screen.out) == 1 {
                let value = RETIRE_VALUE.fetch_add(1, Ordering::Relaxed) + 1;
                // SAFETY: the layer's graphics queue and a fence of ours.
                if unsafe { r.queue.Signal(&r.fence, value) }.is_ok() {
                    r.value = Some(value);
                }
            }
        }
        // (A removed device completes every fence.)
        // SAFETY: a fence of ours.
        let (done, kept) = std::mem::take(&mut *retired)
            .into_iter()
            .partition(|r| r.value.is_some_and(|value| unsafe { r.fence.GetCompletedValue() } >= value));
        *retired = kept;
        done
    };
    // Destroyed outside the lock: the runtime's swapchain goes here.
    drop(done);
}

// SAFETY: D3D12 objects are free-threaded; the swapchain is used under the mutex only.
unsafe impl Send for Screen {}

struct Vr {
    session: xr::Session<xr::D3D12>,
    /// The swapchain's format (an sRGB one).
    format: DXGI_FORMAT,
    root: ID3D12RootSignature,
    space: xr::Space,
    /// The eyes' distance as the runtime last located them (stereo only).
    ipd: AtomicU32,
    screen: Mutex<Option<Screen>>,
    /// An image of the current screen has been released: the loop may show it.
    shown: AtomicBool,
    /// The session runs (between READY and STOPPING).
    running: AtomicBool,
    /// The loop has ended (instance lost, session exited): no more mirroring.
    ended: AtomicBool,
    /// Pictures handed over, for the log.
    pictures: AtomicU64,
    /// Where the picture last handed over sits (set under `screen`'s lock).
    place: Mutex<Place>,
    /// The runtime wants pictures (`should_render` of the loop's last frame): while it does not
    /// (the headset is off the head, the session only SYNCHRONIZED), presents make none.
    rendering: AtomicBool,
    /// The graphics queue the session was made with, and a fence of ours on it ([`retire`]).
    queue: ID3D12CommandQueue,
    fence: Option<ID3D12Fence>,
}

// SAFETY: as above; the session is thread-safe by the openxr crate's design.
unsafe impl Send for Vr {}
// SAFETY: as above.
unsafe impl Sync for Vr {}

enum State {
    Untried,
    Failed(std::time::Instant),
    Ready(Arc<Vr>),
}

static STATE: Mutex<State> = Mutex::new(State::Untried);

/// How evenly the pictures reach the eyes, for the log: counted by the
/// headset's loop, one call a refresh.
#[derive(Default)]
struct Pacing {
    /// Pictures handed over as of the last refresh (unpaced).
    handed: u64,
    /// Refreshes the picture now shown has stayed.
    held: u32,
    /// Pictures that stayed 1, 2, 3 and 4 or more refreshes.
    stayed: [u32; 4],
    /// Pictures the eyes never saw: another came in the same refresh (unpaced).
    passed: u64,
    refreshes: u32,
    skipped: u64,
    /// The skips by reason as of the last line (screen held, image not ready, paced one waiting).
    reasons: [u64; 3],
    since: Option<Instant>,
    /// The refreshes a picture stays at least before the next takes its
    /// place (paced), less one: 0 until the rates are known.
    least: u32,
    /// Pictures made (shown or not) and refreshes run in the second being counted, and since when.
    made: u64,
    ticks: u32,
    second: Option<Instant>,
}

impl Pacing {
    /// The picture now shown has stayed its refreshes: the next may take its place.
    fn due(&self) -> bool {
        self.held == 0 || self.held > self.least
    }

    /// A refresh of the headset's, for which `fresh` new pictures came;
    /// `handed`: the pictures made so far that were not skipped.
    fn refresh(&mut self, fresh: u64, handed: u64, period_ns: i64) {
        // How many refreshes a picture should stay: the whole refreshes to
        // a picture where the two rates nearly divide (120 Hz and 60
        // pictures: 2, each picture two refreshes, none for one or three);
        // else as they come (90 and 60: 1, which gives 1, 2, 1, 2).
        let made = handed + SKIPPED.load(Ordering::Relaxed);
        self.ticks += 1;
        match self.second {
            Some(at) if at.elapsed().as_millis() >= 1000 => {
                let pictures = made.saturating_sub(self.made);
                if pictures > 0 {
                    let each = f64::from(self.ticks) / pictures as f64;
                    self.least = ((each + 0.15).floor() as u32).clamp(1, 4) - 1;
                }
                (self.made, self.ticks, self.second) = (made, 0, Some(Instant::now()));
            }
            Some(_) => {}
            None => (self.made, self.ticks, self.second) = (made, 0, Some(Instant::now())),
        }
        if self.held == 0 && fresh == 0 {
            // No picture yet.
            return;
        }
        self.refreshes += 1;
        if fresh == 0 {
            self.held += 1;
        } else {
            if self.held > 0 {
                self.stayed[(self.held as usize).min(4) - 1] += 1;
            }
            self.passed += fresh - 1;
            self.held = 1;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        let secs = since.elapsed().as_secs_f64();
        if secs < 5.0 {
            return;
        }
        let skipped = SKIPPED.load(Ordering::Relaxed);
        let shown: u32 = self.stayed.iter().sum();
        if shown > 0 {
            let hz = if period_ns > 0 { 1e9 / period_ns as f64 } else { 0.0 };
            tracing::info!(
                "vr: pacing {}: headset {hz:.0} Hz ({:.1} refreshes a second run), {:.1} pictures a second shown; stayed 1/2/3/4+ refreshes: {}/{}/{}/{}; never shown: {}; each stays at least {}",
                if pace() { "on" } else { "off" },
                f64::from(self.refreshes) / secs,
                f64::from(shown) / secs,
                self.stayed[0],
                self.stayed[1],
                self.stayed[2],
                self.stayed[3],
                self.passed + skipped.saturating_sub(self.skipped),
                self.least + 1,
            );
        }
        // Why, and what held things up (said apart: the line above is read by its shape).
        let reasons = [&SKIPPED_LOCK, &SKIPPED_IMAGE, &SKIPPED_QUEUE].map(|why| why.load(Ordering::Relaxed));
        let ms = |of: &AtomicU64| of.swap(0, Ordering::Relaxed) as f64 / 1000.0;
        tracing::info!(
            "vr: never shown by reason: screen held {}, image not ready {}, paced one waiting {}, another came the same refresh {}; longest ms: present for the screen {:.1}, present for an image {:.1}, loop for the screen {:.1}, loop's end of frame {:.1}",
            reasons[0].saturating_sub(self.reasons[0]),
            reasons[1].saturating_sub(self.reasons[1]),
            reasons[2].saturating_sub(self.reasons[2]),
            self.passed,
            ms(&LONGEST_PRESENT_LOCK),
            ms(&LONGEST_IMAGE_WAIT),
            ms(&LONGEST_LOOP_LOCK),
            ms(&LONGEST_END),
        );
        self.reasons = reasons;
        self.stayed = [0; 4];
        self.passed = 0;
        self.refreshes = 0;
        self.skipped = skipped;
        self.since = Some(Instant::now());
    }
}

/// The headset session, made on first use (and tried again every 10 s if
/// the headset was not there).
fn vr(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Option<Arc<Vr>> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*state {
        State::Ready(vr) if !vr.ended.load(Ordering::Acquire) => return Some(vr.clone()),
        State::Ready(_) => {
            *state = State::Failed(std::time::Instant::now());
            return None;
        }
        State::Failed(at) if at.elapsed() < std::time::Duration::from_secs(10) => return None,
        _ => {}
    }
    match start(device, queue) {
        Ok(vr) => {
            *state = State::Ready(vr.clone());
            Some(vr)
        }
        Err(e) => {
            tracing::warn!(error = %e, "vr: no headset session (tried again in 10 s)");
            *state = State::Failed(std::time::Instant::now());
            None
        }
    }
}

fn start(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> anyhow::Result<Arc<Vr>> {
    // SAFETY: the Khronos loader, from beside vodka.exe or the search path.
    let entry = unsafe { xr::Entry::load(&()) }
        .map_err(|e| anyhow::anyhow!("openxr_loader.dll not loaded: {e}"))?;
    let available = entry.enumerate_extensions()?;
    if !available.khr_d3d12_enable {
        anyhow::bail!("the OpenXR runtime has no D3D12 support (XR_KHR_D3D12_enable)");
    }
    let mut wanted = xr::ExtensionSet::default();
    wanted.khr_d3d12_enable = true;
    let instance = entry.create_instance(
        &xr::ApplicationInfo {
            application_name: "VODKA VR",
            application_version: 1,
            engine_name: "VODKA",
            engine_version: 1,
            api_version: xr::Version::new(1, 0, 0),
        },
        &wanted,
        &[],
        &(),
    )?;
    let props = instance.properties()?;
    tracing::info!(runtime = %props.runtime_name, version = %props.runtime_version, "vr: OpenXR runtime");
    let system = instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
    // Required before the session; also says which card the runtime wants.
    let wants = instance.graphics_requirements::<xr::D3D12>(system)?;
    // SAFETY: a live device.
    let ours = unsafe { device.GetAdapterLuid() };
    if (wants.adapter_luid.LowPart, wants.adapter_luid.HighPart) != (ours.LowPart, ours.HighPart) {
        tracing::warn!("vr: the runtime asks for another graphics card than the one VODKA draws on");
    }
    // SAFETY: the layer's device and graphics queue outlive the process's use of the session.
    let (session, waiter, stream) = unsafe {
        instance.create_session::<xr::D3D12>(
            system,
            &xr::d3d::SessionCreateInfoD3D12 { device: device.as_raw() as _, queue: queue.as_raw() as _ },
        )?
    };
    let formats = session.enumerate_swapchain_formats()?;
    let format = [DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB]
        .into_iter()
        .find(|f| formats.contains(&(f.0 as u32)))
        .ok_or_else(|| anyhow::anyhow!("the runtime offers no 8-bit sRGB swapchain format ({formats:?})"))?;
    let space = session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;
    let head = session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;
    let root = root_signature(device)?;
    let vr = Arc::new(Vr {
        session,
        format,
        root,
        space,
        ipd: AtomicU32::new(0),
        screen: Mutex::new(None),
        shown: AtomicBool::new(false),
        running: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        pictures: AtomicU64::new(0),
        place: Mutex::new(Place::Screen { yaw: 0.0 }),
        rendering: AtomicBool::new(false),
        queue: queue.clone(),
        // SAFETY: plain object creation.
        fence: unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok(),
    });
    new_session();
    let looped = vr.clone();
    std::thread::Builder::new().name("vr frames".into()).spawn(move || {
        if let Err(e) = frames(&looped, instance, waiter, stream, head) {
            tracing::warn!(error = %e, "vr: the headset's frame loop ended");
        }
        looped.ended.store(true, Ordering::Release);
        looped.running.store(false, Ordering::Release);
        looped.rendering.store(false, Ordering::Release);
        // Its screen goes once the lists that draw into it have run, not with the session's last holder.
        if let Some(screen) = looped.screen.lock().unwrap_or_else(|e| e.into_inner()).take() {
            retire(&looped, screen);
        }
    })?;
    tracing::info!(format = format.0, "vr: headset session made; the screen shows once the runtime starts it");
    Ok(vr)
}

/// A new headset session: what was gathered for the last one's pictures
/// (the look's ticks and cameras, eye pictures not yet shown) is not of it.
fn new_session() {
    *HEAD.lock().unwrap_or_else(|e| e.into_inner()) = None;
    FRESH.store(false, Ordering::Release);
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    look.last = None;
    look.ticks.clear();
    look.pitches.clear();
    look.cam = None;
    look.pending.clear();
    look.submitted = None;
    look.placed = None;
    look.before = None;
    look.driving = false;
    look.said = None;
}

/// The headset's frame loop: events, then a frame at the headset's rate
/// with the screen in it.
fn frames(
    vr: &Vr,
    instance: xr::Instance,
    mut waiter: xr::FrameWaiter,
    mut stream: xr::FrameStream<xr::D3D12>,
    head: xr::Space,
) -> anyhow::Result<()> {
    let space = &vr.space;
    let world_distance = world_distance();
    let fov_scale = env_f32("LARP_VR_FOV_SCALE", 1.0).clamp(0.2, 3.0);
    let mut key_was = false;
    let distance = env_f32("LARP_VR_DISTANCE", 3.0).max(0.3);
    let width_m = env_f32("LARP_VR_WIDTH", 4.0).max(0.1);
    let lift = env_f32("LARP_VR_HEIGHT", 0.0);
    // The hand controllers as a gamepad (`vr_input.rs`; off unless LARP_VR_CONTROLLERS=1).
    let mut input = crate::vr_input::Input::new(&instance, &vr.session);
    let mut events = xr::EventDataBuffer::new();
    let mut pacing = Pacing::default();
    loop {
        while let Some(event) = instance.poll_event(&mut events)? {
            match event {
                xr::Event::SessionStateChanged(e) => {
                    let state = e.state();
                    tracing::info!(state = ?state, "vr: session state");
                    if let Some(input) = input.as_mut() {
                        input.state(state);
                    }
                    match state {
                        xr::SessionState::READY => {
                            vr.session.begin(xr::ViewConfigurationType::PRIMARY_STEREO)?;
                            vr.running.store(true, Ordering::Release);
                        }
                        xr::SessionState::STOPPING => {
                            vr.running.store(false, Ordering::Release);
                            vr.rendering.store(false, Ordering::Release);
                            vr.session.end()?;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => return Ok(()),
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => return Ok(()),
                _ => {}
            }
        }
        if !vr.running.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        let frame = waiter.wait()?;
        stream.begin()?;
        vr.rendering.store(frame.should_render, Ordering::Release);
        reap();
        if let Some(input) = input.as_mut() {
            input.sync(&instance, &vr.session, &vr.space, frame.predicted_display_time);
        }
        // The eyes' distance, for stereo.
        if stereo() {
            match vr.session.locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, frame.predicted_display_time, space) {
                Ok((flags, views)) if views.len() >= 2 && flags.contains(xr::ViewStateFlags::POSITION_VALID) => {
                    let (a, b) = (views[0].pose.position, views[1].pose.position);
                    let ipd = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt();
                    if ipd.is_finite() && (0.04..0.09).contains(&ipd) {
                        vr.ipd.store(ipd.to_bits(), Ordering::Relaxed);
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(error = %e, "vr: eyes not located"),
            }
        }
        // The head, for the title's look and for where the picture sits.
        let mut eye = [0.0f32; 3];
        if let Ok(at) = head.locate(space, frame.predicted_display_time)
            && at.location_flags.contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
        {
            let q = at.pose.orientation;
            let f = [-2.0 * (q.x * q.z + q.w * q.y), -2.0 * (q.y * q.z - q.w * q.x), -(1.0 - 2.0 * (q.x * q.x + q.y * q.y))];
            if at.location_flags.contains(xr::SpaceLocationFlags::POSITION_VALID) {
                eye = [at.pose.position.x, at.pose.position.y, at.pose.position.z];
            }
            *HEAD.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Head { yaw: (-f[0]).atan2(-f[2]), pitch: f[1].clamp(-1.0, 1.0).asin(), at: Instant::now() });
        }
        // F11 switches head-look.
        // SAFETY: a key's state, of any thread.
        let key = unsafe { GetAsyncKeyState(0x7A) } as u16 & 0x8000 != 0;
        if key && !key_was {
            let on = !headlook().fetch_xor(true, Ordering::AcqRel);
            tracing::info!(on, "vr: head-look switched (F11)");
        }
        key_was = key;
        let locking = Instant::now();
        let mut screen = vr.screen.lock().unwrap_or_else(|e| e.into_inner());
        longest(&LONGEST_LOOP_LOCK, locking);
        // Paced: the next waiting picture goes to the runtime now, one a refresh.
        let mut fresh = 0u64;
        if !vr.shown.load(Ordering::Acquire) {
            // No picture shows (none yet, or the screen was replaced): the next goes at once.
            pacing.held = 0;
        }
        if let Some(s) = screen.as_mut() {
            // Not before the picture now shown has stayed its refreshes ([`Pacing::least`]).
            while pacing.due() && let Some(waiting) = s.waiting.front().copied() {
                if !s.chain.release() {
                    break;
                }
                s.waiting.pop_front();
                match waiting {
                    Some(place) => {
                        *vr.place.lock().unwrap_or_else(|e| e.into_inner()) = place;
                        vr.shown.store(true, Ordering::Release);
                        fresh = 1;
                        break;
                    }
                    // Nothing was drawn into it, and it is the image the runtime shows now: no
                    // layer until a drawn one follows (none waits behind it: one waits at most).
                    None => vr.shown.store(false, Ordering::Release),
                }
            }
        }
        // A swapchain that failed goes; the next picture makes another.
        if screen.as_ref().is_some_and(|s| s.chain.broken)
            && let Some(old) = screen.take()
        {
            retire(vr, old);
        }
        if !pace() {
            let handed = vr.pictures.load(Ordering::Relaxed);
            fresh = handed.saturating_sub(pacing.handed);
            pacing.handed = handed;
        }
        if frame.should_render {
            pacing.refresh(fresh, vr.pictures.load(Ordering::Relaxed), frame.predicted_display_period.as_nanos());
        }
        let ending = Instant::now();
        match screen.as_ref() {
            Some(s) if frame.should_render && vr.shown.load(Ordering::Acquire) => {
                let place = *vr.place.lock().unwrap_or_else(|e| e.into_inner());
                // With head-look: the picture's own orientation and field of view, for a projection layer.
                let mut world: Option<(xr::Quaternionf, xr::Fovf)> = None;
                let (pose, width_m, height_m) = match place {
                    Place::World { yaw, pitch, fov, aspect } => {
                        let (sy, cy) = (yaw * 0.5).sin_cos();
                        let (sp, cp) = (pitch * 0.5).sin_cos();
                        // Forward of yaw then pitch: (-sin yaw cos pitch, sin pitch, -cos yaw cos pitch).
                        let dir = [-yaw.sin() * pitch.cos(), pitch.sin(), -yaw.cos() * pitch.cos()];
                        let h = 2.0 * world_distance * (fov * 0.5).tan() * fov_scale;
                        let orientation = xr::Quaternionf { x: cy * sp, y: sy * cp, z: -sy * sp, w: cy * cp };
                        let (v, across) = ((fov * 0.5).tan() * fov_scale, (fov * 0.5).tan() * fov_scale * aspect);
                        world = Some((
                            orientation,
                            xr::Fovf { angle_left: -across.atan(), angle_right: across.atan(), angle_up: v.atan(), angle_down: -v.atan() },
                        ));
                        (
                            xr::Posef {
                                orientation,
                                position: xr::Vector3f {
                                    x: eye[0] + dir[0] * world_distance,
                                    y: eye[1] + dir[1] * world_distance,
                                    z: eye[2] + dir[2] * world_distance,
                                },
                            },
                            h * aspect,
                            h,
                        )
                    }
                    Place::Screen { yaw } => {
                        let (sy, cy) = (yaw * 0.5).sin_cos();
                        (
                            xr::Posef {
                                orientation: xr::Quaternionf { x: 0.0, y: sy, z: 0.0, w: cy },
                                position: xr::Vector3f { x: -yaw.sin() * distance, y: lift, z: -yaw.cos() * distance },
                            },
                            width_m,
                            width_m * s.height as f32 / s.width as f32,
                        )
                    }
                };
                let rect = |eye: u32| {
                    xr::SwapchainSubImage::new().swapchain(&s.chain.swapchain).image_rect(xr::Rect2Di {
                        offset: xr::Offset2Di { x: (eye * s.width) as i32, y: 0 },
                        extent: xr::Extent2Di { width: s.width as i32, height: s.height as i32 },
                    })
                };
                let quad = |eye: u32, visibility: xr::EyeVisibility| {
                    xr::CompositionLayerQuad::new()
                        .space(space)
                        .eye_visibility(visibility)
                        .sub_image(rect(eye))
                        .pose(pose)
                        .size(xr::Extent2Df { width: width_m, height: height_m })
                };
                if s.eyes == 1 {
                    let mono = quad(0, xr::EyeVisibility::BOTH);
                    stream.end(frame.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[&mono])?;
                } else if let (Layer::Projection, Some((q, fov))) = (layer(), world) {
                    // Each eye half an eye distance along the picture's right axis from the head.
                    let right = [1.0 - 2.0 * (q.y * q.y + q.z * q.z), 2.0 * (q.x * q.y + q.w * q.z), 2.0 * (q.x * q.z - q.w * q.y)];
                    let half = ipd_metres(Some(vr)) * 0.5;
                    let at = |side: f32| xr::Posef {
                        orientation: q,
                        position: xr::Vector3f {
                            x: eye[0] + side * half * right[0],
                            y: eye[1] + side * half * right[1],
                            z: eye[2] + side * half * right[2],
                        },
                    };
                    let projected = [
                        xr::CompositionLayerProjectionView::new().pose(at(-1.0)).fov(fov).sub_image(rect(0)),
                        xr::CompositionLayerProjectionView::new().pose(at(1.0)).fov(fov).sub_image(rect(1)),
                    ];
                    let projection = xr::CompositionLayerProjection::new().space(space).views(&projected);
                    stream.end(frame.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[&projection])?;
                } else {
                    let (left, right) = (quad(0, xr::EyeVisibility::LEFT), quad(1, xr::EyeVisibility::RIGHT));
                    stream.end(frame.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[&left, &right])?;
                }
            }
            _ => stream.end(frame.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[])?,
        }
        drop(screen);
        longest(&LONGEST_END, ending);
    }
}

fn root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
    };
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 3 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    // SAFETY: the description points at live data; the blob is read before it is dropped.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

fn pipeline(device: &ID3D12Device, root: &ID3D12RootSignature, format: DXGI_FORMAT) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::s;
    let vs = crate::host::compile(SHADER, s!("corner"), s!("vs_5_1"))?;
    let ps = crate::host::compile(SHADER, s!("texel"), s!("ps_5_1"))?;
    let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
    let mut blending = D3D12_BLEND_DESC::default();
    blending.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
    targets[0] = format;
    // SAFETY: the description points at live data through the call.
    unsafe {
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(root),
            VS: code(&vs[..]),
            PS: code(&ps[..]),
            BlendState: blending,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: targets,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        device.CreateGraphicsPipelineState(&desc)
    }
}

fn make_screen(vr: &Vr, device: &ID3D12Device, width: u32, height: u32, eyes: u32, source: DXGI_FORMAT) -> anyhow::Result<Screen> {
    let swapchain = vr.session.create_swapchain(&xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format: vr.format.0 as u32,
        sample_count: 1,
        width: width * eyes,
        height,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    })?;
    let images: Vec<ID3D12Resource> = swapchain
        .enumerate_images()?
        .into_iter()
        // SAFETY: the runtime's live textures; cloned (AddRef) to hold them.
        .filter_map(|raw| {
            let raw = raw as *mut std::ffi::c_void;
            unsafe { ID3D12Resource::from_raw_borrowed(&raw) }.cloned()
        })
        .collect();
    if images.is_empty() {
        anyhow::bail!("the swapchain has no images");
    }
    // SAFETY: plain object creation; views of live resources.
    unsafe {
        let mut mirror: Option<ID3D12Resource> = None;
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: source,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut mirror,
        )?;
        let mirror = mirror.ok_or_else(|| anyhow::anyhow!("no mirror texture"))?;
        let rtvs: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: images.len() as u32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        })?;
        let rtv_step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let start = rtvs.GetCPUDescriptorHandleForHeapStart().ptr;
        for (i, image) in images.iter().enumerate() {
            let desc = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: vr.format,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_RTV { MipSlice: 0, PlaneSlice: 0 } },
            };
            device.CreateRenderTargetView(
                image,
                Some(&desc),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * rtv_step as usize },
            );
        }
        let srv: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        device.CreateShaderResourceView(
            &mirror,
            Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: source,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                },
            }),
            srv.GetCPUDescriptorHandleForHeapStart(),
        );
        let pipeline = pipeline(device, &vr.root, vr.format)?;
        tracing::info!(width, height, eyes, source = source.0, images = images.len(), "vr: headset screen made");
        static IDS: AtomicU64 = AtomicU64::new(0);
        let id = IDS.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Screen { chain: Chain::new(swapchain), id, out: Arc::new(()), images, width, height, eyes, source, mirror, rtvs, rtv_step, srv, pipeline, waiting: VecDeque::new() })
    }
}

fn barrier(list: &ID3D12GraphicsCommandList, resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) {
    let b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer for the call; not released (ManuallyDrop).
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    };
    // SAFETY: an open list and a live resource.
    unsafe { list.ResourceBarrier(&[b]) };
}

/// An image of the headset's swapchain taken for this present: released
/// once the list that draws into it has been sent ([`Taken::release`]).
pub(crate) struct Taken {
    vr: Arc<Vr>,
    /// The screen the image is of ([`Screen::id`]): gone by the time of the release, nothing is released.
    screen: u64,
    /// The screen's share ([`Screen::out`]): a retired screen is not destroyed while this lives.
    #[allow(dead_code)]
    out: Arc<()>,
    place: Place,
}

impl Taken {
    /// The list that was to draw into the image did not go to the queue:
    /// the image goes back to the runtime (it must), uncounted.
    pub(crate) fn discard(self) {
        let mut screen = self.vr.screen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = screen.as_mut().filter(|s| s.id == self.screen) {
            s.give_back(&self.vr);
        }
    }

    /// The list that draws the picture into the image has gone to the
    /// graphics queue (the one the session was made with): hand the image
    /// to the runtime.
    pub(crate) fn release(self) {
        let mut screen = self.vr.screen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = screen.as_mut().filter(|s| s.id == self.screen) {
            if pace() {
                // The headset's loop releases it, one picture a refresh.
                s.waiting.push_back(Some(self.place));
                let n = self.vr.pictures.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n % 3000 == 0 {
                    tracing::info!(pictures = n, "vr: pictures handed to the headset");
                }
                rate(n);
                return;
            }
            if s.chain.release() {
                *self.vr.place.lock().unwrap_or_else(|e| e.into_inner()) = self.place;
                self.vr.shown.store(true, Ordering::Release);
                let n = self.vr.pictures.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n % 3000 == 0 {
                    tracing::info!(pictures = n, "vr: pictures handed to the headset");
                }
                rate(n);
            } else if let Some(old) = screen.take() {
                // The swapchain failed: it goes, and the next picture makes another.
                retire(&self.vr, old);
            }
        }
    }
}

/// Logs the pictures a second handed to the headset, every 5 seconds
/// (`n`: handed so far); with frame generation they include the generated ones.
fn rate(n: u64) {
    static SINCE: Mutex<Option<(std::time::Instant, u64)>> = Mutex::new(None);
    let mut since = SINCE.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    match *since {
        Some((at, from)) => {
            let secs = now.duration_since(at).as_secs_f64();
            if n < from {
                // A new session counts from nothing again.
                *since = Some((now, n));
            } else if secs >= 5.0 {
                let fps = (n - from) as f64 / secs;
                let generated = crate::dlssfg::running().map_or("none", |g| g.name());
                tracing::info!("vr: {fps:.1} pictures a second to the headset (frame generation: {generated})");
                *since = Some((now, n));
            }
        }
        None => *since = Some((now, n)),
    }
}

/// Records into `list` (open, of the layer's own, sent to the graphics
/// queue next) the copy of `back` (`size`, `format`, in COPY_SOURCE) to the
/// headset's screen. `None` when there is no headset screen this frame.
/// The caller sends the list, then calls [`Taken::release`].
pub(crate) fn record(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    picture: Picture,
) -> Option<Taken> {
    if !enabled() {
        return None;
    }
    // (Before the session is asked for: a session that ended leaves its screen here.)
    reap();
    let vr = vr(device, queue)?;
    let eyes = if stereo() { 2 } else { 1 };
    // This present's eye pictures, if the stereo pass made them (taken even where the picture is not shown).
    let fresh = eyes == 2 && FRESH.swap(false, Ordering::AcqRel);
    // Not while the runtime wants no pictures (the headset off the head, the session only
    // SYNCHRONIZED): it gives no image back then, and each present would wait for one.
    if !vr.running.load(Ordering::Acquire) || !vr.rendering.load(Ordering::Acquire) {
        return None;
    }
    // The headset's loop holds the screen while it ends a frame: this present waits for it,
    // as long as an end of frame may take, and its picture is not shown if that is not enough.
    let Some(mut guard) = screen_for_present(&vr) else {
        skipped(&SKIPPED_LOCK);
        return None;
    };
    // Again under the lock: the loop takes the screen away under it when the session ends.
    if vr.ended.load(Ordering::Acquire) || !vr.running.load(Ordering::Acquire) || !vr.rendering.load(Ordering::Acquire) {
        return None;
    }
    if guard.as_ref().is_some_and(|s| s.chain.broken || (s.width, s.height, s.eyes, s.source) != (size[0], size[1], eyes, format))
        && let Some(old) = guard.take()
    {
        // Another size or format, or a swapchain that failed: a new one. The loop shows
        // nothing until it has a picture; the old one goes when the queue is done with it.
        retire(&vr, old);
    }
    if guard.is_none() {
        match make_screen(&vr, device, size[0], size[1], eyes, format) {
            Ok(s) => *guard = Some(s),
            Err(e) => {
                static ONCE: AtomicBool = AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %e, "vr: headset screen not made (said once)");
                }
                return None;
            }
        }
    }
    let s = guard.as_mut()?;
    if s.waiting.len() >= WAITING_MOST {
        // The headset's loop is behind (or stopped): this picture is not shown.
        skipped(&SKIPPED_QUEUE);
        return None;
    }
    // The image: acquired under the lock, waited for off it (the headset's loop runs on
    // meanwhile), and the answer taken under it again.
    let id = s.id;
    let got = match s.chain.begin() {
        Ok(swapchain) => {
            drop(guard);
            let waited = wait_image(&swapchain);
            // (Not bounded: the answer must reach the swapchain's state. The loop holds it for an end of frame at most.)
            guard = vr.screen.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(s) if s.id == id => s.chain.waited(waited),
                // The screen went meanwhile (the session ended, its swapchain failed): its images with it.
                _ => return None,
            }
        }
        Err(got) => got,
    };
    if vr.ended.load(Ordering::Acquire) {
        return None;
    }
    let s = guard.as_mut()?;
    let index = match got {
        Got::Image(index) => index,
        Got::NotReady => {
            // Nothing is drawn or released before a wait that succeeds: the image acquired
            // is waited for again at the next picture.
            skipped(&SKIPPED_IMAGE);
            return None;
        }
        Got::Broken => {
            if let Some(old) = guard.take() {
                retire(&vr, old);
            }
            return None;
        }
    };
    if index >= s.images.len() {
        s.give_back(&vr);
        return None;
    }
    let (screen, out) = (s.id, s.out.clone());
    let mode: u32 = if crate::hdr::hdr_active() {
        if format == DXGI_FORMAT_R16G16B16A16_FLOAT { 2 } else { 1 }
    } else {
        0
    };
    let paper = crate::hdr::paper_white().max(1.0).to_bits();
    let eye_pictures = if fresh { EYES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|e| (e.heap.clone(), e.gpu(1), e.gpu(2))) } else { None };
    // SAFETY: an open list; our heaps, pipeline and live resources.
    unsafe {
        if eye_pictures.is_none() {
            list.CopyResource(&s.mirror, back);
            barrier(list, &s.mirror, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        }
        let target = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: s.rtvs.GetCPUDescriptorHandleForHeapStart().ptr + index * s.rtv_step as usize,
        };
        // Swapchain colour images are in RENDER_TARGET when acquired and must be when released.
        match &eye_pictures {
            Some((heap, _, _)) => list.SetDescriptorHeaps(&[Some(heap.clone())]),
            None => list.SetDescriptorHeaps(&[Some(s.srv.clone())]),
        }
        list.SetGraphicsRootSignature(&vr.root);
        list.SetPipelineState(&s.pipeline);
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
        for eye in 0..s.eyes {
            let picture = match &eye_pictures {
                Some((_, left, right)) => if eye == 0 { *left } else { *right },
                None => s.srv.GetGPUDescriptorHandleForHeapStart(),
            };
            let x = eye * s.width;
            let constants = [paper, mode, x];
            list.SetGraphicsRootDescriptorTable(0, picture);
            list.SetGraphicsRoot32BitConstants(1, constants.len() as u32, constants.as_ptr().cast(), 0);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: x as f32,
                TopLeftY: 0.0,
                Width: s.width as f32,
                Height: s.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT { left: x as i32, top: 0, right: (x + s.width) as i32, bottom: s.height as i32 }]);
            list.DrawInstanced(3, 1, 0, 0);
        }
        if eye_pictures.is_none() {
            barrier(list, &s.mirror, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        }
    }
    drop(guard);
    let place = place_now(picture);
    Some(Taken { vr, screen, out, place })
}

// ---- Head-look (stage 2) ----

fn world_distance() -> f32 {
    env_f32("LARP_VR_WORLD_DISTANCE", 10.0).max(0.5)
}

/// Whether pictures are being placed by head-look (true to scale) rather than on the flat screen.
fn head_placed() -> bool {
    LOOK.lock().unwrap_or_else(|e| e.into_inner()).driving
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vkey: i32) -> i16;
}

/// Where a picture sits in the room.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// The flat screen, in front of a heading (radians, left positive).
    Screen { yaw: f32 },
    /// Where the head pointed when the title made the picture, as wide as
    /// the title's field of view (vertical, radians) and aspect.
    World { yaw: f32, pitch: f32, fov: f32, aspect: f32 },
}

/// The head in the room: heading (left positive) and pitch (up positive).
#[derive(Clone, Copy)]
struct Head {
    yaw: f32,
    pitch: f32,
    at: Instant,
}

static HEAD: Mutex<Option<Head>> = Mutex::new(None);

fn headlook() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(env_on("LARP_VR_HEADLOOK") || aim_mode() || env_is("LARP_VR_HEADLOOK", "free")))
}

fn env_is(name: &str, value: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim().eq_ignore_ascii_case(value))
}

/// `LARP_VR_HEADLOOK=aim`: the head turns the title's aim (the first way
/// it was done). Otherwise the head turns only the camera the title draws
/// with ([`head_view`]), and the aim stays with the stick and the mouse.
fn aim_mode() -> bool {
    static AIM: OnceLock<bool> = OnceLock::new();
    *AIM.get_or_init(|| env_is("LARP_VR_HEADLOOK", "aim"))
}

fn head_now() -> Option<Head> {
    (*HEAD.lock().unwrap_or_else(|e| e.into_inner())).filter(|h| h.at.elapsed().as_millis() < 250)
}

fn wrap(a: f32) -> f32 {
    let t = std::f32::consts::TAU;
    let a = a % t;
    if a > t * 0.5 { a - t } else if a < -t * 0.5 { a + t } else { a }
}

/// The title's camera at its latest upscaler dispatch.
#[derive(Clone, Copy)]
struct Cam {
    yaw: f32,
    pitch: f32,
    fov: f32,
    aspect: f32,
    /// The head's heading at the run of the look this frame came from.
    head_yaw: Option<f32>,
    /// Free look: the head's pitch at that tick (the picture sits there, not at the camera's pitch).
    head_pitch: Option<f32>,
    at: Instant,
}

const LAGS: usize = 5;

struct Look {
    /// The head at the last run of the look, and when.
    last: Option<Head>,
    /// The head's heading at each of the last runs, and the turn given there.
    ticks: VecDeque<(f32, f32)>,
    /// Free look: the head's heading that looks along the title's aim.
    forward: f32,
    /// Free look: the aim's pitch in the camera last published, before the head's turn.
    aim_pitch: f32,
    /// Free look: the head's pitch at each tick of `ticks`.
    pitches: VecDeque<f32>,
    cam: Option<Cam>,
    /// Cameras by the list their dispatch was recorded on, until it is submitted.
    pending: Vec<(usize, Cam)>,
    /// The camera of the last list submitted, until its present; and the one last placed.
    submitted: Option<Cam>,
    placed: Option<Cam>,
    /// The camera of the frame before the one last placed (frame generation's pictures sit between the two).
    before: Option<Cam>,
    /// Squared misfit of the camera's turn against the turn given 0..4 runs back.
    misfit: [f32; LAGS],
    moved: f32,
    /// Sum of camera turn times given turn at the chosen lag: its sign says
    /// whether the camera follows the head the right way round.
    agree: f32,
    lag: usize,
    /// The look was driven lately; the flat screen's heading when it is not.
    driving: bool,
    screen_yaw: f32,
    said: Option<Instant>,
}

static LOOK: Mutex<Look> = Mutex::new(Look {
    last: None,
    ticks: VecDeque::new(),
    forward: 0.0,
    aim_pitch: 0.0,
    pitches: VecDeque::new(),
    cam: None,
    pending: Vec::new(),
    submitted: None,
    placed: None,
    before: None,
    misfit: [0.0; LAGS],
    moved: 0.0,
    agree: 0.0,
    lag: 1,
    driving: false,
    screen_yaw: 0.0,
    said: None,
});

fn lag_fixed() -> Option<usize> {
    static FIXED: OnceLock<Option<usize>> = OnceLock::new();
    *FIXED.get_or_init(|| std::env::var("LARP_VR_LAG_TICKS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n < LAGS))
}

/// The head's turn since the last run of the title's look, as (heading,
/// pitch) in radians to add to the look's own (heading up is to the left,
/// pitch up is up), once for each run. `None` when head-look is off or
/// there is no head. Called by `larp_hle::mouselook` on the title's thread.
pub fn head_turn() -> Option<[f32; 2]> {
    if !enabled() || !aim_mode() {
        return None;
    }
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    let head = if headlook().load(Ordering::Acquire) { head_now() } else { None };
    let Some(head) = head else {
        look.last = None;
        return None;
    };
    let turn = match look.last {
        // A gap (the title held the camera, head-look was off): start from here.
        Some(last) if last.at.elapsed().as_millis() < 300 => {
            let dt = last.at.elapsed().as_secs_f32().min(0.1);
            let mut pitch = head.pitch - last.pitch;
            // The camera's pitch is pulled to the head's, so the horizon stays level with the room's.
            // Only while the head is nearly still and past a half-degree deadband: the camera
            // seen is a few frames old, and pulling during a turn overshoots (Astra's review).
            if let Some(cam) = look.cam.filter(|c| c.at.elapsed().as_millis() < 300) {
                let off = head.pitch - cam.pitch;
                if pitch.abs() < 0.004 && off.abs() > 0.009 {
                    pitch += (off * 2.0 * dt).clamp(-0.6 * dt, 0.6 * dt);
                }
            }
            [wrap(head.yaw - last.yaw).clamp(-0.8, 0.8), pitch.clamp(-0.8, 0.8)]
        }
        _ => [0.0, 0.0],
    };
    look.last = Some(Head { at: Instant::now(), ..head });
    if look.ticks.len() >= 16 {
        look.ticks.pop_front();
    }
    look.ticks.push_back((head.yaw, turn[0]));
    Some(turn)
}

/// Arm aiming (`LARP_VR_HAND_AIM`, `vr_input.rs`): the right controller's
/// turn since the last run of the title's look, to add to the look as the
/// head's is in aim mode. Only with free look on: in aim mode the head has
/// the aim. Called by `larp_hle::mouselook` on the title's thread.
pub fn hand_turn() -> Option<[f32; 2]> {
    if !enabled() || aim_mode() || !headlook().load(Ordering::Acquire) {
        return None;
    }
    let (forward, aim_pitch) = {
        let look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
        // The aim's pitch as `head_view` last saw it; not known when that was a while ago.
        let fresh = look.last.is_some_and(|h| h.at.elapsed().as_millis() < 300);
        (look.forward, if fresh { look.aim_pitch } else { f32::NAN })
    };
    crate::vr_input::hand_turn(forward, aim_pitch)
}

/// The title holds the camera at this run of its look (a cutscene, a
/// minigame): nothing was given, and the next turn starts afresh.
pub fn head_idle() {
    if enabled() && aim_mode() {
        LOOK.lock().unwrap_or_else(|e| e.into_inner()).last = None;
    }
}

/// The title's camera at an upscaler dispatch, on the thread that records it.
pub(crate) fn note_camera(list: usize, camera: Option<crate::dlssfg::Camera>) {
    let Some(c) = camera else { return };
    // Rows right, up, back, position; the world's up is +Z, heading 0 looks along +Y.
    let f = [-c.matrix[2][0], -c.matrix[2][1], -c.matrix[2][2]];
    if !f.iter().all(|v| v.is_finite()) || !(5.0..175.0).contains(&c.fov_degrees) || !(0.2..8.0).contains(&c.aspect) {
        return;
    }
    let yaw = (-f[0]).atan2(f[1]);
    let pitch = f[2].atan2(f[0].hypot(f[1]));
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    // Which run of the look this frame came from: the lag at which the
    // camera's turn best matches the turn given.
    if let Some(prev) = look.cam.filter(|p| p.at.elapsed().as_millis() < 200) {
        let turned = wrap(yaw - prev.yaw);
        let n = look.ticks.len();
        if n >= LAGS {
            let given: [f32; LAGS] = std::array::from_fn(|k| look.ticks[n - 1 - k].1);
            let energy: f32 = given.iter().map(|g| g * g).sum::<f32>() + turned * turned;
            if energy > 1e-6 {
                for k in 0..LAGS {
                    look.misfit[k] = look.misfit[k] * 0.995 + (turned - given[k]).powi(2);
                }
                look.moved = look.moved * 0.995 + energy;
                if look.moved > 0.02 {
                    // Changed only for a lag that fits clearly better (5%) than the one in use.
                    let best = (0..LAGS).min_by(|a, b| look.misfit[*a].total_cmp(&look.misfit[*b])).unwrap_or(1);
                    if look.misfit[best] < look.misfit[look.lag] * 0.95 {
                        look.lag = best;
                    }
                }
                let lag = lag_fixed().unwrap_or(look.lag);
                look.agree = look.agree * 0.995 + turned * given[lag];
            }
        }
    }
    let lag = lag_fixed().unwrap_or(look.lag);
    let n = look.ticks.len();
    let head_yaw = (n > lag && look.last.is_some()).then(|| look.ticks[n - 1 - lag].0);
    let head_pitch = (head_yaw.is_some() && look.pitches.len() == n).then(|| look.pitches[n - 1 - lag]);
    let cam = Cam { yaw, pitch, fov: c.fov_degrees.to_radians(), aspect: c.aspect, head_yaw, head_pitch, at: Instant::now() };
    look.cam = Some(cam);
    // The camera waits with its list: the title records the next frame while this one is still to be shown.
    if list != 0 {
        look.pending.retain(|(k, _)| *k != list);
        if look.pending.len() >= 32 {
            look.pending.remove(0);
        }
        look.pending.push((list, cam));
    } else {
        look.submitted = Some(cam);
    }
    if look.last.is_some() && look.said.is_none_or(|t| t.elapsed().as_secs() >= 10) {
        look.said = Some(Instant::now());
        let head_pitch = look.last.map_or(0.0, |h| h.pitch.to_degrees());
        tracing::info!(
            lag_ticks = lag,
            misfit = ?look.misfit,
            follows = look.agree,
            head_pitch_deg = head_pitch,
            camera_pitch_deg = pitch.to_degrees(),
            fov_deg = c.fov_degrees,
            aspect = c.aspect,
            "vr: head-look"
        );
    }
}

/// Whether the camera is wanted at each dispatch.
pub(crate) fn wants_camera() -> bool {
    enabled()
}

/// Which of a frame's pictures is shown: frame generation (`crate::dlssfg`,
/// FSR's) shows more than one to each of the title's frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Picture {
    /// The title's frame, presented the plain way.
    Whole,
    /// A generated picture, between the frame before and this one.
    Generated,
    /// The title's own frame, shown after the pictures generated before it.
    Kept,
}

/// Frame generation takes up one of the title's frames ([`Picture::Generated`]
/// and [`Picture::Kept`] are of it from here on): its camera is the one of
/// the dispatch submitted since the last, and the one before is kept for
/// the pictures between the two.
pub(crate) fn frame_begins() {
    if !enabled() {
        return;
    }
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cam) = look.submitted.take() {
        look.before = look.placed.replace(cam);
    }
}

/// Midway between two frames' cameras, for the picture generated between
/// them; the later one's where the two are not of one continuous look (a
/// cut, a gap, no head for either).
fn midway(before: Option<Cam>, cam: Cam) -> Cam {
    let Some(b) = before else { return cam };
    let (Some(from), Some(to)) = (b.head_yaw, cam.head_yaw) else { return cam };
    let turn = wrap(to - from);
    if cam.at.duration_since(b.at).as_millis() > 150 || turn.abs() > 0.5 || (cam.pitch - b.pitch).abs() > 0.5 {
        return cam;
    }
    Cam {
        head_yaw: Some(wrap(from + turn * 0.5)),
        pitch: (b.pitch + cam.pitch) * 0.5,
        head_pitch: match (b.head_pitch, cam.head_pitch) {
            (Some(x), Some(y)) => Some((x + y) * 0.5),
            _ => cam.head_pitch,
        },
        fov: (b.fov + cam.fov) * 0.5,
        ..cam
    }
}

/// Where the picture being presented now sits.
fn place_now(picture: Picture) -> Place {
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    let driven = look.last.is_some_and(|h| h.at.elapsed().as_millis() < 300);
    // This picture's own camera: the one of the dispatch submitted since the last present, else the last placed.
    // (With frame generation [`frame_begins`] took it already.)
    if picture == Picture::Whole
        && let Some(cam) = look.submitted.take()
    {
        look.before = look.placed.replace(cam);
    }
    let cam = look.placed.filter(|c| c.at.elapsed().as_millis() < 400);
    let cam = if picture == Picture::Generated { cam.map(|c| midway(look.before, c)) } else { cam };
    if let (true, Some(cam)) = (driven, cam)
        && let Some(yaw) = cam.head_yaw
    {
        look.driving = true;
        return Place::World { yaw, pitch: cam.head_pitch.unwrap_or(cam.pitch), fov: cam.fov, aspect: cam.aspect };
    }
    if look.driving || !look.screen_set() {
        // Head-look ends (or has not begun): the flat screen, in front of the head as it is now.
        look.driving = false;
        if let Some(head) = head_now() {
            look.screen_yaw = head.yaw;
            look.said = None;
        }
    }
    Place::Screen { yaw: look.screen_yaw }
}

impl Look {
    /// The flat screen has had a heading from the head (not the start's 0 only).
    fn screen_set(&self) -> bool {
        self.screen_yaw != 0.0 || self.cam.is_none()
    }
}

/// The title submits these lists on the thread that presents: the camera
/// recorded with one of them is the next picture's.
pub(crate) fn submitted(lists: impl Iterator<Item = usize>) {
    if !enabled() {
        return;
    }
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    if look.pending.is_empty() {
        return;
    }
    for list in lists {
        if let Some(i) = look.pending.iter().position(|(k, _)| *k == list) {
            let cam = look.pending.remove(i).1;
            look.submitted = Some(cam);
        }
    }
}

/// A recording that is dropped or reset never reaches [`submitted`].
pub(crate) fn discard(list: usize) {
    if !enabled() {
        return;
    }
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    look.pending.retain(|(k, _)| *k != list);
}

/// Free look: how far the camera the title is about to publish is to be
/// turned from its aim, as (heading, pitch) in radians (heading up is to
/// the left, about the world's up; pitch up is up, about the camera's
/// right). The head's heading when free look starts (or starts again
/// after F11, a cutscene) is the one that looks along the aim. `None`
/// when free look is off or there is no head. Called by `apps/larp` on
/// the title's camera thread, once for each camera published.
pub fn head_view(aim_pitch: f32) -> Option<[f32; 2]> {
    if !enabled() || aim_mode() {
        return None;
    }
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    let head = if headlook().load(Ordering::Acquire) { head_now() } else { None };
    let Some(head) = head else {
        look.last = None;
        return None;
    };
    let turned = match look.last {
        Some(last) if last.at.elapsed().as_millis() < 300 => wrap(head.yaw - last.yaw),
        _ => {
            // Free look begins (again): the aim as it is now is straight ahead, for the head and
            // for the arm, and the frames' cameras from before are not this view's.
            look.forward = head.yaw;
            crate::vr_input::hand_rebase(aim_pitch);
            look.ticks.clear();
            look.pitches.clear();
            look.submitted = None;
            look.placed = None;
            look.before = None;
            look.pending.clear();
            0.0
        }
    };
    look.last = Some(Head { at: Instant::now(), ..head });
    if look.ticks.len() >= 16 {
        look.ticks.pop_front();
    }
    look.ticks.push_back((head.yaw, turned));
    while look.pitches.len() >= look.ticks.len() {
        look.pitches.pop_front();
    }
    look.pitches.push_back(head.pitch);
    // Arm aiming turns the aim, and the camera with it: that turn is taken off, so the view stays the head's.
    let arm = crate::vr_input::hand_given();
    // Up and down the view is the head's own, whatever the aim's pitch (the stick's, the arm's).
    look.aim_pitch = aim_pitch;
    Some([wrap(head.yaw - look.forward - arm[0]), head.pitch - aim_pitch])
}

// ---------------------------------------------------------------------------
// Stereo (`LARP_VR_STEREO=1`): two eye pictures from the scene and its depth.
// ---------------------------------------------------------------------------

/// Set by [`record_eyes`] when this present's eye pictures are made; taken by [`record`].
static FRESH: AtomicBool = AtomicBool::new(false);

fn ipd_metres(vr: Option<&Vr>) -> f32 {
    static SET: OnceLock<Option<f32>> = OnceLock::new();
    if let Some(ipd) = *SET.get_or_init(|| {
        std::env::var("LARP_VR_IPD").ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v > 0.0 && *v < 0.2)
    }) {
        return ipd;
    }
    let measured = vr.map(|v| f32::from_bits(v.ipd.load(Ordering::Relaxed))).unwrap_or(0.0);
    if measured > 0.0 { measured } else { 0.064 }
}

const EYE_SHADER: &str = r#"
Texture2D<float4> scene : register(t0);
Texture2D<float> depth : register(t1);
SamplerState smooth : register(s0);
cbuffer Params : register(b0) {
    float2 out_size;
    float2 depth_size;
    float parallax;
    float inv_convergence;
    float za;
    float zb;
    float max_shift;
    uint has_depth;
    float max_nearness;
};
float4 corner(uint i : SV_VertexID) : SV_Position {
    float2 uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    return float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}
// One over the distance from the camera (game units) at a point of the
// picture: 0 at an infinite far plane, more when nearer.
float nearness_at(float u, float v) {
    int2 t = int2(clamp(float2(u, v) * depth_size, float2(0.0, 0.0), depth_size - 1.0));
    float d = depth.Load(int3(t, 0));
    // Nothing counts as nearer than the least distance (the weapon and hands in first person).
    return clamp((d + za) / zb, 0.0, max_nearness);
}
// How far (texture units) a point of that nearness moves sideways for this eye.
float shift_of(float n) {
    return clamp(parallax * (n - inv_convergence), -max_shift, max_shift);
}
float4 eye(float4 at : SV_Position) : SV_Target {
    float2 uv = at.xy / out_size;
    if (has_depth == 0u || max_shift <= 0.0) {
        return scene.SampleLevel(smooth, uv, 0);
    }
    // Gather: the nearest surface along the row that lands on this pixel.
    // Only as far as a point can have come: from the shift of the farthest to that of the nearest.
    const int FULL = 32;
    float stepu = 2.0 * max_shift / FULL;
    float s0 = shift_of(0.0);
    float s1 = shift_of(max_nearness);
    float first = uv.x - max(s0, s1) - stepu;
    int N = clamp(int(ceil(abs(s1 - s0) / stepu)) + 2, 2, FULL);
    float tolerance = 0.6 * stepu + 1.0 / out_size.x;
    float best = -1.0;
    float farthest = max_nearness;
    [loop] for (int i = 0; i <= N; i++) {
        float u = first + stepu * i;
        float n = nearness_at(u, uv.y);
        farthest = min(farthest, n);
        if (abs(u + shift_of(n) - uv.x) <= tolerance && n > best) {
            best = n;
        }
    }
    if (best < 0.0) {
        // A hole (uncovered beside a near thing) takes the background beside it, from the
        // background's own side: the background point that lands nearest. (Reading back by
        // the background's shift landed on the near thing again, which then showed twice.)
        float limit = farthest * 1.25 + 0.02;
        float least = 1e9;
        float from = uv.x - shift_of(farthest);
        [loop] for (int k = 0; k <= N; k++) {
            float uk = first + stepu * k;
            float nk = nearness_at(uk, uv.y);
            float off = abs(uk + shift_of(nk) - uv.x);
            if (nk <= limit && off < least) {
                least = off;
                from = uk;
            }
        }
        return scene.SampleLevel(smooth, float2(from, uv.y), 0);
    }
    float n = best;
    float u = uv.x - shift_of(n);
    // Settle on the surface: the source point's own nearness, twice.
    [unroll] for (int j = 0; j < 2; j++) {
        float nr = nearness_at(u, uv.y);
        if (abs(nr - n) <= 0.15 * max(n, 1e-4)) {
            n = nr;
            u = uv.x - shift_of(n);
        }
    }
    return scene.SampleLevel(smooth, float2(u, uv.y), 0);
}
"#;

/// Descriptor slots in [`Eyes::heap`]: the scene, the two eyes, then a ring for the depth copies.
const SLOT_SCENE: u32 = 0;
const DEPTH_RING: u32 = 16;
const SLOT_DEPTH: u32 = 3;

/// The stereo pass's own textures and views, for one output size and format.
struct Eyes {
    size: [u32; 2],
    format: DXGI_FORMAT,
    /// A copy of the HUD-less scene (PIXEL_SHADER_RESOURCE between presents).
    scene: ID3D12Resource,
    /// The eye pictures (PIXEL_SHADER_RESOURCE between presents).
    eyes: [ID3D12Resource; 2],
    heap: ID3D12DescriptorHeap,
    step: u32,
    next_depth: u32,
    rtvs: ID3D12DescriptorHeap,
    rtv_step: u32,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded; used under the mutex only.
unsafe impl Send for Eyes {}

static EYES: Mutex<Option<Eyes>> = Mutex::new(None);

impl Eyes {
    fn cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: our live heap.
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() }.ptr + (slot * self.step) as usize }
    }

    fn gpu(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: our live heap.
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() }.ptr + u64::from(slot * self.step) }
    }

    fn rtv(&self, eye: usize) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: our live heap.
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: unsafe { self.rtvs.GetCPUDescriptorHandleForHeapStart() }.ptr + eye * self.rtv_step as usize }
    }
}

fn eye_root(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let ranges = [0u32, 1].map(|register| D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: register,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
    });
    let table = |range: &D3D12_DESCRIPTOR_RANGE| D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: range },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let params = [
        table(&ranges[0]),
        table(&ranges[1]),
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 11 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
    ];
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
        MinLOD: 0.0,
        MaxLOD: 0.0,
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    // SAFETY: the description points at live data; the blob is read before it is dropped.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

fn eye_pipeline(device: &ID3D12Device, root: &ID3D12RootSignature, format: DXGI_FORMAT) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::s;
    let vs = crate::host::compile(EYE_SHADER, s!("corner"), s!("vs_5_1"))?;
    let ps = crate::host::compile(EYE_SHADER, s!("eye"), s!("ps_5_1"))?;
    let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
    let mut blending = D3D12_BLEND_DESC::default();
    blending.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
    targets[0] = format;
    // SAFETY: the description points at live data through the call.
    unsafe {
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(root),
            VS: code(&vs[..]),
            PS: code(&ps[..]),
            BlendState: blending,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: targets,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        device.CreateGraphicsPipelineState(&desc)
    }
}

fn make_eyes(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> anyhow::Result<Eyes> {
    let texture = |flags: D3D12_RESOURCE_FLAGS| -> anyhow::Result<ID3D12Resource> {
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a texture.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(size[0]),
                    Height: size[1],
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: flags,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                None,
                &mut made,
            )?;
        }
        made.ok_or_else(|| anyhow::anyhow!("no texture"))
    };
    let scene = texture(D3D12_RESOURCE_FLAG_NONE)?;
    let eyes = [texture(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)?, texture(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)?];
    let root = eye_root(device)?;
    let pipeline = eye_pipeline(device, &root, format)?;
    // SAFETY: plain object creation; views of live resources.
    unsafe {
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: SLOT_DEPTH + DEPTH_RING,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        let rtvs: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 2,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        })?;
        let made = Eyes {
            size,
            format,
            scene,
            eyes,
            step: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
            heap,
            next_depth: 0,
            rtv_step: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV),
            rtvs,
            root,
            pipeline,
        };
        let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
            },
        };
        device.CreateShaderResourceView(&made.scene, Some(&view), made.cpu(SLOT_SCENE));
        for (i, eye) in made.eyes.iter().enumerate() {
            device.CreateShaderResourceView(eye, Some(&view), made.cpu(1 + i as u32));
            device.CreateRenderTargetView(eye, None, made.rtv(i));
        }
        tracing::info!(width = size[0], height = size[1], format = format.0, "vr: stereo eye pictures made");
        Ok(made)
    }
}

/// The format a depth copy is read in, as the shader wants it.
fn depth_view_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format {
        // A fully typed depth-stencil resource cannot be read by a shader.
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R24G8_TYPELESS => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_R32G8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        _ => return None,
    })
}

/// Records into `list` the two eye pictures of this present: `back` (in
/// COPY_SOURCE) holds the HUD-less scene, `planes` (readable as shader
/// resources) the HUD and menus laid over it. What the list reads of ours
/// is returned, to be held until it has run. `None` leaves the headset on
/// the mono picture.
pub(crate) fn record_eyes(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    planes: &[(&ID3D12Resource, DXGI_FORMAT)],
    after_generator: bool,
) -> Option<Box<dyn std::any::Any + Send>> {
    if !stereo() {
        return None;
    }
    let vr = match &*STATE.lock().unwrap_or_else(|e| e.into_inner()) {
        // (Not while the runtime wants no pictures: `record` shows none then.)
        State::Ready(vr) if vr.running.load(Ordering::Acquire) && vr.rendering.load(Ordering::Acquire) => vr.clone(),
        _ => return None,
    };
    let device = &host.device;
    let mut guard = EYES.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|e| (e.size, e.format) != (size, format)) {
        *guard = None;
    }
    if guard.is_none() {
        match make_eyes(device, size, format) {
            Ok(e) => *guard = Some(e),
            Err(e) => {
                static ONCE: AtomicBool = AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %e, "vr: stereo eye pictures not made (said once)");
                }
                return None;
            }
        }
    }
    let e = guard.as_mut()?;
    // The frame's depth and camera, if the upscaler had them.
    let (inputs, mut why) = match crate::dlssfg::peek_for_vr(after_generator) {
        // The same dispatch seen at many presents is an old one (a menu over nothing new):
        // frame generation shows up to four pictures to a frame.
        Ok(i) => {
            static SEEN: Mutex<(u64, u32)> = Mutex::new((0, 0));
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            *seen = if seen.0 == i.serial { (i.serial, seen.1.saturating_add(1)) } else { (i.serial, 0) };
            if seen.1 > 6 { (None, "no new upscaler dispatch for some presents") } else { (Some(i), "") }
        }
        Err(why) => (None, why),
    };
    let depth = inputs.as_ref().and_then(|i| {
        // SAFETY: a live resource.
        let desc = unsafe { i.depth.GetDesc() };
        let Some(viewed) = depth_view_format(desc.Format) else {
            why = "the depth copy's format cannot be read by a shader";
            tracing::debug!(format = desc.Format.0, "vr: depth format");
            return None;
        };
        let slot = SLOT_DEPTH + e.next_depth;
        e.next_depth = (e.next_depth + 1) % DEPTH_RING;
        // SAFETY: a slot of our heap no list in flight still reads (a ring of 16 presents).
        unsafe {
            device.CreateShaderResourceView(
                &i.depth,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: viewed,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                    },
                }),
                e.cpu(slot),
            );
        }
        Some((i, slot))
    });
    // Parallax terms. Z (game units) = zb / (d + za); an eye `half` metres to the
    // side sees a point at Z moved by -side * half * scale * sx / (2 Z) of the width.
    let scale = env_f32("LARP_VR_STEREO_SCALE", 1.0).max(0.0);
    let convergence = env_f32("LARP_VR_STEREO_CONVERGENCE", 4.0).max(0.1);
    let max_shift = env_f32("LARP_VR_STEREO_MAX", 0.04).clamp(0.0, 0.2);
    // The least distance (metres) anything is shown at: nearer things (the weapon, hands) sit there.
    let max_nearness = 1.0 / (env_f32("LARP_VR_STEREO_NEAR", 0.6).max(0.05) * scale.max(1e-3));
    // With head-look the picture is true to scale: a quad `world_distance` away (what is that far
    // in the game sits on it), or a projection layer (parallel eyes: nothing sits on it).
    let inv_convergence = match (head_placed(), layer()) {
        (true, Layer::Projection) => 0.0,
        (true, Layer::Screen) => 1.0 / (world_distance() * scale.max(1e-3)),
        (false, _) => 1.0 / (convergence * scale.max(1e-3)),
    };
    let half = ipd_metres(Some(&vr)) * 0.5 * scale;
    // As `dlssfg::View::of`: depth d = a + b / z over the camera's -z, either way round.
    let terms = depth.as_ref().map(|(i, _)| {
        let (near, far) = (i.near, i.far);
        let aspect = i.render[0] as f32 / i.render[1] as f32;
        let sx = 1.0 / ((i.fov * 0.5).tan() * aspect);
        let (a, b) = if i.depth_inverted {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        (sx, a, b, [i.render[0] as f32, i.render[1] as f32])
    });
    // SAFETY: an open list; our heaps, pipeline and live resources; states restored.
    unsafe {
        barrier(list, &e.scene, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        list.CopyResource(&e.scene, back);
        barrier(list, &e.scene, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        if let Some((i, _)) = &depth {
            barrier(
                list,
                &i.depth,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
        }
        for eye in 0..2usize {
            // Left eye half an eye distance to the left (-), right to the right (+).
            let side = if eye == 0 { -1.0f32 } else { 1.0 };
            let (parallax, za, zb, depth_size, has) = match terms {
                Some((sx, za, zb, depth_size)) => (-side * half * sx * 0.5, za, zb, depth_size, 1u32),
                None => (0.0, 0.0, 1.0, [1.0, 1.0], 0u32),
            };
            let constants: [u32; 11] = [
                (size[0] as f32).to_bits(),
                (size[1] as f32).to_bits(),
                depth_size[0].to_bits(),
                depth_size[1].to_bits(),
                parallax.to_bits(),
                inv_convergence.to_bits(),
                za.to_bits(),
                zb.to_bits(),
                max_shift.to_bits(),
                has,
                max_nearness.to_bits(),
            ];
            barrier(list, &e.eyes[eye], D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
            let target = e.rtv(eye);
            list.SetDescriptorHeaps(&[Some(e.heap.clone())]);
            list.SetGraphicsRootSignature(&e.root);
            list.SetPipelineState(&e.pipeline);
            list.SetGraphicsRootDescriptorTable(0, e.gpu(SLOT_SCENE));
            // Without depth the shader reads only the scene; the table still needs a valid view.
            list.SetGraphicsRootDescriptorTable(1, e.gpu(depth.as_ref().map_or(SLOT_SCENE, |(_, slot)| *slot)));
            list.SetGraphicsRoot32BitConstants(2, constants.len() as u32, constants.as_ptr().cast(), 0);
            list.OMSetRenderTargets(1, Some(&target), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: size[0] as f32,
                Height: size[1] as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
            list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
            list.DrawInstanced(3, 1, 0, 0);
            // The HUD and menus over each eye, unshifted (at the screen's depth).
            for (plane, viewed) in planes {
                crate::planes::record(host, list, &e.eyes[eye], size, format, plane, *viewed, true);
            }
            barrier(list, &e.eyes[eye], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        }
        if let Some((i, _)) = &depth {
            barrier(
                list,
                &i.depth,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            );
        }
    }
    static SAID: AtomicBool = AtomicBool::new(false);
    // Said again when the zero-parallax distance changes (head-look placing the picture, or not).
    static SAID_CONVERGENCE: AtomicU32 = AtomicU32::new(u32::MAX);
    let changed = depth.is_some() && SAID_CONVERGENCE.swap(inv_convergence.to_bits(), Ordering::Relaxed) != inv_convergence.to_bits();
    if !SAID.swap(true, Ordering::Relaxed) || (depth.is_some() != HAD_DEPTH.swap(depth.is_some(), Ordering::Relaxed)) || changed {
        match (&depth, terms) {
            (Some((i, _)), Some((sx, a, b, _))) => tracing::info!(
                ipd = ipd_metres(Some(&vr)), near = i.near, far = i.far, fov_deg = i.fov.to_degrees(), inverted = i.depth_inverted,
                render = ?i.render, sx, a, b, inv_convergence, max_shift, max_nearness, "vr: stereo eyes from depth"
            ),
            _ => tracing::info!(why, "vr: stereo eyes flat (no depth this frame)"),
        }
    }
    FRESH.store(true, Ordering::Release);
    let hold: Box<dyn std::any::Any + Send> = Box::new((e.scene.clone(), e.eyes.clone(), inputs.map(|i| i.hold)));
    Some(hold)
}

static HAD_DEPTH: AtomicBool = AtomicBool::new(false);

/// Free look: where the title's HUD (its crosshair above all) belongs in the
/// picture now shown, as a shift from the centre in half-pictures (right
/// and down are positive). The title draws the HUD about the centre of its
/// picture, which is where the aim points only while the head looks along
/// it; turned away, the HUD goes with the aim. `None` when free look is
/// off, `LARP_VR_HUD_FOLLOWS_AIM=0`, or there is no camera to go by.
pub(crate) fn hud_shift() -> Option<[f32; 2]> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !enabled() || aim_mode() || !*ON.get_or_init(|| !["0", "off", "false", "no"].iter().any(|v| env_is("LARP_VR_HUD_FOLLOWS_AIM", v))) {
        return None;
    }
    let look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    if !look.driving {
        return None;
    }
    // The camera of the picture being drawn: the one submitted and not yet placed (a plain
    // present draws its HUD before the picture is placed), else the one last placed.
    let cam = look.submitted.or(look.placed).filter(|c| c.at.elapsed().as_millis() < 400)?;
    let arm = crate::vr_input::hand_given();
    // The camera's heading from the aim's, its pitch, and the aim's pitch.
    let (h, hp, ap) = (wrap(cam.head_yaw? - look.forward - arm[0]), cam.head_pitch?, look.aim_pitch);
    // The aim's direction in the camera's own axes (right, up, forward), then onto the picture.
    let right = ap.cos() * h.sin();
    let up = ap.sin() * hp.cos() - ap.cos() * h.cos() * hp.sin();
    let forward = ap.cos() * h.cos() * hp.cos() + ap.sin() * hp.sin();
    if forward < 0.15 {
        // Looking away from the aim altogether: the HUD is out of the picture.
        return Some([4.0, 0.0]);
    }
    let half_v = (cam.fov * 0.5).tan();
    let half_h = half_v * cam.aspect;
    if !(half_v.is_finite() && half_v > 0.01 && half_h.is_finite() && half_h > 0.01) {
        return None;
    }
    // The head turned left puts the aim to the right; the head up puts it below.
    Some([right / forward / half_h, -up / forward / half_v])
}
