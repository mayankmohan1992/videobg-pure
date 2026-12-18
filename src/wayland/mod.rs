//! Wayland layer-shell client: binds the globals nvpaper needs, brings up one
//! background surface per output (with hotplug), learns the compositor's
//! DMA-BUF capabilities, and presents decoded frames as zero-copy `wl_buffer`s.
//!
//! Adapted, single-process and stripped to wallpaper essentials, from the
//! reference layer-shell client recovered from the waywallen git history.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::FileExt;

use anyhow::{bail, Context, Result};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_registry::WlRegistry,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::frame::{source_rect, DmabufImage, Fit};

/// Per-output state, keyed by the `wl_registry` global `name` (a u32).
struct OutputEntry {
    wl_output: WlOutput,
    reg_name: u32,
    name: Option<String>,
    scale: i32,
    fractional_scale_120: u32,
    surface: Option<WlSurface>,
    layer_surface: Option<ZwlrLayerSurfaceV1>,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    logical_size: Option<(u32, u32)>,
    configured: bool,
}

impl OutputEntry {
    fn label(&self) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => n.clone(),
            _ => format!("output-{}", self.reg_name),
        }
    }
}

/// The currently-shown frame: its `wl_buffer` plus the source video dimensions
/// (so a newly-plugged or reconfigured output can re-fit it).
struct Current {
    buffer: WlBuffer,
    src_w: u32,
    src_h: u32,
}

pub struct App {
    qh: QueueHandle<App>,
    compositor: Option<WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    viewporter: Option<WpViewporter>,
    fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,
    _dmabuf_feedback: Option<ZwpLinuxDmabufFeedbackV1>,

    /// DRM (major, minor) of the GPU the compositor imports client buffers on.
    pub main_device: Option<(u32, u32)>,
    format_table: Vec<(u32, u64)>,
    caps: BTreeMap<u32, BTreeSet<u64>>,

    outputs: HashMap<u32, OutputEntry>,

    fit: Fit,
    /// If non-empty, only paint outputs whose connector name is in this list.
    output_filter: Vec<String>,
    /// Backing images kept alive until the compositor releases their `wl_buffer`.
    inflight: HashMap<ObjectId, Box<dyn DmabufImage>>,
    current: Option<Current>,
}

impl App {
    fn new(qh: QueueHandle<App>, fit: Fit, output_filter: Vec<String>) -> Self {
        Self {
            qh,
            compositor: None,
            layer_shell: None,
            dmabuf: None,
            viewporter: None,
            fractional_scale_mgr: None,
            _dmabuf_feedback: None,
            main_device: None,
            format_table: Vec::new(),
            caps: BTreeMap::new(),
            outputs: HashMap::new(),
            fit,
            output_filter,
            inflight: HashMap::new(),
            current: None,
        }
    }

    /// When filtering by output name we can't decide until the name arrives, so
    /// surface creation is deferred to the `wl_output.name` event.
    fn consider_bring_up(&mut self, reg_name: u32) {
        if self.output_filter.is_empty() {
            return; // un-filtered outputs are brought up eagerly in add_output
        }
        let Some(name) = self.outputs.get(&reg_name).and_then(|e| e.name.clone()) else {
            return;
        };
        if self.output_filter.iter().any(|f| f == &name) {
            self.bring_up_surface(reg_name);
        } else {
            log::info!("output {reg_name} ({name}): not in --output list; leaving blank");
        }
    }

    fn add_output(&mut self, registry: &WlRegistry, name: u32, version: u32) {
        if self.outputs.contains_key(&name) {
            return;
        }
        let wl_output = registry.bind::<WlOutput, _, _>(name, version.min(4), &self.qh, name);
        self.outputs.insert(
            name,
            OutputEntry {
                wl_output,
                reg_name: name,
                name: None,
                scale: 1,
                fractional_scale_120: 0,
                surface: None,
                layer_surface: None,
                viewport: None,
                fractional_scale: None,
                logical_size: None,
                configured: false,
            },
        );
        log::info!("output {name}: discovered");
        // Un-filtered: paint every output as soon as it appears. Filtered: wait
        // for its name (wl_output.name) to decide — see consider_bring_up.
        if self.output_filter.is_empty() {
            self.bring_up_surface(name);
        }
    }

