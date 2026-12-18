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
//! The picture reaches the headset only on the presentation paths that come
//! through [`crate::host::Host::present`]'s own copy: with DLSS or XeSS frame
//! generation on, the generator presents and the headset shows nothing (a
//! warning says so once). Turn frame generation off for the headset.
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
//! field of view (`projection`, for when the game camera follows the head:
//! the pose of each picture is the one given by [`set_frame_pose`], else
//! the head's when it is handed over). See `DESIGN-stereo-v1.md`.
//! - `LARP_VR_IPD` eye distance in metres (default: the headset's, else 0.064).
//! - `LARP_VR_STEREO_SCALE` game units per metre (default 1.0).
//! - `LARP_VR_STEREO_CONVERGENCE` screen mode: the game distance (metres)
//!   that sits on the screen (default 4.0).
//! - `LARP_VR_STEREO_MAX` the most parallax, a share of the width (default 0.04).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
pub(crate) fn enabled() -> bool {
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

/// The head pose (in the session's LOCAL space: orientation x, y, z, w and
/// position) the title's camera was set from for the frame being drawn,
/// from head-look. The projection layer shows the next picture there.
#[allow(dead_code)]
pub(crate) fn set_frame_pose(orientation: [f32; 4], position: [f32; 3]) {
    *FRAME_POSE.lock().unwrap_or_else(|e| e.into_inner()) = Some(xr::Posef {
        orientation: xr::Quaternionf { x: orientation[0], y: orientation[1], z: orientation[2], w: orientation[3] },
        position: xr::Vector3f { x: position[0], y: position[1], z: position[2] },
    });
}

static FRAME_POSE: Mutex<Option<xr::Posef>> = Mutex::new(None);

/// Said once when frame generation presents and the headset gets nothing.
pub(crate) fn note_frame_generation() {
    if !enabled() {
        return;
    }
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!("vr: frame generation presents on its own, the headset screen gets no pictures; turn frame generation off for VR");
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
    swapchain: xr::Swapchain<xr::D3D12>,
    images: Vec<ID3D12Resource>,
    /// One eye's size; the swapchain is `eyes` times as wide.
    width: u32,
    height: u32,
    eyes: u32,
    /// Projection layer: where each eye was for the picture last handed over.
    views: Option<[xr::View; 2]>,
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
}

// SAFETY: D3D12 objects are free-threaded; the swapchain is used under the mutex only.
unsafe impl Send for Screen {}

struct Vr {
    session: xr::Session<xr::D3D12>,
    /// The swapchain's format (an sRGB one).
    format: DXGI_FORMAT,
    root: ID3D12RootSignature,
    space: xr::Space,
    /// The eyes as the runtime last located them (stereo only), and their distance.
    latest: Mutex<Option<[xr::View; 2]>>,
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
    let root = root_signature(device)?;
    let vr = Arc::new(Vr {
        session,
        format,
        root,
        space,
        latest: Mutex::new(None),
        ipd: AtomicU32::new(0),
        screen: Mutex::new(None),
        shown: AtomicBool::new(false),
        running: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        pictures: AtomicU64::new(0),
    });
    let looped = vr.clone();
    std::thread::Builder::new().name("vr frames".into()).spawn(move || {
        if let Err(e) = frames(&looped, instance, waiter, stream) {
            tracing::warn!(error = %e, "vr: the headset's frame loop ended");
        }
        looped.ended.store(true, Ordering::Release);
        looped.running.store(false, Ordering::Release);
    })?;
    tracing::info!(format = format.0, "vr: headset session made; the screen shows once the runtime starts it");
    Ok(vr)
}

/// The headset's frame loop: events, then a frame at the headset's rate
/// with the screen in it.
fn frames(
    vr: &Vr,
    instance: xr::Instance,
    mut waiter: xr::FrameWaiter,
    mut stream: xr::FrameStream<xr::D3D12>,
) -> anyhow::Result<()> {
    let space = &vr.space;
    let distance = env_f32("LARP_VR_DISTANCE", 3.0).max(0.3);
    let width_m = env_f32("LARP_VR_WIDTH", 4.0).max(0.1);
    let lift = env_f32("LARP_VR_HEIGHT", 0.0);
    let mut events = xr::EventDataBuffer::new();
    loop {
        while let Some(event) = instance.poll_event(&mut events)? {
            match event {
                xr::Event::SessionStateChanged(e) => {
                    let state = e.state();
                    tracing::info!(state = ?state, "vr: session state");
                    match state {
                        xr::SessionState::READY => {
                            vr.session.begin(xr::ViewConfigurationType::PRIMARY_STEREO)?;
                            vr.running.store(true, Ordering::Release);
                        }
                        xr::SessionState::STOPPING => {
                            vr.running.store(false, Ordering::Release);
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
        if stereo() {
            match vr.session.locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, frame.predicted_display_time, space) {
                Ok((flags, views)) if views.len() >= 2 && flags.contains(xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID) => {
                    let (a, b) = (views[0].pose.position, views[1].pose.position);
                    let ipd = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt();
                    if ipd.is_finite() && (0.04..0.09).contains(&ipd) {
                        vr.ipd.store(ipd.to_bits(), Ordering::Relaxed);
                    }
                    *vr.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some([views[0], views[1]]);
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(error = %e, "vr: eyes not located"),
            }
        }
        let screen = vr.screen.lock().unwrap_or_else(|e| e.into_inner());
        match screen.as_ref() {
            Some(s) if frame.should_render && vr.shown.load(Ordering::Acquire) => {
                let height_m = width_m * s.height as f32 / s.width as f32;
                let rect = |eye: u32| {
                    xr::SwapchainSubImage::new().swapchain(&s.swapchain).image_rect(xr::Rect2Di {
                        offset: xr::Offset2Di { x: (eye * s.width) as i32, y: 0 },
                        extent: xr::Extent2Di { width: s.width as i32, height: s.height as i32 },
                    })
                };
                let quad = |eye: u32, visibility: xr::EyeVisibility| {
                    xr::CompositionLayerQuad::new()
                        .space(space)
                        .eye_visibility(visibility)
                        .sub_image(rect(eye))
                        .pose(xr::Posef {
                            orientation: xr::Quaternionf::IDENTITY,
                            position: xr::Vector3f { x: 0.0, y: lift, z: -distance },
                        })
                        .size(xr::Extent2Df { width: width_m, height: height_m })
                };
                if s.eyes == 1 {
                    let mono = quad(0, xr::EyeVisibility::BOTH);
                    stream.end(frame.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[&mono])?;
                } else if let (Layer::Projection, Some(views)) = (layer(), s.views.as_ref()) {
                    let projected = [
                        xr::CompositionLayerProjectionView::new().pose(views[0].pose).fov(views[0].fov).sub_image(rect(0)),
                        xr::CompositionLayerProjectionView::new().pose(views[1].pose).fov(views[1].fov).sub_image(rect(1)),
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
        Ok(Screen { swapchain, images, width, height, eyes, views: None, source, mirror, rtvs, rtv_step, srv, pipeline })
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
}

impl Taken {
    /// The list that draws the picture into the image has gone to the
    /// graphics queue (the one the session was made with): hand the image
    /// to the runtime.
    pub(crate) fn release(self) {
        let mut screen = self.vr.screen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = screen.as_mut() {
            if s.eyes == 2 {
                s.views = picture_views(&self.vr);
            }
            match s.swapchain.release_image() {
                Ok(()) => {
                    self.vr.shown.store(true, Ordering::Release);
                    let n = self.vr.pictures.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n % 3000 == 0 {
                        tracing::info!(pictures = n, "vr: pictures handed to the headset");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "vr: swapchain image not released"),
            }
        }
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
) -> Option<Taken> {
    if !enabled() {
        return None;
    }
    let vr = vr(device, queue)?;
    if !vr.running.load(Ordering::Acquire) {
        return None;
    }
    let eyes = if stereo() { 2 } else { 1 };
    // This present's eye pictures, if the stereo pass made them.
    let fresh = eyes == 2 && FRESH.swap(false, Ordering::AcqRel);
    let mut guard = vr.screen.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|s| (s.width, s.height, s.eyes, s.source) != (size[0], size[1], eyes, format)) {
        // Another size or format: a new swapchain. The loop shows nothing until it has a picture.
        vr.shown.store(false, Ordering::Release);
        *guard = None;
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
    let index = match s.swapchain.acquire_image() {
        Ok(i) => i as usize,
        Err(e) => {
            tracing::debug!(error = %e, "vr: no swapchain image");
            return None;
        }
    };
    if let Err(e) = s.swapchain.wait_image(xr::Duration::from_nanos(100_000_000)) {
        // An acquired image must still be released; this one shows what it held.
        tracing::debug!(error = %e, "vr: swapchain image not ready in time");
        let _ = s.swapchain.release_image();
        return None;
    }
    if index >= s.images.len() {
        let _ = s.swapchain.release_image();
        return None;
    }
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
    Some(Taken { vr })
}

// ---------------------------------------------------------------------------
// Stereo (`LARP_VR_STEREO=1`): two eye pictures from the scene and its depth.
// ---------------------------------------------------------------------------

/// Set by [`record_eyes`] when this present's eye pictures are made; taken by [`record`].
static FRESH: AtomicBool = AtomicBool::new(false);

/// The title's last field of view (vertical, radians) and aspect, for the projection layer.
static GAME_FOV: Mutex<(f32, f32)> = Mutex::new((1.2, 16.0 / 9.0));

fn game_fov() -> xr::Fovf {
    let (fov, aspect) = *GAME_FOV.lock().unwrap_or_else(|e| e.into_inner());
    let v = fov * 0.5;
    let h = (v.tan() * aspect).atan();
    xr::Fovf { angle_left: -h, angle_right: h, angle_up: v, angle_down: -v }
}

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

/// Where the eyes were for the picture being handed over: from head-look's
/// pose if it gave one, else the head as the runtime last located it.
fn picture_views(vr: &Vr) -> Option<[xr::View; 2]> {
    let fov = game_fov();
    if let Some(head) = FRAME_POSE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let q = head.orientation;
        // The head's right axis: the quaternion applied to (1, 0, 0).
        let right = [1.0 - 2.0 * (q.y * q.y + q.z * q.z), 2.0 * (q.x * q.y + q.w * q.z), 2.0 * (q.x * q.z - q.w * q.y)];
        let half = ipd_metres(Some(vr)) * 0.5;
        let eye = |sign: f32| xr::View {
            pose: xr::Posef {
                orientation: q,
                position: xr::Vector3f {
                    x: head.position.x + sign * half * right[0],
                    y: head.position.y + sign * half * right[1],
                    z: head.position.z + sign * half * right[2],
                },
            },
            fov,
        };
        return Some([eye(-1.0), eye(1.0)]);
    }
    let latest = *vr.latest.lock().unwrap_or_else(|e| e.into_inner());
    latest.map(|views| views.map(|v| xr::View { pose: v.pose, fov }))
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
    return clamp((d + za) / zb, 0.0, 1000.0);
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
    const int N = 48;
    float stepu = 2.0 * max_shift / N;
    float tolerance = 0.6 * stepu + 1.0 / out_size.x;
    float best = -1.0;
    float farthest = 1000.0;
    [loop] for (int i = 0; i <= N; i++) {
        float u = uv.x - max_shift + stepu * i;
        float n = nearness_at(u, uv.y);
        farthest = min(farthest, n);
        if (abs(u + shift_of(n) - uv.x) <= tolerance && n > best) {
            best = n;
        }
    }
    // A hole (behind a near thing) takes the background.
    float n = best >= 0.0 ? best : farthest;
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
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 10 },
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
) -> Option<Box<dyn std::any::Any + Send>> {
    if !stereo() {
        return None;
    }
    let vr = match &*STATE.lock().unwrap_or_else(|e| e.into_inner()) {
        State::Ready(vr) if vr.running.load(Ordering::Acquire) => vr.clone(),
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
    let inputs = crate::dlssfg::peek_for_vr();
    let depth = inputs.as_ref().and_then(|i| {
        // SAFETY: a live resource.
        let desc = unsafe { i.depth.GetDesc() };
        let viewed = depth_view_format(desc.Format)?;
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
    if let Some((i, _)) = &depth {
        *GAME_FOV.lock().unwrap_or_else(|e| e.into_inner()) = (i.view.fov, i.view.aspect);
    }
    // Parallax terms. Z (game units) = zb / (d + za); an eye `half` metres to the
    // side sees a point at Z moved by -side * half * scale * sx / (2 Z) of the width.
    let scale = env_f32("LARP_VR_STEREO_SCALE", 1.0).max(0.0);
    let convergence = env_f32("LARP_VR_STEREO_CONVERGENCE", 4.0).max(0.1);
    let max_shift = env_f32("LARP_VR_STEREO_MAX", 0.04).clamp(0.0, 0.2);
    let inv_convergence = if layer() == Layer::Projection { 0.0 } else { 1.0 / (convergence * scale.max(1e-3)) };
    let half = ipd_metres(Some(&vr)) * 0.5 * scale;
    let terms = depth.as_ref().map(|(i, _)| {
        let v = &i.view;
        (v.to_clip[0][0] as f32, v.to_clip[2][2] as f32, v.to_clip[3][2] as f32, [i.render[0] as f32, i.render[1] as f32])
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
            let constants: [u32; 10] = [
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
    if !SAID.swap(true, Ordering::Relaxed) || (depth.is_some() != HAD_DEPTH.swap(depth.is_some(), Ordering::Relaxed)) {
        tracing::info!(depth = depth.is_some(), ipd = ipd_metres(Some(&vr)), "vr: stereo eyes {}", if depth.is_some() { "from depth" } else { "flat (no depth this frame)" });
    }
    FRESH.store(true, Ordering::Release);
    let hold: Box<dyn std::any::Any + Send> = Box::new((e.scene.clone(), e.eyes.clone(), inputs.map(|i| i.hold)));
    Some(hold)
}

static HAD_DEPTH: AtomicBool = AtomicBool::new(false);
