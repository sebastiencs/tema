#![allow(unused)]

pub mod color_management;
pub mod ext_background_effect_manager_v1;
pub mod ext_background_effect_surface_v1;
pub mod ext_data_control_device_v1;
pub mod ext_data_control_manager_v1;
pub mod ext_data_control_offer_v1;
pub mod ext_data_control_source_v1;
pub mod ext_foreign_toplevel_handle_v1;
pub mod ext_foreign_toplevel_image_capture_source_manager_v1;
pub mod ext_foreign_toplevel_list_v1;
pub mod ext_idle_notification_v1;
pub mod ext_idle_notifier_v1;
pub mod ext_image_capture_source_v1;
pub mod ext_image_copy_capture_cursor_session_v1;
pub mod ext_image_copy_capture_frame_v1;
pub mod ext_image_copy_capture_manager_v1;
pub mod ext_image_copy_capture_session_v1;
pub mod ext_output_image_capture_source_manager_v1;
pub mod ext_session_lock_manager_v1;
pub mod ext_session_lock_surface_v1;
pub mod ext_session_lock_v1;
pub mod ext_transient_seat_manager_v1;
pub mod ext_transient_seat_v1;
pub mod ext_workspace_group_handle_v1;
pub mod ext_workspace_handle_v1;
pub mod ext_workspace_manager_v1;
pub mod hyprland_ctm_control_manager_v1;
pub(crate) mod pointer_constraint;
pub mod wl_buffer;
pub mod wl_callback;
pub mod wl_compositor;
pub mod wl_data_device;
pub mod wl_data_device_manager;
pub mod wl_data_offer;
pub mod wl_data_source;
pub mod wl_display;
pub mod wl_fixes;
pub mod wl_keyboard;
pub mod wl_output;
pub mod wl_pointer;
pub mod wl_region;
pub mod wl_registry;
pub mod wl_seat;
pub mod wl_shm;
pub mod wl_shm_pool;
pub mod wl_subcompositor;
pub mod wl_subsurface;
pub mod wl_surface;
pub mod wl_touch;
pub mod wp_alpha_modifier_surface_v1;
pub mod wp_alpha_modifier_v1;
pub mod wp_color_representation_manager_v1;
pub mod wp_color_representation_surface_v1;
pub mod wp_commit_timer_v1;
pub mod wp_commit_timing_manager_v1;
pub mod wp_content_type_manager_v1;
pub mod wp_content_type_v1;
pub mod wp_cursor_shape_device_v1;
pub mod wp_cursor_shape_manager_v1;
pub mod wp_fifo_manager_v1;
pub mod wp_fifo_v1;
pub mod wp_fractional_scale_manager_v1;
pub mod wp_fractional_scale_v1;
pub mod wp_linux_drm_syncobj_manager_v1;
pub mod wp_linux_drm_syncobj_surface_v1;
pub mod wp_linux_drm_syncobj_timeline_v1;
pub mod wp_pointer_warp_v1;
pub mod wp_presentation;
pub mod wp_presentation_feedback;
pub mod wp_security_context_manager_v1;
pub mod wp_security_context_v1;
pub mod wp_single_pixel_buffer_manager_v1;
pub mod wp_tearing_control_manager_v1;
pub mod wp_tearing_control_v1;
pub mod wp_viewport;
pub mod wp_viewporter;
pub mod xdg_activation_token_v1;
pub mod xdg_activation_v1;
pub mod xdg_dialog_v1;
pub(crate) mod xdg_foreign;
pub mod xdg_foreign_v1;
pub mod xdg_foreign_v2;
pub mod xdg_popup;
pub mod xdg_positioner;
pub mod xdg_session_manager_v1;
pub mod xdg_session_v1;
pub mod xdg_surface;
pub mod xdg_system_bell_v1;
pub mod xdg_toplevel_drag_manager_v1;
pub mod xdg_toplevel_drag_v1;
pub mod xdg_toplevel_icon_manager_v1;
pub mod xdg_toplevel_icon_v1;
pub mod xdg_toplevel_session_v1;
pub mod xdg_toplevel_tag_manager_v1;
pub mod xdg_wm_base;
pub mod xwayland_shell_v1;
pub mod xwayland_surface_v1;
pub mod zwlr_data_control_device_v1;
pub mod zwlr_data_control_manager_v1;
pub mod zwlr_data_control_offer_v1;
pub mod zwlr_data_control_source_v1;
pub mod zwlr_foreign_toplevel_handle_v1;
pub mod zwlr_foreign_toplevel_manager_v1;
pub mod zwlr_gamma_control_manager_v1;
pub mod zwlr_gamma_control_v1;
pub mod zwlr_layer_shell_v1;
pub mod zwlr_layer_surface_v1;
pub mod zwlr_output_configuration_head_v1;
pub mod zwlr_output_configuration_v1;
pub mod zwlr_output_head_v1;
pub mod zwlr_output_manager_v1;
pub mod zwlr_output_mode_v1;
pub mod zwlr_output_power_manager_v1;
pub mod zwlr_output_power_v1;
pub mod zwlr_screencopy_frame_v1;
pub mod zwlr_screencopy_manager_v1;
pub mod zwlr_virtual_pointer_manager_v1;
pub mod zwlr_virtual_pointer_v1;
pub mod zwp_confined_pointer_v1;
pub mod zwp_idle_inhibit_manager_v1;
pub mod zwp_idle_inhibitor_v1;
pub mod zwp_input_method_keyboard_grab_v2;
pub mod zwp_input_method_manager_v2;
pub mod zwp_input_method_v2;
pub mod zwp_input_popup_surface_v2;
pub mod zwp_input_timestamps_manager_v1;
pub mod zwp_input_timestamps_v1;
pub mod zwp_keyboard_shortcuts_inhibit_manager_v1;
pub mod zwp_keyboard_shortcuts_inhibitor_v1;
pub mod zwp_linux_buffer_params_v1;
pub mod zwp_linux_dmabuf_feedback_v1;
pub mod zwp_linux_dmabuf_v1;
pub mod zwp_locked_pointer_v1;
pub mod zwp_pointer_constraints_v1;
pub mod zwp_pointer_gesture_hold_v1;
pub mod zwp_pointer_gesture_pinch_v1;
pub mod zwp_pointer_gesture_swipe_v1;
pub mod zwp_pointer_gestures_v1;
pub mod zwp_primary_selection_device_manager_v1;
pub mod zwp_primary_selection_device_v1;
pub mod zwp_primary_selection_offer_v1;
pub mod zwp_primary_selection_source_v1;
pub mod zwp_relative_pointer_manager_v1;
pub mod zwp_relative_pointer_v1;
pub mod zwp_text_input_manager_v3;
pub mod zwp_text_input_v3;
pub mod zwp_virtual_keyboard_manager_v1;
pub mod zwp_virtual_keyboard_v1;
pub mod zwp_xwayland_keyboard_grab_manager_v1;
pub mod zwp_xwayland_keyboard_grab_v1;
pub mod zxdg_decoration_manager_v1;
pub mod zxdg_output_manager_v1;
pub mod zxdg_output_v1;
pub mod zxdg_toplevel_decoration_v1;