    fn bring_up_surface(&mut self, reg_name: u32) {
        let (Some(comp), Some(shell)) = (self.compositor.clone(), self.layer_shell.clone()) else {
            return;
        };
        let viewporter = self.viewporter.clone();
        let frac_mgr = self.fractional_scale_mgr.clone();
        let qh = self.qh.clone();

        let Some(entry) = self.outputs.get_mut(&reg_name) else { return };
        if entry.surface.is_some() {
            return;
        }

        let surface = comp.create_surface(&qh, reg_name);
        let layer_surface = shell.get_layer_surface(
            &surface,
            Some(&entry.wl_output),
            Layer::Background,
            "nvpaper".to_string(),
            &qh,
            reg_name,
        );
        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer_surface.set_size(0, 0);

        entry.viewport = viewporter.map(|vp| vp.get_viewport(&surface, &qh, reg_name));
        entry.fractional_scale = frac_mgr.map(|m| m.get_fractional_scale(&surface, &qh, reg_name));

        surface.commit();
        entry.surface = Some(surface);
        entry.layer_surface = Some(layer_surface);
        log::info!("output {reg_name}: layer surface committed, awaiting configure");
    }

    fn remove_output(&mut self, name: u32) {
        if let Some(entry) = self.outputs.remove(&name) {
            log::info!("output {name} ({}): removed", entry.label());
            if let Some(ls) = entry.layer_surface {
                ls.destroy();
            }
            if let Some(vp) = entry.viewport {
                vp.destroy();
            }
            if let Some(fs) = entry.fractional_scale {
                fs.destroy();
            }
            if let Some(s) = entry.surface {
                s.destroy();
            }
        }
    }

    /// Present a freshly-decoded (or test) frame: import it once as a `wl_buffer`
    /// and attach it to every configured output, scaled per-output via viewport.
    pub fn present(&mut self, image: Box<dyn DmabufImage>) {
        // Back-pressure guard: if the compositor is still holding many buffers
        // (Release stalled), skip this frame rather than grow GPU memory / fds
        // without bound. Dropping `image` here frees its backing immediately.
        const MAX_INFLIGHT: usize = 8;
        if self.inflight.len() >= MAX_INFLIGHT {
            log::trace!("skipping frame: {} buffers still in flight", self.inflight.len());
            return;
        }
        let Some(buffer) = self.import_dmabuf(image.as_ref()) else {
            return;
        };
        let src_w = image.width();
        let src_h = image.height();

        let names: Vec<u32> = self.outputs.keys().copied().collect();
        for name in names {
            self.attach_to_output(name, &buffer, src_w, src_h);
        }

        // Retain the backing memory until the compositor releases this buffer.
        self.inflight.insert(buffer.id(), image);
        self.current = Some(Current { buffer, src_w, src_h });
    }

    fn import_dmabuf(&self, image: &dyn DmabufImage) -> Option<WlBuffer> {
        let dmabuf = self.dmabuf.as_ref()?;
        let params = dmabuf.create_params(&self.qh, ());
        let modifier = image.modifier();
        let mod_hi = (modifier >> 32) as u32;
        let mod_lo = (modifier & 0xffff_ffff) as u32;
        let fd = image.as_fd();
        for (i, p) in image.planes().iter().enumerate() {
            params.add(fd, i as u32, p.offset, p.stride, mod_hi, mod_lo);
        }
        let buffer = params.create_immed(
            image.width() as i32,
            image.height() as i32,
            image.fourcc(),
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        );
        Some(buffer)
    }

    fn attach_to_output(&self, reg_name: u32, buffer: &WlBuffer, src_w: u32, src_h: u32) {
        let Some(entry) = self.outputs.get(&reg_name) else { return };
        if !entry.configured {
            return;
        }
        let Some(surface) = entry.surface.as_ref() else { return };
        let (lw, lh) = entry.logical_size.unwrap_or((src_w, src_h));

        surface.attach(Some(buffer), 0, 0);
        if let Some(vp) = entry.viewport.as_ref() {
            let (sx, sy, sw, sh) =
                source_rect(self.fit, src_w as f64, src_h as f64, lw as f64, lh as f64);
            vp.set_source(sx, sy, sw, sh);
            vp.set_destination(lw.max(1) as i32, lh.max(1) as i32);
        }
        surface.damage_buffer(0, 0, src_w as i32, src_h as i32);
        surface.commit();
    }

    /// Re-attach the current frame to one output (after configure / hotplug).
    fn refresh_output(&self, reg_name: u32) {
        if let Some(cur) = self.current.as_ref() {
            self.attach_to_output(reg_name, &cur.buffer, cur.src_w, cur.src_h);
        }
    }

