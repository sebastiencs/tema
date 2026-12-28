use std::collections::{BTreeMap, VecDeque};

use crate::{
    clients::{Client, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, zwlr_layer_shell_v1, zwlr_layer_surface_v1, Constants, WaylandId, WlSurfaceId,
        XdgPopupId, ZwlrLayerShellV1Id, ZwlrLayerSurfaceV1Id,
    },
    region::RectI,
    state::{ObjectId, OutputId, State},
    wayland_objects::{
        wl_display::WlDisplay,
        wl_surface::WlSurface,
        xdg_popup::{AssignLayerParentError, XdgPopup},
        zwlr_layer_shell_v1::ZwlrLayerShellV1,
    },
};

const ANCHOR_TOP: u32 = 1;
const ANCHOR_BOTTOM: u32 = 2;
const ANCHOR_LEFT: u32 = 4;
const ANCHOR_RIGHT: u32 = 8;
const ANCHOR_MASK: u32 = ANCHOR_TOP | ANCHOR_BOTTOM | ANCHOR_LEFT | ANCHOR_RIGHT;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LayerMargins {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum LayerShellLayer {
    Background,
    Bottom,
    Top,
    Overlay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayerKeyboardFocus {
    None,
    OnDemand { layer: LayerShellLayer },
    Exclusive { layer: LayerShellLayer },
}

fn max_keyboard_interactivity_for_version(version: u32) -> u32 {
    if version >= 4 {
        zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand as u32
    } else {
        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32
    }
}

impl LayerShellLayer {
    pub fn from_raw(raw: u32) -> Option<Self> {
        Some(match raw {
            value if value == zwlr_layer_shell_v1::Layer::Background as u32 => Self::Background,
            value if value == zwlr_layer_shell_v1::Layer::Bottom as u32 => Self::Bottom,
            value if value == zwlr_layer_shell_v1::Layer::Top as u32 => Self::Top,
            value if value == zwlr_layer_shell_v1::Layer::Overlay as u32 => Self::Overlay,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LayerSurfaceState {
    layer: LayerShellLayer,
    desired_width: i32,
    desired_height: i32,
    anchor: u32,
    exclusive_zone: i32,
    margin: LayerMargins,
    keyboard_interactivity: u32,
    exclusive_edge: Option<u32>,
}

impl LayerSurfaceState {
    fn new(layer: LayerShellLayer) -> Self {
        Self {
            layer,
            desired_width: 0,
            desired_height: 0,
            anchor: 0,
            exclusive_zone: 0,
            margin: LayerMargins::default(),
            keyboard_interactivity: zwlr_layer_surface_v1::KeyboardInteractivity::None as u32,
            exclusive_edge: None,
        }
    }
}

/// Assigns every field the pending state sets onto `target`. Returns whether
/// any field actually changed value. Does not take the pending state.
fn merge_pending(target: &mut LayerSurfaceState, pending: &PendingLayerSurfaceState) -> bool {
    let mut changed = false;
    if let Some(width) = pending.desired_width {
        if target.desired_width != width {
            target.desired_width = width;
            changed = true;
        }
    }
    if let Some(height) = pending.desired_height {
        if target.desired_height != height {
            target.desired_height = height;
            changed = true;
        }
    }
    if let Some(anchor) = pending.anchor {
        if target.anchor != anchor {
            target.anchor = anchor;
            changed = true;
        }
    }
    if let Some(exclusive_zone) = pending.exclusive_zone {
        if target.exclusive_zone != exclusive_zone {
            target.exclusive_zone = exclusive_zone;
            changed = true;
        }
    }
    if let Some(margin) = pending.margin {
        if target.margin != margin {
            target.margin = margin;
            changed = true;
        }
    }
    if let Some(keyboard_interactivity) = pending.keyboard_interactivity {
        if target.keyboard_interactivity != keyboard_interactivity {
            target.keyboard_interactivity = keyboard_interactivity;
            changed = true;
        }
    }
    if let Some(layer) = pending.layer {
        if target.layer != layer {
            target.layer = layer;
            changed = true;
        }
    }
    if let Some(exclusive_edge) = pending.exclusive_edge {
        if target.exclusive_edge != exclusive_edge {
            target.exclusive_edge = exclusive_edge;
            changed = true;
        }
    }
    changed
}
#[derive(Clone, Debug, Default)]
pub(crate) struct PendingLayerSurfaceState {
    desired_width: Option<i32>,
    desired_height: Option<i32>,
    anchor: Option<u32>,
    exclusive_zone: Option<i32>,
    margin: Option<LayerMargins>,
    keyboard_interactivity: Option<u32>,
    layer: Option<LayerShellLayer>,
    exclusive_edge: Option<Option<u32>>,
}

/// The request-time outcome of checking one layer-surface commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LayerCommitKind {
    /// The layer surface was closed; the commit is accepted and does nothing.
    Closed,
    /// The initial commit, which attaches no buffer.
    Initial,
    /// A commit attaching a buffer.
    Map,
    /// A null-buffer commit while mapped.
    Unmap,
    /// Any other commit.
    Other,
}

/// The layer part of one content update.
#[derive(Clone, Debug, Default)]
pub(crate) struct LayerCommitCapture {
    pub(crate) initial: bool,
    pub(crate) pending: PendingLayerSurfaceState,
    pub(crate) map: bool,
    pub(crate) unmap: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LayerConfigure {
    serial: u32,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerPlacement {
    pub output_id: OutputId,
    pub rect: RectI,
    pub configure_size: (u32, u32),
    pub layer: LayerShellLayer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SceneLayerPlacement {
    pub output_id: OutputId,
    pub rect: RectI,
    pub layer: LayerShellLayer,
}

pub(crate) struct SceneLayerLayout {
    pub background_roots: Vec<Resolved<WlSurfaceId>>,
    pub bottom_roots: Vec<Resolved<WlSurfaceId>>,
    pub top_roots: Vec<Resolved<WlSurfaceId>>,
    pub overlay_roots: Vec<Resolved<WlSurfaceId>>,
    pub usable_by_output: BTreeMap<OutputId, RectI>,
    pub placements_by_root: BTreeMap<Resolved<WlSurfaceId>, SceneLayerPlacement>,
}

#[derive(Clone, Copy, Debug)]
struct LayerSnapshot {
    root_surface: Resolved<WlSurfaceId>,
    root_index: usize,
    output_id: OutputId,
    mapped: bool,
    layer: LayerShellLayer,
    desired_width: i32,
    desired_height: i32,
    anchor: u32,
    exclusive_zone: i32,
    margin: LayerMargins,
    exclusive_edge: Option<u32>,
    actual_width: i32,
    actual_height: i32,
}

#[derive(Debug, Default)]
struct ComputedLayerLayout {
    placements: BTreeMap<Resolved<WlSurfaceId>, LayerPlacement>,
    usable_by_output: BTreeMap<OutputId, RectI>,
    background_roots: Vec<Resolved<WlSurfaceId>>,
    bottom_roots: Vec<Resolved<WlSurfaceId>>,
    top_roots: Vec<Resolved<WlSurfaceId>>,
    overlay_roots: Vec<Resolved<WlSurfaceId>>,
}

#[derive(Clone, Copy, Debug)]
pub struct LayerLayoutObjectSnapshot<'a> {
    pub root_surface: Resolved<WlSurfaceId>,
    /// `root_surface`'s object, for a caller that holds it grabbed: the layout
    /// reads this instead of looking the root up in the object map.
    pub surface: Option<&'a WlSurface>,
    pub resolved_layer_surface: Option<Resolved<ZwlrLayerSurfaceV1Id>>,
    pub layer_surface: Option<&'a ZwlrLayerSurfaceV1>,
}

impl LayerLayoutObjectSnapshot<'static> {
    pub fn for_surface(root_surface: Resolved<WlSurfaceId>) -> Self {
        Self {
            root_surface,
            surface: None,
            resolved_layer_surface: None,
            layer_surface: None,
        }
    }
}

impl<'a> LayerLayoutObjectSnapshot<'a> {
    pub fn with_surface<'b>(self, surface: &'b WlSurface) -> LayerLayoutObjectSnapshot<'b>
    where
        'a: 'b,
    {
        LayerLayoutObjectSnapshot {
            root_surface: self.root_surface,
            surface: Some(surface),
            resolved_layer_surface: self.resolved_layer_surface,
            layer_surface: self.layer_surface,
        }
    }

    pub fn with_layer_surface<'b>(
        self,
        resolved_layer_surface: Resolved<ZwlrLayerSurfaceV1Id>,
        layer_surface: &'b ZwlrLayerSurfaceV1,
    ) -> LayerLayoutObjectSnapshot<'b>
    where
        'a: 'b,
    {
        LayerLayoutObjectSnapshot {
            root_surface: self.root_surface,
            surface: self.surface,
            resolved_layer_surface: Some(resolved_layer_surface),
            layer_surface: Some(layer_surface),
        }
    }
}

#[derive(Debug)]
pub struct ZwlrLayerSurfaceV1 {
    id: ZwlrLayerSurfaceV1Id,
    manager: Resolved<ZwlrLayerShellV1Id>,
    version: u32,
    surface: Resolved<WlSurfaceId>,
    requested_output_id: Option<OutputId>,
    assigned_output_id: Option<OutputId>,
    namespace: String,
    initial_layer: LayerShellLayer,
    current: LayerSurfaceState,
    /// The state as the client has committed it so far: `current` once every
    /// captured commit is applied. Request-time checks read this.
    committed: LayerSurfaceState,
    pending: PendingLayerSurfaceState,
    initial_commit_complete: bool,
    /// Set when the initial commit is captured (request time).
    initial_commit_requested: bool,
    mapped: bool,
    /// Set when a map commit is captured and cleared on unmap/close (request time).
    mapped_requested: bool,
    closed: bool,
    needs_layout_refresh: bool,
    next_configure_serial: u32,
    pending_configures: VecDeque<LayerConfigure>,
    last_acked: Option<LayerConfigure>,
    last_sent_configure_size: Option<(u32, u32)>,
    popup_children: Vec<Resolved<XdgPopupId>>,
}

impl ZwlrLayerSurfaceV1 {
    pub fn new(
        id: ZwlrLayerSurfaceV1Id,
        manager: Resolved<ZwlrLayerShellV1Id>,
        version: u32,
        surface: Resolved<WlSurfaceId>,
        requested_output_id: Option<OutputId>,
        layer: LayerShellLayer,
        namespace: String,
    ) -> Self {
        Self {
            id,
            manager,
            version,
            surface,
            requested_output_id,
            assigned_output_id: requested_output_id,
            namespace,
            initial_layer: layer,
            current: LayerSurfaceState::new(layer),
            committed: LayerSurfaceState::new(layer),
            pending: PendingLayerSurfaceState::default(),
            initial_commit_complete: false,
            initial_commit_requested: false,
            mapped: false,
            mapped_requested: false,
            closed: false,
            needs_layout_refresh: false,
            next_configure_serial: 1,
            pending_configures: VecDeque::new(),
            last_acked: None,
            last_sent_configure_size: None,
            popup_children: Vec::new(),
        }
    }

    pub fn client_id(&self) -> ClientId {
        self.surface.client_id()
    }

    pub fn surface_id(&self) -> WlSurfaceId {
        self.surface.wayland_id()
    }

    pub fn surface_object_id(&self) -> ObjectId {
        self.surface.object_id()
    }

    pub fn surface(&self) -> Resolved<WlSurfaceId> {
        self.surface
    }

    pub fn manager(&self) -> Resolved<ZwlrLayerShellV1Id> {
        self.manager
    }

    pub fn requested_output_id(&self) -> Option<OutputId> {
        self.requested_output_id
    }

    pub fn resolved_output_id(&self, state: &State) -> Option<OutputId> {
        match self.requested_output_id {
            Some(output_id) => state.output_bounds(output_id).map(|_| output_id),
            None => self
                .assigned_output_id
                .filter(|output_id| state.output_bounds(*output_id).is_some()),
        }
    }

    pub fn layer(&self) -> LayerShellLayer {
        self.current.layer
    }

    pub fn keyboard_interactivity(&self) -> u32 {
        self.current.keyboard_interactivity
    }

    pub fn is_mapped(&self) -> bool {
        self.mapped
    }

    #[cfg(test)]
    pub(crate) fn test_set_mapped(&mut self, mapped: bool) {
        self.mapped = mapped;
        self.mapped_requested = mapped;
    }

    #[cfg(test)]
    pub(crate) fn test_set_keyboard_interactivity(&mut self, keyboard_interactivity: u32) {
        self.current.keyboard_interactivity = keyboard_interactivity;
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn add_popup_child(&mut self, popup: Resolved<XdgPopupId>) {
        self.popup_children.push(popup);
    }

    pub fn remove_popup_child(&mut self, popup: Resolved<XdgPopupId>) {
        self.popup_children.retain(|candidate| *candidate != popup);
    }

    pub fn has_popup_child(&self, popup: Resolved<XdgPopupId>) -> bool {
        self.popup_children.contains(&popup)
    }

    pub fn is_topmost_popup(&self, popup: Resolved<XdgPopupId>) -> bool {
        self.popup_children.last().copied() == Some(popup)
    }

    pub fn popup_children(&self) -> &[Resolved<XdgPopupId>] {
        &self.popup_children
    }

    pub fn popup_anchor_geometry(&self, state: &State) -> RectI {
        let Some(surface) = self.surface.try_ref(state) else {
            return RectI { x: 0, y: 0, width: 0, height: 0 };
        };
        surface
            .logical_size()
            .map(|size| RectI { x: 0, y: 0, width: size.width, height: size.height })
            .unwrap_or(RectI { x: 0, y: 0, width: 0, height: 0 })
    }

    fn reset_after_unmap(&mut self) {
        // Keep `pending_configures` so in-flight configures stay distinguishable
        // after an unmap/remap cycle. Smithay carries this for clients like waybar.
        // Keep `current` layer properties (size, anchor, margin, layer, exclusive
        // zone, keyboard interactivity) across unmap/remap, matching wlroots,
        // Smithay, jay, and Hyprland. `pending`, `last_acked`, `committed`,
        // `initial_commit_requested`, and `mapped_requested` are request-time state
        // handled by `take_commit_capture`.
        self.initial_commit_complete = false;
        self.mapped = false;
        self.last_sent_configure_size = None;
        self.needs_layout_refresh = true;
    }

    fn make_inert_after_close(&mut self) {
        self.current = LayerSurfaceState::new(self.initial_layer);
        self.committed = LayerSurfaceState::new(self.initial_layer);
        self.pending = PendingLayerSurfaceState::default();
        self.initial_commit_complete = false;
        self.initial_commit_requested = false;
        self.mapped = false;
        self.mapped_requested = false;
        self.pending_configures.clear();
        self.last_acked = None;
        self.last_sent_configure_size = None;
        self.needs_layout_refresh = false;
    }

    fn next_serial(&mut self) -> u32 {
        let serial = self.next_configure_serial;
        self.next_configure_serial = self.next_configure_serial.saturating_add(1);
        serial
    }

    fn send_error(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        code: zwlr_layer_surface_v1::Error,
        message: impl AsRef<str>,
    ) {
        client.send_protocol_error(dispatcher, self.id.into(), code as u32, message);
    }

    /// The error checks of a layer state; sends the protocol error and returns
    /// `Err` on the first failure. Changes nothing.
    fn validate_state(
        &self,
        state: &LayerSurfaceState,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<(), ()> {
        if state.anchor & !ANCHOR_MASK != 0 {
            self.send_error(
                client,
                dispatcher,
                zwlr_layer_surface_v1::Error::InvalidAnchor,
                "zwlr_layer_surface_v1.set_anchor contained unknown bits",
            );
            return Err(());
        }

        let max_keyboard = max_keyboard_interactivity_for_version(self.version);
        if state.keyboard_interactivity > max_keyboard {
            self.send_error(
                client,
                dispatcher,
                zwlr_layer_surface_v1::Error::InvalidKeyboardInteractivity,
                "zwlr_layer_surface_v1.set_keyboard_interactivity used an invalid value",
            );
            return Err(());
        }

        if state.desired_width == 0
            && (state.anchor & (ANCHOR_LEFT | ANCHOR_RIGHT)) != (ANCHOR_LEFT | ANCHOR_RIGHT)
        {
            self.send_error(
                client,
                dispatcher,
                zwlr_layer_surface_v1::Error::InvalidSize,
                "zwlr_layer_surface_v1 width 0 requires left and right anchors",
            );
            return Err(());
        }

        if state.desired_height == 0
            && (state.anchor & (ANCHOR_TOP | ANCHOR_BOTTOM)) != (ANCHOR_TOP | ANCHOR_BOTTOM)
        {
            self.send_error(
                client,
                dispatcher,
                zwlr_layer_surface_v1::Error::InvalidSize,
                "zwlr_layer_surface_v1 height 0 requires top and bottom anchors",
            );
            return Err(());
        }

        if let Some(edge) = state.exclusive_edge {
            if self.version < zwlr_layer_surface_v1::SET_EXCLUSIVE_EDGE_SINCE {
                self.send_error(
                    client,
                    dispatcher,
                    zwlr_layer_surface_v1::Error::InvalidExclusiveEdge,
                    "zwlr_layer_surface_v1.set_exclusive_edge requires version 5",
                );
                return Err(());
            }
            if edge & !ANCHOR_MASK != 0 || edge.count_ones() != 1 || state.anchor & edge != edge {
                self.send_error(
                    client,
                    dispatcher,
                    zwlr_layer_surface_v1::Error::InvalidExclusiveEdge,
                    "zwlr_layer_surface_v1 exclusive edge must be one of the anchored edges",
                );
                return Err(());
            }
        }

        Ok(())
    }

    /// Request-time check of a commit: read-only apart from the protocol errors
    /// it sends. `None` means the commit is rejected.
    pub(crate) fn check_commit(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        has_pending_buffer_attach: bool,
        is_null_buffer_commit: bool,
    ) -> Option<LayerCommitKind> {
        if self.closed {
            return Some(LayerCommitKind::Closed);
        }

        let mut next = self.committed;
        merge_pending(&mut next, &self.pending);
        self.validate_state(&next, client, dispatcher).ok()?;

        if !self.initial_commit_requested {
            if has_pending_buffer_attach {
                self.send_error(
                    client,
                    dispatcher,
                    zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                    "initial layer-surface commit must not attach a buffer",
                );
                return None;
            }
            return Some(LayerCommitKind::Initial);
        }

        if has_pending_buffer_attach && self.last_acked.is_none() {
            self.send_error(
                client,
                dispatcher,
                zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                "layer-surface must ack the latest configure before attaching a buffer",
            );
            return None;
        }

        Some(if is_null_buffer_commit && self.mapped_requested {
            LayerCommitKind::Unmap
        } else if has_pending_buffer_attach {
            LayerCommitKind::Map
        } else {
            LayerCommitKind::Other
        })
    }

    /// Request-time capture of a checked commit: moves the pending state into the
    /// committed state and records what the apply step must do.
    pub(crate) fn take_commit_capture(&mut self, kind: LayerCommitKind) -> LayerCommitCapture {
        if kind == LayerCommitKind::Closed {
            return LayerCommitCapture::default();
        }
        let pending = std::mem::take(&mut self.pending);
        merge_pending(&mut self.committed, &pending);
        match kind {
            LayerCommitKind::Initial => self.initial_commit_requested = true,
            LayerCommitKind::Map => self.mapped_requested = true,
            LayerCommitKind::Unmap => {
                self.initial_commit_requested = false;
                self.mapped_requested = false;
                self.last_acked = None;
            }
            LayerCommitKind::Other | LayerCommitKind::Closed => {}
        }
        LayerCommitCapture {
            initial: kind == LayerCommitKind::Initial,
            pending,
            map: kind == LayerCommitKind::Map,
            unmap: kind == LayerCommitKind::Unmap,
        }
    }

    fn send_configure(&mut self, size: (u32, u32), dispatcher: &mut ClientDispatcher) {
        let serial = self.next_serial();
        self.pending_configures
            .push_back(LayerConfigure { serial, width: size.0, height: size.1 });
        self.last_sent_configure_size = Some(size);
        self.send_event(
            zwlr_layer_surface_v1::Event::Configure { serial, width: size.0, height: size.1 },
            dispatcher,
        );
    }

    pub fn send_closed(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.closed {
            return;
        }
        self.make_inert_after_close();
        self.closed = true;
        self.send_event(zwlr_layer_surface_v1::Event::Closed, dispatcher);
    }

    fn snapshot(
        &self,
        state: &State,
        root_surface: Resolved<WlSurfaceId>,
        root_index: usize,
    ) -> Option<LayerSnapshot> {
        if self.closed {
            return None;
        }
        let output_id = self.resolved_output_id(state)?;
        let actual_size = self
            .surface
            .try_ref(state)
            .and_then(WlSurface::logical_size);
        let (actual_width, actual_height) = actual_size
            .map(|size| (size.width, size.height))
            .unwrap_or((self.current.desired_width.max(0), self.current.desired_height.max(0)));
        Some(LayerSnapshot {
            root_surface,
            root_index,
            output_id,
            mapped: self.mapped,
            layer: self.current.layer,
            desired_width: self.current.desired_width,
            desired_height: self.current.desired_height,
            anchor: self.current.anchor,
            exclusive_zone: self.current.exclusive_zone,
            margin: self.current.margin,
            exclusive_edge: self.current.exclusive_edge,
            actual_width,
            actual_height,
        })
    }
}

impl Resolved<ZwlrLayerSurfaceV1Id> {
    fn ensure_output_assignment(self, state: &mut State) {
        let (requested_output_id, assigned_output_id) = {
            let layer = self.rref(state);
            (layer.requested_output_id, layer.assigned_output_id)
        };
        if requested_output_id.is_some() {
            return;
        }
        if assigned_output_id.is_some_and(|output_id| state.output_bounds(output_id).is_some()) {
            return;
        }
        let active_output = state.active_output_id();
        self.ref_mut(state).assigned_output_id = active_output;
    }

    fn dismiss_popup_children(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let popups = std::mem::take(&mut self.ref_mut(state).popup_children);
        if popups.is_empty() {
            return;
        }
        client.dismiss_popup_ids(
            state,
            dispatcher,
            popups
                .into_iter()
                .filter(|popup| popup.exists(state))
                .collect(),
            Some(self.wayland_id()),
        );
    }

    fn unregister_from_manager(self, state: &mut State) {
        let manager = self.rref(state).manager;
        let Some(manager) = manager.try_ref_mut(state) else {
            return;
        };
        manager.unregister_surface(self.wayland_id());
    }

    /// Applies a captured commit: the layer state, then the map / unmap / initial
    /// effects. It sends no protocol error; the check already did.
    pub(crate) fn apply_commit(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        capture: &LayerCommitCapture,
    ) {
        let (was_mapped, was_keyboard_interactivity, was_layer) = {
            let Some(layer) = self.try_ref_mut(state) else {
                return;
            };
            if layer.closed {
                return;
            }
            let was_mapped = layer.mapped;
            let was_keyboard_interactivity = layer.current.keyboard_interactivity;
            let was_layer = layer.current.layer;

            if merge_pending(&mut layer.current, &capture.pending) {
                layer.needs_layout_refresh = true;
            }

            (was_mapped, was_keyboard_interactivity, was_layer)
        };

        if capture.initial {
            let needs_refresh = {
                let layer = self.ref_mut(state);
                layer.initial_commit_complete = true;
                layer.needs_layout_refresh = true;
                should_refresh_focus_after_commit(
                    was_mapped,
                    was_keyboard_interactivity,
                    was_layer,
                    layer,
                )
            };
            if needs_refresh {
                for seat in state.seats.ids() {
                    crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
                }
            }
            return;
        }

        if capture.map {
            self.ref_mut(state).mapped = true;
        }

        if capture.unmap {
            self.dismiss_popup_children(client, state, dispatcher);
            self.ref_mut(state).reset_after_unmap();
        }

        let needs_refresh = should_refresh_focus_after_commit(
            was_mapped,
            was_keyboard_interactivity,
            was_layer,
            self.rref(state),
        );
        if needs_refresh {
            for seat in state.seats.ids() {
                crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
            }
        }
    }

    fn destroy_impl(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (popups, surface_id) = {
            let layer = self.rref(state);
            (layer.popup_children.clone(), layer.surface)
        };
        self.dismiss_popup_children(client, state, dispatcher);
        // The dismissed popups outlive this object: drop their link to it.
        for popup in popups {
            let Some(popup) = popup.try_ref_mut(state) else {
                continue;
            };
            popup.parent_destroyed();
            let popup_surface = popup
                .xdg_surface()
                .try_ref(state)
                .map(|xdg_surface| xdg_surface.wl_surface());
            if let Some(popup_surface) = popup_surface.and_then(|id| id.try_ref_mut(state)) {
                popup_surface.set_popup_parent_layer_surface(None);
            }
        }
        if surface_id.exists(state) {
            surface_id.force_unmap_for_role_dismissal(client, state, dispatcher);
            if let Some(surface) = surface_id.try_ref_mut(state) {
                surface.clear_layer_surface_role(self);
            }
        }
        state.unregister_layer_surface_object(self);
        self.unregister_from_manager(state);
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.wayland_id().into());
        state.schedule_layer_shell_reconcile(dispatcher);
        for seat in state.seats.ids() {
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
        }
    }

    fn apply_layout(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        placement: Option<LayerPlacement>,
    ) {
        let (requested_output_id, surface_id, already_closed) = {
            let layer = self.rref(state);
            (layer.requested_output_id, layer.surface, layer.closed)
        };
        if already_closed {
            return;
        }
        let requested_output_missing = requested_output_id.is_some()
            && requested_output_id
                .is_some_and(|output_id| state.output_bounds(output_id).is_none());
        if requested_output_missing {
            self.dismiss_popup_children(client, state, dispatcher);
            if surface_id.exists(state) {
                surface_id.force_unmap_for_role_dismissal(client, state, dispatcher);
            }
            self.ref_mut(state).send_closed(dispatcher);
            state.schedule_layer_shell_reconcile(dispatcher);
            for seat in state.seats.ids() {
                crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
            }
            return;
        }

        let Some(placement) = placement else {
            return;
        };

        if let Some(surface) = surface_id.try_ref_mut(state) {
            surface.set_root_position(placement.rect.x, placement.rect.y);
            state.mark_root_geometry_dirty(surface_id);
        }

        let layer = self.ref_mut(state);
        let should_send_configure = layer.initial_commit_complete
            && !layer.closed
            && (layer.needs_layout_refresh
                || layer.last_sent_configure_size != Some(placement.configure_size)
                || layer.last_acked.is_none());
        if should_send_configure {
            layer.send_configure(placement.configure_size, dispatcher);
            layer.needs_layout_refresh = false;
        }
    }
}

fn anchor_has(anchor: u32, edge: u32) -> bool {
    anchor & edge != 0
}

fn resolve_configure_size(snapshot: LayerSnapshot, placement_bounds: RectI) -> (u32, u32) {
    let available_width = placement_bounds
        .width
        .saturating_sub(snapshot.margin.left)
        .saturating_sub(snapshot.margin.right);
    let available_height = placement_bounds
        .height
        .saturating_sub(snapshot.margin.top)
        .saturating_sub(snapshot.margin.bottom);
    let width = if snapshot.desired_width == 0 {
        available_width.max(0)
    } else {
        snapshot.desired_width.max(0)
    } as u32;
    let height = if snapshot.desired_height == 0 {
        available_height.max(0)
    } else {
        snapshot.desired_height.max(0)
    } as u32;
    (width, height)
}

fn anchored_rect(
    placement_bounds: RectI,
    snapshot: LayerSnapshot,
    actual_width: i32,
    actual_height: i32,
) -> RectI {
    let x =
        match (anchor_has(snapshot.anchor, ANCHOR_LEFT), anchor_has(snapshot.anchor, ANCHOR_RIGHT))
        {
            (true, true) => {
                let available_width = placement_bounds
                    .width
                    .saturating_sub(snapshot.margin.left)
                    .saturating_sub(snapshot.margin.right);
                placement_bounds.x
                    + snapshot.margin.left
                    + available_width.saturating_sub(actual_width).div_euclid(2)
            }
            (true, false) => placement_bounds.x + snapshot.margin.left,
            (false, true) => placement_bounds.x2() - snapshot.margin.right - actual_width,
            (false, false) => {
                placement_bounds.x + placement_bounds.width.saturating_sub(actual_width) / 2
            }
        };
    let y =
        match (anchor_has(snapshot.anchor, ANCHOR_TOP), anchor_has(snapshot.anchor, ANCHOR_BOTTOM))
        {
            (true, true) => {
                let available_height = placement_bounds
                    .height
                    .saturating_sub(snapshot.margin.top)
                    .saturating_sub(snapshot.margin.bottom);
                placement_bounds.y
                    + snapshot.margin.top
                    + available_height.saturating_sub(actual_height).div_euclid(2)
            }
            (true, false) => placement_bounds.y + snapshot.margin.top,
            (false, true) => placement_bounds.y2() - snapshot.margin.bottom - actual_height,
            (false, false) => {
                placement_bounds.y + placement_bounds.height.saturating_sub(actual_height) / 2
            }
        };
    RectI {
        x,
        y,
        width: actual_width.max(0),
        height: actual_height.max(0),
    }
}

fn deduce_exclusive_edge(snapshot: LayerSnapshot) -> Option<u32> {
    if let Some(edge) = snapshot.exclusive_edge {
        return Some(edge);
    }

    let top = anchor_has(snapshot.anchor, ANCHOR_TOP);
    let bottom = anchor_has(snapshot.anchor, ANCHOR_BOTTOM);
    let left = anchor_has(snapshot.anchor, ANCHOR_LEFT);
    let right = anchor_has(snapshot.anchor, ANCHOR_RIGHT);

    match (top, bottom, left, right) {
        (true, false, false, false) | (true, false, true, true) => Some(ANCHOR_TOP),
        (false, true, false, false) | (false, true, true, true) => Some(ANCHOR_BOTTOM),
        (false, false, true, false) | (true, true, true, false) => Some(ANCHOR_LEFT),
        (false, false, false, true) | (true, true, false, true) => Some(ANCHOR_RIGHT),
        _ => None,
    }
}

fn effective_exclusive_edge(snapshot: LayerSnapshot) -> Option<u32> {
    (snapshot.exclusive_zone > 0)
        .then(|| deduce_exclusive_edge(snapshot))
        .flatten()
}

fn snapshot_reserves_usable_bounds(snapshot: LayerSnapshot) -> bool {
    snapshot.exclusive_zone > 0 && effective_exclusive_edge(snapshot).is_some()
}

fn apply_exclusive_zone(
    bounds: RectI,
    exclusive_edge: u32,
    zone: i32,
    margin: LayerMargins,
) -> RectI {
    if zone <= 0 {
        return bounds;
    }
    let reserved = match exclusive_edge {
        ANCHOR_TOP => zone.saturating_add(margin.top),
        ANCHOR_BOTTOM => zone.saturating_add(margin.bottom),
        ANCHOR_LEFT => zone.saturating_add(margin.left),
        ANCHOR_RIGHT => zone.saturating_add(margin.right),
        _ => zone,
    };
    match exclusive_edge {
        ANCHOR_TOP => {
            RectI::new(bounds.x, bounds.y + reserved, bounds.width, bounds.height - reserved)
                .unwrap_or(RectI { x: bounds.x, y: bounds.y, width: bounds.width, height: 0 })
        }
        ANCHOR_BOTTOM => RectI::new(bounds.x, bounds.y, bounds.width, bounds.height - reserved)
            .unwrap_or(RectI { x: bounds.x, y: bounds.y, width: bounds.width, height: 0 }),
        ANCHOR_LEFT => {
            RectI::new(bounds.x + reserved, bounds.y, bounds.width - reserved, bounds.height)
                .unwrap_or(RectI { x: bounds.x, y: bounds.y, width: 0, height: bounds.height })
        }
        ANCHOR_RIGHT => RectI::new(bounds.x, bounds.y, bounds.width - reserved, bounds.height)
            .unwrap_or(RectI { x: bounds.x, y: bounds.y, width: 0, height: bounds.height }),
        _ => bounds,
    }
}

fn reserve_usable_bounds_for_snapshot(usable: RectI, snapshot: LayerSnapshot) -> RectI {
    if !snapshot.mapped {
        return usable;
    }
    let Some(exclusive_edge) = effective_exclusive_edge(snapshot) else {
        return usable;
    };
    apply_exclusive_zone(usable, exclusive_edge, snapshot.exclusive_zone, snapshot.margin)
}

fn should_refresh_focus_after_commit(
    was_mapped: bool,
    was_keyboard_interactivity: u32,
    was_layer: LayerShellLayer,
    layer_surface: &ZwlrLayerSurfaceV1,
) -> bool {
    if was_mapped != layer_surface.mapped {
        return true;
    }
    (was_mapped || layer_surface.mapped)
        && (was_keyboard_interactivity != layer_surface.current.keyboard_interactivity
            || was_layer != layer_surface.current.layer)
}

fn keyboard_focus_from_layer_surface(layer_surface: &ZwlrLayerSurfaceV1) -> LayerKeyboardFocus {
    match layer_surface.keyboard_interactivity() {
        value if value == zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32 => {
            LayerKeyboardFocus::Exclusive { layer: layer_surface.layer() }
        }
        value if value == zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand as u32 => {
            LayerKeyboardFocus::OnDemand { layer: layer_surface.layer() }
        }
        _ => LayerKeyboardFocus::None,
    }
}

fn popup_parent_layer_surface_keyboard_focus(
    state: &State,
    surface: &WlSurface,
) -> Option<LayerKeyboardFocus> {
    let parent_layer_surface_id = surface.popup_parent_layer_surface()?;
    let parent_layer_surface = state.layer_surface(parent_layer_surface_id)?;
    let parent_layer_surface = state
        .objects
        .try_ref_object::<ZwlrLayerSurfaceV1>(parent_layer_surface.object_id())?;
    Some(keyboard_focus_from_layer_surface(parent_layer_surface))
}

#[derive(Debug)]
struct OutputLayerLayout {
    placements: BTreeMap<Resolved<WlSurfaceId>, LayerPlacement>,
    usable: RectI,
    background_roots: Vec<Resolved<WlSurfaceId>>,
    bottom_roots: Vec<Resolved<WlSurfaceId>>,
    top_roots: Vec<Resolved<WlSurfaceId>>,
    overlay_roots: Vec<Resolved<WlSurfaceId>>,
}

fn compute_output_layout(
    full_bounds: RectI,
    mut snapshots: Vec<LayerSnapshot>,
) -> OutputLayerLayout {
    snapshots.sort_by_key(|snapshot| {
        (snapshot.layer, !snapshot_reserves_usable_bounds(*snapshot), snapshot.root_index)
    });
    let mut usable = full_bounds;
    let mut output_layout = OutputLayerLayout {
        placements: BTreeMap::new(),
        usable,
        background_roots: Vec::new(),
        bottom_roots: Vec::new(),
        top_roots: Vec::new(),
        overlay_roots: Vec::new(),
    };

    for snapshot in snapshots {
        let placement_bounds = if snapshot.exclusive_zone == -1 { full_bounds } else { usable };
        let configure_size = resolve_configure_size(snapshot, placement_bounds);
        let actual_width =
            if snapshot.actual_width > 0 { snapshot.actual_width } else { configure_size.0 as i32 };
        let actual_height = if snapshot.actual_height > 0 {
            snapshot.actual_height
        } else {
            configure_size.1 as i32
        };
        let rect = anchored_rect(placement_bounds, snapshot, actual_width, actual_height);
        output_layout.placements.insert(
            snapshot.root_surface,
            LayerPlacement {
                output_id: snapshot.output_id,
                rect,
                configure_size,
                layer: snapshot.layer,
            },
        );
        if snapshot.mapped {
            match snapshot.layer {
                LayerShellLayer::Background => {
                    output_layout.background_roots.push(snapshot.root_surface)
                }
                LayerShellLayer::Bottom => output_layout.bottom_roots.push(snapshot.root_surface),
                LayerShellLayer::Top => output_layout.top_roots.push(snapshot.root_surface),
                LayerShellLayer::Overlay => output_layout.overlay_roots.push(snapshot.root_surface),
            }
        }
        usable = reserve_usable_bounds_for_snapshot(usable, snapshot);
    }

    output_layout.usable = usable;
    output_layout
}

fn lookup_snapshot_surface<'a>(
    state: &'a State,
    snapshot: Option<LayerLayoutObjectSnapshot<'a>>,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<&'a WlSurface> {
    snapshot
        .filter(|snapshot| snapshot.root_surface == root_surface)
        .and_then(|snapshot| snapshot.surface)
        .or_else(|| root_surface.try_ref(state))
}

fn snapshot_layer_surface<'a>(
    state: &'a State,
    snapshot: Option<LayerLayoutObjectSnapshot<'a>>,
    layer_surface: Resolved<ZwlrLayerSurfaceV1Id>,
) -> Option<&'a ZwlrLayerSurfaceV1> {
    snapshot
        .filter(|snapshot| {
            snapshot
                .resolved_layer_surface
                .is_some_and(|resolved| resolved == layer_surface)
        })
        .and_then(|snapshot| snapshot.layer_surface)
        .or_else(|| layer_surface.try_ref(state))
}

fn compute_layer_layout(
    state: &State,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> ComputedLayerLayout {
    let live_root_ids = state.root_surfaces();
    let root_order = live_root_ids
        .iter()
        .enumerate()
        .map(|(index, surface)| (*surface, index))
        .collect::<BTreeMap<_, _>>();
    let mut snapshots_by_output = BTreeMap::<OutputId, Vec<LayerSnapshot>>::new();

    for root_surface in live_root_ids.iter().copied() {
        let Some(surface) = lookup_snapshot_surface(state, snapshot, root_surface) else {
            continue;
        };
        let Some(layer_surface_id) = surface.layer_surface() else {
            continue;
        };
        let Some(layer_surface) = state.layer_surface(layer_surface_id) else {
            continue;
        };
        let Some(layer_surface_ref) = snapshot_layer_surface(state, snapshot, layer_surface) else {
            continue;
        };
        let Some(&root_index) = root_order.get(&root_surface) else {
            continue;
        };
        let Some(snapshot) = layer_surface_ref.snapshot(state, root_surface, root_index) else {
            continue;
        };
        snapshots_by_output
            .entry(snapshot.output_id)
            .or_default()
            .push(snapshot);
    }

    let mut computed = ComputedLayerLayout::default();
    for (output_id, snapshots) in snapshots_by_output {
        let Some(full_bounds) = state.output_bounds(output_id) else {
            continue;
        };
        let output_layout = compute_output_layout(full_bounds, snapshots);
        computed.placements.extend(output_layout.placements);
        computed
            .background_roots
            .extend(output_layout.background_roots);
        computed.bottom_roots.extend(output_layout.bottom_roots);
        computed.top_roots.extend(output_layout.top_roots);
        computed.overlay_roots.extend(output_layout.overlay_roots);
        computed
            .usable_by_output
            .insert(output_id, output_layout.usable);
    }

    computed
}

pub fn output_usable_bounds(state: &State, output_id: OutputId) -> Option<RectI> {
    output_usable_bounds_with_snapshot(state, output_id, None)
}

pub fn output_usable_bounds_with_snapshot(
    state: &State,
    output_id: OutputId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> Option<RectI> {
    let layout = compute_layer_layout(state, snapshot);
    layout
        .usable_by_output
        .get(&output_id)
        .copied()
        .or_else(|| state.output_bounds(output_id))
}

pub(crate) fn scene_layer_layout(
    state: &State,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> SceneLayerLayout {
    let layout = compute_layer_layout(state, snapshot);
    SceneLayerLayout {
        background_roots: layout.background_roots,
        bottom_roots: layout.bottom_roots,
        top_roots: layout.top_roots,
        overlay_roots: layout.overlay_roots,
        usable_by_output: layout.usable_by_output,
        placements_by_root: layout
            .placements
            .into_iter()
            .map(|(root_surface, placement)| {
                (
                    root_surface,
                    SceneLayerPlacement {
                        output_id: placement.output_id,
                        rect: placement.rect,
                        layer: placement.layer,
                    },
                )
            })
            .collect(),
    }
}

pub fn layer_surface_keyboard_focus(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<LayerKeyboardFocus> {
    layer_surface_keyboard_focus_with_snapshot(state, root_surface, None)
}

pub fn layer_surface_keyboard_focus_with_snapshot(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> Option<LayerKeyboardFocus> {
    let surface = lookup_snapshot_surface(state, snapshot, root_surface)?;
    let Some(layer_surface_id) = surface.layer_surface() else {
        return popup_parent_layer_surface_keyboard_focus(state, surface);
    };
    let Some(layer_surface) = state.layer_surface(layer_surface_id) else {
        return Some(LayerKeyboardFocus::None);
    };
    let Some(layer_surface) = snapshot_layer_surface(state, snapshot, layer_surface) else {
        return Some(LayerKeyboardFocus::None);
    };
    Some(keyboard_focus_from_layer_surface(layer_surface))
}

pub(crate) fn ensure_layer_surface_output_assignments(state: &mut State) {
    let layer_surfaces: Vec<_> = state.layer_surface_objects.iter().copied().collect();
    for layer_surface in layer_surfaces {
        if layer_surface.exists(state) {
            layer_surface.ensure_output_assignment(state);
        }
    }
}

pub fn relayout_client_layer_surfaces(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
) {
    let layer_surfaces = state
        .layer_surface_objects
        .iter()
        .copied()
        .filter_map(|layer_id| {
            let layer = layer_id.try_ref(state)?;
            (layer.client_id() == client.client_id()).then_some(layer_id)
        })
        .collect::<Vec<_>>();

    for layer_surface in layer_surfaces.iter().copied() {
        layer_surface.ensure_output_assignment(state);
    }

    let layout = compute_layer_layout(state, None);

    for layer_surface in layer_surfaces {
        let Some(root_surface) = layer_surface
            .try_ref(state)
            .map(ZwlrLayerSurfaceV1::surface)
        else {
            continue;
        };
        layer_surface.apply_layout(
            client,
            state,
            dispatcher,
            layout.placements.get(&root_surface).copied(),
        );
    }
}

impl WaylandObject for ZwlrLayerSurfaceV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_layer_surface_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            request if this.rref(state).closed => {
                if matches!(request, Destroy) {
                    this.destroy_impl(client, state, dispatcher);
                }
            }
            SetSize { width, height } => {
                let layer = this.ref_mut(state);
                layer.pending.desired_width = Some(width.min(i32::MAX as u32) as i32);
                layer.pending.desired_height = Some(height.min(i32::MAX as u32) as i32);
            }
            SetAnchor { anchor } => {
                if anchor & !ANCHOR_MASK != 0 {
                    this.rref(state).send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidAnchor,
                        "zwlr_layer_surface_v1.set_anchor contained unknown bits",
                    );
                    return Ok(());
                }
                this.ref_mut(state).pending.anchor = Some(anchor);
            }
            SetExclusiveZone { zone } => {
                this.ref_mut(state).pending.exclusive_zone = Some(zone);
            }
            SetMargin { top, right, bottom, left } => {
                this.ref_mut(state).pending.margin =
                    Some(LayerMargins { top, right, bottom, left });
            }
            SetKeyboardInteractivity { keyboard_interactivity } => {
                let layer = this.ref_mut(state);
                if keyboard_interactivity > max_keyboard_interactivity_for_version(layer.version) {
                    layer.send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidKeyboardInteractivity,
                        "zwlr_layer_surface_v1.set_keyboard_interactivity used an invalid value",
                    );
                    return Ok(());
                }
                layer.pending.keyboard_interactivity = Some(keyboard_interactivity);
            }
            GetPopup { popup } => {
                let popup = client.resolve_or_disconnect(popup, state, dispatcher)?;
                let self_surface = this.rref(state).surface;
                let popup_surface_alive = popup.try_ref(state).is_some_and(|popup| {
                    popup
                        .xdg_surface()
                        .try_ref(state)
                        .is_some_and(|xdg_surface| !xdg_surface.surface_gone(state))
                });
                if !popup_surface_alive || self_surface.try_ref(state).is_none() {
                    // The popup's wl_surface was destroyed: it is inert.
                    return Ok(());
                }
                let Some(popup_wl) = popup
                    .try_ref(state)
                    .and_then(|p| p.xdg_surface().try_ref(state))
                    .map(|xdg| xdg.wl_surface())
                else {
                    return Ok(());
                };
                let parent_depth = crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(
                    self_surface,
                    state,
                );
                let child_height =
                    crate::wayland_objects::wl_surface::surface_tree_descendant_depth(
                        popup_wl, state,
                    );
                if parent_depth.saturating_add(1).saturating_add(child_height)
                    > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
                {
                    this.rref(state).send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                        "layer popup exceeds maximum surface tree depth",
                    );
                    return Ok(());
                }
                let popup_object = popup.ref_mut(state);
                let assigned = popup_object.assign_layer_parent(this);
                let popup_xdg_surface = popup_object.xdg_surface();
                if let Err(err) = assigned {
                    let message = match err {
                        AssignLayerParentError::AlreadyHasParent => {
                            "zwlr_layer_surface_v1.get_popup requires an unparented xdg_popup"
                        }
                        AssignLayerParentError::AlreadyMapped => {
                            "zwlr_layer_surface_v1.get_popup must happen before the popup is mapped"
                        }
                    };
                    this.rref(state).send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                        message,
                    );
                    return Ok(());
                }
                let popup_surface_id = {
                    let xdg_surface = popup_xdg_surface.rref(state);
                    xdg_surface.wl_surface()
                };
                let _ = state.clear_root_surface_workspace_assignment(popup_surface_id);
                if let Some(mut popup_surface) = popup_surface_id.try_ref_mut(state) {
                    popup_surface.set_popup_parent_layer_surface(Some(this));
                }
                this.ref_mut(state).add_popup_child(popup);
            }
            AckConfigure { serial } => {
                let layer = this.ref_mut(state);
                let Some(position) = layer
                    .pending_configures
                    .iter()
                    .position(|configure| configure.serial == serial)
                else {
                    layer.send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                        "zwlr_layer_surface_v1.ack_configure referenced an unknown serial",
                    );
                    return Ok(());
                };
                let acked = layer.pending_configures[position];
                layer.pending_configures.drain(..=position);
                layer.last_acked = Some(acked);
            }
            SetLayer { layer } => {
                if this.rref(state).version < zwlr_layer_surface_v1::SET_LAYER_SINCE {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        "zwlr_layer_surface_v1.set_layer requires version 2",
                    );
                    return Ok(());
                }
                let Some(layer) = LayerShellLayer::from_raw(layer) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        zwlr_layer_shell_v1::Error::InvalidLayer as u32,
                        "zwlr_layer_surface_v1.set_layer used an invalid layer value",
                    );
                    return Ok(());
                };
                this.ref_mut(state).pending.layer = Some(layer);
            }
            SetExclusiveEdge { edge } => {
                let layer = this.ref_mut(state);
                if layer.version < zwlr_layer_surface_v1::SET_EXCLUSIVE_EDGE_SINCE {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        "zwlr_layer_surface_v1.set_exclusive_edge requires version 5",
                    );
                    return Ok(());
                }
                if edge == 0 {
                    layer.pending.exclusive_edge = Some(None);
                    return Ok(());
                }
                if edge & !ANCHOR_MASK != 0 || edge.count_ones() != 1 {
                    layer.send_error(
                        client,
                        dispatcher,
                        zwlr_layer_surface_v1::Error::InvalidExclusiveEdge,
                        "zwlr_layer_surface_v1.set_exclusive_edge requires exactly one edge or 0",
                    );
                    return Ok(());
                }
                layer.pending.exclusive_edge = Some(Some(edge));
            }
            Destroy => {
                this.destroy_impl(client, state, dispatcher);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        this.dismiss_popup_children(client, state, dispatcher);
        let surface_id = this.rref(state).surface;
        if let Some(surface) = surface_id.try_ref_mut(state) {
            surface.clear_layer_surface_role(this);
        }
        state.unregister_layer_surface_object(this);
        this.unregister_from_manager(state);
        state.schedule_layer_shell_reconcile(dispatcher);
        for seat in state.seats.ids() {
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
        }
    }
}