macro_rules! fake_obj {
    ($({$module:ident, $name:ident},)+) => ($(
        pub mod $module {
            use crate::clients::{Client, ClientDispatcher, RawRequest, Resolved};
            use crate::object::{RequestResult, WaylandObject};
            use crate::protocol_generated::WaylandId;
            use crate::state::State;
            pub struct $name;
            impl WaylandObject for $name {
                fn wayland_id(&self) -> WaylandId {
                    todo!()
                }
                fn on(
                    _id: Resolved<Self::Id>,
                    _client: &mut Client,
                    _state: &mut State,
                    _request: RawRequest,
                    _dispatcher: &mut ClientDispatcher,
                ) -> RequestResult {
                    todo!()
                }
            }
            crate::object::impl_object_for_wayland!($name);
        }
    )+)
}

pub use xdg_surface::xdg_toplevel;

pub mod wp_color_manager_v1 {
    pub use super::color_management::wp_color_manager_v1::*;
}
pub mod wp_image_description_creator_icc_v1 {
    pub use super::color_management::wp_image_description_creator_icc_v1::*;
}
pub mod wp_image_description_creator_params_v1 {
    pub use super::color_management::wp_image_description_creator_params_v1::*;
}
pub mod wp_image_description_info_v1 {
    pub use super::color_management::wp_image_description_info_v1::*;
}
pub mod wp_image_description_reference_v1 {
    pub use super::color_management::wp_image_description_reference_v1::*;
}
pub mod wp_image_description_v1 {
    pub use super::color_management::wp_image_description_v1::*;
}
pub mod wp_color_management_output_v1 {
    pub use super::color_management::wp_color_management_output_v1::*;
}
pub mod wp_color_management_surface_v1 {
    pub use super::color_management::wp_color_management_surface_v1::*;
}
pub mod wp_color_management_surface_feedback_v1 {
    pub use super::color_management::wp_color_management_surface_feedback_v1::*;
}