    fn decode_dev_t(bytes: &[u8]) -> Option<(u32, u32)> {
        if bytes.len() < 8 {
            return None;
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&bytes[..8]);
        let dev = u64::from_ne_bytes(buf);
        let major = (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff_u64)) as u32;
        let minor = ((dev & 0xff) | ((dev >> 12) & !0xff_u64)) as u32;
        Some((major, minor))
    }

    /// The DRM modifiers the compositor advertised for `fourcc` (sans the
    /// INVALID sentinel) — used to negotiate a tiled same-GPU export.
    pub fn modifiers_for(&self, fourcc: u32) -> Vec<u64> {
        const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
        self.caps
            .get(&fourcc)
            .map(|s| s.iter().copied().filter(|m| *m != DRM_FORMAT_MOD_INVALID).collect())
            .unwrap_or_default()
    }

    fn caps_summary(&self) -> String {
        let pairs: usize = self.caps.values().map(|v| v.len()).sum();
        format!("{} fourccs / {} (fourcc,modifier) pairs", self.caps.len(), pairs)
    }
}

/// Connection + event queue + state, ready for the player loop to drive.
pub struct Wayland {
    pub conn: Connection,
    pub queue: EventQueue<App>,
    pub app: App,
}

/// Connect to the compositor, bind globals, and bring up a surface per output
/// (optionally restricted to `output_filter` connector names).
pub fn connect(fit: Fit, output_filter: Vec<String>) -> Result<Wayland> {
    let conn = Connection::connect_to_env()
        .context("connect to WAYLAND_DISPLAY — is a Wayland compositor running?")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).context("registry init")?;
    let qh: QueueHandle<App> = queue.handle();
    let mut app = App::new(qh.clone(), fit, output_filter);

    for g in globals.contents().clone_list() {
        match g.interface.as_str() {
            "wl_compositor" => {
                app.compositor = Some(globals.registry().bind::<WlCompositor, _, _>(
                    g.name,
                    g.version.min(6),
                    &qh,
                    (),
                ));
            }
            "zwlr_layer_shell_v1" => {
                app.layer_shell = Some(globals.registry().bind::<ZwlrLayerShellV1, _, _>(
                    g.name,
                    g.version.min(4),
                    &qh,
                    (),
                ));
            }
            "zwp_linux_dmabuf_v1" => {
                let dmabuf = globals.registry().bind::<ZwpLinuxDmabufV1, _, _>(
                    g.name,
                    g.version.min(5),
                    &qh,
                    (),
                );
                if dmabuf.version() >= 4 {
                    app._dmabuf_feedback = Some(dmabuf.get_default_feedback(&qh, ()));
                }
                app.dmabuf = Some(dmabuf);
            }
            "wp_viewporter" => {
                app.viewporter = Some(globals.registry().bind::<WpViewporter, _, _>(
                    g.name,
                    g.version.min(1),
                    &qh,
                    (),
                ));
            }
            "wp_fractional_scale_manager_v1" => {
                app.fractional_scale_mgr =
                    Some(globals.registry().bind::<WpFractionalScaleManagerV1, _, _>(
                        g.name,
                        g.version.min(1),
                        &qh,
                        (),
                    ));
            }
            "wl_output" => {
                app.add_output(&globals.registry(), g.name, g.version);
            }
            _ => {}
        }
    }

    if app.compositor.is_none() {
        bail!("compositor does not expose wl_compositor");
    }
    if app.layer_shell.is_none() {
        bail!("compositor does not expose zwlr_layer_shell_v1 (need Hyprland/niri/Sway/River/KWin)");
    }
    if app.dmabuf.is_none() {
        bail!("compositor does not expose zwp_linux_dmabuf_v1");
    }
    if app.outputs.is_empty() {
        bail!("no wl_output available");
    }

    log::info!(
        "bound: layer_shell + dmabuf v{} (feedback={}) + viewporter={} + fractional_scale={} + {} output(s)",
        app.dmabuf.as_ref().map(|d| d.version()).unwrap_or(0),
        app._dmabuf_feedback.is_some(),
        app.viewporter.is_some(),
        app.fractional_scale_mgr.is_some(),
        app.outputs.len(),
    );

    queue.roundtrip(&mut app).context("initial roundtrip")?;

    log::info!(
        "compositor render device (main_device) = {:?}; dmabuf caps: {}",
        app.main_device,
        app.caps_summary(),
    );

    if !app.output_filter.is_empty() {
        let painted: Vec<String> = app
            .outputs
            .values()
            .filter(|e| e.surface.is_some())
            .map(|e| e.label())
            .collect();
        if painted.is_empty() {
            let avail: Vec<String> = app.outputs.values().map(|e| e.label()).collect();
            log::warn!("--output matched no connected output; available: {avail:?}");
        } else {
            log::info!("painting outputs: {painted:?}");
        }
    }

    Ok(Wayland { conn, queue, app })
}