crate::object::impl_object_for_wayland!(ZwlrLayerSurfaceV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Client, ClientId, ClientManagerAction, RawEvent},
            runner::Dispatcher,
            state::State,
            test_support::{
                insert_root_surface, insert_window, resolved_wl_surface, state_for_tests,
                test_output_drm1_crtc, test_resolved_wl_surface_client1,
            },
            wayland_objects::wl_display::WlDisplay,
        },
    };

    fn set_layer_request(
        layer_surface_id: ZwlrLayerSurfaceV1Id,
        layer: zwlr_layer_shell_v1::Layer,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(layer_surface_id.into(), 8, 1);
        event.uint(layer as u32);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn set_anchor_request(
        layer_surface_id: ZwlrLayerSurfaceV1Id,
        anchor: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(layer_surface_id.into(), 1, 1);
        event.uint(anchor);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn set_keyboard_interactivity_request(
        layer_surface_id: ZwlrLayerSurfaceV1Id,
        keyboard_interactivity: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(layer_surface_id.into(), 4, 1);
        event.uint(keyboard_interactivity);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn fake_layer_manager(raw: usize) -> Resolved<ZwlrLayerShellV1Id> {
        Resolved::new(
            ClientId::from_raw(3),
            ZwlrLayerShellV1Id::from(raw as u32),
            ObjectId::from(raw),
        )
    }

    fn fake_layer_surface_handle(surface_id: u32, object_raw: usize) -> Resolved<WlSurfaceId> {
        Resolved::new(
            ClientId::from_raw(3),
            WlSurfaceId::from(surface_id),
            ObjectId::from(object_raw),
        )
    }

    fn make_test_layer_surface(
        id: ZwlrLayerSurfaceV1Id,
        version: u32,
        requested_output_id: Option<OutputId>,
        layer: LayerShellLayer,
        namespace: &str,
    ) -> ZwlrLayerSurfaceV1 {
        ZwlrLayerSurfaceV1::new(
            id,
            fake_layer_manager(2),
            version,
            fake_layer_surface_handle(4, 5),
            requested_output_id,
            layer,
            namespace.to_string(),
        )
    }

    fn snapshot_with_zone(zone: i32, margin: LayerMargins) -> LayerSnapshot {
        LayerSnapshot {
            root_surface: test_resolved_wl_surface_client1(1),
            root_index: 0,
            output_id: OutputId::from(0usize),
            mapped: true,
            layer: LayerShellLayer::Top,
            desired_width: 0,
            desired_height: 0,
            anchor: ANCHOR_TOP,
            exclusive_zone: zone,
            margin,
            exclusive_edge: None,
            actual_width: 10,
            actual_height: 10,
        }
    }

    fn top_panel_snapshot(
        surface_object_id: usize,
        root_index: usize,
        exclusive_zone: i32,
    ) -> LayerSnapshot {
        LayerSnapshot {
            root_surface: test_resolved_wl_surface_client1(surface_object_id),
            root_index,
            output_id: OutputId::from(0usize),
            mapped: true,
            layer: LayerShellLayer::Top,
            desired_width: 0,
            desired_height: 10,
            anchor: ANCHOR_TOP | ANCHOR_LEFT | ANCHOR_RIGHT,
            exclusive_zone,
            margin: LayerMargins::default(),
            exclusive_edge: None,
            actual_width: 100,
            actual_height: 10,
        }
    }

    #[test]
    fn exclusive_zone_shrinks_usable_bounds_by_zone_and_margin() {
        let bounds = RectI { x: 0, y: 0, width: 200, height: 100 };
        let updated = apply_exclusive_zone(
            bounds,
            ANCHOR_TOP,
            20,
            LayerMargins { top: 5, right: 0, bottom: 0, left: 0 },
        );

        assert_eq!(updated, RectI { x: 0, y: 25, width: 200, height: 75 });
    }

    #[test]
    fn unmapped_positive_exclusive_zone_does_not_shrink_usable_bounds() {
        let bounds = RectI { x: 0, y: 0, width: 200, height: 100 };
        let snapshot = LayerSnapshot {
            mapped: false,
            ..snapshot_with_zone(20, LayerMargins::default())
        };

        let updated = reserve_usable_bounds_for_snapshot(bounds, snapshot);

        assert_eq!(updated, bounds);
    }

    #[test]
    fn mapped_positive_exclusive_zone_shrinks_usable_bounds() {
        let bounds = RectI { x: 0, y: 0, width: 200, height: 100 };
        let snapshot =
            snapshot_with_zone(20, LayerMargins { top: 5, right: 0, bottom: 0, left: 0 });

        let updated = reserve_usable_bounds_for_snapshot(bounds, snapshot);

        assert_eq!(updated, RectI { x: 0, y: 25, width: 200, height: 75 });
    }

    #[test]
    fn initial_fullscreen_geometry_uses_usable_bounds_when_layers_reserve_space() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 100, 80));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let root_object_id = insert_root_surface(&mut state, 40);
        let root_surface = resolved_wl_surface(&state, root_object_id);
        insert_window(&mut state, root_surface);
        state.managed_window_mut(root_surface).unwrap().fullscreen = true;

        let layer_wl_object_id = insert_root_surface(&mut state, 42);
        let layer_wl_surface = resolved_wl_surface(&state, layer_wl_object_id);
        let mut layer_surface = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(41u32),
            fake_layer_manager(2),
            5,
            layer_wl_surface,
            Some(output_id),
            LayerShellLayer::Top,
            "panel".to_string(),
        );
        layer_surface.assigned_output_id = Some(output_id);
        layer_surface.mapped = true;
        layer_surface.current.anchor = ANCHOR_TOP | ANCHOR_LEFT | ANCHOR_RIGHT;
        layer_surface.current.desired_width = 0;
        layer_surface.current.desired_height = 10;
        layer_surface.current.exclusive_zone = 10;
        let layer_surface_object_id = state.insert_object(layer_surface);
        let layer_surface_resolved = Resolved::new(
            ClientId::from_raw(1),
            ZwlrLayerSurfaceV1Id::from(41u32),
            layer_surface_object_id,
        );
        {
            let surface = layer_wl_surface.ref_mut(&mut state);
            assert!(surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher,
                )
                .is_ok());
            surface.set_layer_surface_impl(layer_surface_resolved);
        }
        state.register_layer_surface_object(layer_surface_resolved);

        assert!(state.config.general.fullscreen_hides_top_layer);
        let geometry = crate::tiling::initial_root_geometry_for_surface(
            &mut state,
            root_surface,
            crate::config::DecorationInsets::default(),
            crate::wayland_objects::xdg_surface::xdg_toplevel::ToplevelDecorationMode::ClientSide,
            None,
            None,
            None,
        )
        .expect("initial fullscreen geometry should resolve");

        assert!(geometry.fullscreen);
        assert_eq!(geometry.layout_rect_global, RectI { x: 0, y: 0, width: 100, height: 80 });

        state.config.general.fullscreen_hides_top_layer = false;
        let opted_out_geometry = crate::tiling::initial_root_geometry_for_surface(
            &mut state,
            root_surface,
            crate::config::DecorationInsets::default(),
            crate::wayland_objects::xdg_surface::xdg_toplevel::ToplevelDecorationMode::ClientSide,
            None,
            None,
            None,
        )
        .expect("opted-out fullscreen geometry should resolve");

        assert!(opted_out_geometry.fullscreen);
        assert_eq!(
            opted_out_geometry.layout_rect_global,
            RectI { x: 0, y: 10, width: 100, height: 70 }
        );
    }

    #[test]
    fn positive_exclusive_surfaces_stack_inside_remaining_usable_bounds() {
        let output_layout = compute_output_layout(
            RectI { x: 0, y: 0, width: 100, height: 100 },
            vec![top_panel_snapshot(1, 0, 10), top_panel_snapshot(2, 1, 10)],
        );

        assert_eq!(
            output_layout.placements[&test_resolved_wl_surface_client1(1)]
                .rect
                .y,
            0
        );
        assert_eq!(
            output_layout.placements[&test_resolved_wl_surface_client1(2)]
                .rect
                .y,
            10
        );
        assert_eq!(output_layout.usable, RectI { x: 0, y: 20, width: 100, height: 80 });
    }

    #[test]
    fn non_exclusive_surfaces_are_arranged_after_exclusive_ones() {
        let output_layout = compute_output_layout(
            RectI { x: 0, y: 0, width: 100, height: 100 },
            vec![top_panel_snapshot(1, 0, 0), top_panel_snapshot(2, 1, 10)],
        );

        assert_eq!(
            output_layout.placements[&test_resolved_wl_surface_client1(2)]
                .rect
                .y,
            0
        );
        assert_eq!(
            output_layout.placements[&test_resolved_wl_surface_client1(1)]
                .rect
                .y,
            10
        );
        assert_eq!(output_layout.usable, RectI { x: 0, y: 10, width: 100, height: 90 });
    }

    #[test]
    fn non_positive_exclusive_zones_do_not_reserve_an_edge() {
        assert_eq!(effective_exclusive_edge(snapshot_with_zone(0, LayerMargins::default())), None);
        assert_eq!(effective_exclusive_edge(snapshot_with_zone(-1, LayerMargins::default())), None);
    }

    #[test]
    fn reset_after_unmap_keeps_pending_configures() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Top,
            "panel",
        );
        layer_surface.pending_configures.push_back(LayerConfigure {
            serial: 7,
            width: 800,
            height: 30,
        });
        layer_surface.last_acked = Some(LayerConfigure { serial: 7, width: 800, height: 30 });
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.current.desired_width = 10;
        layer_surface.current.desired_height = 10;
        layer_surface.committed = layer_surface.current;
        layer_surface.test_set_mapped(true);

        layer_surface.reset_after_unmap();

        assert_eq!(layer_surface.pending_configures.len(), 1);
        assert_eq!(layer_surface.pending_configures[0].serial, 7);
        assert!(!layer_surface.mapped);
        // `last_acked` is request-time state, reset at the unmap capture, not here.
        assert!(layer_surface.last_acked.is_some());
        assert!(!layer_surface.initial_commit_complete);
        assert_eq!(layer_surface.current.desired_width, 10);
        assert_eq!(layer_surface.current.desired_height, 10);
    }

    #[test]
    fn send_closed_makes_surface_inert() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            Some(OutputId::from(6usize)),
            LayerShellLayer::Overlay,
            "lock",
        );
        layer_surface.pending_configures.push_back(LayerConfigure {
            serial: 11,
            width: 1920,
            height: 1080,
        });
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.test_set_mapped(true);
        layer_surface.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        layer_surface.committed = layer_surface.current;
        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client = crate::clients::Client::new_for_tests(ClientId::from_raw(9));
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        layer_surface.send_closed(&mut client_dispatcher);

        assert!(layer_surface.closed);
        assert!(!layer_surface.mapped);
        assert!(!layer_surface.mapped_requested);
        assert!(layer_surface.pending_configures.is_empty());
        assert_eq!(
            layer_surface.keyboard_interactivity(),
            zwlr_layer_surface_v1::KeyboardInteractivity::None as u32
        );
    }

    #[test]
    fn requested_output_does_not_fallback_to_active_output_when_missing() {
        let mut state = state_for_tests();
        let _active_output = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let missing_output = OutputId::from(99usize);
        let layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            Some(missing_output),
            LayerShellLayer::Top,
            "panel",
        );

        assert_eq!(layer_surface.resolved_output_id(&state), None);
    }

    #[test]
    fn relayout_after_missing_output_closes_surface_once_without_looping() {
        let mut state = state_for_tests();
        let mut client = crate::clients::Client::new_for_tests(ClientId::from_raw(9));
        let surface_id = WlSurfaceId::from(10u32);
        let (surface_resolved, _) = client.insert_object(
            &mut state,
            crate::wayland_objects::wl_surface::WlSurface::new(surface_id, client.client_id(), 6),
        );
        let missing_output = OutputId::from_parts(99, 0);
        let layer_id = ZwlrLayerSurfaceV1Id::from(11u32);
        let (layer_resolved, _) = client.insert_object(
            &mut state,
            ZwlrLayerSurfaceV1::new(
                layer_id,
                fake_layer_manager(2),
                5,
                surface_resolved,
                Some(missing_output),
                LayerShellLayer::Top,
                "panel".to_string(),
            ),
        );
        state.layer_surface_objects.insert(layer_resolved);

        // First relayout closes the layer surface and schedules one follow-up reconcile.
        let mut dispatcher1 = crate::runner::Dispatcher::default();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher1);
            relayout_client_layer_surfaces(&mut client, &mut state, &mut cd);
        }
        assert!(layer_resolved.rref(&state).closed);
        assert!(state.pending_layout.layer_shell);

        // Second relayout (simulating the follow-up ReconcileLayout before the client destroys
        // the closed resource) must NOT schedule another reconcile, preventing an infinite loop.
        state.pending_layout = Default::default();
        let mut dispatcher2 = crate::runner::Dispatcher::default();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher2);
            relayout_client_layer_surfaces(&mut client, &mut state, &mut cd);
        }
        assert!(!state.pending_layout.layer_shell);
        assert!(!dispatcher2.test_has_queued_action::<crate::clients::ClientManagerAction>(|a| {
            matches!(a, crate::clients::ClientManagerAction::ReconcileLayout)
        }));
    }

    #[test]
    fn focus_refresh_is_not_needed_for_unmapped_pending_state_changes() {
        let layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Bottom,
            "panel",
        );

        let needs_refresh = should_refresh_focus_after_commit(
            false,
            zwlr_layer_surface_v1::KeyboardInteractivity::None as u32,
            LayerShellLayer::Bottom,
            &layer_surface,
        );

        assert!(!needs_refresh);
    }

    #[test]
    fn focus_refresh_is_needed_when_layer_surface_maps() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Bottom,
            "panel",
        );
        layer_surface.mapped = true;

        let needs_refresh = should_refresh_focus_after_commit(
            false,
            zwlr_layer_surface_v1::KeyboardInteractivity::None as u32,
            LayerShellLayer::Bottom,
            &layer_surface,
        );

        assert!(needs_refresh);
    }

    #[test]
    fn focus_refresh_is_needed_for_mapped_interactivity_changes() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Bottom,
            "panel",
        );
        layer_surface.mapped = true;
        layer_surface.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;

        let needs_refresh = should_refresh_focus_after_commit(
            true,
            zwlr_layer_surface_v1::KeyboardInteractivity::None as u32,
            LayerShellLayer::Bottom,
            &layer_surface,
        );

        assert!(needs_refresh);
    }

    #[test]
    fn focus_refresh_is_needed_for_mapped_layer_changes() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Bottom,
            "panel",
        );
        layer_surface.mapped = true;
        layer_surface.current.layer = LayerShellLayer::Overlay;

        let needs_refresh = should_refresh_focus_after_commit(
            true,
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32,
            LayerShellLayer::Bottom,
            &layer_surface,
        );

        assert!(needs_refresh);
    }

    #[test]
    fn refresh_keyboard_focus_with_snapshot_prefers_topmost_exclusive_layer_from_composed_views() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let top_root_object_id = insert_root_surface(&mut state, 51);
        let overlay_root_object_id = insert_root_surface(&mut state, 52);
        let top_root = resolved_wl_surface(&state, top_root_object_id);
        let overlay_root = resolved_wl_surface(&state, overlay_root_object_id);

        state
            .objects
            .get_mut(top_root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(251usize), 0, 0, 200, 40);
        state
            .objects
            .get_mut(overlay_root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(252usize), 0, 0, 220, 50);

        let mut top_layer_surface = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(61u32),
            fake_layer_manager(2),
            5,
            top_root,
            Some(output_id),
            LayerShellLayer::Top,
            "top".to_string(),
        );
        top_layer_surface.assigned_output_id = Some(output_id);
        top_layer_surface.initial_commit_complete = true;
        top_layer_surface.initial_commit_requested = true;
        top_layer_surface.mapped = true;
        top_layer_surface.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        top_layer_surface.committed = top_layer_surface.current;
        let top_layer_oid = state.insert_object(top_layer_surface);
        let top_layer_resolved =
            Resolved::new(ClientId::from_raw(1), ZwlrLayerSurfaceV1Id::from(61u32), top_layer_oid);

        let mut overlay_layer_surface = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(62u32),
            fake_layer_manager(2),
            5,
            overlay_root,
            Some(output_id),
            LayerShellLayer::Top,
            "overlay".to_string(),
        );
        overlay_layer_surface.assigned_output_id = Some(output_id);
        overlay_layer_surface.initial_commit_complete = true;
        overlay_layer_surface.initial_commit_requested = true;
        overlay_layer_surface.mapped = true;
        overlay_layer_surface.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        overlay_layer_surface.committed = overlay_layer_surface.current;
        let overlay_layer_oid = state.insert_object(overlay_layer_surface);
        let overlay_layer_resolved = Resolved::new(
            ClientId::from_raw(1),
            ZwlrLayerSurfaceV1Id::from(62u32),
            overlay_layer_oid,
        );

        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client = crate::clients::Client::new_for_tests(ClientId::from_raw(1));
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        {
            let surface = top_root.ref_mut(&mut state);
            assert!(surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher
                )
                .is_ok());
            surface.set_layer_surface_impl(top_layer_resolved);
        }
        {
            let surface = overlay_root.ref_mut(&mut state);
            assert!(surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher
                )
                .is_ok());
            surface.set_layer_surface_impl(overlay_layer_resolved);
        }
        state.register_layer_surface_object(top_layer_resolved);
        state.register_layer_surface_object(overlay_layer_resolved);

        let mut overlay_snapshot_layer = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(62u32),
            fake_layer_manager(2),
            5,
            overlay_root,
            Some(output_id),
            LayerShellLayer::Overlay,
            "overlay".to_string(),
        );
        overlay_snapshot_layer.assigned_output_id = Some(output_id);
        overlay_snapshot_layer.initial_commit_complete = true;
        overlay_snapshot_layer.initial_commit_requested = true;
        overlay_snapshot_layer.mapped = true;
        overlay_snapshot_layer.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        overlay_snapshot_layer.committed = overlay_snapshot_layer.current;

        let snapshot = LayerLayoutObjectSnapshot::for_surface(overlay_root)
            .with_layer_surface(overlay_layer_resolved, &overlay_snapshot_layer);

        crate::input::refresh_keyboard_focus_with_snapshot(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(snapshot),
        );

        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(overlay_root))
        );
    }

    #[test]
    fn mapping_an_exclusive_overlay_refreshes_focus_while_its_layer_surface_is_grabbed() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1280, 800));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let surface_id = WlSurfaceId::from(3u32);
        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        state.register_root_surface(surface_resolved);

        let layer_id = ZwlrLayerSurfaceV1Id::from(10u32);
        let mut layer = ZwlrLayerSurfaceV1::new(
            layer_id,
            fake_layer_manager(2),
            4,
            surface_resolved,
            Some(output_id),
            LayerShellLayer::Overlay,
            "selection".to_string(),
        );
        layer.assigned_output_id = Some(output_id);
        layer.initial_commit_complete = true;
        layer.initial_commit_requested = true;
        layer.current.anchor = ANCHOR_MASK;
        layer.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        layer.current.exclusive_zone = -1;
        layer.committed = layer.current;
        layer.last_acked = Some(LayerConfigure { serial: 1, width: 1280, height: 800 });
        let (layer_resolved, _) = client.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        {
            let mut surface = surface_resolved.ref_mut(&mut state);
            surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher,
                )
                .unwrap();
            surface.set_layer_surface_impl(layer_resolved);
        }

        let pixels = vec![0u8; 16];
        let (buffer, _) = client.insert_object(
            &mut state,
            crate::wayland_objects::wl_buffer::WlBuffer::new(
                crate::wayland_objects::wl_buffer::NewWlBufferParams {
                    id: crate::protocol_generated::WlBufferId::from(17u32),
                    offset: 0,
                    width: 2,
                    height: 2,
                    stride: 8,
                    format: &crate::drm::ARGB8888,
                    mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
                },
            )
            .unwrap(),
        );
        let mut attach = RawEvent::new(surface_id.into(), 1, 3);
        attach.id(buffer.wayland_id());
        attach.int(0);
        attach.int(0);
        client
            .dispatch_request_for_tests(
                surface_id,
                &mut state,
                crate::test_support::raw_request_from_event(attach),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                surface_id,
                &mut state,
                crate::test_support::raw_request_from_event(RawEvent::new(surface_id.into(), 6, 0)),
                &mut client_dispatcher,
            )
            .unwrap();

        assert!(!dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::Close { .. })
        }));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(surface_resolved))
        );
    }

    #[test]
    fn destroying_a_focused_layer_restores_the_previous_window() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1280, 800));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

        let window_surface_id = WlSurfaceId::from(20u32);
        let (window_root, _) = client
            .insert_object(&mut state, WlSurface::new(window_surface_id, client.client_id(), 6));
        state.register_root_surface(window_root);
        crate::test_support::insert_window(&mut state, window_root);
        crate::test_support::attach_test_xdg_toplevel(&mut state, window_root);
        state
            .objects
            .get_mut(window_root.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(20usize), 0, 0, 30, 30);
        let _ = state.assign_root_surface_to_workspace(window_root, workspace_id);
        state.managed_window_mut(window_root).unwrap().mapped = true;
        // Focus the window before the exclusive layer exists: normalization prefers a mapped
        // exclusive layer over any requested focus.
        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(window_root)),
        );
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );

        let layer_surface_root_id = WlSurfaceId::from(21u32);
        let (layer_root, _) = client.insert_object(
            &mut state,
            WlSurface::new(layer_surface_root_id, client.client_id(), 6),
        );
        state.register_root_surface(layer_root);
        state
            .objects
            .get_mut(layer_root.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(21usize), 0, 700, 200, 40);
        let layer_id = ZwlrLayerSurfaceV1Id::from(10u32);
        let mut layer = ZwlrLayerSurfaceV1::new(
            layer_id,
            fake_layer_manager(9_999),
            4,
            layer_root,
            Some(output_id),
            LayerShellLayer::Overlay,
            "launcher".to_string(),
        );
        layer.assigned_output_id = Some(output_id);
        layer.initial_commit_complete = true;
        layer.initial_commit_requested = true;
        layer.mapped = true;
        layer.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        layer.committed = layer.current;
        let (layer_resolved, _) = client.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let mut surface = layer_root.ref_mut(&mut state);
            surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher,
                )
                .unwrap();
            surface.set_layer_surface_impl(layer_resolved);
        }

        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(layer_root)),
        );
        state.seats.seat0.pointer_pos = (900.0, 700.0);
        crate::input::focus::refresh_pointer_focus_only(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(layer_root))
        );

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.destroy_impl(&mut client, &mut state, &mut client_dispatcher);
            drop(client_dispatcher);
        }

        assert!(!client.contains_object(layer_id, &state));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );
    }

    #[test]
    fn apply_layout_refreshes_cached_root_geometry_on_next_read_after_root_move() {
        let mut state = state_for_tests();
        let root_object_id = insert_root_surface(&mut state, 1);
        {
            let surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(210usize), 0, 0, 200, 40);
        }
        let root_surface = resolved_wl_surface(&state, root_object_id);
        state.mark_root_geometry_dirty(root_surface);
        let _ = state.committed_root_geometry(root_surface);
        assert_eq!(
            state.root_geometry_cache[&root_surface]
                .get()
                .geometry
                .unwrap()
                .layout_rect_global,
            RectI { x: 0, y: 0, width: 200, height: 40 }
        );

        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let layer_surface = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(10u32),
            fake_layer_manager(2),
            5,
            root_surface,
            None,
            LayerShellLayer::Top,
            "panel".to_string(),
        );
        let (layer_resolved, _) = client.insert_object(&mut state, layer_surface);

        layer_resolved.apply_layout(
            &mut client,
            &mut state,
            &mut client_dispatcher,
            Some(LayerPlacement {
                output_id: OutputId::from(1usize),
                rect: RectI { x: 50, y: 60, width: 200, height: 40 },
                configure_size: (200, 40),
                layer: LayerShellLayer::Top,
            }),
        );

        let geometry = state
            .committed_root_geometry(root_surface)
            .expect("geometry should refresh on read");
        assert_eq!(geometry.layout_rect_global, RectI { x: 50, y: 60, width: 200, height: 40 });
        assert!(state.root_geometry_cache[&root_surface].get().is_fresh());
    }

    #[test]
    fn set_layer_reports_error_for_version_one_objects() {
        let mut state = state_for_tests();
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 1, None, LayerShellLayer::Bottom, "panel"),
        );
        let _ = client.dispatch_request_for_tests(
            layer_surface_id,
            &mut state,
            set_layer_request(layer_surface_id, zwlr_layer_shell_v1::Layer::Overlay),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        let layer_surface = state
            .objects
            .get(client.object_id(layer_surface_id))
            .downcast_ref::<ZwlrLayerSurfaceV1>()
            .unwrap();
        assert_eq!(layer_surface.pending.layer, None);
        assert_eq!(layer_surface.layer(), LayerShellLayer::Bottom);
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        }));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn set_anchor_rejects_invalid_bits_immediately() {
        let mut state = state_for_tests();
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 5, None, LayerShellLayer::Bottom, "panel"),
        );
        let _ = client.dispatch_request_for_tests(
            layer_surface_id,
            &mut state,
            set_anchor_request(layer_surface_id, ANCHOR_MASK | 0x10),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        let layer_surface = state
            .objects
            .get(client.object_id(layer_surface_id))
            .downcast_ref::<ZwlrLayerSurfaceV1>()
            .unwrap();
        assert_eq!(layer_surface.pending.anchor, None);
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        }));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn set_keyboard_interactivity_rejects_invalid_values_immediately() {
        let mut state = state_for_tests();
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 5, None, LayerShellLayer::Bottom, "panel"),
        );
        let _ = client.dispatch_request_for_tests(
            layer_surface_id,
            &mut state,
            set_keyboard_interactivity_request(layer_surface_id, 99),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        let layer_surface = state
            .objects
            .get(client.object_id(layer_surface_id))
            .downcast_ref::<ZwlrLayerSurfaceV1>()
            .unwrap();
        assert_eq!(layer_surface.pending.keyboard_interactivity, None);
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        }));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    fn set_exclusive_edge_request(
        layer_surface_id: ZwlrLayerSurfaceV1Id,
        edge: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(layer_surface_id.into(), 9, 1);
        event.uint(edge);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn malformed_request(
        layer_surface_id: ZwlrLayerSurfaceV1Id,
    ) -> crate::clients::RawRequest<'static> {
        let event = RawEvent::new(layer_surface_id.into(), 99, 0);
        (&*event.into_bytes()).try_into().unwrap()
    }

    #[test]
    fn set_exclusive_edge_reports_invalid_method_before_version_five() {
        let mut state = state_for_tests();
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 4, None, LayerShellLayer::Bottom, "panel"),
        );
        let _ = client.dispatch_request_for_tests(
            layer_surface_id,
            &mut state,
            set_exclusive_edge_request(layer_surface_id, ANCHOR_TOP),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        let layer_surface = state
            .objects
            .get(client.object_id(layer_surface_id))
            .downcast_ref::<ZwlrLayerSurfaceV1>()
            .unwrap();
        assert_eq!(layer_surface.pending.exclusive_edge, None);
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        }));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn destroy_ignores_missing_manager_binding() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        let (layer_resolved, _) = client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 5, None, LayerShellLayer::Top, "panel"),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        layer_resolved.destroy_impl(&mut client, &mut state, &mut client_dispatcher);
        drop(client_dispatcher);

        assert!(!client.contains_object(layer_surface_id, &state));
        assert!(state.pending_layout.layer_shell);
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));
    }

    #[test]
    fn malformed_requests_disconnect_the_client() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let layer_surface_id = ZwlrLayerSurfaceV1Id::from(1u32);
        client.insert_object(
            &mut state,
            make_test_layer_surface(layer_surface_id, 5, None, LayerShellLayer::Top, "panel"),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let _ = client.dispatch_request_for_tests(
            layer_surface_id,
            &mut state,
            malformed_request(layer_surface_id),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::Close { id } if *id == client.client_id())
        }));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn invalid_anchor_is_rejected_before_any_state_changes() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Top,
            "panel",
        );
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.committed = layer_surface.current;
        let before = layer_surface.current;
        // A width of 0 needs left and right anchors; none are set.
        layer_surface.pending.desired_width = Some(0);
        let client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        assert!(layer_surface
            .check_commit(&client, &mut client_dispatcher, false, false)
            .is_none());

        assert_eq!(layer_surface.current, before);
        assert_eq!(layer_surface.committed, before);
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn pending_layer_state_applies_with_its_update() {
        let mut state = state_for_tests();
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Top,
            "panel",
        );
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.current.desired_width = 10;
        layer_surface.committed = layer_surface.current;
        layer_surface.last_acked = Some(LayerConfigure { serial: 1, width: 800, height: 30 });
        layer_surface.pending.desired_height = Some(42);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let kind = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, false)
            .expect("the commit is valid");
        let capture = layer_surface.take_commit_capture(kind);

        assert_eq!(layer_surface.current.desired_height, 0);
        assert_eq!(layer_surface.committed.desired_height, 42);
        let (layer_resolved, _) = client.insert_object(&mut state, layer_surface);
        layer_resolved.apply_commit(&mut client, &mut state, &mut client_dispatcher, &capture);
        assert_eq!(layer_resolved.rref(&state).current.desired_height, 42);
    }

    #[test]
    fn merge_pending_ignores_noop_field_updates() {
        let mut target = LayerSurfaceState::new(LayerShellLayer::Top);
        target.desired_width = 200;
        target.margin = LayerMargins { top: 0, right: 0, bottom: 44, left: 100 };

        let mut pending = PendingLayerSurfaceState {
            desired_width: Some(200),
            margin: Some(LayerMargins { top: 0, right: 0, bottom: 44, left: 100 }),
            ..Default::default()
        };
        assert!(!merge_pending(&mut target, &pending));

        let updated_margin = LayerMargins { top: 0, right: 0, bottom: 44, left: 120 };
        pending.margin = Some(updated_margin);
        assert!(merge_pending(&mut target, &pending));
        assert_eq!(target.margin, updated_margin);
    }

    #[test]
    fn noop_margin_commit_after_initial_does_not_mark_layout_refresh() {
        let mut state = state_for_tests();
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Top,
            "panel",
        );
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.needs_layout_refresh = false;
        layer_surface.last_acked = Some(LayerConfigure { serial: 1, width: 200, height: 100 });
        layer_surface.current.desired_width = 200;
        layer_surface.current.desired_height = 100;
        layer_surface.current.margin = LayerMargins { top: 0, right: 0, bottom: 44, left: 100 };
        layer_surface.committed = layer_surface.current;
        layer_surface.pending.margin = Some(layer_surface.current.margin);
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let kind = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, false)
            .expect("the no-op margin commit is valid");
        let capture = layer_surface.take_commit_capture(kind);
        let (layer_resolved, _) = client.insert_object(&mut state, layer_surface);
        layer_resolved.apply_commit(&mut client, &mut state, &mut client_dispatcher, &capture);
        assert!(!layer_resolved.rref(&state).needs_layout_refresh);

        let updated_margin = LayerMargins { top: 0, right: 0, bottom: 44, left: 120 };
        layer_resolved.ref_mut(&mut state).pending.margin = Some(updated_margin);
        let kind = layer_resolved
            .rref(&state)
            .check_commit(&client, &mut client_dispatcher, false, false)
            .expect("the changed margin commit is valid");
        let capture = layer_resolved.ref_mut(&mut state).take_commit_capture(kind);
        layer_resolved.apply_commit(&mut client, &mut state, &mut client_dispatcher, &capture);
        assert!(layer_resolved.rref(&state).needs_layout_refresh);
        assert_eq!(layer_resolved.rref(&state).current.margin, updated_margin);
    }

    #[test]
    fn unmap_capture_resets_initial_commit_requested_and_last_acked() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Top,
            "panel",
        );
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.current.desired_width = 10;
        layer_surface.current.desired_height = 10;
        layer_surface.committed = layer_surface.current;
        layer_surface.test_set_mapped(true);
        layer_surface.last_acked = Some(LayerConfigure { serial: 1, width: 800, height: 30 });
        let client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let kind = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, true)
            .expect("a null-buffer commit is valid");
        let capture = layer_surface.take_commit_capture(kind);

        assert!(capture.unmap);
        assert!(!layer_surface.initial_commit_requested);
        assert!(!layer_surface.mapped_requested);
        assert!(layer_surface.last_acked.is_none());
        assert_eq!(layer_surface.committed.desired_width, 10);
        assert_eq!(layer_surface.committed.desired_height, 10);
    }

    #[test]
    fn null_buffer_commit_while_unmapped_is_not_an_unmap() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Overlay,
            "osd",
        );
        layer_surface.pending.desired_width = Some(260);
        layer_surface.pending.desired_height = Some(56);
        layer_surface.pending.anchor = Some(ANCHOR_BOTTOM);
        let client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let init_kind = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, false)
            .expect("initial commit is valid");
        assert_eq!(init_kind, LayerCommitKind::Initial);
        let _ = layer_surface.take_commit_capture(init_kind);
        assert!(layer_surface.initial_commit_requested);
        assert!(!layer_surface.mapped_requested);

        let kind_1 = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, true)
            .expect("null-buffer commit while unmapped is valid");
        assert_eq!(kind_1, LayerCommitKind::Other);
        let capture_1 = layer_surface.take_commit_capture(kind_1);
        assert!(!capture_1.unmap);
        assert!(layer_surface.initial_commit_requested);
        assert!(!layer_surface.mapped_requested);
        assert_eq!(layer_surface.committed.desired_width, 260);
        assert_eq!(layer_surface.committed.desired_height, 56);
        assert_eq!(layer_surface.committed.anchor, ANCHOR_BOTTOM);

        let kind_2 = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, true)
            .expect("second null-buffer commit while unmapped is valid");
        assert_eq!(kind_2, LayerCommitKind::Other);
        let capture_2 = layer_surface.take_commit_capture(kind_2);
        assert!(!capture_2.unmap);
        assert!(layer_surface.initial_commit_requested);
        drop(client_dispatcher);
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn unmap_and_remap_preserves_size_and_anchor_across_apply_commit() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Overlay,
            "osd",
        );
        layer_surface.pending.desired_width = Some(260);
        layer_surface.pending.desired_height = Some(56);
        layer_surface.pending.anchor = Some(ANCHOR_BOTTOM);
        let (layer_resolved, _) = client.insert_object(&mut state, layer_surface);

        // 1. Initial commit -> apply_commit
        let init_capture = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let kind = layer_resolved
                .rref(&state)
                .check_commit(&client, &mut client_dispatcher, false, false)
                .expect("initial commit is valid");
            assert_eq!(kind, LayerCommitKind::Initial);
            layer_resolved.ref_mut(&mut state).take_commit_capture(kind)
        };
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.apply_commit(
                &mut client,
                &mut state,
                &mut client_dispatcher,
                &init_capture,
            );
        }
        assert!(layer_resolved.rref(&state).initial_commit_complete);

        // 2. Ack configure + map commit -> apply_commit
        layer_resolved.ref_mut(&mut state).last_acked =
            Some(LayerConfigure { serial: 1, width: 260, height: 56 });
        let map_capture = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let kind = layer_resolved
                .rref(&state)
                .check_commit(&client, &mut client_dispatcher, true, false)
                .expect("map commit is valid");
            assert_eq!(kind, LayerCommitKind::Map);
            layer_resolved.ref_mut(&mut state).take_commit_capture(kind)
        };
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.apply_commit(
                &mut client,
                &mut state,
                &mut client_dispatcher,
                &map_capture,
            );
        }
        assert!(layer_resolved.rref(&state).mapped);
        assert!(layer_resolved.rref(&state).mapped_requested);

        // 3. Null-buffer unmap commit -> apply_commit
        let unmap_capture = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let kind = layer_resolved
                .rref(&state)
                .check_commit(&client, &mut client_dispatcher, false, true)
                .expect("unmap commit is valid");
            assert_eq!(kind, LayerCommitKind::Unmap);
            layer_resolved.ref_mut(&mut state).take_commit_capture(kind)
        };
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.apply_commit(
                &mut client,
                &mut state,
                &mut client_dispatcher,
                &unmap_capture,
            );
        }
        {
            let layer = layer_resolved.rref(&state);
            assert!(!layer.mapped);
            assert!(!layer.mapped_requested);
            assert!(!layer.initial_commit_complete);
            assert!(!layer.initial_commit_requested);
            assert_eq!(layer.current.desired_width, 260);
            assert_eq!(layer.current.desired_height, 56);
            assert_eq!(layer.current.anchor, ANCHOR_BOTTOM);
        }

        // 4. Remap initial commit without re-sending set_size/set_anchor
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let remap_kind = layer_resolved
                .rref(&state)
                .check_commit(&client, &mut client_dispatcher, false, false)
                .expect("remap initial commit is valid without re-sending size or anchor");
            assert_eq!(remap_kind, LayerCommitKind::Initial);
        }
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn double_null_buffer_commit_after_map_does_not_fail_validation() {
        let mut layer_surface = make_test_layer_surface(
            ZwlrLayerSurfaceV1Id::from(1u32),
            5,
            None,
            LayerShellLayer::Overlay,
            "osd",
        );
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.current.desired_width = 260;
        layer_surface.current.desired_height = 56;
        layer_surface.current.anchor = ANCHOR_BOTTOM;
        layer_surface.committed = layer_surface.current;
        layer_surface.test_set_mapped(true);
        layer_surface.last_acked = Some(LayerConfigure { serial: 1, width: 260, height: 56 });
        let client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let kind_1 = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, true)
            .expect("first null-buffer commit unmaps");
        assert_eq!(kind_1, LayerCommitKind::Unmap);
        let capture_1 = layer_surface.take_commit_capture(kind_1);
        assert!(capture_1.unmap);

        let kind_2 = layer_surface
            .check_commit(&client, &mut client_dispatcher, false, true)
            .expect("second null-buffer commit succeeds without re-sending size or anchor");
        assert_eq!(kind_2, LayerCommitKind::Initial);
        drop(client_dispatcher);
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn get_popup_rejects_nesting_past_max_depth() {
        use crate::{
            protocol_generated::{WlSubsurfaceId, XdgPopupId, XdgSurfaceId, XdgWmBaseId},
            wayland_objects::{
                wl_subsurface::WlSubsurface, wl_surface::MAX_SURFACE_TREE_DEPTH,
                xdg_popup::XdgPopup, xdg_positioner::PositionerState, xdg_surface::XdgSurface,
            },
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();

        let (layer_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        let layer_id = ZwlrLayerSurfaceV1Id::from(11u32);
        client.insert_object(
            &mut state,
            ZwlrLayerSurfaceV1::new(
                layer_id,
                fake_layer_manager(2),
                5,
                layer_wl,
                None,
                LayerShellLayer::Top,
                "panel".to_string(),
            ),
        );

        let (popup_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(20), client.client_id(), 6),
        );
        let (popup_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(21),
                Resolved::new(client.client_id(), XdgWmBaseId::from(4), ObjectId::from(4usize)),
                popup_wl,
                7,
            ),
        );
        popup_wl.ref_mut(&mut state).set_xdg_surface_impl(popup_xdg);
        let popup_id = XdgPopupId::from(22);
        let (popup, _) = client.insert_object(
            &mut state,
            XdgPopup::new(popup_id, popup_xdg, None, PositionerState::default(), 7),
        );

        let mut current_parent = popup_wl;
        for depth in 0..MAX_SURFACE_TREE_DEPTH {
            let child_id = WlSurfaceId::from(100 + depth as u32);
            let sub_id = WlSubsurfaceId::from(200 + depth as u32);
            let (child, _) =
                client.insert_object(&mut state, WlSurface::new(child_id, client.client_id(), 6));
            let (sub, _) =
                client.insert_object(&mut state, WlSubsurface::new(sub_id, child, current_parent));
            child
                .ref_mut(&mut state)
                .assign_subsurface(sub, current_parent);
            current_parent.ref_mut(&mut state).add_pending_child(child);
            current_parent = child;
        }

        let mut event = RawEvent::new(layer_id.into(), 5, 1);
        event.id(popup_id);
        let request: crate::clients::RawRequest<'static> =
            (&*event.into_bytes()).try_into().unwrap();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client
            .dispatch_request_for_tests(layer_id, &mut state, request, &mut client_dispatcher)
            .unwrap();
        drop(client_dispatcher);

        let mut errors = Vec::new();
        dispatcher.test_for_each_sent_event(|sent| {
            let buffer = &sent.buffer;
            let word = |index: usize| {
                u32::from_ne_bytes(buffer[index * 4..index * 4 + 4].try_into().unwrap())
            };
            if word(0) == 1 && (word(1) & 0xffff) == 0 {
                errors.push((word(2), word(3)));
            }
        });
        assert_eq!(
            errors,
            vec![(u32::from(layer_id), zwlr_layer_surface_v1::Error::InvalidSurfaceState as u32)]
        );
        assert!(popup.rref(&state).parent_layer_surface().is_none());
    }

    #[test]
    fn mapping_and_unmapping_kb_none_overlay_keeps_window_keyboard_focus() {
        let mut state = state_for_tests();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 1280, 800,
        ));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();

        let (window_root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(20u32), client.client_id(), 6),
        );
        state.register_root_surface(window_root);
        crate::test_support::attach_test_xdg_toplevel(&mut state, window_root);
        window_root
            .ref_mut(&mut state)
            .test_map(ObjectId::from(20usize), 0, 0, 600, 600);
        crate::test_support::insert_window(&mut state, window_root);
        let _ = state.assign_root_surface_to_workspace(window_root, workspace_id);
        state.managed_window_mut(window_root).unwrap().mapped = true;

        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(window_root)),
        );
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );

        let (layer_root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(21u32), client.client_id(), 6),
        );
        state.register_root_surface(layer_root);
        layer_root
            .ref_mut(&mut state)
            .test_map(ObjectId::from(21usize), 0, 700, 300, 100);
        let layer_id = ZwlrLayerSurfaceV1Id::from(10u32);
        let mut layer = ZwlrLayerSurfaceV1::new(
            layer_id,
            fake_layer_manager(9_999),
            4,
            layer_root,
            Some(output_id),
            LayerShellLayer::Overlay,
            "tema-shell-preview".to_string(),
        );
        layer.assigned_output_id = Some(output_id);
        layer.initial_commit_complete = true;
        layer.initial_commit_requested = true;
        layer.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::None as u32;
        layer.committed = layer.current;
        let (layer_resolved, _) = client.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let mut surface = layer_root.ref_mut(&mut state);
            surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher,
                )
                .unwrap();
            surface.set_layer_surface_impl(layer_resolved);
        }

        // Pointer is over the KB_NONE overlay (outside the focused window).
        state.seats.seat0.pointer_pos = (100.0, 750.0);
        crate::input::focus::refresh_pointer_focus_only(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );

        // Mapping the KB_NONE overlay must NOT steal or clear keyboard focus.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.apply_commit(
                &mut client,
                &mut state,
                &mut client_dispatcher,
                &LayerCommitCapture { map: true, ..Default::default() },
            );
        }
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );

        // Unmapping the KB_NONE overlay must also keep keyboard focus on the window.
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            layer_resolved.apply_commit(
                &mut client,
                &mut state,
                &mut client_dispatcher,
                &LayerCommitCapture { unmap: true, ..Default::default() },
            );
        }
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(window_root))
        );
    }
}
