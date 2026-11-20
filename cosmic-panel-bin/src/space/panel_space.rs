use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::iced::elements::background::BackgroundElement;
use crate::iced::elements::{PanelSpaceElement, PopupMappedInternal};
use crate::workspaces_dbus::CosmicWorkspaces;
use crate::xdg_shell_wrapper::client::handlers::overlap::{OverlapNotificationV1, OverlapNotifyV1};
use crate::xdg_shell_wrapper::client_state::{ClientFocus, FocusStatus};
use crate::xdg_shell_wrapper::server::handlers::cosmic_corner_radius::{CacheableCorners, Corners};
use crate::xdg_shell_wrapper::server::handlers::panel_applet::{AppletSettings, PanelSettings};
use crate::xdg_shell_wrapper::server_state::{ServerFocus, ServerPtrFocus};
use crate::xdg_shell_wrapper::shared_state::GlobalState;
use crate::xdg_shell_wrapper::space::{
    ClientEglDisplay, ClientEglSurface, PanelPopup, PanelSubsurface, SpaceEvent, Visibility,
    WrapperPopup, WrapperSpace, WrapperSubsurface,
};
use crate::xdg_shell_wrapper::util::smootherstep;
use crate::xdg_shell_wrapper::wp_fractional_scaling::FractionalScalingManager;
use crate::xdg_shell_wrapper::wp_security_context::SecurityContextManager;
use crate::xdg_shell_wrapper::wp_viewporter::ViewporterState;
use anyhow::bail;
use cctk::cosmic_protocols::corner_radius::v1::client::cosmic_corner_radius_manager_v1::CosmicCornerRadiusManagerV1;
use cctk::cosmic_protocols::overlap_notify::v1::client::zcosmic_overlap_notification_v1::ZcosmicOverlapNotificationV1;
use cctk::sctk::shell::wlr_layer::Layer;
use cctk::wayland_client::Connection;

use cosmic::iced::id;
use cosmic_protocols::corner_radius::v1::client::cosmic_corner_radius_layer_v1::CosmicCornerRadiusLayerV1;
use freedesktop_desktop_entry::PathSource;
use launch_pad::process::Process;
use sctk::compositor::{CompositorState, Region};
use sctk::output::OutputInfo;
use sctk::reexports::calloop;
use sctk::reexports::client::protocol::wl_display::WlDisplay;
use sctk::reexports::client::protocol::wl_output as c_wl_output;
use sctk::reexports::client::{Proxy, QueueHandle};
use sctk::shell::WaylandSurface;
use sctk::shell::wlr_layer::{
    KeyboardInteractivity, LayerShell, LayerSurface, LayerSurfaceConfigure, SurfaceKind,
};
use sctk::shell::xdg::XdgPositioner;
use sctk::subcompositor::SubcompositorState;
use smithay::backend::egl::EGLContext;
use smithay::backend::egl::context::{GlAttributes, PixelFormatRequirements};
use smithay::backend::egl::display::EGLDisplay;
use smithay::backend::egl::ffi::egl::SwapInterval;
use smithay::backend::egl::surface::EGLSurface;
use smithay::backend::renderer::Bind;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::utils::bbox_from_surface_tree;
use smithay::desktop::{PopupManager, Space};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_positioner::{Anchor, Gravity};
use smithay::reexports::wayland_server::backend::{ClientId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DisplayHandle, Resource};
use smithay::utils::{Logical, Rectangle, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::{PopupSurface, PositionerState, ToplevelSurface};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info};
use wayland_egl::WlEglSurface;
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1;
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1;
use wayland_protocols::wp::security_context::v1::client::wp_security_context_v1::WpSecurityContextV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::xdg::shell::client::xdg_positioner::ConstraintAdjustment;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1;

use cosmic_panel_config::{AutoHide, CosmicPanelBackground, CosmicPanelConfig, PanelAnchor, Side};

use crate::PanelCalloopMsg;
use crate::iced::elements::CosmicMappedInternal;

use super::Spacer;
use super::layout::OverflowSection;

pub enum AppletMsg {
    NewProcess {
        panel: String,
        applet: String,
        process: Process,
    },
    NewNotificationsProcess {
        panel: String,
        applet: String,
        process: Process,
        env: Vec<(String, String)>,
        fds: Vec<OwnedFd>,
    },
    StopApplet(String, String),
    NeedNewNotificationFd(oneshot::Sender<OwnedFd>),
    ClientSocketPair(ClientId),
    Cleanup(String),
}

impl Debug for AppletMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewProcess { panel, applet, .. } => {
                f.debug_tuple("NewProcess").field(panel).field(applet).finish()
            },
            Self::NewNotificationsProcess { panel, applet, env, fds, .. } => f
                .debug_tuple("NewNotificationsProcess")
                .field(panel)
                .field(applet)
                .field(env)
                .field(fds)
                .finish(),
            Self::StopApplet(panel, applet) => {
                f.debug_tuple("StopApplet").field(panel).field(applet).finish()
            },
            Self::NeedNewNotificationFd(arg0) => {
                f.debug_tuple("NeedNewNotificationFd").field(arg0).finish()
            },
            Self::ClientSocketPair(arg0) => f.debug_tuple("ClientSocketPair").field(arg0).finish(),
            Self::Cleanup(arg0) => f.debug_tuple("Cleanup").field(arg0).finish(),
        }
    }
}

pub type Clients = Arc<Mutex<Vec<PanelClient>>>;

#[derive(Debug)]
pub struct PanelClient {
    pub name: String,
    pub path: Option<PathBuf>,
    pub client: Option<Client>,
    pub stream: Option<UnixStream>,
    pub security_ctx: Option<WpSecurityContextV1>,
    pub exec: Option<String>,
    pub minimize_priority: Option<u32>,
    pub is_minimize_applet: bool,
    pub requests_wayland_display: Option<bool>,
    pub is_notification_applet: Option<bool>,
    pub shrink_priority: Option<u32>,
    pub shrink_min_size: Option<ClientShrinkSize>,
    pub padding_shrinkable: bool,
    /// If there is an existing popup, this applet with be pressed when hovered.
    pub auto_popup_hover_press: Option<AppletAutoClickAnchor>,
    pub applet_settings: Option<AppletSettings>,
}

#[derive(Debug, Clone, Copy)]
pub enum ClientShrinkSize {
    AppletUnit(u32),
    Pixel(u32),
}

impl ClientShrinkSize {
    pub fn to_pixels(&self, applet_size: u32) -> u32 {
        match self {
            // TODO get spacing / padding from the theme or panel config?
            Self::AppletUnit(units) => 4 + applet_size * units + 4 * units.saturating_sub(1),
            Self::Pixel(pixels) => *pixels,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub enum AppletAutoClickAnchor {
    #[default]
    Auto,
    Left,
    Right,
    Top,
    Bottom,
    Center,
    Start,
    End,
}

impl FromStr for AppletAutoClickAnchor {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            "center" => Ok(Self::Center),
            "start" => Ok(Self::Start),
            "end" => Ok(Self::End),
            _ => Err(()),
        }
    }
}

impl PanelClient {
    pub fn new(
        name: String,
        path: Option<PathBuf>,
        client: Client,
        stream: Option<UnixStream>,
    ) -> Self {
        Self {
            name,
            path,
            client: Some(client),
            stream,
            security_ctx: None,
            exec: None,
            minimize_priority: None,
            is_minimize_applet: false,
            requests_wayland_display: None,
            is_notification_applet: None,
            auto_popup_hover_press: None,
            padding_shrinkable: false,
            shrink_priority: None,
            shrink_min_size: None,
            applet_settings: None,
        }
    }

    pub fn is_flatpak(&self) -> bool {
        let Some(path) = self.path.as_ref() else {
            return false;
        };
        matches!(PathSource::guess_from(path), PathSource::SystemFlatpak | PathSource::LocalFlatpak)
    }

    /// Whether this applet is the client with the given id.
    fn has_client(&self, client: &ClientId) -> bool {
        self.client.as_ref().is_some_and(|c| c.id() == *client)
    }
}

impl Drop for PanelClient {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }

        if let Some(security_ctx) = self.security_ctx.take() {
            security_ctx.destroy();
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnimatableState {
    bg_color: [f32; 4],
    border_radius: u32,
    pub expanded: f32,
    gap: u16,
}

#[derive(Debug, Clone)]
pub struct AnimateState {
    start: AnimatableState,
    end: AnimatableState,
    pub cur: AnimatableState,
    started_at: Instant,
    progress: f32,
    duration: Duration,
}

#[derive(Debug, Clone)]
pub struct PanelColors {
    pub theme: cosmic::Theme,
    pub color_override: Option<[f32; 4]>,
    pub blur_enabled: bool,
}

impl PanelColors {
    pub fn new(theme: cosmic::Theme) -> Self {
        Self { theme, color_override: None, blur_enabled: false }
    }

    pub fn enable_blur(&mut self) {
        self.blur_enabled = true;
    }

    pub fn with_color_override(mut self, color_override: Option<[f32; 4]>) -> Self {
        self.color_override = color_override;
        self
    }

    pub fn bg_color(&self, mut alpha: f32, opaque: bool) -> [f32; 4] {
        if self.theme.cosmic().frosted_panel && self.blur_enabled {
            alpha *= self.theme.cosmic().alpha_map.blurred_alpha(self.theme.cosmic().frosted);
        }
        if opaque {
            alpha = 1.;
        }

        self.color_override.unwrap_or_else(|| {
            let c = self.theme.cosmic().bg_color();
            [c.red, c.green, c.blue, alpha]
        })
    }

    pub fn panel_blur(&self, alpha: f32) -> bool {
        self.theme.cosmic().frosted_panel && alpha > 0.001
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HoverTrack {
    pub hover_id: Option<HoverId>,
    pub generation: u32,
}
impl HoverTrack {
    pub fn set_hover_id(&mut self, hover_id: Option<HoverId>) {
        self.hover_id = hover_id;
        self.generation += 1;
    }
}

// first check if the motion is on a popup's client surface
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HoverId {
    Client(ClientId),
    Overflow(id::Id),
}

#[derive(Debug)]
pub struct PanelSharedState {
    pub c_focused_surface: Rc<RefCell<ClientFocus>>,
    pub c_hovered_surface: Rc<RefCell<ClientFocus>>,
    pub applet_tx: mpsc::Sender<AppletMsg>,
    pub security_context_manager: RefCell<Option<SecurityContextManager>>,
    pub cosmic_workspaces: Option<CosmicWorkspaces>,
    pub panel_tx: calloop::channel::Sender<PanelCalloopMsg>,
    pub loop_handle: calloop::LoopHandle<'static, GlobalState>,
    pub workspaces_shown: Cell<bool>,
}

// space for the cosmic panel
#[derive(Debug)]
pub struct PanelSpace {
    // XXX implicitly drops egl_surface first to avoid segfault
    pub egl_surface: Option<EGLSurface>,
    pub c_display: Option<WlDisplay>,
    pub config: CosmicPanelConfig,
    pub space: Space<CosmicMappedInternal>,
    pub unmapped_windows: Vec<CosmicMappedInternal>,
    pub damage_tracked_renderer: Option<OutputDamageTracker>,
    pub clients_left: Clients,
    pub clients_center: Clients,
    pub clients_right: Clients,
    pub overflow_left: Space<PopupMappedInternal>,
    pub overflow_center: Space<PopupMappedInternal>,
    pub overflow_right: Space<PopupMappedInternal>,
    pub last_dirty: Option<Instant>,
    // pending size of the panel
    pub pending_dimensions: Option<Size<i32, Logical>>,
    // suggested length of the panel
    pub suggested_length: Option<u32>,
    // size of the panel
    pub actual_size: Size<i32, Logical>,
    /// dimensions of the layer surface
    /// this will be the same as the output size on the major axis of the panel
    pub dimensions: Size<i32, Logical>,
    // Logical size of the panel, with the applied animation state
    pub container_length: i32,
    pub is_dirty: bool,
    /// Set alongside `is_dirty`, cleared when a layout pass runs, unlike
    /// `is_dirty`, which is only cleared after rendering.
    /// Keeping these separate prevents a layout loop while frame callbacks
    /// are not being processed for example when the session is locked.
    pub needs_layout: bool,
    pub space_event: Rc<Cell<Option<SpaceEvent>>>,
    pub s_focused_surface: ServerFocus,
    pub s_hovered_surface: ServerPtrFocus,
    pub visibility: Visibility,
    pub transitioning: bool,
    pub output: Option<(c_wl_output::WlOutput, Output, OutputInfo)>,
    pub s_display: Option<DisplayHandle>,
    pub layer: Option<LayerSurface>,
    pub layer_fractional_scale: Option<WpFractionalScaleV1>,
    pub layer_viewport: Option<WpViewport>,
    pub popups: Vec<WrapperPopup>,
    pub subsurfaces: Vec<WrapperSubsurface>,
    pub start_instant: Instant,
    pub colors: PanelColors,
    pub blur_manager: Option<ExtBackgroundEffectManagerV1>,
    pub blur_surface: Option<ExtBackgroundEffectSurfaceV1>,
    pub corner_radius_manager: Option<CosmicCornerRadiusManagerV1>,
    pub corner_radius_wlr: Option<CosmicCornerRadiusLayerV1>,
    pub render_failing_since: Option<Instant>,
    pub compositor_state: Option<CompositorState>,
    pub input_region: Option<Region>,
    pub has_frame: bool,
    pub scale: f64,
    pub animate_state: Option<AnimateState>,
    pub maximized: bool,
    pub minimize_applet_rect: Rectangle<i32, Logical>,
    pub scale_change_retries: u32,
    /// Extra gap for stacked panels. Logical coordinate space.
    pub additional_gap: i32,
    /// Target gap for the panel on its anchored edge. Logical coordinate space.
    pub anchor_gap: i32,
    pub left_overflow_button_id: id::Id,
    pub center_overflow_button_id: id::Id,
    pub right_overflow_button_id: id::Id,
    pub left_overflow_popup_id: id::Id,
    pub center_overflow_popup_id: id::Id,
    pub right_overflow_popup_id: id::Id,
    pub overflow_popup: Option<(PanelPopup, OverflowSection)>,
    pub remap_attempts: u32,
    pub background_element: Option<BackgroundElement>,
    pub is_background_dirty: bool,
    pub last_minimize_update: Instant,
    pub(crate) minimized_toplevels: HashSet<wayland_backend::client::ObjectId>,
    pub(crate) toplevel_overlaps: HashSet<wayland_backend::client::ObjectId>,
    pub(crate) layer_overlaps: HashMap<String, smithay::utils::Rectangle<i32, Logical>>,
    pub(crate) logical_layer_start_overlap: i32,
    pub(crate) logical_layer_end_overlap: i32,
    pub(crate) notification_subscription: Option<ZcosmicOverlapNotificationV1>,
    pub(crate) overlap_notify: Option<OverlapNotifyV1>,
    pub(crate) hover_track: HoverTrack,
    pub(crate) start_show_instant: Rc<RefCell<Option<Instant>>>,
    pub shared: Rc<PanelSharedState>,
    pub(crate) qh: QueueHandle<GlobalState>,
}

impl PanelSpace {
    /// create a new space for the cosmic panel
    pub fn new(
        config: CosmicPanelConfig,
        shared: &Rc<PanelSharedState>,
        theme: cosmic::Theme,
        s_display: DisplayHandle,
        conn: &Connection,
        qh: &QueueHandle<GlobalState>,
        corner_radius_manager: Option<&CosmicCornerRadiusManagerV1>,
    ) -> Self {
        let name = format!("{}-{}", config.name, config.output);
        let visibility =
            if config.autohide_enabled() { Visibility::Hidden } else { Visibility::Visible };
        let color_override = config.bg_color_override();
        Self {
            config,
            shared: shared.clone(),
            space: Space::default(),
            unmapped_windows: Vec::new(),
            overflow_left: Space::default(),
            overflow_center: Space::default(),
            overflow_right: Space::default(),
            clients_left: Default::default(),
            clients_center: Default::default(),
            clients_right: Default::default(),
            last_dirty: Default::default(),
            pending_dimensions: Default::default(),
            space_event: Default::default(),
            dimensions: Default::default(),
            suggested_length: None,
            output: Default::default(),
            s_display: Some(s_display.clone()),
            c_display: Some(conn.display().clone()),
            layer: Default::default(),
            layer_fractional_scale: Default::default(),
            layer_viewport: Default::default(),
            egl_surface: Default::default(),
            popups: Default::default(),
            subsurfaces: Default::default(),
            visibility,
            start_instant: Instant::now(),
            s_focused_surface: Default::default(),
            s_hovered_surface: Default::default(),
            colors: PanelColors::new(theme).with_color_override(color_override),
            actual_size: (0, 0).into(),
            input_region: None,
            damage_tracked_renderer: None,
            is_dirty: false,
            needs_layout: false,
            has_frame: true,
            scale: 1.0,
            animate_state: None,
            maximized: false,
            minimize_applet_rect: Default::default(),
            container_length: 0,
            scale_change_retries: 0,
            additional_gap: 0,
            left_overflow_button_id: id::Id::new(format!("{}-left-overflow-button", name)),
            center_overflow_button_id: id::Id::new(format!("{}-center-overflow-button", name)),
            right_overflow_button_id: id::Id::new(format!("{}-right-overflow-button", name)),
            left_overflow_popup_id: id::Id::new(format!("{}-left-overflow-popup", name)),
            center_overflow_popup_id: id::Id::new(format!("{}-center-overflow-popup", name)),
            right_overflow_popup_id: id::Id::new(format!("{}-right-overflow-popup", name)),
            overflow_popup: None,
            remap_attempts: 0,
            background_element: None,
            is_background_dirty: false,
            last_minimize_update: Instant::now() - Duration::from_secs(1),
            anchor_gap: 0,
            notification_subscription: None,
            overlap_notify: None,
            hover_track: HoverTrack::default(),
            transitioning: false,
            logical_layer_start_overlap: 0,
            logical_layer_end_overlap: 0,

            toplevel_overlaps: HashSet::new(),
            layer_overlaps: HashMap::new(),
            minimized_toplevels: HashSet::new(),

            start_show_instant: Rc::new(RefCell::new(None)),
            qh: qh.clone(),

            blur_surface: None,
            blur_manager: None,
            compositor_state: None,
            corner_radius_manager: corner_radius_manager.cloned(),
            corner_radius_wlr: None,
            render_failing_since: None,
        }
    }

    pub fn render_stuck(&self) -> bool {
        self.render_failing_since.is_some_and(|since| since.elapsed() > Duration::from_secs(15))
    }

    pub fn has_toplevel_overlap(&self) -> bool {
        self.toplevel_overlaps.iter().any(|t| !self.minimized_toplevels.contains(t))
    }

    pub fn crosswise(&self) -> i32 {
        if self.config.is_horizontal() { self.dimensions.h } else { self.dimensions.w }
    }

    pub fn insert_layer_overlap(&mut self, id: String, rect: Rectangle<i32, Logical>) {
        self.layer_overlaps.insert(id, rect);
        self.apply_layer_overlaps();
    }

    pub fn remove_layer_overlap(&mut self, id: &str) {
        self.layer_overlaps.remove(id);
        self.apply_layer_overlaps();
    }

    pub fn has_layer_overlap(&self) -> bool {
        !self.layer_overlaps.is_empty()
    }

    pub fn apply_layer_overlaps(&mut self) {
        self.is_dirty = true;
        self.needs_layout = true;
        self.is_background_dirty = true;
        self.logical_layer_start_overlap = 0;
        self.logical_layer_end_overlap = 0;

        if self.dimensions.w <= 0 || self.dimensions.h <= 0 {
            return;
        }
        for rect in self.layer_overlaps.values() {
            if self.config.is_horizontal() {
                if rect.loc.x + rect.size.w < self.dimensions.w / 2 {
                    self.logical_layer_start_overlap =
                        self.logical_layer_start_overlap.max(rect.loc.x + rect.size.w)
                            - self.config.spacing as i32
                            + self.config.margin as i32;
                } else {
                    self.logical_layer_end_overlap =
                        self.logical_layer_end_overlap.max(self.dimensions.w - rect.loc.x)
                            - self.config.spacing as i32
                            + self.config.margin as i32;
                }
            } else if rect.loc.y + rect.size.h < self.dimensions.h / 2 {
                self.logical_layer_start_overlap =
                    self.logical_layer_start_overlap.max(rect.loc.y + rect.size.h)
                        - self.config.spacing as i32
                        + self.config.margin as i32;
            } else {
                self.logical_layer_end_overlap =
                    self.logical_layer_end_overlap.max(self.dimensions.h - rect.loc.y)
                        - self.config.spacing as i32
                        + self.config.margin as i32;
            }
        }
        let layer_major = match self.config.anchor {
            PanelAnchor::Left | PanelAnchor::Right => self.dimensions.h,
            PanelAnchor::Top | PanelAnchor::Bottom => self.dimensions.w,
        };
        let container_length = self.container_length;
        let is_overlapping_start =
            layer_major.saturating_sub(container_length) < 2 * self.logical_layer_start_overlap;
        let is_overlapping_end =
            layer_major.saturating_sub(container_length) < 2 * self.logical_layer_end_overlap;
        if is_overlapping_start {
            self.add_spacer_element_to_start(self.logical_layer_start_overlap as u32);
        } else {
            self.clear_spacer_start();
        }

        if is_overlapping_end {
            self.add_spacer_element_to_end(self.logical_layer_end_overlap as u32);
        } else {
            self.clear_spacer_end();
        }
    }

    fn clear_spacer_start(&mut self) {
        // remove fake client from start of left client list or middle client
        // list if left is empty this is used to create a spacer element
        let mut left_guard = self.clients_left.lock().unwrap();
        let mut center_guard = self.clients_center.lock().unwrap();

        if left_guard.first().is_some_and(|c| c.name == "spacer-start") {
            left_guard.remove(0);
        } else if center_guard.first().is_some_and(|c| c.name == "spacer-start") {
            center_guard.remove(0);
        }

        // remove from space
        if let Some(element) = self
            .space
            .element_under((0., 0.))
            .filter(|e| matches!(e.0, CosmicMappedInternal::Spacer(_)))
            .map(|e| e.0.clone())
        {
            self.space.unmap_elem(&element);
        }
    }

    fn clear_spacer_end(&mut self) {
        // remove fake client from end of right client list
        // this is used to create a spacer element
        let mut right_guard = self.clients_right.lock().unwrap();
        let mut center_guard = self.clients_center.lock().unwrap();

        if right_guard.first().is_some_and(|c| c.name == "spacer-end") {
            right_guard.remove(0);
        } else if center_guard.first().is_some_and(|c| c.name == "spacer-end") {
            center_guard.remove(0);
        }

        // remove from space
        if let Some(element) = self
            .space
            .element_under((self.dimensions.w as f64, self.dimensions.h as f64))
            .filter(|e| matches!(e.0, CosmicMappedInternal::Spacer(_)))
            .map(|e| e.0.clone())
        {
            self.space.unmap_elem(&element);
        }
    }

    pub fn add_spacer_element_to_start(&mut self, dim: u32) {
        // add fake client to start of left client list or middle client list if
        // left is empty this is used to create a spacer element
        let mut left_guard = self.clients_left.lock().unwrap();
        let mut center_guard = self.clients_center.lock().unwrap();

        let spacer_client = PanelClient {
            name: "spacer-start".to_string(),
            path: None,
            client: None,
            stream: None,
            security_ctx: None,
            exec: None,
            minimize_priority: None,
            is_minimize_applet: false,
            requests_wayland_display: None,
            is_notification_applet: None,
            shrink_priority: None,
            shrink_min_size: None,
            padding_shrinkable: false,
            auto_popup_hover_press: None,
            applet_settings: None,
        };

        // add to list if not already there
        if left_guard.first().is_some_and(|c| c.name != "spacer-start") {
            left_guard.insert(0, spacer_client);
        } else if center_guard.first().is_some_and(|c| c.name != "spacer-start") {
            center_guard.insert(0, spacer_client);
        }

        // add to space if not already there
        if let Some(e) = self
            .space
            .element_under((0.5, 0.5))
            .filter(|e| !matches!(e.0, CosmicMappedInternal::Spacer(_)))
            .map(|e| e.0.clone())
        {
            self.space.unmap_elem(&e);
        }

        let size =
            if self.config.is_horizontal() { (dim as i32, 4_i32) } else { (4_i32, dim as i32) };
        self.space.map_element(
            CosmicMappedInternal::Spacer(Spacer {
                name: "spacer-start".to_string(),
                bbox: Rectangle::new((0, 0).into(), size.into()),
            }),
            (0, 0),
            false,
        );
    }

    pub fn add_spacer_element_to_end(&mut self, dim: u32) {
        // add fake client to end of right client list
        // this is used to create a spacer element
        let mut right_guard = self.clients_right.lock().unwrap();
        let mut center_guard = self.clients_center.lock().unwrap();

        let spacer_client = PanelClient {
            name: "spacer-end".to_string(),
            path: None,
            client: None,
            stream: None,
            security_ctx: None,
            exec: None,
            minimize_priority: None,
            is_minimize_applet: false,
            requests_wayland_display: None,
            is_notification_applet: None,
            shrink_priority: None,
            shrink_min_size: None,
            padding_shrinkable: false,
            auto_popup_hover_press: None,
            applet_settings: None,
        };
        // add to list if not already there
        if right_guard.last().is_some_and(|c| c.name != "spacer-end") {
            right_guard.push(spacer_client);
        } else if center_guard.last().is_some_and(|c| c.name != "spacer-end") {
            center_guard.push(spacer_client);
        }
        // location should be layer dimensions - dim
        // add to space if not already there
        let loc = if self.config.is_horizontal() {
            (self.dimensions.w - dim as i32, 0)
        } else {
            (0, self.dimensions.h - dim as i32)
        };

        if let Some(e) = self
            .space
            .element_under((self.dimensions.w as f64, self.dimensions.h as f64))
            .filter(|e| !matches!(e.0, CosmicMappedInternal::Spacer(_)))
            .map(|e| e.0.clone())
        {
            self.space.unmap_elem(&e);
        }
        let size =
            if self.config.is_horizontal() { (dim as i32, 4_i32) } else { (4_i32, dim as i32) };
        self.space.map_element(
            CosmicMappedInternal::Spacer(Spacer {
                name: "spacer-end".to_string(),
                bbox: Rectangle::new(loc.into(), size.into()),
            }),
            loc,
            false,
        );
    }

    pub fn bg_color(&self) -> [f32; 4] {
        if let Some(animatable_state) = self.animate_state.as_ref() {
            animatable_state.cur.bg_color
        } else {
            self.colors.bg_color(self.config.opacity, self.maximized)
        }
    }

    fn border_radius_with_theme(&self, config: &CosmicPanelConfig, theme: &cosmic::Theme) -> u32 {
        if let Some(radius) = config.border_radius_override {
            return radius;
        }
        let radius = theme.cosmic().corner_radii.radius_xl[0] as u32;
        if config.anchor_gap {
            radius
        } else if !config.expand_to_edges {
            radius.min(12)
        } else {
            0
        }
    }

    fn border_radius_for(&self, config: &CosmicPanelConfig) -> u32 {
        self.border_radius_with_theme(config, &self.colors.theme)
    }

    fn max_corner_radius(&self) -> u32 {
        let min_dim = self.actual_size.h.min(self.actual_size.w) as u32;
        min_dim.saturating_div(2)
    }

    fn padding_with_theme(&self, config: &CosmicPanelConfig, theme: &cosmic::Theme) -> u32 {
        if let Some(padding) = config.padding_override {
            return padding.min(config.max_padding());
        }
        if config.name == "Dock" {
            let roundness: cosmic::cosmic_theme::Roundness = theme.cosmic().corner_radii.into();
            match roundness {
                cosmic::cosmic_theme::Roundness::Round
                | cosmic::cosmic_theme::Roundness::SlightlyRound => 4,
                cosmic::cosmic_theme::Roundness::Square => 0,
            }
        } else {
            0
        }
    }

    pub fn padding(&self) -> u32 {
        self.padding_with_theme(&self.config, &self.colors.theme)
    }

    pub fn border_radius(&self) -> u32 {
        if let Some(animatable_state) = self.animate_state.as_ref() {
            animatable_state.cur.border_radius
        } else {
            self.border_radius_for(&self.config)
        }
    }

    pub fn gap(&self) -> u16 {
        if let Some(animatable_state) = self.animate_state.as_ref() {
            animatable_state.cur.gap
        } else {
            self.config.get_effective_anchor_gap() as u16
        }
    }

    pub fn id(&self) -> String {
        let id = format!(
            "panel-{}-{}-{}",
            self.config.name,
            self.config.output,
            self.output.as_ref().map(|o| o.2.name.clone().unwrap_or_default()).unwrap_or_default()
        );
        id
    }

    fn start_show_delay(&mut self) {
        if self.start_show_instant.borrow().is_none() {
            self.start_show_instant.borrow_mut().replace(Instant::now());
        }
    }

    fn show_delay_done(&self, intellihide: bool) -> bool {
        let mut start_show_instant_opt = self.start_show_instant.borrow_mut();
        if intellihide {
            *start_show_instant_opt = None;
            return true;
        }
        let unhide_delay = self.config.autohide_behavior.unhide_delay;
        if let Some(start_show_instant) = *start_show_instant_opt {
            let start_show_duration =
                match Instant::now().checked_duration_since(start_show_instant) {
                    Some(d) => d,
                    None => {
                        *start_show_instant_opt = None;
                        return true;
                    },
                };
            if start_show_duration >= Duration::from_millis(unhide_delay as u64) {
                *start_show_instant_opt = None;
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    fn reset_show_delay(&mut self) {
        *self.start_show_instant.borrow_mut() = None;
    }

    pub fn handle_focus(&mut self) {
        let (layer_surface, _) = if let Some(layer_surface) = self.layer.as_ref() {
            (layer_surface, layer_surface.wl_surface())
        } else {
            return;
        };

        let intellihide =
            matches!(self.config.autohide, AutoHide::OnOverlap) && self.overlap_notify.is_some();
        let intellihide_no_toplevel = intellihide && !self.has_toplevel_overlap();

        // Panel should remain visible until workspaces overview is no longer
        // shown
        if self.shared.workspaces_shown.get() {
            return;
        }

        let cur_hover = {
            let c_focused_surface = self.shared.c_focused_surface.borrow();
            let c_hovered_surface = self.shared.c_hovered_surface.borrow();
            // no transition if not configured for autohide
            let no_hover_focus =
                c_focused_surface.iter().all(|f| matches!(f.2, FocusStatus::LastFocused(_)))
                    && c_hovered_surface.iter().all(|f| matches!(f.2, FocusStatus::LastFocused(_)));
            if !self.config.autohide_enabled() {
                if no_hover_focus && self.animate_state.is_none() {
                    self.visibility = Visibility::Hidden;
                } else {
                    self.visibility = Visibility::Visible;
                }
                return;
            };

            c_hovered_surface.iter().fold(
                if self.animate_state.is_some() || intellihide_no_toplevel {
                    FocusStatus::Focused
                } else {
                    FocusStatus::LastFocused(self.start_instant)
                },
                |acc, (surface, _, f)| {
                    if surface.is_alive()
                        && (self.layer.as_ref().is_some_and(|s| *s.wl_surface() == *surface)
                            || self.popups.iter().any(|p| {
                                p.popup.c_popup.wl_surface() == surface
                                    || self
                                        .popups
                                        .iter()
                                        .any(|p| p.popup.c_popup.wl_surface() == surface)
                            }))
                        || self
                            .overflow_popup
                            .as_ref()
                            .is_some_and(|(p, _)| p.c_popup.wl_surface() == surface)
                    {
                        match (&acc, &f) {
                            (FocusStatus::LastFocused(t_acc), FocusStatus::LastFocused(t_cur)) => {
                                if t_cur > t_acc {
                                    *f
                                } else {
                                    acc
                                }
                            },
                            (FocusStatus::LastFocused(_), FocusStatus::Focused) => *f,
                            _ => acc,
                        }
                    } else {
                        acc
                    }
                },
            )
        };

        match self.visibility {
            Visibility::Hidden => {
                if matches!(cur_hover, FocusStatus::Focused) || intellihide_no_toplevel {
                    if self.show_delay_done(intellihide_no_toplevel) {
                        self.transitioning = true;
                        // start transition to visible
                        let margin = match self.config.anchor() {
                            PanelAnchor::Left | PanelAnchor::Right => -(self.dimensions.w),
                            PanelAnchor::Top | PanelAnchor::Bottom => -(self.dimensions.h),
                        } + self.config.get_hide_handle() as i32;
                        self.is_dirty = true;
                        self.needs_layout = true;
                        self.visibility = Visibility::TransitionToVisible {
                            last_instant: Instant::now(),
                            progress: Duration::new(0, 0),
                            prev_margin: margin,
                        };
                        Self::set_margin(
                            self.config.anchor,
                            self.config.get_margin() as i32,
                            self.additional_gap,
                            layer_surface,
                        );
                    } else {
                        self.start_show_delay();
                    }
                } else {
                    self.reset_show_delay();
                }
            },
            Visibility::Visible => {
                if let FocusStatus::LastFocused(t) = cur_hover {
                    // start transition to hidden
                    let duration_since_last_focus = match Instant::now().checked_duration_since(t) {
                        Some(d) => d,
                        None => return,
                    };

                    if duration_since_last_focus > self.config.get_hide_wait()
                        && (!intellihide || self.has_toplevel_overlap())
                    {
                        self.transitioning = true;
                        self.is_dirty = true;
                        self.needs_layout = true;
                        self.visibility = Visibility::TransitionToHidden {
                            last_instant: Instant::now(),
                            progress: Duration::new(0, 0),
                            prev_margin: 0,
                        }
                    }
                }
            },
            Visibility::TransitionToHidden { last_instant, progress, prev_margin } => {
                self.transitioning = true;

                let now = Instant::now();
                let total_t = self.config.get_hide_transition();
                let delta_t = match now.checked_duration_since(last_instant) {
                    Some(d) => d,
                    None => return,
                };
                let prev_progress = progress;
                let progress = match prev_progress.checked_add(delta_t) {
                    Some(d) => d,
                    None => return,
                };
                let progress_norm =
                    smootherstep(progress.as_millis() as f32 / total_t.as_millis() as f32);
                let handle = self.config.get_hide_handle() as i32;
                self.is_dirty = true;
                self.needs_layout = true;

                if matches!(cur_hover, FocusStatus::Focused)
                    || (intellihide && !self.has_toplevel_overlap())
                {
                    // start transition to visible
                    self.visibility = Visibility::TransitionToVisible {
                        last_instant: now,
                        progress: total_t.checked_sub(progress).unwrap_or_default(),
                        prev_margin,
                    }
                } else {
                    let panel_size = if self.config().is_horizontal() {
                        self.dimensions.h
                    } else {
                        self.dimensions.w
                    };
                    let target = -panel_size + handle;

                    let cur_pix = (progress_norm * target as f32) as i32;

                    if progress >= total_t {
                        if self.config.exclusive_zone() {
                            layer_surface.set_exclusive_zone(panel_size);
                        }

                        self.anchor_gap = target;
                        self.visibility = Visibility::Hidden;
                    } else {
                        if prev_margin != cur_pix {
                            if self.config.exclusive_zone() {
                                layer_surface.set_exclusive_zone(panel_size - cur_pix);
                            }

                            self.anchor_gap = cur_pix;
                        }
                        self.close_popups(|_| false);
                        self.visibility = Visibility::TransitionToHidden {
                            last_instant: now,
                            progress,
                            prev_margin: cur_pix,
                        };
                    }
                }
            },
            Visibility::TransitionToVisible { last_instant, progress, prev_margin } => {
                self.transitioning = true;

                let now = Instant::now();
                let total_t = self.config.get_hide_transition();
                let delta_t = match now.checked_duration_since(last_instant) {
                    Some(d) => d,
                    None => return,
                };
                let prev_progress = progress;
                let progress = match prev_progress.checked_add(delta_t) {
                    Some(d) => d,
                    None => return,
                };
                let progress_norm =
                    smootherstep(progress.as_millis() as f32 / total_t.as_millis() as f32);
                let handle = self.config.get_hide_handle() as i32;
                self.is_dirty = true;
                self.needs_layout = true;

                if matches!(cur_hover, FocusStatus::LastFocused(_))
                    && (!intellihide || !self.has_toplevel_overlap())
                {
                    // start transition to hide
                    self.close_popups(|_| false);
                    self.visibility = Visibility::TransitionToHidden {
                        last_instant: now,
                        progress: total_t.checked_sub(progress).unwrap_or_default(),
                        prev_margin,
                    }
                } else {
                    let panel_size = if self.config().is_horizontal() {
                        self.dimensions.h
                    } else {
                        self.dimensions.w
                    };
                    let start = -panel_size + handle;

                    let cur_pix = ((1.0 - progress_norm) * start as f32) as i32;

                    if progress >= total_t {
                        if self.config.exclusive_zone() {
                            layer_surface.set_exclusive_zone(panel_size);
                        }

                        self.anchor_gap = 0;
                        self.visibility = Visibility::Visible;
                        Self::set_margin(
                            self.config.anchor,
                            self.config.get_margin() as i32,
                            self.additional_gap,
                            layer_surface,
                        );
                    } else {
                        if prev_margin != cur_pix {
                            if self.config.exclusive_zone() {
                                layer_surface.set_exclusive_zone(panel_size - cur_pix);
                            }

                            self.anchor_gap = cur_pix;
                        }
                        self.visibility = Visibility::TransitionToVisible {
                            last_instant: now,
                            progress,
                            prev_margin: cur_pix,
                        };
                    }
                }
            },
        }
    }

    // Show auto-hide panels when workspace overlay is shown
    pub fn update_workspaces_shown(&mut self) {
        let (layer_surface, _) = if let Some(layer_surface) = self.layer.as_ref() {
            (layer_surface, layer_surface.wl_surface())
        } else {
            return;
        };

        // If panel isn't autohide, nothing to do
        if !self.config.autohide_enabled() {
            return;
        }

        if self.shared.workspaces_shown.get() {
            // Change to visibile state, without transition

            self.transitioning = true;
            self.is_dirty = true;
            self.needs_layout = true;
            let _panel_size =
                if self.config().is_horizontal() { self.dimensions.h } else { self.dimensions.w };

            self.anchor_gap = 0;
            self.visibility = Visibility::Visible;
            Self::set_margin(
                self.config.anchor,
                self.config.get_margin() as i32,
                self.additional_gap,
                layer_surface,
            );

            // Force panel to `Overlay` layer, so it will be above workspaces
            // overlay. TODO: Better solution?
            layer_surface.set_layer(Layer::Overlay);
        } else {
            // Restore layer
            let layer = match self.config().layer() {
                zwlr_layer_shell_v1::Layer::Background => Layer::Background,
                zwlr_layer_shell_v1::Layer::Bottom => Layer::Bottom,
                zwlr_layer_shell_v1::Layer::Top => Layer::Top,
                zwlr_layer_shell_v1::Layer::Overlay => Layer::Overlay,
                _ => {
                    return;
                },
            };
            layer_surface.set_layer(layer);

            // Transition visibility
            self.handle_focus();
        }
    }

    fn set_margin(
        anchor: PanelAnchor,
        margin: i32,
        additional_gap: i32,
        layer_surface: &LayerSurface,
    ) {
        match anchor {
            PanelAnchor::Left => layer_surface.set_margin(margin, 0, margin, additional_gap),
            PanelAnchor::Right => layer_surface.set_margin(margin, additional_gap, margin, 0),
            PanelAnchor::Top => layer_surface.set_margin(additional_gap, margin, 0, margin),
            PanelAnchor::Bottom => layer_surface.set_margin(0, margin, additional_gap, margin),
        };
    }

    pub fn constrain_dim(
        &self,
        size: Size<i32, Logical>,
        active_gap: Option<u32>,
    ) -> Size<i32, Logical> {
        let mut w: i32 = size.w;
        let mut h: i32 = size.h;

        let output_dims = self
            .output
            .as_ref()
            .and_then(|(_, _, info)| {
                info.modes.iter().find_map(|m| if m.current { Some(m.dimensions) } else { None })
            })
            .map(|(w, h)| (w as u32, h as u32));

        let (constrained_w, constrained_h) = self.config.get_dimensions(
            output_dims,
            self.suggested_length,
            active_gap,
            self.padding(),
        );
        if let Some(w_range) = constrained_w {
            w = w.clamp(w_range.start as i32, w_range.end as i32 - 1);
        }
        if let Some(h_range) = constrained_h {
            h = h.clamp(h_range.start as i32, h_range.end as i32 - 1);
        }

        (w, h).into()
    }

    pub(crate) fn create_layer_surface(
        &mut self,
        config: &CosmicPanelConfig,
        c_output: Option<&c_wl_output::WlOutput>,
        compositor_state: &CompositorState,
        fractional_scale_manager: Option<&FractionalScalingManager>,
        viewport: Option<&ViewporterState>,
        layer_state: &mut LayerShell,
        qh: &QueueHandle<GlobalState>,
    ) -> anyhow::Result<()> {
        let dimensions: Size<i32, Logical> =
            self.constrain_dim((0, 0).into(), Some(self.gap() as u32));

        let layer = match config.layer() {
            zwlr_layer_shell_v1::Layer::Background => Layer::Background,
            zwlr_layer_shell_v1::Layer::Bottom => Layer::Bottom,
            zwlr_layer_shell_v1::Layer::Top => Layer::Top,
            zwlr_layer_shell_v1::Layer::Overlay => Layer::Overlay,
            _ => bail!("Invalid layer"),
        };

        let surface = compositor_state.create_surface(qh);
        let client_surface = layer_state.create_layer_surface(
            qh,
            surface,
            layer,
            Some(config.name.clone()),
            c_output,
        );
        client_surface.set_keyboard_interactivity(match config.keyboard_interactivity {
            xdg_shell_wrapper_config::KeyboardInteractivity::None => KeyboardInteractivity::None,
            xdg_shell_wrapper_config::KeyboardInteractivity::Exclusive => {
                KeyboardInteractivity::Exclusive
            },
            xdg_shell_wrapper_config::KeyboardInteractivity::OnDemand => {
                KeyboardInteractivity::OnDemand
            },
        });
        client_surface.set_size(dimensions.w.try_into().unwrap(), dimensions.h.try_into().unwrap());

        client_surface.set_anchor(config.anchor.into());

        let input_region = Region::new(compositor_state)?;
        client_surface.wl_surface().set_input_region(Some(input_region.wl_region()));
        self.input_region.replace(input_region);
        self.compositor_state = Some(compositor_state.clone());

        let fractional_scale =
            fractional_scale_manager.map(|f| f.fractional_scaling(client_surface.wl_surface(), qh));

        let viewport = viewport.map(|v| v.get_viewport(client_surface.wl_surface(), qh));

        client_surface.commit();
        if let Some(notify) = self.overlap_notify.as_ref() {
            let notification = notify.notify.notify_on_overlap(
                match client_surface.kind() {
                    SurfaceKind::Wlr(zwlr_layer_surface_v1) => zwlr_layer_surface_v1,
                    _ => unimplemented!(),
                },
                qh,
                OverlapNotificationV1 { surface: client_surface.wl_surface().clone() },
            );
            self.notification_subscription = Some(notification);
        }

        if let Some(blur_manager) = self.blur_manager.as_ref() {
            self.blur_surface =
                Some(blur_manager.get_background_effect(client_surface.wl_surface(), qh, ()));
            self.corner_radius_wlr =
                self.corner_radius_manager.as_ref().filter(|m| m.version() >= 2).map(|m| {
                    m.get_corner_radius_layer(
                        match client_surface.kind() {
                            SurfaceKind::Wlr(w) => w,
                            _ => unimplemented!(),
                        },
                        qh,
                        (),
                    )
                });
        }
        self.layer = Some(client_surface);
        self.layer_fractional_scale = fractional_scale;
        self.layer_viewport = viewport;
        self.dimensions = dimensions;
        self.has_frame = true;
        self.space_event = Rc::new(Cell::new(Some(SpaceEvent::WaitConfigure {
            first: true,
            width: dimensions.w,
            height: dimensions.h,
        })));
        self.is_dirty = true;
        self.needs_layout = true;
        Ok(())
    }

    pub(crate) fn recreate_layer_surface(
        &mut self,
        config: &CosmicPanelConfig,
        compositor_state: &CompositorState,
        fractional_scale_manager: Option<&FractionalScalingManager>,
        viewport: Option<&ViewporterState>,
        layer_state: &mut LayerShell,
        qh: &QueueHandle<GlobalState>,
    ) -> anyhow::Result<()> {
        info!("Recreating the layer surface of panel {} for anchor {:?}", self.id(), config.anchor);

        self.close_popups(|_| false);
        for mut subsurface in std::mem::take(&mut self.subsurfaces) {
            if let Some(fractional_scale) = subsurface.subsurface.fractional_scale.take() {
                fractional_scale.destroy();
            }
            if let Some(viewport) = subsurface.subsurface.viewport.take() {
                viewport.destroy();
            }
            subsurface.subsurface.c_subsurface.destroy();
            subsurface.subsurface.c_surface.destroy();
        }

        // objects referencing the previous layer surface
        self.notification_subscription = None;
        self.blur_surface = None;
        self.corner_radius_wlr = None;
        self.layer_fractional_scale = None;
        self.layer_viewport = None;
        self.input_region = None;

        // XXX implicitly drops egl_surface first to avoid segfault
        self.egl_surface = None;
        let previous_surface = self.layer.take().map(|layer| layer.wl_surface().clone());
        self.damage_tracked_renderer = None;

        if let Some(previous_surface) = previous_surface {
            self.shared
                .c_focused_surface
                .borrow_mut()
                .retain(|(surface, _, _)| *surface != previous_surface);
            self.shared
                .c_hovered_surface
                .borrow_mut()
                .retain(|(surface, _, _)| *surface != previous_surface);
        }

        let mut config = config.clone();
        if self.maximized && !config.keep_style_on_maximize {
            config.maximize();
        }

        // state which is relative to the orientation of the panel or to the
        // size of its layer surface
        self.dimensions = Default::default();
        self.actual_size = Default::default();
        self.container_length = 0;
        self.suggested_length = None;
        self.pending_dimensions = None;
        self.animate_state = None;
        self.minimize_applet_rect = Default::default();

        self.layer_overlaps.clear();
        self.toplevel_overlaps.clear();
        self.logical_layer_start_overlap = 0;
        self.logical_layer_end_overlap = 0;
        self.transitioning = false;
        self.visibility =
            if config.autohide_enabled() { Visibility::Hidden } else { Visibility::Visible };
        self.anchor_gap = 0;
        self.is_background_dirty = true;

        if let Some(bg) = self.background_element.take() {
            self.space.unmap_elem(&CosmicMappedInternal::Background(bg));
        }

        self.config = config.clone();

        let c_output = self.output.as_ref().map(|(o, _, _)| o.clone());
        self.create_layer_surface(
            &config,
            c_output.as_ref(),
            compositor_state,
            fractional_scale_manager,
            viewport,
            layer_state,
            qh,
        )?;

        Ok(())
    }

    fn apply_animation_state(&mut self) {
        if let Some(animation_state) = self.animate_state.as_mut() {
            self.damage_tracked_renderer = Some(OutputDamageTracker::new(
                self.dimensions.to_f64().to_physical(self.scale).to_i32_round(),
                self.scale,
                smithay::utils::Transform::Flipped180,
            ));
            let progress = (Instant::now().duration_since(animation_state.started_at).as_millis()
                as f32)
                / animation_state.duration.as_millis() as f32;
            self.is_dirty = true;
            self.needs_layout = true;
            if progress >= 1.0 {
                tracing::info!("Animation finished, setting bg_color to end value");
                if let CosmicPanelBackground::Color(c) = self.config.background {
                    self.colors = PanelColors::new(self.colors.theme.clone())
                        .with_color_override(Some([c[0], c[1], c[2], self.config.opacity]));
                } else {
                    self.colors.color_override = None;
                }
                self.animate_state = None;
                self.relax_all();
                return;
            }

            animation_state.progress = progress;
            let progress = smootherstep(progress);
            let new_cur = AnimatableState {
                // TODO: blend in perceptual color space?
                bg_color: [
                    animation_state.start.bg_color[0]
                        + (animation_state.end.bg_color[0] - animation_state.start.bg_color[0])
                            * progress,
                    animation_state.start.bg_color[1]
                        + (animation_state.end.bg_color[1] - animation_state.start.bg_color[1])
                            * progress,
                    animation_state.start.bg_color[2]
                        + (animation_state.end.bg_color[2] - animation_state.start.bg_color[2])
                            * progress,
                    animation_state.start.bg_color[3]
                        + (animation_state.end.bg_color[3] - animation_state.start.bg_color[3])
                            * progress,
                ],
                border_radius: (animation_state.start.border_radius as f32
                    + ((animation_state.end.border_radius as f32
                        - animation_state.start.border_radius as f32)
                        * progress))
                    .round() as u32,
                expanded: animation_state.start.expanded
                    + ((animation_state.end.expanded - animation_state.start.expanded) * progress),
                gap: (animation_state.start.gap as f32
                    + ((animation_state.end.gap as f32 - animation_state.start.gap as f32)
                        * progress))
                    .round() as u16,
            };
            animation_state.cur = new_cur;
        }
    }

    pub fn set_additional_gap(&mut self, gap: i32) {
        if self.additional_gap == gap {
            return;
        }
        self.is_dirty = true;
        self.needs_layout = true;
        self.additional_gap = gap;
        let intellihide = self.overlap_notify.is_some();
        if ((intellihide && !self.has_toplevel_overlap())
            || matches!(self.visibility, Visibility::Visible))
            && !matches!(
                self.space_event.as_ref().get(),
                Some(SpaceEvent::WaitConfigure { first, .. }) if first
            )
            && let Some(layer) = self.layer.as_ref()
        {
            Self::set_margin(
                self.config.anchor,
                self.config.get_margin() as i32,
                self.additional_gap,
                layer,
            );
            self.anchor_gap = 0;
        }
    }

    pub fn handle_events(
        &mut self,
        _dh: &DisplayHandle,
        popup_manager: &mut PopupManager,
        time: u32,
        throttle: Option<Duration>,
        mut renderer: Option<&mut GlesRenderer>,
        qh: &QueueHandle<GlobalState>,
    ) -> Instant {
        let mapped = self.space.elements().count();
        self.space.refresh();
        if self.space.elements().count() != mapped {
            self.is_dirty = true;
            self.needs_layout = true;
        }
        self.apply_animation_state();

        self.handle_focus();
        let mut should_render = false;

        match self.space_event.take() {
            Some(SpaceEvent::Quit) => {
                info!("root layer shell surface removed.");
            },
            Some(SpaceEvent::WaitConfigure { first, width, height }) if first => {
                tracing::info!("Waiting for configure event");
                self.space_event.replace(Some(SpaceEvent::WaitConfigure { first, width, height }));
            },
            _ => {
                if let (Some(size), Some(layer_surface)) =
                    (self.pending_dimensions.take(), self.layer.as_ref())
                {
                    if let Some(corner_radius_wlr) = self.corner_radius_wlr.as_ref() {
                        corner_radius_wlr.unset_radius();
                        corner_radius_wlr.unset_padding();
                    }

                    let width: u32 = size.w.try_into().unwrap();
                    let height: u32 = size.h.try_into().unwrap();
                    if self.config.is_horizontal() {
                        layer_surface.set_size(0, height);
                    } else {
                        layer_surface.set_size(width, 0);
                    }
                    let list_thickness = match self.config.anchor() {
                        PanelAnchor::Left | PanelAnchor::Right => width,
                        PanelAnchor::Top | PanelAnchor::Bottom => height,
                    };

                    if !self.config.autohide_enabled() && self.config.exclusive_zone() {
                        self.layer.as_ref().unwrap().set_exclusive_zone(list_thickness as i32);
                        if self.config.get_effective_anchor_gap() > 0 {
                            Self::set_margin(
                                self.config.anchor,
                                self.config.get_effective_anchor_gap() as i32,
                                self.additional_gap,
                                layer_surface,
                            );
                            self.anchor_gap = 0;
                        }
                    } else if self.config.autohide_enabled()
                        && matches!(self.visibility, Visibility::Hidden)
                    {
                        if self.config.exclusive_zone() {
                            layer_surface.set_exclusive_zone(list_thickness as i32);
                        }
                        Self::set_margin(
                            self.config.anchor,
                            self.config.get_margin() as i32,
                            self.additional_gap,
                            layer_surface,
                        );
                        self.anchor_gap =
                            -(list_thickness as i32) + self.config.get_hide_handle() as i32;
                    }
                    layer_surface.wl_surface().commit();
                    layer_surface.wl_surface().frame(qh, layer_surface.wl_surface().clone());

                    info!("{:?}", self.space_event);
                } else if self.layer.is_some() {
                    should_render = true;
                    if self.needs_layout {
                        _ = self.layout_();
                    }
                }
            },
        }

        if let Some(renderer) = renderer.as_mut() {
            let prev = self.popups.len();
            self.popups.retain_mut(|p: &mut WrapperPopup| {
                let ret = p.handle_events(popup_manager, renderer);
                if !ret {
                    if let Some(w) = p.popup.fractional_scale.as_ref() {
                        w.destroy();
                    }
                    if let Some(w) = p.popup.viewport.as_ref() {
                        w.destroy();
                    }
                    self.shared
                        .c_focused_surface
                        .borrow_mut()
                        .retain(|s| s.0 != *p.popup.c_popup.wl_surface());
                    self.shared
                        .c_hovered_surface
                        .borrow_mut()
                        .retain(|s| s.0 != *p.popup.c_popup.wl_surface());
                    self.s_focused_surface.retain(|s| {
                        !s.0.wl_surface().is_some_and(|s| s.as_ref() == p.s_surface.wl_surface())
                    });
                    self.s_hovered_surface.retain(|s| {
                        !s.surface
                            .wl_surface()
                            .is_some_and(|s| s.as_ref() == p.s_surface.wl_surface())
                    });
                }
                ret
            });
            self.subsurfaces.retain_mut(|s: &mut WrapperSubsurface| s.handle_events());
            self.handle_overflow_popup_events(renderer);
            if prev == self.popups.len() && should_render {
                let frame_due = self.is_dirty && self.has_frame;
                let res = self.render(renderer, time, throttle, qh);
                if res.is_err() && frame_due && self.is_dirty && self.has_frame {
                    self.render_failing_since.get_or_insert_with(Instant::now);
                } else {
                    self.render_failing_since = None;
                }
                if let Err(e) = res {
                    error!("Failed to render, error: {:?}", e);
                }
            }
        }

        self.last_dirty.unwrap_or_else(Instant::now)
    }

    pub fn configure_panel_layer(
        &mut self,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        renderer: &mut Option<GlesRenderer>,
    ) {
        self.is_dirty = true;
        self.needs_layout = true;
        let (w, h) = configure.new_size;
        match self.space_event.take() {
            Some(e) => match e {
                SpaceEvent::WaitConfigure { first, mut width, mut height } => {
                    if w != 0 {
                        width = w as i32;
                        if self.config.is_horizontal() {
                            self.suggested_length.replace(w);
                        }
                    }
                    if h != 0 {
                        height = h as i32;
                        if !self.config.is_horizontal() {
                            self.suggested_length.replace(h);
                        }
                    }

                    if width <= 0 {
                        width = 1;
                    }
                    if height <= 0 {
                        height = 1;
                    }
                    let dim = self.constrain_dim((width, height).into(), Some(self.gap() as u32));

                    if first {
                        if self.additional_gap != 0 {
                            let additional_gap = std::mem::take(&mut self.additional_gap);
                            // force update of the margin
                            self.set_additional_gap(additional_gap);
                        }
                        let client_egl_surface = unsafe {
                            ClientEglSurface::new(
                                WlEglSurface::new(
                                    self.layer.as_ref().unwrap().wl_surface().id(),
                                    dim.w,
                                    dim.h,
                                )
                                .unwrap(), // TODO remove unwrap
                                self.layer.as_ref().unwrap().wl_surface().clone(),
                            )
                        };
                        let new_egl_display = if let Some(renderer) = renderer.as_ref() {
                            renderer.egl_context().display().clone()
                        } else {
                            let client_egl_display = ClientEglDisplay {
                                display: self.c_display.as_ref().unwrap().clone(),
                            };
                            unsafe {
                                EGLDisplay::new(client_egl_display)
                                    .expect("Failed to create EGL display")
                            }
                        };

                        let egl_context = EGLContext::new_with_config(
                            &new_egl_display,
                            GlAttributes {
                                version: (2, 0),
                                profile: None,
                                debug: cfg!(debug_assertions),
                                vsync: false,
                            },
                            PixelFormatRequirements::_8_bit(),
                        )
                        .expect("Failed to create EGL context");

                        let mut new_renderer = if let Some(renderer) = renderer.take() {
                            renderer
                        } else {
                            unsafe {
                                _ = egl_context.make_current();

                                let capabilities =
                                    GlesRenderer::supported_capabilities(&egl_context)
                                        .expect("Failed to query EGL Context");
                                // capabilities.retain(|cap| *cap !=
                                // Capability::);
                                GlesRenderer::with_capabilities(egl_context, capabilities)
                                    .expect("Failed to create EGL Surface")
                            }
                        };

                        let mut egl_surface = unsafe {
                            EGLSurface::new(
                                &new_egl_display,
                                new_renderer
                                    .egl_context()
                                    .pixel_format()
                                    .expect("Failed to get pixel format from EGL context "),
                                new_renderer.egl_context().config_id(),
                                client_egl_surface,
                            )
                            .expect("Failed to create EGL Surface")
                        };
                        _ = unsafe {
                            new_renderer.egl_context().make_current_with_surface(&egl_surface)
                        };

                        // bind before setting swap interval
                        let _ = new_renderer.bind(&mut egl_surface);
                        let swap_success =
                            unsafe { SwapInterval(new_egl_display.get_display_handle().handle, 0) }
                                == 1;
                        if !swap_success {
                            error!("Failed to set swap interval");
                        }

                        renderer.replace(new_renderer);
                        self.egl_surface.replace(egl_surface);
                    }
                    if let (Some(renderer), Some(egl_surface)) =
                        (renderer.as_mut(), self.egl_surface.as_mut())
                    {
                        let scaled_size = dim.to_f64().to_physical(self.scale).to_i32_round();
                        _ = unsafe {
                            renderer.egl_context().make_current_with_surface(egl_surface)
                        };
                        let _ = renderer.bind(egl_surface);

                        // The panel deliberately collapses to a degenerate size
                        // to force a reconfigure but
                        // that size must not be *published*
                        // to the compositor because a too-small surface causes
                        // fatal `radius_too_large`.
                        // `render()` already refuses to
                        // draw below 20px keep the published size in lockstep
                        // with that.
                        if dim.w > 20 && dim.h > 20 {
                            egl_surface.resize(scaled_size.w, scaled_size.h, 0, 0);
                            if let Some(viewport) = self.layer_viewport.as_ref() {
                                viewport.set_destination(dim.w.max(1), dim.h.max(1));
                            }
                        }
                    }

                    self.dimensions = (dim.w, dim.h).into();
                    self.damage_tracked_renderer = Some(OutputDamageTracker::new(
                        dim.to_f64().to_physical(self.scale).to_i32_round(),
                        self.scale,
                        smithay::utils::Transform::Flipped180,
                    ));
                },
                SpaceEvent::Quit => (),
            },
            None => {
                let mut width = self.dimensions.w;
                let mut height = self.dimensions.h;
                if w != 0 {
                    width = w as i32;
                    if self.config.is_horizontal() {
                        self.suggested_length.replace(w);
                    }
                }
                if h != 0 {
                    height = h as i32;
                    if !self.config.is_horizontal() {
                        self.suggested_length.replace(h);
                    }
                }
                if width == 0 {
                    width = 1;
                }
                if height == 0 {
                    height = 1;
                }
                let dim = self.constrain_dim((width, height).into(), Some(self.gap() as u32));

                if let (Some(renderer), Some(egl_surface)) =
                    (renderer.as_mut(), self.egl_surface.as_mut())
                {
                    _ = unsafe { renderer.egl_context().make_current_with_surface(egl_surface) };
                    let _ = renderer.bind(egl_surface);
                    let scaled_size = dim.to_f64().to_physical(self.scale).to_i32_round();
                    // See note in the other resize branch (never publish a
                    // degenerate intermediate size)
                    if dim.w > 20 && dim.h > 20 {
                        egl_surface.resize(scaled_size.w, scaled_size.h, 0, 0);
                        if let Some(viewport) = self.layer_viewport.as_ref() {
                            viewport.set_destination(dim.w, dim.h);
                        }
                    }
                }
                self.dimensions = (dim.w, dim.h).into();
                self.damage_tracked_renderer = Some(OutputDamageTracker::new(
                    dim.to_f64().to_physical(self.scale).to_i32_round(),
                    self.scale,
                    smithay::utils::Transform::Flipped180,
                ));
            },
        }
    }

    pub fn is_dark(&self, system_is_dark: bool) -> bool {
        match &self.config.background {
            CosmicPanelBackground::ThemeDefault | CosmicPanelBackground::Color(_) => system_is_dark,
            CosmicPanelBackground::Dark => true,
            CosmicPanelBackground::Light => false,
        }
    }

    pub fn set_theme(&mut self, colors: PanelColors) {
        let color = colors.bg_color(self.config.opacity, self.maximized);

        // clamp border radius
        let border_radius = self
            .border_radius_with_theme(&self.config, &colors.theme)
            .min(self.actual_size.w as u32 / 2)
            .min(self.actual_size.h as u32 / 2);
        if let Some(animate_state) = self.animate_state.as_mut() {
            animate_state.end.bg_color = color;
            animate_state.end.border_radius = border_radius;
        } else {
            let start = AnimatableState {
                bg_color: self.colors.bg_color(self.config.opacity, self.maximized),
                border_radius: self
                    .border_radius()
                    .min(self.actual_size.w as u32 / 2)
                    .min(self.actual_size.h as u32 / 2),
                expanded: if self.config.expand_to_edges { 1.0 } else { 0.0 },
                gap: self.gap(),
            };

            let cur = start.clone();
            let mut end = start.clone();
            end.bg_color = color;
            end.border_radius = border_radius;
            self.animate_state = Some(AnimateState {
                start,
                end,
                cur,
                started_at: Instant::now(),
                progress: 0.0,
                duration: Duration::from_millis(300),
            })
        }

        for e in self.space.elements() {
            let CosmicMappedInternal::OverflowButton(b) = e else {
                continue;
            };
            b.set_theme(colors.theme.clone());
            b.force_redraw();
        }
        for e in self
            .overflow_center
            .elements()
            .chain(self.overflow_left.elements())
            .chain(self.overflow_right.elements())
        {
            let PopupMappedInternal::Popup(e) = e else {
                continue;
            };
            e.set_theme(colors.theme.clone());
            e.force_redraw();
        }
        self.colors = colors;
        self.is_dirty = true;
        self.needs_layout = true;
    }

    /// clear the panel
    pub fn clear(&mut self) {
        self.is_dirty = true;
        self.needs_layout = true;
        self.close_popups(|_| false);
        self.overflow_popup = None;
        self.damage_tracked_renderer = Some(OutputDamageTracker::new(
            self.dimensions.to_f64().to_physical(self.scale).to_i32_round(),
            self.scale,
            smithay::utils::Transform::Flipped180,
        ));
        self.space.refresh();
    }

    pub fn apply_positioner_state(
        &self,
        positioner: &XdgPositioner,
        pos_state: PositionerState,
        s_surface: &PopupSurface,
    ) {
        let PositionerState {
            rect_size,
            anchor_rect,
            anchor_edges,
            gravity,
            constraint_adjustment,
            offset,
            reactive,
            parent_size,
            parent_configure: _,
        } = pos_state;
        let p_offset =
            if let Some(s) = self.space.elements().find(|w| {
                s_surface
                    .get_parent_surface()
                    .is_some_and(|s| w.wl_surface().is_some_and(|w| w.as_ref() == &s))
            }) {
                self.space.element_location(s).unwrap_or_else(|| (0, 0).into())
            } else if self.popups.iter().any(|p| {
                s_surface.get_parent_surface().is_some_and(|s| &s == p.s_surface.wl_surface())
            }) {
                (0, 0).into()
            } else if let Some(p) = self.overflow_popup.as_ref().and_then(|(_, section)| {
                let space = match section {
                    OverflowSection::Left => &self.overflow_left,
                    OverflowSection::Center => &self.overflow_center,
                    OverflowSection::Right => &self.overflow_right,
                };
                space
                    .elements()
                    .find(|w| {
                        s_surface
                            .get_parent_surface()
                            .is_some_and(|s| w.wl_surface().is_some_and(|w| w.as_ref() == &s))
                    })
                    .map(|w| space.element_location(w).unwrap_or_else(|| (0, 0).into()))
            }) {
                p
            } else {
                tracing::warn!("No parent surface found for popup");
                (0, 0).into()
            };

        positioner.set_size(rect_size.w.max(1), rect_size.h.max(1));
        positioner.set_anchor_rect(
            anchor_rect.loc.x + p_offset.x,
            anchor_rect.loc.y + p_offset.y,
            anchor_rect.size.w.max(1),
            anchor_rect.size.h.max(1),
        );
        positioner.set_anchor(Anchor::try_from(anchor_edges as u32).unwrap_or(Anchor::None));
        positioner.set_gravity(Gravity::try_from(gravity as u32).unwrap_or(Gravity::None));

        positioner.set_constraint_adjustment(
            u32::from(constraint_adjustment).try_into().unwrap_or(ConstraintAdjustment::empty()),
        );
        positioner.set_offset(offset.x, offset.y);
        if positioner.version() >= 3 {
            if reactive {
                positioner.set_reactive();
            }
            if let Some(parent_size) = parent_size {
                positioner.set_parent_size(parent_size.w, parent_size.h);
            }
        }
    }

    pub fn update_config(
        &mut self,
        config: CosmicPanelConfig,
        bg_color: Option<[f32; 4]>,
        animate: bool,
    ) {
        // avoid animating if currently maximized
        if self.maximized {
            return;
        }

        self.apply_config(config, bg_color, animate);
    }

    fn apply_config(
        &mut self,
        config: CosmicPanelConfig,
        bg_color: Option<[f32; 4]>,
        animate: bool,
    ) {
        let bg_color =
            bg_color.unwrap_or_else(|| self.colors.bg_color(config.opacity, self.maximized));
        if config.anchor() != self.config.anchor() {
            panic!("Applying an anchor change without recreating the layer surface");
        }

        let mut needs_commit = false;
        if config.exclusive_zone != self.config.exclusive_zone
            && let Some(l) = self.layer.as_ref()
        {
            let list_thickness = if config.exclusive_zone {
                match self.config.anchor() {
                    PanelAnchor::Left | PanelAnchor::Right => self.dimensions.w,
                    PanelAnchor::Top | PanelAnchor::Bottom => self.dimensions.h,
                }
            } else {
                -1
            };

            l.set_exclusive_zone(list_thickness);
            needs_commit = true;
        }

        if !config.autohide_enabled() && self.config.autohide_enabled() {
            if let Some(l) = self.layer.as_ref() {
                let margin = config.get_effective_anchor_gap() as i32;
                Self::set_margin(config.anchor, margin, self.additional_gap, l);
                self.anchor_gap = 0;
                let list_thickness = match self.config.anchor() {
                    PanelAnchor::Left | PanelAnchor::Right => self.dimensions.w,
                    PanelAnchor::Top | PanelAnchor::Bottom => self.dimensions.h,
                };
                l.set_exclusive_zone(list_thickness);
                let (width, height) = if self.config.is_horizontal() {
                    (0, self.dimensions.h)
                } else {
                    (self.dimensions.w, 0)
                };
                l.set_size(width as u32, height as u32);
                needs_commit = true;
            }
        } else if self.config.get_effective_anchor_gap() != config.get_effective_anchor_gap()
            && let Some(l) = self.layer.as_ref()
        {
            let margin = config.get_effective_anchor_gap() as i32;
            Self::set_margin(config.anchor, margin, self.additional_gap, l);
            self.anchor_gap = 0;
            needs_commit = true;
        }

        // try to force rearrangement
        if config.autohide_enabled() && !self.config.autohide_enabled()
            || !config.autohide_enabled() && self.config.autohide_enabled()
        {
            if let Some(l) = self.layer.as_ref() {
                let (w, h) = match self.config.anchor() {
                    PanelAnchor::Left | PanelAnchor::Right => {
                        (self.dimensions.w.saturating_add(1), self.dimensions.h)
                    },
                    PanelAnchor::Top | PanelAnchor::Bottom => {
                        (self.dimensions.w, self.dimensions.h.saturating_add(1))
                    },
                };

                l.set_size(w as u32, h as u32);
                needs_commit = true;
            }
            self.is_dirty = true;
            self.needs_layout = true;
        }

        if config.anchor_gap != self.config.anchor_gap {
            if self.config.is_horizontal() {
                if let Some(l) = self.suggested_length {
                    self.dimensions.w = l as i32;
                }
            } else if let Some(l) = self.suggested_length {
                self.dimensions.h = l as i32;
            }
        }

        if self.config.expand_to_edges != config.expand_to_edges {
            self.reset_overflow();
        }

        if needs_commit && let Some(l) = self.layer.as_ref() {
            l.commit();
        }

        if animate {
            let start = AnimatableState {
                bg_color: self.colors.bg_color(self.config.opacity, self.maximized),
                border_radius: self
                    .border_radius()
                    .min(self.actual_size.w as u32 / 2)
                    .min(self.actual_size.h as u32 / 2),
                expanded: if self.config.expand_to_edges { 1.0 } else { 0.0 },
                gap: self.gap(),
            };
            let end = AnimatableState {
                bg_color,
                border_radius: self
                    .border_radius_with_theme(&config, &self.colors.theme)
                    .min(self.actual_size.w as u32 / 2)
                    .min(self.actual_size.h as u32 / 2),
                expanded: if config.expand_to_edges { 1.0 } else { 0.0 },
                gap: config.get_effective_anchor_gap() as u16,
            };
            if let Some(animated_state) = self.animate_state.as_mut() {
                animated_state.start = animated_state.cur.clone();
                animated_state.end = end;
                animated_state.started_at = Instant::now();
                animated_state.progress = 0.0;
            } else {
                self.animate_state = Some(AnimateState {
                    cur: start.clone(),
                    start,
                    end,
                    progress: 0.0,
                    started_at: Instant::now(),
                    duration: Duration::from_millis(300), // TODO make configurable
                });
            }
        }

        let applet_size_changed = config.size != self.config.size
            || config.size_center != self.config.size_center
            || config.size_wings != self.config.size_wings;
        let spacing_changed =
            config.spacing != self.config.spacing || config.margin != self.config.margin;

        self.config = config;

        if applet_size_changed {
            self.pending_dimensions =
                Some(if self.config.is_horizontal() { (0, 1) } else { (1, 0) }.into());
            self.is_dirty = true;
            self.needs_layout = true;
        }

        if spacing_changed {
            self.apply_layer_overlaps();
        }

        self.clear();
        self.update_applet_settings();
    }

    pub(crate) fn output_name(&self) -> String {
        self.output.as_ref().and_then(|o| o.2.name.clone()).unwrap_or_default()
    }

    fn clients_for(
        &self,
        client: &ClientId,
    ) -> Option<(Side, std::sync::MutexGuard<'_, Vec<PanelClient>>)> {
        for (side, clients) in [
            (Side::WingStart, &self.clients_left),
            (Side::Center, &self.clients_center),
            (Side::WingEnd, &self.clients_right),
        ] {
            let guard = clients.lock().unwrap();
            if guard.iter().any(|c| c.has_client(client)) {
                return Some((side, guard));
            }
        }
        None
    }

    pub fn panel_settings_for(&self, client: &ClientId) -> Option<PanelSettings> {
        let (side, _clients) = self.clients_for(client)?;
        Some(PanelSettings::new(&self.config, self.output_name(), side))
    }

    pub fn has_applet_settings(&self, client: &ClientId) -> bool {
        self.clients_for(client).is_some_and(|(_, clients)| {
            clients.iter().any(|c| {
                c.has_client(client)
                    && c.applet_settings.as_ref().is_some_and(AppletSettings::is_alive)
            })
        })
    }

    pub fn set_applet_settings(&self, client: &ClientId, settings: AppletSettings) {
        if let Some((_, mut clients)) = self.clients_for(client)
            && let Some(panel_client) = clients.iter_mut().find(|c| c.has_client(client))
        {
            panel_client.applet_settings = Some(settings);
        }
    }

    pub fn remove_applet_settings(&self, client: &ClientId, object: ObjectId) {
        if let Some((_, mut clients)) = self.clients_for(client)
            && let Some(panel_client) = clients.iter_mut().find(|c| c.has_client(client))
            && panel_client.applet_settings.as_ref().is_some_and(|s| s.object_id() == object)
        {
            panel_client.applet_settings = None;
        }
    }

    pub fn update_applet_settings(&self) {
        for (side, clients) in [
            (Side::WingStart, &self.clients_left),
            (Side::Center, &self.clients_center),
            (Side::WingEnd, &self.clients_right),
        ] {
            let settings = PanelSettings::new(&self.config, self.output_name(), side);
            let mut clients = clients.lock().unwrap();
            for client in clients.iter_mut() {
                if client.applet_settings.as_ref().is_some_and(|s| !s.is_alive()) {
                    client.applet_settings = None;
                    continue;
                }
                if let Some(applet_settings) = client.applet_settings.as_mut() {
                    applet_settings.update(settings.clone());
                }
            }
        }
    }

    pub fn applets_use_settings_protocol(&self) -> bool {
        [&self.clients_left, &self.clients_center, &self.clients_right].into_iter().all(|clients| {
            clients.lock().unwrap().iter().all(|client| {
                client.client.is_none()
                    || client.applet_settings.as_ref().is_some_and(AppletSettings::is_alive)
            })
        })
    }

    pub fn reset_overflow(&mut self) {
        // re-map all windows to the main space from overflow
        // remove all overflow buttons and popups
        let overflow = self
            .overflow_left
            .elements()
            .cloned()
            .chain(self.overflow_center.elements().cloned())
            .chain(self.overflow_right.elements().cloned())
            .collect::<Vec<_>>();

        for e in overflow {
            self.overflow_left.unmap_elem(&e);
            self.overflow_center.unmap_elem(&e);
            self.overflow_right.unmap_elem(&e);
            let window = match e {
                PopupMappedInternal::Window(w) => w,
                _ => continue,
            };
            let Some(wl_surface) = window.wl_surface() else {
                continue;
            };
            with_states(&wl_surface, |states| {
                with_fractional_scale(states, |fractional_scale| {
                    fractional_scale.set_preferred_scale(self.scale);
                });
            });
            self.space.map_element(CosmicMappedInternal::Window(window), (0, 0), false);
        }
        // remove all button elements from the space
        let buttons = self
            .space
            .elements()
            .cloned()
            .filter_map(|e| {
                if let CosmicMappedInternal::OverflowButton(b) = e { Some(b) } else { None }
            })
            .collect::<Vec<_>>();

        for b in buttons {
            self.space.unmap_elem(&CosmicMappedInternal::OverflowButton(b.clone()));
        }

        // send None for configure to force re-configure all windows
        let elements = self.space.elements().cloned().collect::<Vec<_>>();
        for e in elements {
            if let CosmicMappedInternal::Window(w) = e
                && let Some(t) = w.toplevel()
            {
                t.with_pending_state(|s| {
                    s.size = None;
                });
                t.send_pending_configure();
            }
        }
        self.close_popups(|_| false);

        self.is_dirty = true;
        self.needs_layout = true;
    }

    pub fn set_maximized(&mut self, maximized: bool, config: CosmicPanelConfig, opacity: f32) {
        let was_maximized = self.maximized;
        if was_maximized == maximized && self.config == config {
            return;
        }

        let bg_color = self.colors.bg_color(opacity, was_maximized);
        let animate = !self.config.autohide_enabled();
        if !was_maximized {
            self.apply_config(config, Some(bg_color), animate);
            self.maximized = maximized;
        } else {
            self.maximized = maximized;
            self.apply_config(config, Some(bg_color), animate);
            if let Some(s) = self.animate_state.as_mut() {
                s.end.bg_color[3] = self.config.opacity;
            }
        }
    }

    pub fn cleanup(&mut self, compositor_state: &sctk::compositor::CompositorState) {
        self.input_region = Some(Region::new(compositor_state).unwrap());
    }

    pub fn dirty_subsurface(
        &mut self,
        renderer: Option<&mut GlesRenderer>,
        compositor_state: &sctk::compositor::CompositorState,
        wl_subcompositor: &SubcompositorState,
        fractional_scale_manager: Option<&FractionalScalingManager>,
        viewport: Option<&ViewporterState>,
        qh: &QueueHandle<GlobalState>,
        wlsurface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        let Some(renderer) = renderer else {
            return;
        };
        self.is_dirty = true;
        self.needs_layout = true;
        self.space.refresh();

        let mut s_bbox = bbox_from_surface_tree(wlsurface, (0, 0));
        s_bbox.size.w += 20;
        if let Some(s) = self.subsurfaces.iter_mut().find(|s| s.s_surface == *wlsurface) {
            let Some(offset) = self.space.element_location(&s.parent) else {
                return;
            };

            if s_bbox != s.subsurface.rectangle && s_bbox.size.w > 0 && s_bbox.size.h > 0 {
                let p_s_bbox = s_bbox.to_f64().to_physical_precise_round(self.scale);
                _ = unsafe {
                    renderer.egl_context().make_current_with_surface(&s.subsurface.egl_surface)
                };
                s.subsurface.egl_surface.resize(p_s_bbox.size.w, p_s_bbox.size.h, 0, 0);
                s.subsurface
                    .c_subsurface
                    .set_position(offset.x + s_bbox.loc.x, offset.y + s_bbox.loc.y);
                s.subsurface.rectangle = s_bbox;

                if let Some(viewport) = &s.subsurface.viewport {
                    viewport.set_destination(s_bbox.size.w.max(1), s_bbox.size.h.max(1));
                }
            }

            s.subsurface.dirty = true;
        } else if let Some(ls) = self.layer.as_ref() {
            if s_bbox.size.w == 0 || s_bbox.size.h == 0 {
                return;
            }
            let Some(parent_id) = self.space.elements().find(|m| {
                let Some(t) = m.toplevel() else {
                    return false;
                };
                t.wl_surface().client() == wlsurface.client()
            }) else {
                return;
            };

            let Some(offset) = self.space.element_location(parent_id) else {
                return;
            };
            // create and insert subsurface
            // let new_surface = self
            let (c_subsurface, c_surface) =
                wl_subcompositor.create_subsurface(ls.wl_surface().clone(), qh);
            let fractional_scale =
                fractional_scale_manager.map(|f| f.fractional_scaling(&c_surface, qh));

            let viewport = viewport.map(|v| {
                with_states(wlsurface, |states| {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale.set_preferred_scale(self.scale);
                    });
                });
                let viewport = v.get_viewport(&c_surface, qh);
                viewport.set_destination(s_bbox.size.w.max(1), s_bbox.size.h.max(1));
                viewport
            });
            if fractional_scale.is_none() {
                c_surface.set_buffer_scale(self.scale as i32);
            }
            let input_region = Region::new(compositor_state).ok();

            // TODO: support input in subsurfaces...
            c_surface.set_input_region(input_region.as_ref().map(|r| r.wl_region()));
            let p_s_bbox = s_bbox.to_f64().to_physical_precise_round(self.scale);
            let wl_egl_surface =
                match WlEglSurface::new(c_surface.id(), p_s_bbox.size.w, p_s_bbox.size.h) {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::error!("Failed to create WlEglSurface: {:?}", err);
                        return;
                    },
                };
            let client_egl_surface =
                unsafe { ClientEglSurface::new(wl_egl_surface, c_surface.clone()) };

            c_subsurface.set_position(offset.x + s_bbox.loc.x, offset.y + s_bbox.loc.y);

            c_surface.commit();

            self.subsurfaces.push(WrapperSubsurface {
                parent: parent_id.clone(),
                subsurface: PanelSubsurface {
                    egl_surface: unsafe {
                        EGLSurface::new(
                            renderer.egl_context().display(),
                            renderer
                                .egl_context()
                                .pixel_format()
                                .expect("Failed to get pixel format from EGL context "),
                            renderer.egl_context().config_id(),
                            client_egl_surface,
                        )
                        .expect("Failed to initialize EGL Surface")
                    },
                    c_subsurface,
                    c_surface,
                    dirty: true,
                    rectangle: s_bbox,
                    wrapper_rectangle: offset,
                    has_frame: true,
                    fractional_scale,
                    viewport,
                    scale: self.scale,
                    damage_tracked_renderer: OutputDamageTracker::new(
                        s_bbox.size.to_f64().to_physical(self.scale).to_i32_round(),
                        self.scale,
                        smithay::utils::Transform::Flipped180,
                    ),
                    parent: ls.wl_surface().clone(),
                },
                s_surface: wlsurface.clone(),
            });
        }
    }

    pub fn minimize_window(&mut self, surface: ToplevelSurface) -> bool {
        let w = self
            .space
            .elements()
            .find(|e| {
                if let CosmicMappedInternal::Window(w) = e
                    && let Some(t) = w.toplevel()
                {
                    return *t == surface;
                }
                false
            })
            .cloned();

        if let Some(window) = w {
            self.space.unmap_elem(&window);
            self.unmapped_windows.push(window);
            true
        } else {
            false
        }
    }

    pub fn unminimize_window(&mut self, surface: ToplevelSurface) -> bool {
        let pos = self.unmapped_windows.iter().position(|e| {
            if let CosmicMappedInternal::Window(w) = e
                && let Some(t) = w.toplevel()
            {
                return *t == surface;
            }
            false
        });

        if let Some(idx) = pos {
            let window = self.unmapped_windows.remove(idx);
            if let Some(wl_surface) = window.wl_surface() {
                with_states(&wl_surface, |states| {
                    with_fractional_scale(states, |fractional_scale| {
                        fractional_scale.set_preferred_scale(self.scale);
                    });
                });
            }
            self.space.map_element(window, (0, 0), false);
            true
        } else {
            false
        }
    }

    pub(crate) fn blur(
        &self,
        rect: smithay::utils::Rectangle<i32, Logical>,
        mut corners: [u32; 4],
    ) {
        if self.colors.panel_blur(self.config.opacity) {
            if let Some(corner_radius_wlr) = self.corner_radius_wlr.as_ref() {
                let max_radius = self.max_corner_radius().min(
                    rect.size.h.min(rect.size.w).min(self.actual_size.w).min(self.actual_size.h)
                        as u32
                        / 2,
                );
                let gap = (self.gap() as u32).min(max_radius);

                let padding = match self.config.anchor {
                    PanelAnchor::Left => [rect.loc.y, 0, rect.loc.y, gap as i32],
                    PanelAnchor::Right => [rect.loc.y, gap as i32, rect.loc.y, 0],
                    PanelAnchor::Top => [gap as i32, rect.loc.x, 0, rect.loc.x],
                    PanelAnchor::Bottom => [0, rect.loc.x, gap as i32, rect.loc.x],
                };
                if self.actual_size.w <= 1 || self.actual_size.h <= 1 {
                    corner_radius_wlr.unset_padding();
                } else {
                    corner_radius_wlr.set_padding(padding[0], padding[1], padding[2], padding[3]);
                }
                for corner in &mut corners {
                    *corner = (*corner).min(max_radius);
                }

                if self.actual_size.w <= 1 || self.actual_size.h <= 1 {
                    corner_radius_wlr.unset_radius();
                } else {
                    corner_radius_wlr.set_radius(corners[0], corners[1], corners[2], corners[3]);
                }
            }
            if let Some((blur_surface, compositor_state)) =
                self.blur_surface.as_ref().zip(self.compositor_state.as_ref())
            {
                let Ok(blur_region) = Region::new(compositor_state) else {
                    tracing::error!("Failed to create input region for blur");
                    return;
                };
                let (x, y) = match self.config.anchor {
                    PanelAnchor::Left => (self.anchor_gap, 0),
                    PanelAnchor::Right => (-self.anchor_gap, 0),
                    PanelAnchor::Top => (0, self.anchor_gap),
                    PanelAnchor::Bottom => (0, -self.anchor_gap),
                };
                blur_region.add(x, y, rect.size.w, rect.size.h);
                blur_surface.set_blur_region(Some(blur_region.wl_region()));
            }
        } else if let Some(blur_surface) = self.blur_surface.as_ref() {
            blur_surface.set_blur_region(None);
        }
    }

    pub(crate) fn enable_blur_capacity(
        &mut self,
        blur_manager: Option<&ExtBackgroundEffectManagerV1>,
    ) {
        if let Some(blur_manager) = blur_manager
            && self.blur_surface.is_none()
        {
            self.colors.enable_blur();

            if let Some(surface) = self.layer.as_ref() {
                self.blur_surface =
                    Some(blur_manager.get_background_effect(surface.wl_surface(), &self.qh, ()));
                if self.corner_radius_wlr.is_none() {
                    self.corner_radius_wlr =
                        self.corner_radius_manager.as_ref().filter(|m| m.version() >= 2).map(|m| {
                            m.get_corner_radius_layer(
                                match surface.kind() {
                                    SurfaceKind::Wlr(w) => w,
                                    _ => unimplemented!(),
                                },
                                &self.qh,
                                (),
                            )
                        });
                }
            }
            self.blur_manager = Some(blur_manager.clone());
        } else if let Some(blur_surface) = self.blur_surface.take()
            && blur_manager.is_none()
        {
            blur_surface.destroy();
            self.blur_manager = None;
        }
        self.is_dirty = true;
        self.needs_layout = true;
    }

    pub(crate) fn update_popup_corners(
        &mut self,
        corners: CacheableCorners,
        surface: &WlSurface,
    ) -> bool {
        let Some(popup) = self.popups.iter_mut().find(|p| p.s_surface.wl_surface() == surface)
        else {
            return false;
        };
        let Some(corner_manager) = self.corner_radius_manager.as_ref() else {
            return false;
        };

        if corner_manager.version() < 2 {
            return false;
        }

        let corners_surface = popup.popup.corner_radius.take().unwrap_or_else(|| {
            corner_manager.get_corner_radius_surface(
                popup.popup.c_popup.xdg_surface(),
                &self.qh,
                (),
            )
        });

        if let Some(Corners { top_left, top_right, bottom_right, bottom_left }) = corners.0 {
            corners_surface.set_radius(top_left, top_right, bottom_right, bottom_left);
        } else {
            corners_surface.unset_radius();
        }

        popup.popup.corner_radius = Some(corners_surface);

        true
    }

    pub(crate) fn commit_popup_blur(
        &mut self,
        region: Option<&Vec<Rectangle<i32, Logical>>>,
        surface: &WlSurface,
    ) -> bool {
        let Some(popup) = self.popups.iter_mut().find(|p| p.s_surface.wl_surface() == surface)
        else {
            return false;
        };
        let Some(blur_manager) = self.blur_manager.as_ref() else {
            return false;
        };

        let blur_surface = popup.popup.blur_surface.take().unwrap_or_else(|| {
            blur_manager.get_background_effect(popup.popup.c_popup.wl_surface(), &self.qh, ())
        });

        let Some(compositor_state) = self.compositor_state.as_ref() else {
            tracing::error!("Missing compositor state");
            return false;
        };

        let region = region.map(|r| {
            let wl_region = Region::new(compositor_state).unwrap();
            for Rectangle { loc, size } in r {
                wl_region.add(loc.x, loc.y, size.w, size.h);
            }
            wl_region
        });
        blur_surface.set_blur_region(region.as_ref().map(|r| r.wl_region()));

        popup.popup.blur_surface = Some(blur_surface);

        true
    }
}

impl Drop for PanelSpace {
    fn drop(&mut self) {
        // request processes to stop
        let _ = self.shared.applet_tx.try_send(AppletMsg::Cleanup(self.id()));
        self.clients_center.lock().unwrap().clear();
        self.clients_left.lock().unwrap().clear();
        self.clients_right.lock().unwrap().clear();
        if let Some(blur_surface) = self.blur_surface.take() {
            blur_surface.destroy();
        }
        if let Some(corner_radius_wlr) = self.corner_radius_wlr.take() {
            corner_radius_wlr.destroy();
        }
    }
}