// ---------------------------------------------------------------------------
// Dispatch impls
// ---------------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_registry::Event;
        match event {
            Event::Global { name, interface, version } => {
                if interface == "wl_output" {
                    state.add_output(registry, name, version);
                }
            }
            Event::GlobalRemove { name } => {
                if state.outputs.contains_key(&name) {
                    state.remove_output(name);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCompositor, ()> for App {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: wayland_client::protocol::wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSurface, u32> for App {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wayland_client::protocol::wl_surface::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for App {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            // The compositor is done sampling this buffer: drop its backing
            // (frees the GPU image + closes the dma-buf fd) and destroy it,
            // unless it's still the on-screen frame.
            let is_current = state
                .current
                .as_ref()
                .map(|c| c.buffer.id() == buffer.id())
                .unwrap_or(false);
            if !is_current {
                state.inflight.remove(&buffer.id());
                buffer.destroy();
            }
        }
    }
}

impl Dispatch<WlOutput, u32> for App {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        data: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let reg_name = *data;
        match event {
            wl_output::Event::Scale { factor } => {
                if let Some(entry) = state.outputs.get_mut(&reg_name) {
                    entry.scale = factor.max(1);
                }
            }
            wl_output::Event::Name { name } => {
                if let Some(entry) = state.outputs.get_mut(&reg_name) {
                    log::info!("output {reg_name}: name = {name:?}");
                    entry.name = Some(name);
                }
                state.consider_bring_up(reg_name);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwlrLayerShellV1,
        _: wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for App {
    fn event(
        state: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        data: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let reg_name = *data;
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer_surface.ack_configure(serial);
                if let Some(entry) = state.outputs.get_mut(&reg_name) {
                    entry.logical_size = Some((width, height));
                    entry.configured = true;
                    log::info!(
                        "output {reg_name} ({}): configure {width}x{height} (scale={}, frac120={})",
                        entry.label(),
                        entry.scale,
                        entry.fractional_scale_120,
                    );
                }
                state.refresh_output(reg_name);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                log::warn!("output {reg_name}: layer surface closed by compositor");
                if let Some(entry) = state.outputs.get_mut(&reg_name) {
                    entry.surface = None;
                    entry.layer_surface = None;
                    entry.viewport = None;
                    entry.fractional_scale = None;
                    entry.configured = false;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.caps.entry(format).or_default().insert(0);
            }
            zwp_linux_dmabuf_v1::Event::Modifier { format, modifier_hi, modifier_lo } => {
                let modifier = ((modifier_hi as u64) << 32) | modifier_lo as u64;
                state.caps.entry(format).or_default().insert(modifier);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                state.main_device = App::decode_dev_t(&device);
                log::info!("dmabuf feedback: main_device -> drm {:?}", state.main_device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                let size = size as usize;
                let mut bytes = vec![0u8; size];
                let file = std::fs::File::from(fd);
                if file.read_exact_at(&mut bytes, 0).is_ok() {
                    state.format_table = bytes
                        .chunks_exact(16)
                        .map(|c| {
                            let fourcc = u32::from_ne_bytes(c[0..4].try_into().unwrap());
                            let modifier = u64::from_ne_bytes(c[8..16].try_into().unwrap());
                            (fourcc, modifier)
                        })
                        .collect();
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                let table = std::mem::take(&mut state.format_table);
                for chunk in indices.chunks_exact(2) {
                    let idx = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                    if let Some(&(fourcc, modifier)) = table.get(idx) {
                        state.caps.entry(fourcc).or_default().insert(modifier);
                    }
                }
                state.format_table = table;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Failed = event {
            log::error!("zwp_linux_buffer_params_v1: dmabuf import rejected by compositor");
        }
    }
}

impl Dispatch<WpViewporter, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: wayland_protocols::wp::viewporter::client::wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, u32> for App {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: wayland_protocols::wp::viewporter::client::wp_viewport::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, u32> for App {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        data: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let reg_name = *data;
            if let Some(entry) = state.outputs.get_mut(&reg_name) {
                entry.fractional_scale_120 = scale;
            }
        }
    }
}