/// Declaring objects, until we properly implement them
/// So `protocol_generated.rs` doesn't contain non-declared types
fake_obj! {
    // { wl_shm_pool, WlShmPool },
    // { wl_buffer, WlBuffer },
    { wl_shell, WlShell },
    { wl_shell_surface, WlShellSurface },
    // { wl_surface, WlSurface },
    // { wl_seat, WlSeat },
    // { wl_keyboard, WlKeyboard },
    // { wl_output, WlOutput },
    // { wl_subcompositor, WlSubcompositor },
    // { wp_presentation, WpPresentation },
    // { wp_presentation_feedback, WpPresentationFeedback },
    // { xdg_wm_base, XdgWmBase },
    // { xdg_positioner, XdgPositioner },
    // { xdg_surface, XdgSurface },
    // { xdg_toplevel, XdgToplevel },
    // { xdg_popup, XdgPopup },
    { wp_drm_lease_device_v1, WpDrmLeaseDeviceV1 },
    { wp_drm_lease_connector_v1, WpDrmLeaseConnectorV1 },
    { wp_drm_lease_request_v1, WpDrmLeaseRequestV1 },
    { wp_drm_lease_v1, WpDrmLeaseV1 },
    // { xdg_activation_v1, XdgActivationV1 },
    { zwp_linux_buffer_release_v1, ZwpLinuxBufferReleaseV1 },
    { zwp_linux_explicit_synchronization_v1, ZwpLinuxExplicitSynchronizationV1 },
    { zwp_linux_surface_synchronization_v1, ZwpLinuxSurfaceSynchronizationV1 },
    { zwp_tablet_manager_v2, ZwpTabletManagerV2 },
    { zwp_tablet_pad_v2, ZwpTabletPadV2 },
    { zwp_tablet_pad_group_v2, ZwpTabletPadGroupV2 },
    { zwp_tablet_pad_strip_v2, ZwpTabletPadStripV2 },
    { zwp_tablet_pad_dial_v2, ZwpTabletPadDialV2 },
    { zwp_tablet_pad_ring_v2, ZwpTabletPadRingV2 },
    { zwp_tablet_v2, ZwpTabletV2 },
    { zwp_tablet_tool_v2, ZwpTabletToolV2 },
    { zwp_tablet_seat_v2, ZwpTabletSeatV2 },
    // Round 4, track A (TOPLEVEL_MAPPING_PLAN.md, TOPLEVEL_EXPORT_PLAN.md)
    { hyprland_toplevel_mapping_manager_v1, HyprlandToplevelMappingManagerV1 },
    { hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1 },
    { hyprland_toplevel_export_manager_v1, HyprlandToplevelExportManagerV1 },
    { hyprland_toplevel_export_frame_v1, HyprlandToplevelExportFrameV1 },
    // Round 4, track B (LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md)
    { hyprland_lock_notifier_v1, HyprlandLockNotifierV1 },
    { hyprland_lock_notification_v1, HyprlandLockNotificationV1 },
    { hyprland_focus_grab_manager_v1, HyprlandFocusGrabManagerV1 },
    { hyprland_focus_grab_v1, HyprlandFocusGrabV1 },
    { hyprland_global_shortcuts_manager_v1, HyprlandGlobalShortcutsManagerV1 },
    { hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1 },
    // Round 4, track C (SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md)
    { org_kde_kwin_server_decoration_manager, OrgKdeKwinServerDecorationManager },
    { org_kde_kwin_server_decoration, OrgKdeKwinServerDecoration },
    { hyprland_surface_manager_v1, HyprlandSurfaceManagerV1 },
    { hyprland_surface_v1, HyprlandSurfaceV1 },
}

pub mod xdg_wm_dialog_v1 {
    pub use super::xdg_dialog_v1::XdgWmDialogV1;
}

pub mod zxdg_exporter_v2 {
    pub use super::xdg_foreign_v2::ZxdgExporterV2;
}
pub mod zxdg_importer_v2 {
    pub use super::xdg_foreign_v2::ZxdgImporterV2;
}
pub mod zxdg_exported_v2 {
    pub use super::xdg_foreign_v2::ZxdgExportedV2;
}
pub mod zxdg_imported_v2 {
    pub use super::xdg_foreign_v2::ZxdgImportedV2;
}

pub mod zxdg_exporter_v1 {
    pub use super::xdg_foreign_v1::ZxdgExporterV1;
}
pub mod zxdg_importer_v1 {
    pub use super::xdg_foreign_v1::ZxdgImporterV1;
}
pub mod zxdg_exported_v1 {
    pub use super::xdg_foreign_v1::ZxdgExportedV1;
}
pub mod zxdg_imported_v1 {
    pub use super::xdg_foreign_v1::ZxdgImportedV1;
}
