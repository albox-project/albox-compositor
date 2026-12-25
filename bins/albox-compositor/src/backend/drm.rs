use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Instant;

use albox_compositor_core::pacing::FlipLog;
use albox_compositor_core::scanout::{opaque_layer, scanout_formats, self_test, ScanoutRules};
use albox_compositor_core::{AlboxState, RenderOutcome, RenderTarget, ScanoutOffer};
use smithay::backend::allocator::dmabuf::AsDmabuf;
use smithay::backend::allocator::format::get_opaque;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Buffer, Format, Fourcc, Modifier};
use smithay::backend::drm::compositor::{FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::gbm::framebuffer_from_dmabuf;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmDeviceNotifier, DrmNode};
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::{Element, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::ImportDma;
use smithay::reexports::drm::control::connector::{Interface, State as ConnectorState};
use smithay::reexports::drm::control::{Device as DrmControlDevice, ModeTypeFlags};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::DeviceFd;

use super::shell_element::{ErrorLayer, ShellElement, SurfaceElement};

type Alloc = GbmAllocator<DrmDeviceFd>;
type Exporter = GbmFramebufferExporter<DrmDeviceFd>;
type Output = DrmOutput<Alloc, Exporter, u64, DrmDeviceFd>;
type Manager = DrmOutputManager<Alloc, Exporter, u64, DrmDeviceFd>;

const PREFERRED_SCANOUT_CODES: [Fourcc; 6] = [
    Fourcc::Xrgb8888,
    Fourcc::Argb8888,
    Fourcc::Rgb565,
    Fourcc::Xrgb2101010,
    Fourcc::Argb2101010,
    Fourcc::Yuyv,
];

pub struct DrmBoard {
    card: PathBuf,
    gpu_device: PathBuf,
    gpu_dev_t: u64,
    crtc: smithay::reexports::drm::control::crtc::Handle,
    mode: smithay::reexports::drm::control::Mode,
    connector_name: String,
    manager: Manager,
    output: Output,
    renderer: GlesRenderer,
    format: Format,
    start: Instant,
    flip_id: u64,
    pending_flip: Option<u64>,
    pending_kind: Option<&'static str>,
    /// Frame callbacks sent for the pending flip, for its completion line.
    pending_callbacks: usize,
    pending_direct: bool,
    /// The pending flip has its line on stdout, so its completion gets one too.
    pending_logged: bool,
    flip_log: FlipLog,
    size: (u32, u32),
    /// The display takes GPU buffers, so a fullscreen app can skip the copy.
    scanout_ready: bool,
    error_layer: ErrorLayer,
}

impl DrmBoard {
    pub fn new(
        card: &Path,
        drm_fd: OwnedFd,
        state: &mut AlboxState,
        dh: &DisplayHandle,
        flip_id: u64,
    ) -> Result<(Self, DrmDeviceNotifier), String> {
        let device_fd = DrmDeviceFd::new(DeviceFd::from(drm_fd));
        let (device, notifier) =
            DrmDevice::new(device_fd.clone(), true).map_err(|e| format!("DrmDevice: {e}"))?;
        let resources = device
            .resource_handles()
            .map_err(|e| format!("DRM resources: {e}"))?;
        let mut found = None;
        for handle in resources.connectors() {
            let info = device
                .get_connector(*handle, true)
                .map_err(|e| format!("connector probe: {e}"))?;
            if info.state() != ConnectorState::Connected
                || !matches!(info.interface(), Interface::HDMIA | Interface::HDMIB)
            {
                continue;
            }
            let modes = info.modes();
            if modes.is_empty() {
                return Err(format!("{} has no HDMI modes", info));
            }
            let preferred = modes
                .iter()
                .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
                .copied();
            let mode = select_mode(modes, preferred)?;
            println!(
                "BOARD_DRM_HDMI connector={} modes={} mode={}x{}@{} preferred_flag={}",
                info,
                modes.len(),
                mode.size().0,
                mode.size().1,
                mode.vrefresh(),
                preferred
                    .map(|candidate| candidate == mode)
                    .unwrap_or(false)
            );
            for candidate in modes {
                println!(
                    "BOARD_DRM_MODE_AVAILABLE connector={} mode={}x{}@{} preferred={}",
                    info,
                    candidate.size().0,
                    candidate.size().1,
                    candidate.vrefresh(),
                    candidate.mode_type().contains(ModeTypeFlags::PREFERRED)
                );
            }
            let crtc = info
                .current_encoder()
                .and_then(|encoder| device.get_encoder(encoder).ok())
                .and_then(|encoder| encoder.crtc())
                .or_else(|| {
                    let encoder = info
                        .encoders()
                        .iter()
                        .find_map(|e| device.get_encoder(*e).ok())?;
                    resources
                        .filter_crtcs(encoder.possible_crtcs())
                        .first()
                        .copied()
                })
                .ok_or_else(|| format!("no CRTC available for {}", info))?;
            found = Some((*handle, crtc, mode, info.to_string()));
            break;
        }
        let (connector, crtc, mode, connector_name) =
            found.ok_or_else(|| "no connected HDMI connector".to_string())?;

        let planes = device
            .planes(&crtc)
            .map_err(|e| format!("DRM planes for {:?}: {e}", crtc))?;
        let primary = planes
            .primary
            .first()
            .ok_or_else(|| format!("no primary DRM plane for {:?}", crtc))?;
        println!(
            "BOARD_DRM_PLANE handle={:?} fourccs={}",
            primary.handle,
            primary
                .formats
                .iter()
                .map(|format| format.code.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );

        let gbm = GbmDevice::new(device_fd.clone()).map_err(|e| format!("GBM device: {e}"))?;
        let node = DrmNode::from_path(card).map_err(|e| format!("DRM node: {e}"))?;
        let exporter = GbmFramebufferExporter::new(gbm.clone(), Some(node));
        let mut allocator = GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );

        let egl_device = EGLDevice::enumerate()
            .map_err(|e| format!("EGL enumerate: {e}"))?
            .into_iter()
            .find(|device| {
                device.drm_device_path().ok().as_deref() == Some(card)
                    || device.render_device_path().ok().as_deref() == Some(card)
            })
            .or_else(|| {
                EGLDevice::enumerate()
                    .ok()
                    .and_then(|list| list.into_iter().next())
            })
            .ok_or_else(|| format!("no EGL device matches {}", card.display()))?;
        let drm_node_path = egl_device.drm_device_path().ok();
        let render_node_path = egl_device.render_device_path().ok();
        println!(
            "BOARD_DRM_EGL_DEVICE drm={:?} render={:?} display_card={}",
            drm_node_path,
            render_node_path,
            card.display()
        );
        let gpu_device = render_node_path
            .clone()
            .or_else(|| drm_node_path.clone())
            .ok_or_else(|| {
                format!(
                    "EGL device exposes no DRM/render node for feedback; card={}",
                    card.display()
                )
            })?;
        let gpu_node = DrmNode::from_path(&gpu_device)
            .map_err(|e| format!("GPU DRM node {}: {e}", gpu_device.display()))?;
        let gpu_dev_t = gpu_node.dev_id();
        println!(
            "BOARD_DRM_GPU_DEVICE display_card={} gpu_render_node={} dev_t={}",
            card.display(),
            gpu_device.display(),
            gpu_dev_t
        );
        let egl_display =
            unsafe { EGLDisplay::new(egl_device) }.map_err(|e| format!("EGL display: {e}"))?;
        let (egl_major, egl_minor) = egl_display.get_egl_version();
        println!(
            "BOARD_DRM_EGL version={egl_major}.{egl_minor} extensions={}",
            egl_display.extensions().len()
        );
        let context = EGLContext::new(&egl_display).map_err(|e| format!("EGL context: {e}"))?;
        let mut renderer =
            unsafe { GlesRenderer::new(context) }.map_err(|e| format!("GLES renderer: {e}"))?;
        println!("BOARD_EGL_GLES_RENDERER_READY");

        let render_formats: Vec<Format> = egl_display
            .dmabuf_render_formats()
            .iter()
            .copied()
            .collect();
        println!(
            "BOARD_DRM_EGL_FORMATS formats={}",
            render_formats
                .iter()
                .map(|format| format.code.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );

        let scanout_codes = scanout_candidates(&primary.formats, &render_formats);
        if scanout_codes.is_empty() {
            return Err(format!(
                "no primary-plane/EGL renderable format intersection: plane={:?} egl={:?}",
                primary
                    .formats
                    .iter()
                    .map(|format| format.code.to_string())
                    .collect::<Vec<_>>(),
                render_formats
                    .iter()
                    .map(|format| format.code.to_string())
                    .collect::<Vec<_>>()
            ));
        }
        println!(
            "BOARD_DRM_FORMAT_CANDIDATES codes={}",
            scanout_codes
                .iter()
                .map(|code| code.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );

        let size = (u32::from(mode.size().0), u32::from(mode.size().1));
        let import_formats = renderer.dmabuf_formats();
        let formats = scanout_formats(&primary.formats, &import_formats);
        let rules = if formats.is_empty() {
            Err("no common LINEAR format".to_string())
        } else {
            test_scanout(
                &device_fd,
                &gbm,
                &mut allocator,
                &gpu_device,
                size,
                scanout_codes[0],
            )
        };
        let scanout_ready = rules.is_ok();
        match &rules {
            Ok(rules) => println!(
                "BOARD_DRM_SCANOUT ready=true line_length={} formats={}",
                rules.line_length,
                formats
                    .iter()
                    .map(|format| format.code.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Err(reason) => println!("BOARD_DRM_SCANOUT ready=false reason={reason:?}"),
        }
        let offer = rules.ok().map(|rules| ScanoutOffer {
            node,
            rules,
            formats,
        });
        state
            .init_dmabuf(dh, import_formats, &gpu_device, gpu_dev_t, offer)
            .map_err(|error| format!("dmabuf global: {error}"))?;
        let output_mode = smithay::output::Mode {
            size: smithay::utils::Size::from((size.0 as i32, size.1 as i32)),
            refresh: (mode.vrefresh() * 1000) as i32,
        };
        let output = smithay::output::Output::new(
            connector_name.clone(),
            smithay::output::PhysicalProperties {
                size: smithay::utils::Size::from((size.0 as i32, size.1 as i32)),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "Albox".into(),
                model: "HDMI".into(),
            },
        );
        output.change_current_state(Some(output_mode), None, None, None);
        output.set_preferred(output_mode);
        let _ = output.create_global::<AlboxState>(dh);
        state.configure_output(size, mode.vrefresh() * 1000);

        let mut manager = Manager::new(
            device,
            allocator,
            exporter,
            Some(gbm),
            scanout_codes,
            render_formats,
        );
        let elements = DrmOutputRenderElements::<GlesRenderer, ShellElement>::new();
        let drm_output = manager
            .initialize_output(
                crtc,
                mode,
                &[connector],
                &output,
                None,
                &mut renderer,
                &elements,
            )
            .map_err(|e| {
                format!(
                    "initialize HDMI output card={} crtc={:?} connector={} mode={}x{}@{}: {e}",
                    card.display(),
                    crtc,
                    connector_name,
                    size.0,
                    size.1,
                    mode.vrefresh()
                )
            })?;
        let actual_code = drm_output.format();
        let actual_format = Format {
            code: actual_code,
            modifier: smithay::backend::allocator::Modifier::Invalid,
        };
        println!(
            "BOARD_DRM_FORMAT_SELECTED code={} requested_modifier={:?}",
            actual_code, actual_format.modifier
        );

        let board = Self {
            card: card.to_path_buf(),
            gpu_device: gpu_device.clone(),
            gpu_dev_t,
            crtc,
            mode,
            connector_name,
            manager,
            output: drm_output,
            renderer,
            format: actual_format,
            start: Instant::now(),
            flip_id,
            pending_flip: None,
            pending_kind: None,
            pending_callbacks: 0,
            pending_direct: false,
            pending_logged: false,
            flip_log: FlipLog::default(),
            size,
            scanout_ready,
            error_layer: ErrorLayer::default(),
        };
        board.log_state();
        Ok((board, notifier))
    }

    pub fn mode_size(&self) -> (u32, u32) {
        self.size
    }

    pub fn mode_refresh(&self) -> u32 {
        self.mode.vrefresh() * 1000
    }

    pub fn connector_name(&self) -> String {
        self.connector_name.clone()
    }

    fn log_state(&self) {
        println!(
            "BOARD_DRM_MODE connector={} crtc={:?} mode={}x{}@{} code={} modifier={:?}",
            self.connector_name,
            self.crtc,
            self.size.0,
            self.size.1,
            self.mode.vrefresh(),
            self.output.format(),
            self.format.modifier
        );
    }

    pub fn vblank(&mut self, crtc: smithay::reexports::drm::control::crtc::Handle) -> bool {
        crtc == self.crtc && self.pending_flip.is_some()
    }

    pub fn flip_pending(&self) -> bool {
        self.pending_flip.is_some()
    }

    pub fn force_repaint(
        &mut self,
        state: &mut AlboxState,
        dh: &mut DisplayHandle,
    ) -> Result<RenderOutcome, String> {
        self.output.reset_buffers();
        self.render_and_queue(state, dh)
    }

    pub fn reprobe(&mut self) -> Result<(), String> {
        self.manager
            .activate(true)
            .map_err(|e| format!("DRM activate: {e}"))?;
        self.log_state();
        Ok(())
    }

    /// Render the scene and queue a flip. Frame callbacks are sent as soon as
    /// the frame is rendered, so clients draw while the GPU finishes.
    pub fn render_and_queue(
        &mut self,
        state: &mut AlboxState,
        dh: &mut DisplayHandle,
    ) -> Result<RenderOutcome, String> {
        if self.pending_flip.is_some() {
            return Ok(RenderOutcome::Empty);
        }
        if state.pacing.debug_on() {
            state.pacing.on_render_start(Instant::now());
        }
        let surfaces = state.mapped_surfaces();
        let size = (self.size.0 as i32, self.size.1 as i32);
        let error = self.error_layer.elements(&mut self.renderer, state, size);
        let error_shown = error.is_some();
        let mut elements: Vec<ShellElement> = error.unwrap_or_default();
        let selected = state.selected_app_snapshot();
        let mut app_rendered = false;
        for surface in &surfaces {
            let rendered =
                render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                    &mut self.renderer,
                    surface,
                    (0, 0),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                );
            if state.pacing.debug_on() {
                println!(
                    "BOARD_DRM_RENDER_ELEMENTS surface={:?} elements={}",
                    surface,
                    rendered.len()
                );
            }
            let is_app = selected
                .as_ref()
                .is_some_and(|(selected, _, _)| selected == surface);
            if !rendered.is_empty() && is_app {
                app_rendered = true;
            }
            let opaque = if is_app && self.scanout_ready {
                let layers: Vec<_> = rendered
                    .iter()
                    .map(|layer| layer.geometry(1.0.into()))
                    .collect();
                opaque_layer(&layers, size.into())
            } else {
                None
            };
            elements.extend(rendered.into_iter().enumerate().map(|(index, inner)| {
                ShellElement::from(SurfaceElement {
                    inner,
                    opaque: opaque == Some(index),
                })
            }));
        }
        let kind = if error_shown {
            "ERROR_SCREEN"
        } else if elements.is_empty() {
            "CLEAR_ONLY"
        } else {
            "CLIENT_CONTENT"
        };
        // Counts the prints above for the debug tick statistics; no-op unless debug is on.
        state.pacing.add_stdout_lines(surfaces.len() as u64);
        let flags = if self.scanout_ready {
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        } else {
            FrameFlags::empty()
        };
        let frame = self
            .output
            .render_frame(&mut self.renderer, &elements, [0.0, 0.0, 0.0, 1.0], flags)
            .map_err(|e| format!("render_frame: {e}"))?;
        state.pacing.on_render(frame.is_empty);
        if frame.is_empty {
            return Ok(RenderOutcome::Empty);
        }
        let time = self.elapsed_millis();
        let callbacks = state.present_frame(time);
        // A client that cannot be written to is dropped by the next dispatch.
        let _ = dh.flush_clients();
        if callbacks > 0 && state.pacing.debug_on() {
            state.pacing.on_callbacks_flushed(Instant::now());
        }
        let direct = matches!(frame.primary_element, PrimaryPlaneElement::Element(_));
        if frame.needs_sync() {
            if let PrimaryPlaneElement::Swapchain(swapchain) = &frame.primary_element {
                let started = Instant::now();
                swapchain
                    .sync
                    .wait()
                    .map_err(|e| format!("swapchain sync: {e}"))?;
                if state.pacing.debug_on() {
                    state.pacing.on_sync(started.elapsed());
                }
            }
        }
        drop(frame);
        self.flip_id += 1;
        let id = self.flip_id;
        if let Err(error) = self.output.queue_frame(id) {
            state.queue_app_flip(id, app_rendered, false);
            return Err(format!("queue_frame id={id}: {error}"));
        }
        state.queue_app_flip(id, !error_shown && app_rendered, true);
        if state.pacing.debug_on() {
            state.pacing.on_queue(Instant::now());
            state.pacing.add_stdout_lines(1);
        }
        self.pending_flip = Some(id);
        self.pending_kind = Some(kind);
        self.pending_callbacks = callbacks;
        self.pending_direct = direct;
        self.pending_logged = self.flip_log.wants(kind, state.pacing.debug_on());
        if self.pending_logged {
            println!(
                "BOARD_DRM_FLIP_QUEUED id={id} kind={kind} elements={} connector={}",
                elements.len(),
                self.connector_name
            );
        }
        Ok(RenderOutcome::Queued)
    }

    pub fn complete_flip(&mut self, state: &mut AlboxState) -> Result<bool, String> {
        if self.pending_flip.is_none() {
            return Ok(false);
        }
        match self.output.frame_submitted() {
            Ok(Some(id)) => {
                if self.pending_flip != Some(id) {
                    state.complete_app_flip(id, false);
                    self.pending_flip = None;
                    self.pending_kind = None;
                    return Err(format!("unexpected flip id={id}"));
                }
                state.complete_app_flip(id, true);
                self.pending_flip = None;
                let kind = self.pending_kind.take().unwrap_or("UNKNOWN");
                let callbacks = self.pending_callbacks;
                if self.pending_logged {
                    println!("BOARD_DRM_FLIP_COMPLETE id={id} kind={kind} callbacks={callbacks}");
                }
                if state.pacing.debug_on() {
                    state.pacing.add_stdout_lines(1);
                    state
                        .pacing
                        .on_flip(Instant::now(), id, kind, self.pending_direct);
                }
                if kind == "CLIENT_CONTENT" {
                    state.shared.record(format!("client_content_flip:{id}"));
                }
                Ok(true)
            }
            Ok(None) => {
                self.pending_flip = None;
                self.pending_kind = None;
                state.complete_app_flip(0, false);
                Err("flip completed without a pending frame".into())
            }
            Err(error) => {
                self.pending_flip = None;
                self.pending_kind = None;
                state.complete_app_flip(0, false);
                Err(format!("frame_submitted: {error}"))
            }
        }
    }

    pub fn gpu_device(&self) -> &Path {
        &self.gpu_device
    }

    pub fn gpu_dev_t(&self) -> u64 {
        self.gpu_dev_t
    }

    pub fn next_flip_id(&self) -> u64 {
        self.flip_id
    }

    pub fn elapsed_millis(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub fn teardown(mut self) {
        self.manager.pause();
        println!(
            "BOARD_DRM_TEARDOWN connector={} card={}",
            self.connector_name,
            self.card.display()
        );
    }
}

/// Check that the display takes a full set of screen-size buffers from the GPU.
/// Without an IOMMU in front of the display it refuses them.
fn test_scanout(
    display: &DrmDeviceFd,
    display_gbm: &GbmDevice<DrmDeviceFd>,
    display_allocator: &mut Alloc,
    gpu_device: &Path,
    (width, height): (u32, u32),
    code: Fourcc,
) -> Result<ScanoutRules, String> {
    let line_length = display_allocator
        .create_buffer(width, height, code, &[Modifier::Linear])
        .map_err(|e| format!("display buffer: {e}"))?
        .stride();
    let gpu = std::fs::File::options()
        .read(true)
        .write(true)
        .open(gpu_device)
        .map_err(|e| format!("open {}: {e}", gpu_device.display()))?;
    let gpu = GbmDevice::new(gpu).map_err(|e| format!("GPU GBM device: {e}"))?;
    let mut gpu = GbmAllocator::new(gpu, GbmBufferFlags::RENDERING);
    let mut reason = "line length".to_string();
    let ready = self_test(line_length, || {
        let mut import = || {
            let buffer = gpu
                .create_buffer(width, height, Fourcc::Xrgb8888, &[Modifier::Linear])
                .map_err(|e| format!("GPU buffer: {e}"))?;
            if buffer.format().modifier != Modifier::Linear {
                return Err("GPU buffer is not LINEAR".to_string());
            }
            let dmabuf = buffer.export().map_err(|e| format!("export: {e}"))?;
            let framebuffer = framebuffer_from_dmabuf(display, display_gbm, &dmabuf, true, false)
                .map_err(|e| format!("framebuffer: {e:?}"))?;
            let stride = buffer.stride();
            Ok(((framebuffer, buffer), stride))
        };
        import().map_err(|error| reason = error).ok()
    });
    if ready {
        Ok(ScanoutRules {
            size: (width, height),
            line_length,
        })
    } else {
        Err(reason)
    }
}

/// The board as the render gate sees it.
pub struct BoardTarget<'a> {
    pub drm: &'a mut DrmBoard,
    pub dh: DisplayHandle,
}

impl RenderTarget for BoardTarget<'_> {
    fn flip_pending(&self) -> bool {
        self.drm.flip_pending()
    }

    fn render(&mut self, state: &mut AlboxState) -> Result<RenderOutcome, String> {
        self.drm.render_and_queue(state, &mut self.dh)
    }

    fn reset_buffers(&mut self) {
        self.drm.output.reset_buffers();
    }
}

fn select_mode(
    modes: &[smithay::reexports::drm::control::Mode],
    preferred: Option<smithay::reexports::drm::control::Mode>,
) -> Result<smithay::reexports::drm::control::Mode, String> {
    if let Ok(request) = std::env::var("ALBOX_DRM_MODE") {
        let mut parts = request.split('@');
        let size = parts.next().unwrap_or_default();
        let refresh = parts.next();
        if parts.next().is_some() {
            return Err(format!("ALBOX_DRM_MODE invalid: {request}"));
        }
        let mut dimensions = size.split('x');
        let width: u16 = dimensions
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| format!("ALBOX_DRM_MODE invalid width: {request}"))?;
        let height: u16 = dimensions
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| format!("ALBOX_DRM_MODE invalid height: {request}"))?;
        if dimensions.next().is_some() {
            return Err(format!("ALBOX_DRM_MODE invalid: {request}"));
        }
        let hz = refresh
            .map(|value| {
                value
                    .parse::<u16>()
                    .map_err(|_| format!("ALBOX_DRM_MODE invalid refresh: {request}"))
            })
            .transpose()?;
        let matches: Vec<_> = modes
            .iter()
            .copied()
            .filter(|mode| {
                mode.size().0 == width
                    && mode.size().1 == height
                    && hz
                        .map(|hz| mode.vrefresh() == u32::from(hz))
                        .unwrap_or(true)
            })
            .collect();
        if matches.len() != 1 {
            return Err(format!(
                "ALBOX_DRM_MODE {request} matched {} modes; available={}",
                matches.len(),
                modes
                    .iter()
                    .map(|mode| format!("{}x{}@{}", mode.size().0, mode.size().1, mode.vrefresh()))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        println!("BOARD_DRM_MODE_OVERRIDE request={request}");
        return Ok(matches[0]);
    }
    preferred
        .or_else(|| {
            modes
                .iter()
                .max_by_key(|mode| {
                    (
                        u32::from(mode.size().0) * u32::from(mode.size().1),
                        mode.vrefresh(),
                    )
                })
                .copied()
        })
        .ok_or_else(|| "no HDMI mode available".to_string())
}

fn scanout_candidates(
    plane_formats: &smithay::backend::allocator::format::FormatSet,
    render_formats: &[Format],
) -> Vec<Fourcc> {
    let mut codes = Vec::new();
    for code in PREFERRED_SCANOUT_CODES {
        let opaque = get_opaque(code);
        let matches = plane_formats.iter().any(|format| format.code == code)
            && render_formats
                .iter()
                .any(|format| format.code == code || Some(format.code) == opaque);
        if matches && !codes.contains(&code) {
            codes.push(code);
        }
    }
    for format in render_formats {
        let code = format.code;
        if plane_formats.iter().any(|plane| plane.code == code) && !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes
}
