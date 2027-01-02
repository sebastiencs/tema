use std::{
    collections::{HashMap, HashSet},
    os::fd::AsFd,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};

use {
    super::{
        dmabuf::GbmDmabuf,
        shm::{is_supported_capture_shm_format, shm_to_rgba, ShmPoolBuffer},
        wire::{MsgBuilder, MsgReader, RawMessage, WaylandSocket, WireError, WL_DISPLAY_ID},
    },
    crate::oracle::{CapturedFrame, RectU},
};

mod proto {
    use crate::wayland::wire::EncodedMessage;

    use super::*;

    pub mod wl_display {
        use super::*;

        pub mod req {
            pub const SYNC: u16 = 0;
            pub const GET_REGISTRY: u16 = 1;
        }
        pub mod evt {
            pub const ERROR: u16 = 0;
            pub const DELETE_ID: u16 = 1;
        }

        pub fn sync(callback_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(callback_id);
            b.finish(WL_DISPLAY_ID, req::SYNC)
        }

        pub fn get_registry(registry_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(registry_id);
            b.finish(WL_DISPLAY_ID, req::GET_REGISTRY)
        }
    }

    pub mod wl_registry {
        use super::*;

        pub mod req {
            pub const BIND: u16 = 0;
        }
        pub mod evt {
            pub const GLOBAL: u16 = 0;
        }

        pub fn bind(
            registry_id: u32,
            name: u32,
            iface: &str,
            version: u32,
            new_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(name).str(iface).u32(version).u32(new_id);
            b.finish(registry_id, req::BIND)
        }
    }

    pub mod wl_callback {
        pub mod evt {
            pub const DONE: u16 = 0;
        }
    }

    pub mod wl_compositor {
        use super::*;

        pub const INTERFACE: &str = "wl_compositor";
        pub mod req {
            pub const CREATE_SURFACE: u16 = 0;
            pub const CREATE_REGION: u16 = 1;
        }

        pub fn create_surface(compositor_id: u32, surface_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(surface_id);
            b.finish(compositor_id, req::CREATE_SURFACE)
        }

        pub fn create_region(compositor_id: u32, region_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(region_id);
            b.finish(compositor_id, req::CREATE_REGION)
        }
    }

    pub mod wl_region {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const ADD: u16 = 1;
        }

        pub fn destroy(region_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(region_id, req::DESTROY)
        }

        pub fn add(region_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y).i32(width).i32(height);
            b.finish(region_id, req::ADD)
        }
    }

    pub mod wl_buffer {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
        }
        pub mod evt {
            pub const RELEASE: u16 = 0;
        }

        pub fn destroy(buffer_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(buffer_id, req::DESTROY)
        }
    }

    pub mod wl_shm {
        pub const INTERFACE: &str = "wl_shm";
    }

    pub mod wl_surface {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const ATTACH: u16 = 1;
            pub const SET_OPAQUE_REGION: u16 = 4;
            pub const COMMIT: u16 = 6;
            pub const SET_BUFFER_TRANSFORM: u16 = 7;
            pub const DAMAGE_BUFFER: u16 = 9;
        }

        pub fn destroy(surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(surface_id, req::DESTROY)
        }

        pub fn attach(surface_id: u32, buffer_id: u32, x: i32, y: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(buffer_id).i32(x).i32(y);
            b.finish(surface_id, req::ATTACH)
        }

        pub fn set_opaque_region(surface_id: u32, region_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(region_id);
            b.finish(surface_id, req::SET_OPAQUE_REGION)
        }

        pub fn commit(surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(surface_id, req::COMMIT)
        }

        pub fn set_buffer_transform(surface_id: u32, transform: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(transform);
            b.finish(surface_id, req::SET_BUFFER_TRANSFORM)
        }

        pub fn damage_buffer(surface_id: u32, x: i32, y: i32, w: i32, h: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y).i32(w).i32(h);
            b.finish(surface_id, req::DAMAGE_BUFFER)
        }
    }

    pub mod wl_subcompositor {
        use super::*;

        pub const INTERFACE: &str = "wl_subcompositor";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_SUBSURFACE: u16 = 1;
        }

        pub fn get_subsurface(
            subcompositor_id: u32,
            id: u32,
            surface: u32,
            parent: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface).u32(parent);
            b.finish(subcompositor_id, req::GET_SUBSURFACE)
        }
    }

    pub mod wl_subsurface {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_POSITION: u16 = 1;
            pub const PLACE_ABOVE: u16 = 2;
            pub const PLACE_BELOW: u16 = 3;
            pub const SET_SYNC: u16 = 4;
            pub const SET_DESYNC: u16 = 5;
        }

        pub fn destroy(subsurface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(subsurface_id, req::DESTROY)
        }

        pub fn set_position(subsurface_id: u32, x: i32, y: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y);
            b.finish(subsurface_id, req::SET_POSITION)
        }

        pub fn place_above(subsurface_id: u32, sibling: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(sibling);
            b.finish(subsurface_id, req::PLACE_ABOVE)
        }

        pub fn place_below(subsurface_id: u32, sibling: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(sibling);
            b.finish(subsurface_id, req::PLACE_BELOW)
        }

        pub fn set_sync(subsurface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(subsurface_id, req::SET_SYNC)
        }

        pub fn set_desync(subsurface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(subsurface_id, req::SET_DESYNC)
        }
    }

    pub mod wl_output {
        pub const INTERFACE: &str = "wl_output";
        pub mod evt {
            pub const GEOMETRY: u16 = 0;
            pub const MODE: u16 = 1;
            pub const DONE: u16 = 2;
            pub const SCALE: u16 = 3;
            pub const NAME: u16 = 4;
            pub const DESCRIPTION: u16 = 5;
        }
    }

    pub mod xdg_wm_base {
        use super::*;

        pub const INTERFACE: &str = "xdg_wm_base";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const CREATE_POSITIONER: u16 = 1;
            pub const GET_XDG_SURFACE: u16 = 2;
            pub const PONG: u16 = 3;
        }
        pub mod evt {
            pub const PING: u16 = 0;
        }

        pub fn create_positioner(wm_base_id: u32, id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id);
            b.finish(wm_base_id, req::CREATE_POSITIONER)
        }

        pub fn get_xdg_surface(
            wm_base_id: u32,
            xdg_surface_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(xdg_surface_id).u32(surface_id);
            b.finish(wm_base_id, req::GET_XDG_SURFACE)
        }

        pub fn pong(wm_base_id: u32, serial: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(serial);
            b.finish(wm_base_id, req::PONG)
        }
    }

    pub mod xdg_surface {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const GET_TOPLEVEL: u16 = 1;
            pub const GET_POPUP: u16 = 2;
            pub const ACK_CONFIGURE: u16 = 4;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
        }

        pub fn destroy(xdg_surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(xdg_surface_id, req::DESTROY)
        }

        pub fn get_toplevel(xdg_surface_id: u32, toplevel_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(toplevel_id);
            b.finish(xdg_surface_id, req::GET_TOPLEVEL)
        }

        pub fn get_popup(
            xdg_surface_id: u32,
            id: u32,
            parent: u32,
            positioner: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(parent).u32(positioner);
            b.finish(xdg_surface_id, req::GET_POPUP)
        }

        pub fn ack_configure(xdg_surface_id: u32, serial: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(serial);
            b.finish(xdg_surface_id, req::ACK_CONFIGURE)
        }
    }

    pub mod xdg_positioner {
        use super::*;

        pub const ANCHOR_TOP_LEFT: u32 = 5;
        pub const GRAVITY_BOTTOM_RIGHT: u32 = 8;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_SIZE: u16 = 1;
            pub const SET_ANCHOR_RECT: u16 = 2;
            pub const SET_ANCHOR: u16 = 3;
            pub const SET_GRAVITY: u16 = 4;
            #[allow(dead_code)]
            pub const SET_CONSTRAINT_ADJUSTMENT: u16 = 5;
            pub const SET_OFFSET: u16 = 6;
        }

        pub fn destroy(positioner_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(positioner_id, req::DESTROY)
        }

        pub fn set_size(positioner_id: u32, w: i32, h: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(w).i32(h);
            b.finish(positioner_id, req::SET_SIZE)
        }

        pub fn set_anchor_rect(
            positioner_id: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y).i32(w).i32(h);
            b.finish(positioner_id, req::SET_ANCHOR_RECT)
        }

        pub fn set_anchor(positioner_id: u32, anchor: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(anchor);
            b.finish(positioner_id, req::SET_ANCHOR)
        }

        pub fn set_gravity(positioner_id: u32, gravity: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(gravity);
            b.finish(positioner_id, req::SET_GRAVITY)
        }

        #[allow(dead_code)]
        pub fn set_constraint_adjustment(positioner_id: u32, adj: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(adj);
            b.finish(positioner_id, req::SET_CONSTRAINT_ADJUSTMENT)
        }

        pub fn set_offset(positioner_id: u32, x: i32, y: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y);
            b.finish(positioner_id, req::SET_OFFSET)
        }
    }

    pub mod xdg_popup {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            #[allow(dead_code)]
            pub const REPOSITION: u16 = 2;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
            pub const POPUP_DONE: u16 = 1;
            pub const REPOSITIONED: u16 = 2;
        }

        pub fn destroy(popup_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(popup_id, req::DESTROY)
        }

        #[allow(dead_code)]
        pub fn reposition(popup_id: u32, positioner: u32, token: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(positioner).u32(token);
            b.finish(popup_id, req::REPOSITION)
        }
    }

    pub mod xdg_toplevel {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_TITLE: u16 = 2;
            pub const SET_FULLSCREEN: u16 = 11;
            pub const UNSET_FULLSCREEN: u16 = 12;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
        }

        pub fn destroy(toplevel_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(toplevel_id, req::DESTROY)
        }

        pub fn set_title(toplevel_id: u32, title: &str) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.str(title);
            b.finish(toplevel_id, req::SET_TITLE)
        }

        pub fn set_fullscreen(toplevel_id: u32, output_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(output_id);
            b.finish(toplevel_id, req::SET_FULLSCREEN)
        }

        pub fn unset_fullscreen(toplevel_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(toplevel_id, req::UNSET_FULLSCREEN)
        }
    }

    pub mod wp_presentation {
        use super::*;

        pub const INTERFACE: &str = "wp_presentation";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const FEEDBACK: u16 = 1;
        }

        pub fn feedback(presentation_id: u32, surface_id: u32, feedback_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(surface_id).u32(feedback_id);
            b.finish(presentation_id, req::FEEDBACK)
        }
    }

    pub mod wp_presentation_feedback {
        pub mod evt {
            pub const SYNC_OUTPUT: u16 = 0;
            pub const PRESENTED: u16 = 1;
            pub const DISCARDED: u16 = 2;
        }
    }

    pub mod wp_viewporter {
        use super::*;

        pub const INTERFACE: &str = "wp_viewporter";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_VIEWPORT: u16 = 1;
        }

        pub fn get_viewport(
            viewporter_id: u32,
            viewport_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(viewport_id).u32(surface_id);
            b.finish(viewporter_id, req::GET_VIEWPORT)
        }
    }

    pub mod wp_viewport {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_SOURCE: u16 = 1;
            pub const SET_DESTINATION: u16 = 2;
        }

        pub fn destroy(viewport_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(viewport_id, req::DESTROY)
        }

        pub fn set_source_raw(
            viewport_id: u32,
            x_24_8: i32,
            y_24_8: i32,
            w_24_8: i32,
            h_24_8: i32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.fixed(x_24_8).fixed(y_24_8).fixed(w_24_8).fixed(h_24_8);
            b.finish(viewport_id, req::SET_SOURCE)
        }

        pub fn set_source_f64(viewport_id: u32, x: f64, y: f64, w: f64, h: f64) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.fixed_f64(x).fixed_f64(y).fixed_f64(w).fixed_f64(h);
            b.finish(viewport_id, req::SET_SOURCE)
        }

        pub fn set_destination(viewport_id: u32, w: i32, h: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(w).i32(h);
            b.finish(viewport_id, req::SET_DESTINATION)
        }
    }

    pub mod zwlr_screencopy_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "zwlr_screencopy_manager_v1";
        pub mod req {
            pub const CAPTURE_OUTPUT: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 2;
        }

        pub fn capture_output(
            manager_id: u32,
            frame_id: u32,
            overlay_cursor: i32,
            output_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(frame_id).i32(overlay_cursor).u32(output_id);
            b.finish(manager_id, req::CAPTURE_OUTPUT)
        }
    }

    pub mod zwlr_screencopy_frame_v1 {
        use super::*;

        pub mod req {
            pub const COPY: u16 = 0;
            pub const DESTROY: u16 = 1;
        }
        pub mod evt {
            pub const BUFFER: u16 = 0;
            pub const FLAGS: u16 = 1;
            pub const READY: u16 = 2;
            pub const FAILED: u16 = 3;
            pub const DAMAGE: u16 = 4;
            pub const LINUX_DMABUF: u16 = 5;
            pub const BUFFER_DONE: u16 = 6;
        }

        pub const FLAG_Y_INVERT: u32 = 1;

        pub fn copy(frame_id: u32, buffer_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(buffer_id);
            b.finish(frame_id, req::COPY)
        }

        pub fn destroy(frame_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(frame_id, req::DESTROY)
        }
    }

    pub mod ext_background_effect_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "ext_background_effect_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_BACKGROUND_EFFECT: u16 = 1;
        }
        #[allow(dead_code)]
        pub mod evt {
            pub const CAPABILITIES: u16 = 0;
        }

        pub fn get_background_effect(
            manager_id: u32,
            effect_surface_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(effect_surface_id).u32(surface_id);
            b.finish(manager_id, req::GET_BACKGROUND_EFFECT)
        }
    }

    pub mod ext_background_effect_surface_v1 {
        use super::*;

        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const SET_BLUR_REGION: u16 = 1;
        }

        pub fn set_blur_region(effect_surface_id: u32, region_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(region_id);
            b.finish(effect_surface_id, req::SET_BLUR_REGION)
        }
    }

    pub mod zwlr_layer_shell_v1 {
        use super::*;

        pub const INTERFACE: &str = "zwlr_layer_shell_v1";
        pub mod req {
            pub const GET_LAYER_SURFACE: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 1;
        }

        pub fn get_layer_surface(
            layer_shell_id: u32,
            layer_surface_id: u32,
            surface_id: u32,
            output_id: u32,
            layer: u32,
            namespace: &str,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(layer_surface_id)
                .u32(surface_id)
                .u32(output_id)
                .u32(layer)
                .str(namespace);
            b.finish(layer_shell_id, req::GET_LAYER_SURFACE)
        }
    }

    pub mod zwlr_layer_surface_v1 {
        use super::*;

        pub mod req {
            pub const SET_SIZE: u16 = 0;
            pub const SET_ANCHOR: u16 = 1;
            pub const SET_EXCLUSIVE_ZONE: u16 = 2;
            pub const SET_MARGIN: u16 = 3;
            pub const SET_KEYBOARD_INTERACTIVITY: u16 = 4;
            pub const ACK_CONFIGURE: u16 = 6;
            pub const DESTROY: u16 = 7;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
            pub const CLOSED: u16 = 1;
        }

        pub fn set_size(layer_surface_id: u32, width: u32, height: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(width).u32(height);
            b.finish(layer_surface_id, req::SET_SIZE)
        }

        pub fn set_anchor(layer_surface_id: u32, anchor: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(anchor);
            b.finish(layer_surface_id, req::SET_ANCHOR)
        }

        pub fn set_exclusive_zone(layer_surface_id: u32, zone: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(zone);
            b.finish(layer_surface_id, req::SET_EXCLUSIVE_ZONE)
        }

        pub fn set_margin(
            layer_surface_id: u32,
            top: i32,
            right: i32,
            bottom: i32,
            left: i32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(top).i32(right).i32(bottom).i32(left);
            b.finish(layer_surface_id, req::SET_MARGIN)
        }

        pub fn set_keyboard_interactivity(layer_surface_id: u32, mode: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(mode);
            b.finish(layer_surface_id, req::SET_KEYBOARD_INTERACTIVITY)
        }

        pub fn ack_configure(layer_surface_id: u32, serial: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(serial);
            b.finish(layer_surface_id, req::ACK_CONFIGURE)
        }

        pub fn destroy(layer_surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(layer_surface_id, req::DESTROY)
        }
    }

    pub mod wp_single_pixel_buffer_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_single_pixel_buffer_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const CREATE_U32_RGBA_BUFFER: u16 = 1;
        }

        pub fn create_u32_rgba_buffer(
            manager_id: u32,
            buffer_id: u32,
            r: u32,
            g: u32,
            b: u32,
            a: u32,
        ) -> EncodedMessage {
            let mut msg = MsgBuilder::new();
            msg.u32(buffer_id).u32(r).u32(g).u32(b).u32(a);
            msg.finish(manager_id, req::CREATE_U32_RGBA_BUFFER)
        }
    }

    pub mod wp_alpha_modifier_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_alpha_modifier_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_SURFACE: u16 = 1;
        }

        pub fn get_surface(
            manager_id: u32,
            alpha_surface_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(alpha_surface_id).u32(surface_id);
            b.finish(manager_id, req::GET_SURFACE)
        }
    }

    pub mod wp_alpha_modifier_surface_v1 {
        use super::*;

        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const SET_MULTIPLIER: u16 = 1;
        }

        pub fn set_multiplier(alpha_surface_id: u32, factor: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(factor);
            b.finish(alpha_surface_id, req::SET_MULTIPLIER)
        }
    }

    pub mod wp_color_representation_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_color_representation_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_SURFACE: u16 = 1;
        }
        #[allow(dead_code)]
        pub mod evt {
            pub const SUPPORTED_ALPHA_MODE: u16 = 0;
            pub const SUPPORTED_COEFFICIENTS_AND_RANGES: u16 = 1;
            pub const DONE: u16 = 2;
        }

        pub fn get_surface(manager_id: u32, cr_surface_id: u32, surface_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(cr_surface_id).u32(surface_id);
            b.finish(manager_id, req::GET_SURFACE)
        }
    }

    pub mod wp_color_representation_surface_v1 {
        use super::*;

        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const SET_ALPHA_MODE: u16 = 1;
        }

        pub fn set_alpha_mode(cr_surface_id: u32, alpha_mode: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(alpha_mode);
            b.finish(cr_surface_id, req::SET_ALPHA_MODE)
        }
    }

    pub mod wp_color_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_color_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_SURFACE: u16 = 2;
            pub const CREATE_PARAMETRIC_CREATOR: u16 = 5;
        }

        pub fn get_surface(manager_id: u32, cm_surface_id: u32, surface_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(cm_surface_id).u32(surface_id);
            b.finish(manager_id, req::GET_SURFACE)
        }

        pub fn create_parametric_creator(manager_id: u32, creator_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(creator_id);
            b.finish(manager_id, req::CREATE_PARAMETRIC_CREATOR)
        }
    }

    pub mod wp_image_description_creator_params_v1 {
        use super::*;

        pub mod req {
            pub const CREATE: u16 = 0;
            pub const SET_TF_NAMED: u16 = 1;
            pub const SET_PRIMARIES_NAMED: u16 = 3;
        }

        pub fn create(creator_id: u32, img_desc_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(img_desc_id);
            b.finish(creator_id, req::CREATE)
        }

        pub fn set_tf_named(creator_id: u32, tf: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(tf);
            b.finish(creator_id, req::SET_TF_NAMED)
        }

        pub fn set_primaries_named(creator_id: u32, primaries: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(primaries);
            b.finish(creator_id, req::SET_PRIMARIES_NAMED)
        }
    }

    pub mod wp_image_description_v1 {
        pub mod req {
            pub const DESTROY: u16 = 0;
        }
        pub mod evt {
            pub const FAILED: u16 = 0;
            pub const READY: u16 = 1;
        }
    }

    pub mod wp_color_management_surface_v1 {
        use super::*;

        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const SET_IMAGE_DESCRIPTION: u16 = 1;
        }

        pub fn set_image_description(
            cm_surface_id: u32,
            img_desc_id: u32,
            intent: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(img_desc_id).u32(intent);
            b.finish(cm_surface_id, req::SET_IMAGE_DESCRIPTION)
        }
    }

    pub mod wp_fractional_scale_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_fractional_scale_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_FRACTIONAL_SCALE: u16 = 1;
        }

        pub fn get_fractional_scale(manager_id: u32, id: u32, surface: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface);
            b.finish(manager_id, req::GET_FRACTIONAL_SCALE)
        }
    }

    pub mod wp_fractional_scale_v1 {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
        }
        pub mod evt {
            pub const PREFERRED_SCALE: u16 = 0;
        }

        pub fn destroy(id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(id, req::DESTROY)
        }
    }

    pub mod wp_tearing_control_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_tearing_control_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_TEARING_CONTROL: u16 = 1;
        }

        pub fn get_tearing_control(manager_id: u32, id: u32, surface: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface);
            b.finish(manager_id, req::GET_TEARING_CONTROL)
        }
    }

    pub mod wp_tearing_control_v1 {
        use super::*;

        #[allow(dead_code)]
        pub const HINT_VSYNC: u32 = 0;
        #[allow(dead_code)]
        pub const HINT_ASYNC: u32 = 1;

        pub mod req {
            pub const SET_PRESENTATION_HINT: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 1;
        }

        pub fn set_presentation_hint(ctrl_id: u32, hint: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(hint);
            b.finish(ctrl_id, req::SET_PRESENTATION_HINT)
        }
    }

    pub mod wp_fifo_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_fifo_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_FIFO: u16 = 1;
        }

        pub fn get_fifo(manager_id: u32, id: u32, surface: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface);
            b.finish(manager_id, req::GET_FIFO)
        }
    }

    pub mod wp_fifo_v1 {
        use super::*;

        pub mod req {
            pub const SET_BARRIER: u16 = 0;
            pub const WAIT_BARRIER: u16 = 1;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 2;
        }

        pub fn set_barrier(fifo_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(fifo_id, req::SET_BARRIER)
        }

        pub fn wait_barrier(fifo_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(fifo_id, req::WAIT_BARRIER)
        }
    }

    pub mod wp_commit_timing_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_commit_timing_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_TIMER: u16 = 1;
        }

        pub fn get_timer(manager_id: u32, id: u32, surface: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface);
            b.finish(manager_id, req::GET_TIMER)
        }
    }

    pub mod wp_commit_timer_v1 {
        use super::*;

        pub mod req {
            pub const SET_TIMESTAMP: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 1;
        }

        pub fn set_timestamp(
            timer_id: u32,
            tv_sec_hi: u32,
            tv_sec_lo: u32,
            tv_nsec: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(tv_sec_hi).u32(tv_sec_lo).u32(tv_nsec);
            b.finish(timer_id, req::SET_TIMESTAMP)
        }
    }

    pub mod wp_linux_drm_syncobj_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "wp_linux_drm_syncobj_manager_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_SURFACE: u16 = 1;
            pub const IMPORT_TIMELINE: u16 = 2;
        }

        pub fn get_surface(manager_id: u32, id: u32, surface: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(id).u32(surface);
            b.finish(manager_id, req::GET_SURFACE)
        }

        pub fn import_timeline(
            manager_id: u32,
            id: u32,
            fd: &impl AsFd,
        ) -> Result<EncodedMessage, crate::wayland::wire::WireError> {
            let mut b = MsgBuilder::new();
            b.u32(id);
            b.fd(fd)?;
            Ok(b.finish(manager_id, req::IMPORT_TIMELINE))
        }
    }

    pub mod wp_linux_drm_syncobj_timeline_v1 {
        #[allow(dead_code)]
        pub mod req {
            pub const DESTROY: u16 = 0;
        }
    }

    pub mod wp_linux_drm_syncobj_surface_v1 {
        use super::*;

        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const SET_ACQUIRE_POINT: u16 = 1;
            pub const SET_RELEASE_POINT: u16 = 2;
        }

        pub fn set_acquire_point(
            sync_surf_id: u32,
            timeline: u32,
            point_hi: u32,
            point_lo: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(timeline).u32(point_hi).u32(point_lo);
            b.finish(sync_surf_id, req::SET_ACQUIRE_POINT)
        }

        pub fn set_release_point(
            sync_surf_id: u32,
            timeline: u32,
            point_hi: u32,
            point_lo: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(timeline).u32(point_hi).u32(point_lo);
            b.finish(sync_surf_id, req::SET_RELEASE_POINT)
        }
    }

    pub mod zwp_linux_dmabuf_v1 {
        use super::*;

        pub const INTERFACE: &str = "zwp_linux_dmabuf_v1";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const CREATE_PARAMS: u16 = 1;
        }

        pub fn create_params(dmabuf_id: u32, params_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(params_id);
            b.finish(dmabuf_id, req::CREATE_PARAMS)
        }
    }

    pub mod zwp_linux_buffer_params_v1 {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const ADD: u16 = 1;
            pub const CREATE_IMMED: u16 = 3;
        }
        pub mod evt {
            pub const FAILED: u16 = 1;
        }

        pub fn destroy(params_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(params_id, req::DESTROY)
        }

        pub fn add(
            params_id: u32,
            fd: &impl AsFd,
            plane_idx: u32,
            offset: u32,
            stride: u32,
            modifier_hi: u32,
            modifier_lo: u32,
        ) -> Result<EncodedMessage, WireError> {
            let mut b = MsgBuilder::new();
            b.fd(fd)?;
            b.u32(plane_idx)
                .u32(offset)
                .u32(stride)
                .u32(modifier_hi)
                .u32(modifier_lo);
            Ok(b.finish(params_id, req::ADD))
        }

        pub fn create_immed(
            params_id: u32,
            buffer_id: u32,
            width: i32,
            height: i32,
            format: u32,
            flags: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(buffer_id)
                .i32(width)
                .i32(height)
                .u32(format)
                .u32(flags);
            b.finish(params_id, req::CREATE_IMMED)
        }
    }

    pub mod zwlr_virtual_pointer_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "zwlr_virtual_pointer_manager_v1";
        pub mod req {
            pub const CREATE_VIRTUAL_POINTER: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 1;
            pub const CREATE_VIRTUAL_POINTER_WITH_OUTPUT: u16 = 2;
        }

        pub fn create_virtual_pointer(manager_id: u32, seat: u32, id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(seat).u32(id);
            b.finish(manager_id, req::CREATE_VIRTUAL_POINTER)
        }

        pub fn create_virtual_pointer_with_output(
            manager_id: u32,
            seat: u32,
            output: u32,
            id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(seat).u32(output).u32(id);
            b.finish(manager_id, req::CREATE_VIRTUAL_POINTER_WITH_OUTPUT)
        }
    }

    pub mod zwlr_virtual_pointer_v1 {
        use super::*;

        pub mod req {
            pub const MOTION: u16 = 0;
            pub const MOTION_ABSOLUTE: u16 = 1;
            pub const FRAME: u16 = 4;
            pub const DESTROY: u16 = 8;
        }

        pub fn motion(vp_id: u32, time: u32, dx: f64, dy: f64) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(time).fixed_f64(dx).fixed_f64(dy);
            b.finish(vp_id, req::MOTION)
        }

        pub fn motion_absolute(
            vp_id: u32,
            time: u32,
            x: u32,
            y: u32,
            x_extent: u32,
            y_extent: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(time).u32(x).u32(y).u32(x_extent).u32(y_extent);
            b.finish(vp_id, req::MOTION_ABSOLUTE)
        }

        pub fn frame(vp_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(vp_id, req::FRAME)
        }

        pub fn destroy(vp_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(vp_id, req::DESTROY)
        }
    }
}

const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(3);

#[allow(dead_code)]
pub const LAYER_BACKGROUND: u32 = 0;
#[allow(dead_code)]
pub const LAYER_BOTTOM: u32 = 1;
#[allow(dead_code)]
pub const LAYER_TOP: u32 = 2;
#[allow(dead_code)]
pub const LAYER_OVERLAY: u32 = 3;

#[allow(dead_code)]
pub const LAYER_ANCHOR_TOP: u32 = 1;
#[allow(dead_code)]
pub const LAYER_ANCHOR_BOTTOM: u32 = 2;
#[allow(dead_code)]
pub const LAYER_ANCHOR_LEFT: u32 = 4;
#[allow(dead_code)]
pub const LAYER_ANCHOR_RIGHT: u32 = 8;

#[allow(dead_code)]
pub const ALPHA_MODE_STRAIGHT: u32 = 2;

#[allow(dead_code)]
pub const TF_GAMMA22: u32 = 2;
#[allow(dead_code)]
pub const TF_ST2084_PQ: u32 = 11;

#[allow(dead_code)]
pub const PRIMARIES_BT2020: u32 = 6;
#[allow(dead_code)]
pub const PRIMARIES_DISPLAY_P3: u32 = 9;

#[allow(dead_code)]
pub const INTENT_PERCEPTUAL: u32 = 0;

#[allow(dead_code)]
pub const TEARING_HINT_VSYNC: u32 = proto::wp_tearing_control_v1::HINT_VSYNC;
#[allow(dead_code)]
pub const TEARING_HINT_ASYNC: u32 = proto::wp_tearing_control_v1::HINT_ASYNC;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentResult {
    Presented { tv_ns: u64, refresh_ns: u32, seq: u64, flags: u32 },
    Discarded,
}

#[allow(dead_code)]
pub struct TestWindow {
    pub surface_id: u32,
    pub xdg_surface_id: u32,
    pub toplevel_id: u32,
    pub viewport_id: Option<u32>,
    pub buffers: [ShmPoolBuffer; 2],
    pub configured_size: Option<(u32, u32)>,
}

#[allow(dead_code)]
pub struct TestLayerSurface {
    pub surface_id: u32,
    pub layer_surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub buffers: [ShmPoolBuffer; 2],
}

#[allow(dead_code)]
pub struct SubsurfaceHandle {
    pub surface_id: u32,
    pub subsurface_id: u32,
    pub buffer: ShmPoolBuffer,
    pub width: u32,
    pub height: u32,
}

#[allow(dead_code)]
pub struct PopupHandle {
    pub surface_id: u32,
    pub xdg_surface_id: u32,
    pub popup_id: u32,
    pub buffer: ShmPoolBuffer,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[allow(dead_code)]
pub struct FractionalScaleHandle {
    pub id: u32,
    pub surface_id: u32,
}

#[allow(dead_code)]
pub struct DmabufWlBuffer {
    pub buffer_id: u32,
    pub width: u32,
    pub height: u32,
}

#[allow(dead_code)]
pub struct VirtualPointerHandle {
    pub id: u32,
}

#[derive(Default)]
struct PopupState {
    configured_rect: Option<(i32, i32, i32, i32)>,
    popup_done: bool,
}

#[derive(Debug, Default)]
struct LayerSurfaceState {
    configured_serial: Option<u32>,
    configured_size: Option<(u32, u32)>,
    closed: bool,
}

#[derive(Debug, Default)]
enum ImageDescriptionState {
    #[default]
    Pending,
    Ready(u32),
    Failed {
        cause: u32,
        msg: String,
    },
}

#[derive(Debug)]
struct OutputState {
    id: u32,
    name: Option<String>,
}

#[derive(Debug, Default)]
struct XdgSurfaceState {
    pending_size: Option<(i32, i32)>,
    configured_serial: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct ScreencopyBufferCandidate {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug, Default)]
struct ScreencopyFrameState {
    candidates: Vec<ScreencopyBufferCandidate>,
    buffer_done: bool,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

#[allow(dead_code)]
pub struct WaylandTestClient {
    socket: WaylandSocket,
    registry_id: u32,
    compositor_id: u32,
    shm_id: u32,
    xdg_wm_base_id: u32,
    presentation_id: u32,
    viewporter_id: u32,
    screencopy_manager_id: u32,
    screencopy_version: u32,
    layer_shell_id: Option<u32>,
    background_effect_manager_id: Option<u32>,
    single_pixel_buffer_manager_id: Option<u32>,
    alpha_modifier_id: Option<u32>,
    color_representation_manager_id: Option<u32>,
    color_manager_id: Option<u32>,
    subcompositor_id: Option<u32>,
    fractional_scale_manager_id: Option<u32>,
    tearing_control_manager_id: Option<u32>,
    fifo_manager_id: Option<u32>,
    commit_timing_manager_id: Option<u32>,
    syncobj_manager_id: Option<u32>,
    dmabuf_id: Option<u32>,
    virtual_pointer_manager_id: Option<u32>,
    virtual_pointer_version: u32,
    outputs: Vec<OutputState>,
    callbacks: HashMap<u32, Option<u32>>,
    xdg_surfaces: HashMap<u32, XdgSurfaceState>,
    toplevel_to_xdg: HashMap<u32, u32>,
    popups: HashMap<u32, PopupState>,
    fractional_scales: HashMap<u32, Option<u32>>,
    layer_surfaces: HashMap<u32, LayerSurfaceState>,
    image_descriptions: HashMap<u32, ImageDescriptionState>,
    dmabuf_params: HashMap<u32, bool>,
    feedbacks: HashMap<u32, Option<PresentResult>>,
    screencopy_frames: HashMap<u32, ScreencopyFrameState>,
    tracked_buffers: HashSet<u32>,
    released_buffers: HashSet<u32>,
}

#[allow(dead_code)]
impl WaylandTestClient {
    pub fn connect() -> anyhow::Result<Self> {
        let socket = WaylandSocket::connect()?;
        Self::connect_with_socket(socket)
    }

    fn connect_with_socket(mut socket: WaylandSocket) -> anyhow::Result<Self> {
        let registry_id = socket.alloc_id();
        let sync1_id = socket.alloc_id();
        socket.send(proto::wl_display::get_registry(registry_id));
        socket.send(proto::wl_display::sync(sync1_id));
        socket.flush()?;

        let mut compositor_id = None;
        let mut shm_id = None;
        let mut xdg_wm_base_id = None;
        let mut presentation_id = None;
        let mut viewporter_id = None;
        let mut screencopy_manager_id = None;
        let mut screencopy_version = 0u32;
        let mut layer_shell_id = None;
        let mut background_effect_manager_id = None;
        let mut single_pixel_buffer_manager_id = None;
        let mut alpha_modifier_id = None;
        let mut color_representation_manager_id = None;
        let mut color_manager_id = None;
        let mut subcompositor_id = None;
        let mut fractional_scale_manager_id = None;
        let mut tearing_control_manager_id = None;
        let mut fifo_manager_id = None;
        let mut commit_timing_manager_id = None;
        let mut syncobj_manager_id = None;
        let mut dmabuf_id = None;
        let mut virtual_pointer_manager_id = None;
        let mut virtual_pointer_version = 0u32;
        let mut outputs = Vec::new();

        let deadline = Instant::now() + DEFAULT_SYNC_TIMEOUT;
        let mut sync1_done = false;
        while !sync1_done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for initial Wayland registry roundtrip");
            }
            for msg in socket.recv_msg_timeout(remaining)? {
                if msg.object_id == WL_DISPLAY_ID {
                    match msg.opcode {
                        proto::wl_display::evt::ERROR => {
                            let mut r = MsgReader::new(&msg.payload);
                            let obj = r.u32()?;
                            let code = r.u32()?;
                            let message = r.str()?;
                            bail!(
                                "Wayland protocol error during registry sync on object {obj} (code {code}): {message}"
                            );
                        }
                        proto::wl_display::evt::DELETE_ID => {
                            let mut r = MsgReader::new(&msg.payload);
                            socket.recycle_id(r.u32()?);
                        }
                        _ => {}
                    }
                } else if msg.object_id == registry_id
                    && msg.opcode == proto::wl_registry::evt::GLOBAL
                {
                    let mut r = MsgReader::new(&msg.payload);
                    let name = r.u32()?;
                    let iface = r.str()?;
                    let version = r.u32()?;
                    match iface {
                        proto::wl_compositor::INTERFACE if compositor_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(4),
                                id,
                            ));
                            compositor_id = Some(id);
                        }
                        proto::wl_shm::INTERFACE if shm_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            shm_id = Some(id);
                        }
                        proto::xdg_wm_base::INTERFACE if xdg_wm_base_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(3),
                                id,
                            ));
                            xdg_wm_base_id = Some(id);
                        }
                        proto::wp_presentation::INTERFACE if presentation_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            presentation_id = Some(id);
                        }
                        proto::wp_viewporter::INTERFACE if viewporter_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            viewporter_id = Some(id);
                        }
                        proto::zwlr_screencopy_manager_v1::INTERFACE
                            if screencopy_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            let bound_ver = version.min(3);
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                bound_ver,
                                id,
                            ));
                            screencopy_manager_id = Some(id);
                            screencopy_version = bound_ver;
                        }
                        proto::wl_output::INTERFACE => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(4),
                                id,
                            ));
                            outputs.push(OutputState { id, name: None });
                        }
                        proto::zwlr_layer_shell_v1::INTERFACE if layer_shell_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(5),
                                id,
                            ));
                            layer_shell_id = Some(id);
                        }
                        proto::ext_background_effect_manager_v1::INTERFACE
                            if background_effect_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            background_effect_manager_id = Some(id);
                        }
                        proto::wp_single_pixel_buffer_manager_v1::INTERFACE
                            if single_pixel_buffer_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            single_pixel_buffer_manager_id = Some(id);
                        }
                        proto::wp_alpha_modifier_v1::INTERFACE if alpha_modifier_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            alpha_modifier_id = Some(id);
                        }
                        proto::wp_color_representation_manager_v1::INTERFACE
                            if color_representation_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            color_representation_manager_id = Some(id);
                        }
                        proto::wp_color_manager_v1::INTERFACE if color_manager_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            color_manager_id = Some(id);
                        }
                        proto::wl_subcompositor::INTERFACE if subcompositor_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            subcompositor_id = Some(id);
                        }
                        proto::wp_fractional_scale_manager_v1::INTERFACE
                            if fractional_scale_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            fractional_scale_manager_id = Some(id);
                        }
                        proto::wp_tearing_control_manager_v1::INTERFACE
                            if tearing_control_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            tearing_control_manager_id = Some(id);
                        }
                        proto::wp_fifo_manager_v1::INTERFACE if fifo_manager_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            fifo_manager_id = Some(id);
                        }
                        proto::wp_commit_timing_manager_v1::INTERFACE
                            if commit_timing_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            commit_timing_manager_id = Some(id);
                        }
                        proto::wp_linux_drm_syncobj_manager_v1::INTERFACE
                            if syncobj_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            syncobj_manager_id = Some(id);
                        }
                        proto::zwp_linux_dmabuf_v1::INTERFACE
                            if dmabuf_id.is_none() && version >= 2 =>
                        {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(4),
                                id,
                            ));
                            dmabuf_id = Some(id);
                        }
                        proto::zwlr_virtual_pointer_manager_v1::INTERFACE
                            if virtual_pointer_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            let bound_ver = version.min(2);
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                bound_ver,
                                id,
                            ));
                            virtual_pointer_manager_id = Some(id);
                            virtual_pointer_version = bound_ver;
                        }
                        _ => {}
                    }
                } else if msg.object_id == sync1_id && msg.opcode == proto::wl_callback::evt::DONE {
                    sync1_done = true;
                }
            }
        }

        let compositor_id =
            compositor_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wl_compositor"))?;
        let shm_id = shm_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wl_shm"))?;
        let xdg_wm_base_id =
            xdg_wm_base_id.ok_or_else(|| anyhow::anyhow!("compositor lacks xdg_wm_base"))?;
        let presentation_id =
            presentation_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wp_presentation"))?;
        let viewporter_id =
            viewporter_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wp_viewporter"))?;
        let screencopy_manager_id = screencopy_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks zwlr_screencopy_manager_v1"))?;

        let mut client = Self {
            socket,
            registry_id,
            compositor_id,
            shm_id,
            xdg_wm_base_id,
            presentation_id,
            viewporter_id,
            screencopy_manager_id,
            screencopy_version,
            layer_shell_id,
            background_effect_manager_id,
            single_pixel_buffer_manager_id,
            alpha_modifier_id,
            color_representation_manager_id,
            color_manager_id,
            subcompositor_id,
            fractional_scale_manager_id,
            tearing_control_manager_id,
            fifo_manager_id,
            commit_timing_manager_id,
            syncobj_manager_id,
            dmabuf_id,
            virtual_pointer_manager_id,
            virtual_pointer_version,
            outputs,
            callbacks: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevel_to_xdg: HashMap::new(),
            popups: HashMap::new(),
            fractional_scales: HashMap::new(),
            layer_surfaces: HashMap::new(),
            image_descriptions: HashMap::new(),
            dmabuf_params: HashMap::new(),
            feedbacks: HashMap::new(),
            screencopy_frames: HashMap::new(),
            tracked_buffers: HashSet::new(),
            released_buffers: HashSet::new(),
        };

        // Second roundtrip so bound wl_output globals deliver their `name` events.
        client.roundtrip(DEFAULT_SYNC_TIMEOUT)?;
        Ok(client)
    }

    pub fn roundtrip(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let cb_id = self.socket.alloc_id();
        self.callbacks.insert(cb_id, None);
        self.socket.send(proto::wl_display::sync(cb_id));
        self.socket.flush()?;

        self.pump_until(timeout, |c| matches!(c.callbacks.get(&cb_id), Some(Some(_))))
            .context("Wayland roundtrip timed out")?;
        self.callbacks.remove(&cb_id);
        Ok(())
    }

    pub fn create_window(
        &mut self,
        width: u32,
        height: u32,
        title: &str,
    ) -> anyhow::Result<TestWindow> {
        let surface_id = self.socket.alloc_id();
        let xdg_surface_id = self.socket.alloc_id();
        let toplevel_id = self.socket.alloc_id();

        self.xdg_surfaces
            .insert(xdg_surface_id, XdgSurfaceState::default());
        self.toplevel_to_xdg.insert(toplevel_id, xdg_surface_id);

        self.socket
            .send(proto::wl_compositor::create_surface(self.compositor_id, surface_id));
        self.socket.send(proto::xdg_wm_base::get_xdg_surface(
            self.xdg_wm_base_id,
            xdg_surface_id,
            surface_id,
        ));
        self.socket
            .send(proto::xdg_surface::get_toplevel(xdg_surface_id, toplevel_id));
        self.socket
            .send(proto::xdg_toplevel::set_title(toplevel_id, title));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        self.pump_until(DEFAULT_SYNC_TIMEOUT, |c| {
            c.xdg_surfaces
                .get(&xdg_surface_id)
                .is_some_and(|s| s.configured_serial.is_some())
        })
        .context("timed out waiting for initial xdg_surface.configure")?;

        let configured_size = self
            .xdg_surfaces
            .get(&xdg_surface_id)
            .and_then(|s| s.pending_size)
            .and_then(|(w, h)| if w > 0 && h > 0 { Some((w as u32, h as u32)) } else { None });

        let (alloc_w, alloc_h) = configured_size.unwrap_or((width, height));
        let buf0 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;
        let buf1 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;
        self.register_buffer(buf0.buffer_id);
        self.register_buffer(buf1.buffer_id);

        Ok(TestWindow {
            surface_id,
            xdg_surface_id,
            toplevel_id,
            viewport_id: None,
            buffers: [buf0, buf1],
            configured_size,
        })
    }

    pub fn resize_window_buffers(
        &mut self,
        win: &mut TestWindow,
        width: u32,
        height: u32,
    ) -> anyhow::Result<()> {
        let new_b0 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, width, height)?;
        let new_b1 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, width, height)?;
        self.register_buffer(new_b0.buffer_id);
        self.register_buffer(new_b1.buffer_id);

        let old_b0 = std::mem::replace(&mut win.buffers[0], new_b0);
        let old_b1 = std::mem::replace(&mut win.buffers[1], new_b1);
        self.unregister_buffer(old_b0.buffer_id);
        self.unregister_buffer(old_b1.buffer_id);
        old_b0.destroy(&mut self.socket);
        old_b1.destroy(&mut self.socket);
        self.socket.flush()?;
        Ok(())
    }

    pub fn has_color_manager(&self) -> bool {
        self.color_manager_id.is_some()
    }

    pub fn has_subcompositor(&self) -> bool {
        self.subcompositor_id.is_some()
    }

    pub fn has_fractional_scale(&self) -> bool {
        self.fractional_scale_manager_id.is_some()
    }

    pub fn has_tearing_control(&self) -> bool {
        self.tearing_control_manager_id.is_some()
    }

    pub fn has_fifo(&self) -> bool {
        self.fifo_manager_id.is_some()
    }

    pub fn has_commit_timing(&self) -> bool {
        self.commit_timing_manager_id.is_some()
    }

    pub fn has_syncobj(&self) -> bool {
        self.syncobj_manager_id.is_some()
    }

    fn register_buffer(&mut self, buffer_id: u32) {
        self.released_buffers.remove(&buffer_id);
        self.tracked_buffers.insert(buffer_id);
    }

    fn unregister_buffer(&mut self, buffer_id: u32) {
        self.tracked_buffers.remove(&buffer_id);
        self.released_buffers.remove(&buffer_id);
    }

    pub fn has_dmabuf(&self) -> bool {
        self.dmabuf_id.is_some()
    }

    pub fn has_virtual_pointer(&self) -> bool {
        self.virtual_pointer_manager_id.is_some()
    }

    pub fn import_dmabuf(&mut self, buf: &GbmDmabuf) -> anyhow::Result<DmabufWlBuffer> {
        let dmabuf_id = self
            .dmabuf_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks zwp_linux_dmabuf_v1"))?;
        let width_i32 = i32::try_from(buf.width).context("dmabuf width exceeds i32")?;
        let height_i32 = i32::try_from(buf.height).context("dmabuf height exceeds i32")?;

        let params_id = self.socket.alloc_id();
        let modifier_hi = (buf.modifier >> 32) as u32;
        let modifier_lo = buf.modifier as u32;
        let add_msg = match proto::zwp_linux_buffer_params_v1::add(
            params_id,
            &buf.fd,
            0,
            buf.offset,
            buf.stride,
            modifier_hi,
            modifier_lo,
        ) {
            Ok(msg) => msg,
            Err(err) => {
                self.socket.recycle_id(params_id);
                return Err(err.into());
            }
        };

        let buffer_id = self.socket.alloc_id();
        self.dmabuf_params.insert(params_id, false);

        self.socket
            .send(proto::zwp_linux_dmabuf_v1::create_params(dmabuf_id, params_id));
        self.socket.send(add_msg);
        self.socket
            .send(proto::zwp_linux_buffer_params_v1::create_immed(
                params_id, buffer_id, width_i32, height_i32, buf.fourcc, 0,
            ));
        self.socket
            .send(proto::zwp_linux_buffer_params_v1::destroy(params_id));
        if let Err(err) = self.socket.flush() {
            self.dmabuf_params.remove(&params_id);
            return Err(err.into());
        }

        let rt = self.roundtrip(DEFAULT_SYNC_TIMEOUT);
        let failed = self.dmabuf_params.remove(&params_id).unwrap_or(false);
        rt?;
        if failed {
            self.destroy_buffer(buffer_id)?;
            bail!("compositor rejected dmabuf import");
        }

        self.register_buffer(buffer_id);
        Ok(DmabufWlBuffer { buffer_id, width: buf.width, height: buf.height })
    }

    pub fn destroy_dmabuf_buffer(&mut self, buf: DmabufWlBuffer) -> anyhow::Result<()> {
        self.destroy_buffer(buf.buffer_id)
    }

    pub fn set_surface_opaque_region(
        &mut self,
        surface_id: u32,
        rect: Option<RectU>,
    ) -> anyhow::Result<()> {
        match rect {
            Some(r) => {
                let x = i32::try_from(r.x).context("opaque rect x exceeds i32")?;
                let y = i32::try_from(r.y).context("opaque rect y exceeds i32")?;
                let width = i32::try_from(r.width).context("opaque rect width exceeds i32")?;
                let height = i32::try_from(r.height).context("opaque rect height exceeds i32")?;

                let region_id = self.socket.alloc_id();
                self.socket
                    .send(proto::wl_compositor::create_region(self.compositor_id, region_id));
                self.socket
                    .send(proto::wl_region::add(region_id, x, y, width, height));
                self.socket
                    .send(proto::wl_surface::set_opaque_region(surface_id, region_id));
                self.socket.send(proto::wl_region::destroy(region_id));
                self.socket.flush()?;
            }
            None => {
                self.socket
                    .send(proto::wl_surface::set_opaque_region(surface_id, 0));
                self.socket.flush()?;
            }
        }
        Ok(())
    }

    pub fn commit_surface_dmabuf(
        &mut self,
        surface_id: u32,
        buf: &DmabufWlBuffer,
        damage: &[RectU],
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        self.commit_buffer_id_and_wait_presented(surface_id, buf.buffer_id, damage, timeout)
    }

    pub fn commit_buffer_id_without_wait(
        &mut self,
        surface_id: u32,
        buffer_id: u32,
        damage: &[RectU],
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_surface::attach(surface_id, buffer_id, 0, 0));
        for r in damage {
            self.socket.send(proto::wl_surface::damage_buffer(
                surface_id,
                r.x as i32,
                r.y as i32,
                r.width as i32,
                r.height as i32,
            ));
        }
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn window_configured_size(&self, win: &TestWindow) -> Option<(u32, u32)> {
        self.xdg_surfaces
            .get(&win.xdg_surface_id)
            .and_then(|s| s.pending_size)
            .and_then(|(w, h)| if w > 0 && h > 0 { Some((w as u32, h as u32)) } else { None })
    }

    pub fn sync_window_configure(
        &mut self,
        win: &mut TestWindow,
        timeout: Duration,
    ) -> anyhow::Result<(u32, u32)> {
        self.roundtrip(timeout)?;
        let size = self
            .window_configured_size(win)
            .unwrap_or((win.buffers[0].width, win.buffers[0].height));
        win.configured_size = Some(size);
        Ok(size)
    }

    pub fn create_virtual_pointer_for_output(
        &mut self,
        output_name: Option<&str>,
    ) -> anyhow::Result<VirtualPointerHandle> {
        let manager_id = self
            .virtual_pointer_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks zwlr_virtual_pointer_manager_v1"))?;
        if self.virtual_pointer_version >= 2 {
            if let Some(name) = output_name {
                let output_id = self.resolve_output_id(name)?;
                let id = self.socket.alloc_id();
                self.socket.send(
                    proto::zwlr_virtual_pointer_manager_v1::create_virtual_pointer_with_output(
                        manager_id, 0, output_id, id,
                    ),
                );
                self.socket.flush()?;
                return Ok(VirtualPointerHandle { id });
            }
        }
        let id = self.socket.alloc_id();
        self.socket
            .send(proto::zwlr_virtual_pointer_manager_v1::create_virtual_pointer(
                manager_id, 0, id,
            ));
        self.socket.flush()?;
        Ok(VirtualPointerHandle { id })
    }

    pub fn virtual_pointer_motion_absolute(
        &mut self,
        vp: &VirtualPointerHandle,
        time_ms: u32,
        x: u32,
        y: u32,
        x_extent: u32,
        y_extent: u32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::zwlr_virtual_pointer_v1::motion_absolute(
                vp.id, time_ms, x, y, x_extent, y_extent,
            ));
        self.socket
            .send(proto::zwlr_virtual_pointer_v1::frame(vp.id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn virtual_pointer_motion(
        &mut self,
        vp: &VirtualPointerHandle,
        time_ms: u32,
        dx: f64,
        dy: f64,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::zwlr_virtual_pointer_v1::motion(vp.id, time_ms, dx, dy));
        self.socket
            .send(proto::zwlr_virtual_pointer_v1::frame(vp.id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn destroy_virtual_pointer(&mut self, vp: VirtualPointerHandle) -> anyhow::Result<()> {
        self.socket
            .send(proto::zwlr_virtual_pointer_v1::destroy(vp.id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn alloc_shm_buffer(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    ) -> anyhow::Result<ShmPoolBuffer> {
        let buf =
            ShmPoolBuffer::create(&mut self.socket, self.shm_id, width, height, stride, format)?;
        self.register_buffer(buf.buffer_id);
        self.socket.flush()?;
        Ok(buf)
    }

    pub fn destroy_shm_buffer(&mut self, buf: ShmPoolBuffer) -> anyhow::Result<()> {
        self.unregister_buffer(buf.buffer_id);
        buf.destroy(&mut self.socket);
        self.socket.flush()?;
        Ok(())
    }

    fn resolve_output_id(&self, output_name: &str) -> anyhow::Result<u32> {
        self.outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(output_name))
            .map(|o| o.id)
            .ok_or_else(|| {
                let known: Vec<&str> = self
                    .outputs
                    .iter()
                    .filter_map(|o| o.name.as_deref())
                    .collect();
                anyhow::anyhow!("Wayland wl_output `{output_name}` not found (known: {known:?})")
            })
    }

    pub fn commit_surface_buffer_no_wait(
        &mut self,
        surface_id: u32,
        buffer_id: u32,
        damage: &[RectU],
    ) -> anyhow::Result<u32> {
        let feedback_id = self.socket.alloc_id();
        self.feedbacks.insert(feedback_id, None);

        self.socket
            .send(proto::wl_surface::attach(surface_id, buffer_id, 0, 0));
        for r in damage {
            self.socket.send(proto::wl_surface::damage_buffer(
                surface_id,
                r.x as i32,
                r.y as i32,
                r.width as i32,
                r.height as i32,
            ));
        }
        self.socket.send(proto::wp_presentation::feedback(
            self.presentation_id,
            surface_id,
            feedback_id,
        ));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;
        Ok(feedback_id)
    }

    pub fn poll_feedback(&mut self, feedback_id: u32) -> anyhow::Result<Option<PresentResult>> {
        self.drain_nonblocking()?;
        if matches!(self.feedbacks.get(&feedback_id), Some(Some(_))) {
            return Ok(self.feedbacks.remove(&feedback_id).flatten());
        }
        Ok(None)
    }

    pub fn wait_feedback(
        &mut self,
        feedback_id: u32,
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        let wait_res =
            self.pump_until(timeout, |c| matches!(c.feedbacks.get(&feedback_id), Some(Some(_))));
        let result = self.feedbacks.remove(&feedback_id).flatten();
        wait_res.context("timed out waiting for wp_presentation feedback")?;
        result.ok_or_else(|| anyhow::anyhow!("missing wp_presentation result"))
    }

    pub fn commit_buffer_id_and_wait_presented(
        &mut self,
        surface_id: u32,
        buffer_id: u32,
        damage: &[RectU],
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        let feedback_id = self.commit_surface_buffer_no_wait(surface_id, buffer_id, damage)?;
        self.wait_feedback(feedback_id, timeout)
    }

    pub fn commit_and_wait_presented(
        &mut self,
        win: &TestWindow,
        buf_idx: usize,
        damage: &[RectU],
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        let buf_id = win
            .buffers
            .get(buf_idx)
            .ok_or_else(|| anyhow::anyhow!("invalid buffer index {buf_idx}"))?
            .buffer_id;
        self.commit_buffer_id_and_wait_presented(win.surface_id, buf_id, damage, timeout)
    }

    pub fn commit_without_wait(
        &mut self,
        win: &TestWindow,
        buf_idx: usize,
        damage: &[RectU],
    ) -> anyhow::Result<()> {
        let buf = win
            .buffers
            .get(buf_idx)
            .ok_or_else(|| anyhow::anyhow!("invalid buffer index {buf_idx}"))?;

        self.socket
            .send(proto::wl_surface::attach(win.surface_id, buf.buffer_id, 0, 0));
        for r in damage {
            self.socket.send(proto::wl_surface::damage_buffer(
                win.surface_id,
                r.x as i32,
                r.y as i32,
                r.width as i32,
                r.height as i32,
            ));
        }
        self.socket.send(proto::wl_surface::commit(win.surface_id));
        self.socket.flush()?;
        self.drain_nonblocking()?;
        Ok(())
    }

    pub fn set_fullscreen_and_reallocate(
        &mut self,
        win: &mut TestWindow,
        fullscreen: bool,
        timeout: Duration,
    ) -> anyhow::Result<(u32, u32)> {
        self.drain_nonblocking()?;
        if let Some(state) = self.xdg_surfaces.get_mut(&win.xdg_surface_id) {
            state.configured_serial = None;
            state.pending_size = None;
        }

        if fullscreen {
            self.socket
                .send(proto::xdg_toplevel::set_fullscreen(win.toplevel_id, 0));
        } else {
            self.socket
                .send(proto::xdg_toplevel::unset_fullscreen(win.toplevel_id));
        }
        self.socket.flush()?;

        self.pump_until(timeout, |c| {
            c.xdg_surfaces
                .get(&win.xdg_surface_id)
                .is_some_and(|s| s.configured_serial.is_some())
        })
        .context("timed out waiting for xdg_surface.configure after fullscreen change")?;

        let new_size = self
            .xdg_surfaces
            .get(&win.xdg_surface_id)
            .and_then(|s| s.pending_size)
            .and_then(|(w, h)| if w > 0 && h > 0 { Some((w as u32, h as u32)) } else { None });

        if let Some((nw, nh)) = new_size {
            win.configured_size = Some((nw, nh));
            if win.buffers[0].width != nw || win.buffers[0].height != nh {
                self.resize_window_buffers(win, nw, nh)?;
            }
            Ok((nw, nh))
        } else {
            Ok((win.buffers[0].width, win.buffers[0].height))
        }
    }

    pub fn set_buffer_transform(&mut self, win: &TestWindow, transform: i32) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_surface::set_buffer_transform(win.surface_id, transform));
        self.socket.flush()?;
        Ok(())
    }

    pub fn set_viewport(
        &mut self,
        win: &mut TestWindow,
        src: Option<(f64, f64, f64, f64)>,
        dst: Option<(i32, i32)>,
    ) -> anyhow::Result<()> {
        let viewport_id = match win.viewport_id {
            Some(id) => id,
            None => {
                let id = self.socket.alloc_id();
                self.socket.send(proto::wp_viewporter::get_viewport(
                    self.viewporter_id,
                    id,
                    win.surface_id,
                ));
                win.viewport_id = Some(id);
                id
            }
        };

        match src {
            Some((x, y, w, h)) => {
                self.socket
                    .send(proto::wp_viewport::set_source_f64(viewport_id, x, y, w, h));
            }
            None => {
                self.socket.send(proto::wp_viewport::set_source_raw(
                    viewport_id,
                    -256,
                    -256,
                    -256,
                    -256,
                ));
            }
        }

        match dst {
            Some((w, h)) => {
                self.socket
                    .send(proto::wp_viewport::set_destination(viewport_id, w, h));
            }
            None => {
                self.socket
                    .send(proto::wp_viewport::set_destination(viewport_id, -1, -1));
            }
        }

        self.socket.flush()?;
        Ok(())
    }

    pub fn destroy_window(&mut self, win: TestWindow) -> anyhow::Result<()> {
        let TestWindow {
            surface_id,
            xdg_surface_id,
            toplevel_id,
            viewport_id,
            buffers: [b0, b1],
            ..
        } = win;

        if let Some(vp_id) = viewport_id {
            self.socket.send(proto::wp_viewport::destroy(vp_id));
        }
        self.socket.send(proto::xdg_toplevel::destroy(toplevel_id));
        self.socket
            .send(proto::xdg_surface::destroy(xdg_surface_id));
        self.socket.send(proto::wl_surface::destroy(surface_id));
        self.unregister_buffer(b0.buffer_id);
        self.unregister_buffer(b1.buffer_id);
        b0.destroy(&mut self.socket);
        b1.destroy(&mut self.socket);

        self.toplevel_to_xdg.remove(&toplevel_id);
        self.xdg_surfaces.remove(&xdg_surface_id);
        self.socket.flush()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_layer_surface(
        &mut self,
        output_name: Option<&str>,
        layer: u32,
        anchor: u32,
        width: u32,
        height: u32,
        margin: (i32, i32, i32, i32),
        exclusive_zone: i32,
        namespace: &str,
        timeout: Duration,
    ) -> anyhow::Result<TestLayerSurface> {
        let layer_shell_id = self
            .layer_shell_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks zwlr_layer_shell_v1"))?;
        let output_id = match output_name {
            Some(name) => self.resolve_output_id(name)?,
            None => 0,
        };

        let surface_id = self.socket.alloc_id();
        let layer_surface_id = self.socket.alloc_id();
        self.layer_surfaces
            .insert(layer_surface_id, LayerSurfaceState::default());

        self.socket
            .send(proto::wl_compositor::create_surface(self.compositor_id, surface_id));
        self.socket
            .send(proto::zwlr_layer_shell_v1::get_layer_surface(
                layer_shell_id,
                layer_surface_id,
                surface_id,
                output_id,
                layer,
                namespace,
            ));
        self.socket
            .send(proto::zwlr_layer_surface_v1::set_size(layer_surface_id, width, height));
        self.socket
            .send(proto::zwlr_layer_surface_v1::set_anchor(layer_surface_id, anchor));
        self.socket.send(proto::zwlr_layer_surface_v1::set_margin(
            layer_surface_id,
            margin.0,
            margin.1,
            margin.2,
            margin.3,
        ));
        self.socket
            .send(proto::zwlr_layer_surface_v1::set_exclusive_zone(
                layer_surface_id,
                exclusive_zone,
            ));
        self.socket
            .send(proto::zwlr_layer_surface_v1::set_keyboard_interactivity(layer_surface_id, 0));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        let wait_res = self.pump_until(timeout, |c| {
            c.layer_surfaces
                .get(&layer_surface_id)
                .is_some_and(|s| s.configured_serial.is_some() || s.closed)
        });
        if let Err(err) = wait_res {
            self.layer_surfaces.remove(&layer_surface_id);
            self.socket
                .send(proto::zwlr_layer_surface_v1::destroy(layer_surface_id));
            self.socket.send(proto::wl_surface::destroy(surface_id));
            let _ = self.socket.flush();
            return Err(err).context("timed out waiting for zwlr_layer_surface_v1.configure");
        }

        let state = self.layer_surfaces.get(&layer_surface_id).unwrap();
        if state.closed && state.configured_serial.is_none() {
            self.layer_surfaces.remove(&layer_surface_id);
            self.socket
                .send(proto::zwlr_layer_surface_v1::destroy(layer_surface_id));
            self.socket.send(proto::wl_surface::destroy(surface_id));
            let _ = self.socket.flush();
            bail!("zwlr_layer_surface_v1 closed before initial configure");
        }
        let serial = state.configured_serial.unwrap();
        let (cfg_w, cfg_h) = state.configured_size.unwrap_or((0, 0));
        self.socket
            .send(proto::zwlr_layer_surface_v1::ack_configure(layer_surface_id, serial));

        let alloc_w = if cfg_w > 0 { cfg_w } else { width };
        let alloc_h = if cfg_h > 0 { cfg_h } else { height };
        let buf0 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;
        let buf1 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;
        self.register_buffer(buf0.buffer_id);
        self.register_buffer(buf1.buffer_id);
        self.socket.flush()?;

        Ok(TestLayerSurface {
            surface_id,
            layer_surface_id,
            width: alloc_w,
            height: alloc_h,
            buffers: [buf0, buf1],
        })
    }

    pub fn commit_layer_and_wait_presented(
        &mut self,
        layer: &TestLayerSurface,
        buf_idx: usize,
        damage: &[RectU],
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        let buf_id = layer
            .buffers
            .get(buf_idx)
            .ok_or_else(|| anyhow::anyhow!("invalid buffer index {buf_idx}"))?
            .buffer_id;
        self.commit_buffer_id_and_wait_presented(layer.surface_id, buf_id, damage, timeout)
    }

    pub fn destroy_layer_surface(&mut self, layer: TestLayerSurface) -> anyhow::Result<()> {
        let TestLayerSurface { surface_id, layer_surface_id, buffers: [b0, b1], .. } = layer;
        self.socket
            .send(proto::zwlr_layer_surface_v1::destroy(layer_surface_id));
        self.socket.send(proto::wl_surface::destroy(surface_id));
        self.unregister_buffer(b0.buffer_id);
        self.unregister_buffer(b1.buffer_id);
        b0.destroy(&mut self.socket);
        b1.destroy(&mut self.socket);

        self.layer_surfaces.remove(&layer_surface_id);
        self.socket.flush()?;
        Ok(())
    }

    pub fn set_surface_blur_region(&mut self, surface_id: u32, rect: RectU) -> anyhow::Result<u32> {
        let manager_id = self
            .background_effect_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks ext_background_effect_manager_v1"))?;
        let effect_surface_id = self.socket.alloc_id();
        let region_id = self.socket.alloc_id();

        self.socket
            .send(proto::ext_background_effect_manager_v1::get_background_effect(
                manager_id,
                effect_surface_id,
                surface_id,
            ));
        self.socket
            .send(proto::wl_compositor::create_region(self.compositor_id, region_id));
        self.socket.send(proto::wl_region::add(
            region_id,
            i32::try_from(rect.x).context("blur rect x exceeds i32")?,
            i32::try_from(rect.y).context("blur rect y exceeds i32")?,
            i32::try_from(rect.width).context("blur rect width exceeds i32")?,
            i32::try_from(rect.height).context("blur rect height exceeds i32")?,
        ));
        self.socket
            .send(proto::ext_background_effect_surface_v1::set_blur_region(
                effect_surface_id,
                region_id,
            ));
        self.socket.send(proto::wl_region::destroy(region_id));
        self.socket.flush()?;
        Ok(effect_surface_id)
    }

    pub fn create_single_pixel_buffer(
        &mut self,
        r: u32,
        g: u32,
        b: u32,
        a: u32,
    ) -> anyhow::Result<u32> {
        let manager_id = self
            .single_pixel_buffer_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_single_pixel_buffer_manager_v1"))?;
        let buffer_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_single_pixel_buffer_manager_v1::create_u32_rgba_buffer(
                manager_id, buffer_id, r, g, b, a,
            ));
        self.register_buffer(buffer_id);
        self.socket.flush()?;
        Ok(buffer_id)
    }

    pub fn destroy_buffer(&mut self, buffer_id: u32) -> anyhow::Result<()> {
        self.unregister_buffer(buffer_id);
        self.socket.send(proto::wl_buffer::destroy(buffer_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_viewport(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let viewport_id = self.socket.alloc_id();
        self.socket.send(proto::wp_viewporter::get_viewport(
            self.viewporter_id,
            viewport_id,
            surface_id,
        ));
        self.socket.flush()?;
        Ok(viewport_id)
    }

    pub fn set_viewport_destination(
        &mut self,
        viewport_id: u32,
        width: i32,
        height: i32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_viewport::set_destination(viewport_id, width, height));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_alpha_modifier_surface(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .alpha_modifier_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_alpha_modifier_v1"))?;
        let alpha_surface_id = self.socket.alloc_id();
        self.socket.send(proto::wp_alpha_modifier_v1::get_surface(
            manager_id,
            alpha_surface_id,
            surface_id,
        ));
        self.socket.flush()?;
        Ok(alpha_surface_id)
    }

    pub fn set_alpha_multiplier(
        &mut self,
        alpha_surface_id: u32,
        factor: u32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_alpha_modifier_surface_v1::set_multiplier(alpha_surface_id, factor));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_color_representation_surface(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self.color_representation_manager_id.ok_or_else(|| {
            anyhow::anyhow!("compositor lacks wp_color_representation_manager_v1")
        })?;
        let cr_surface_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_color_representation_manager_v1::get_surface(
                manager_id,
                cr_surface_id,
                surface_id,
            ));
        self.socket.flush()?;
        Ok(cr_surface_id)
    }

    pub fn set_alpha_mode(&mut self, cr_surface_id: u32, alpha_mode: u32) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_color_representation_surface_v1::set_alpha_mode(
                cr_surface_id,
                alpha_mode,
            ));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_parametric_image_description(
        &mut self,
        primaries: u32,
        tf: u32,
        timeout: Duration,
    ) -> anyhow::Result<u32> {
        let manager_id = self
            .color_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_color_manager_v1"))?;
        let creator_id = self.socket.alloc_id();
        let img_desc_id = self.socket.alloc_id();
        self.image_descriptions
            .insert(img_desc_id, ImageDescriptionState::Pending);

        self.socket
            .send(proto::wp_color_manager_v1::create_parametric_creator(manager_id, creator_id));
        self.socket
            .send(proto::wp_image_description_creator_params_v1::set_primaries_named(
                creator_id, primaries,
            ));
        self.socket
            .send(proto::wp_image_description_creator_params_v1::set_tf_named(creator_id, tf));
        self.socket
            .send(proto::wp_image_description_creator_params_v1::create(creator_id, img_desc_id));
        self.socket.flush()?;

        let wait_res = self.pump_until(timeout, |c| {
            !matches!(
                c.image_descriptions.get(&img_desc_id),
                Some(ImageDescriptionState::Pending) | None
            )
        });
        let state = self.image_descriptions.remove(&img_desc_id);
        if let Err(err) = wait_res {
            let _ = self.destroy_object(img_desc_id, proto::wp_image_description_v1::req::DESTROY);
            return Err(err).context("timed out waiting for wp_image_description_v1.ready");
        }
        match state {
            Some(ImageDescriptionState::Ready(_identity)) => Ok(img_desc_id),
            Some(ImageDescriptionState::Failed { cause, msg }) => {
                let _ =
                    self.destroy_object(img_desc_id, proto::wp_image_description_v1::req::DESTROY);
                bail!("wp_image_description_v1 failed (cause {cause}): {msg}")
            }
            _ => bail!("missing wp_image_description_v1 state"),
        }
    }

    pub fn create_color_management_surface(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .color_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_color_manager_v1"))?;
        let cm_surface_id = self.socket.alloc_id();
        self.socket.send(proto::wp_color_manager_v1::get_surface(
            manager_id,
            cm_surface_id,
            surface_id,
        ));
        self.socket.flush()?;
        Ok(cm_surface_id)
    }

    pub fn set_surface_image_description(
        &mut self,
        cm_surface_id: u32,
        img_desc_id: u32,
        intent: u32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_color_management_surface_v1::set_image_description(
                cm_surface_id,
                img_desc_id,
                intent,
            ));
        self.socket.flush()?;
        Ok(())
    }

    pub fn destroy_object(&mut self, id: u32, destroy_opcode: u16) -> anyhow::Result<()> {
        self.socket
            .send(MsgBuilder::new().finish(id, destroy_opcode));
        self.socket.flush()?;
        Ok(())
    }

    fn commit_and_maybe_wait_presented(
        &mut self,
        surface_id: u32,
        wait_presented: bool,
    ) -> anyhow::Result<Option<PresentResult>> {
        if !wait_presented {
            self.socket.send(proto::wl_surface::commit(surface_id));
            self.socket.flush()?;
            return Ok(None);
        }

        let feedback_id = self.socket.alloc_id();
        self.feedbacks.insert(feedback_id, None);
        self.socket.send(proto::wp_presentation::feedback(
            self.presentation_id,
            surface_id,
            feedback_id,
        ));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        let wait_res = self.pump_until(DEFAULT_SYNC_TIMEOUT, |c| {
            matches!(c.feedbacks.get(&feedback_id), Some(Some(_)))
        });
        let result = self.feedbacks.remove(&feedback_id).flatten();
        wait_res.context("timed out waiting for wp_presentation feedback")?;
        result
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("missing wp_presentation result"))
    }

    pub fn create_subsurface(
        &mut self,
        parent_surface_id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        initial_rgba: [u8; 4],
    ) -> anyhow::Result<SubsurfaceHandle> {
        let subcompositor_id = self
            .subcompositor_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wl_subcompositor"))?;
        let surface_id = self.socket.alloc_id();
        let subsurface_id = self.socket.alloc_id();

        self.socket
            .send(proto::wl_compositor::create_surface(self.compositor_id, surface_id));
        self.socket.send(proto::wl_subcompositor::get_subsurface(
            subcompositor_id,
            subsurface_id,
            surface_id,
            parent_surface_id,
        ));
        self.socket
            .send(proto::wl_subsurface::set_position(subsurface_id, x, y));

        let mut buffer =
            ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, width, height)?;
        self.register_buffer(buffer.buffer_id);
        buffer.fill_rgba(initial_rgba)?;

        self.socket
            .send(proto::wl_surface::attach(surface_id, buffer.buffer_id, 0, 0));
        self.socket.send(proto::wl_surface::damage_buffer(
            surface_id,
            0,
            0,
            width as i32,
            height as i32,
        ));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        Ok(SubsurfaceHandle { surface_id, subsurface_id, buffer, width, height })
    }

    pub fn subsurface_set_position(
        &mut self,
        sub: &SubsurfaceHandle,
        x: i32,
        y: i32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_subsurface::set_position(sub.subsurface_id, x, y));
        self.socket.flush()?;
        Ok(())
    }

    pub fn subsurface_place_above(
        &mut self,
        sub: &SubsurfaceHandle,
        sibling_surface_id: u32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_subsurface::place_above(sub.subsurface_id, sibling_surface_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn subsurface_place_below(
        &mut self,
        sub: &SubsurfaceHandle,
        sibling_surface_id: u32,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_subsurface::place_below(sub.subsurface_id, sibling_surface_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn subsurface_set_sync(&mut self, sub: &SubsurfaceHandle) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_subsurface::set_sync(sub.subsurface_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn subsurface_set_desync(&mut self, sub: &SubsurfaceHandle) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_subsurface::set_desync(sub.subsurface_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn commit_subsurface(
        &mut self,
        sub: &mut SubsurfaceHandle,
        rgba: [u8; 4],
        wait_presented: bool,
    ) -> anyhow::Result<Option<PresentResult>> {
        sub.buffer.fill_rgba(rgba)?;
        self.socket
            .send(proto::wl_surface::attach(sub.surface_id, sub.buffer.buffer_id, 0, 0));
        self.socket.send(proto::wl_surface::damage_buffer(
            sub.surface_id,
            0,
            0,
            sub.width as i32,
            sub.height as i32,
        ));
        self.commit_and_maybe_wait_presented(sub.surface_id, wait_presented)
    }

    pub fn commit_surface_no_buffer(
        &mut self,
        surface_id: u32,
        wait_presented: bool,
    ) -> anyhow::Result<Option<PresentResult>> {
        self.commit_and_maybe_wait_presented(surface_id, wait_presented)
    }

    pub fn destroy_subsurface(&mut self, sub: SubsurfaceHandle) -> anyhow::Result<()> {
        let SubsurfaceHandle { surface_id, subsurface_id, buffer, .. } = sub;
        self.socket
            .send(proto::wl_subsurface::destroy(subsurface_id));
        self.socket.send(proto::wl_surface::destroy(surface_id));
        self.unregister_buffer(buffer.buffer_id);
        buffer.destroy(&mut self.socket);
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_popup(
        &mut self,
        parent_xdg_surface_id: u32,
        anchor_rect: (i32, i32, i32, i32),
        size: (i32, i32),
        offset: (i32, i32),
        initial_rgba: [u8; 4],
    ) -> anyhow::Result<PopupHandle> {
        let positioner_id = self.socket.alloc_id();
        self.socket
            .send(proto::xdg_wm_base::create_positioner(self.xdg_wm_base_id, positioner_id));
        self.socket
            .send(proto::xdg_positioner::set_size(positioner_id, size.0, size.1));
        self.socket.send(proto::xdg_positioner::set_anchor_rect(
            positioner_id,
            anchor_rect.0,
            anchor_rect.1,
            anchor_rect.2,
            anchor_rect.3,
        ));
        self.socket.send(proto::xdg_positioner::set_anchor(
            positioner_id,
            proto::xdg_positioner::ANCHOR_TOP_LEFT,
        ));
        self.socket.send(proto::xdg_positioner::set_gravity(
            positioner_id,
            proto::xdg_positioner::GRAVITY_BOTTOM_RIGHT,
        ));
        self.socket
            .send(proto::xdg_positioner::set_offset(positioner_id, offset.0, offset.1));

        let surface_id = self.socket.alloc_id();
        let xdg_surface_id = self.socket.alloc_id();
        let popup_id = self.socket.alloc_id();

        self.socket
            .send(proto::wl_compositor::create_surface(self.compositor_id, surface_id));
        self.socket.send(proto::xdg_wm_base::get_xdg_surface(
            self.xdg_wm_base_id,
            xdg_surface_id,
            surface_id,
        ));
        self.socket.send(proto::xdg_surface::get_popup(
            xdg_surface_id,
            popup_id,
            parent_xdg_surface_id,
            positioner_id,
        ));
        self.socket
            .send(proto::xdg_positioner::destroy(positioner_id));

        self.xdg_surfaces
            .insert(xdg_surface_id, XdgSurfaceState::default());
        self.popups.insert(popup_id, PopupState::default());

        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        self.pump_until(DEFAULT_SYNC_TIMEOUT, |c| {
            c.xdg_surfaces
                .get(&xdg_surface_id)
                .is_some_and(|s| s.configured_serial.is_some())
        })
        .context("timed out waiting for popup xdg_surface.configure")?;

        let (px, py, pw, ph) = self
            .popups
            .get(&popup_id)
            .and_then(|p| p.configured_rect)
            .unwrap_or((offset.0, offset.1, size.0, size.1));
        let w = pw.max(1) as u32;
        let h = ph.max(1) as u32;

        let mut buffer = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, w, h)?;
        self.register_buffer(buffer.buffer_id);
        buffer.fill_rgba(initial_rgba)?;

        self.commit_buffer_id_and_wait_presented(
            surface_id,
            buffer.buffer_id,
            &[RectU { x: 0, y: 0, width: w, height: h }],
            DEFAULT_SYNC_TIMEOUT,
        )?;

        Ok(PopupHandle {
            surface_id,
            xdg_surface_id,
            popup_id,
            buffer,
            x: px,
            y: py,
            width: w,
            height: h,
        })
    }

    pub fn popup_is_done(&self, popup: &PopupHandle) -> bool {
        self.popups
            .get(&popup.popup_id)
            .is_some_and(|p| p.popup_done)
    }

    pub fn wait_popup_done(
        &mut self,
        popup: &PopupHandle,
        timeout: Duration,
    ) -> anyhow::Result<bool> {
        if self.popup_is_done(popup) {
            return Ok(true);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            match self.socket.recv_msg_timeout(remaining) {
                Ok(msgs) => {
                    for msg in msgs {
                        self.dispatch_message(msg)?;
                    }
                    if self.popup_is_done(popup) {
                        return Ok(true);
                    }
                }
                Err(super::wire::WireError::Io(ref e))
                    if e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn destroy_popup(&mut self, popup: PopupHandle) -> anyhow::Result<()> {
        let PopupHandle { surface_id, xdg_surface_id, popup_id, buffer, .. } = popup;
        self.socket.send(proto::xdg_popup::destroy(popup_id));
        self.socket
            .send(proto::xdg_surface::destroy(xdg_surface_id));
        self.socket.send(proto::wl_surface::destroy(surface_id));
        self.unregister_buffer(buffer.buffer_id);
        buffer.destroy(&mut self.socket);
        self.popups.remove(&popup_id);
        self.xdg_surfaces.remove(&xdg_surface_id);
        self.socket.flush()?;
        Ok(())
    }

    pub fn unmap_window(&mut self, win: &TestWindow) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_surface::attach(win.surface_id, 0, 0, 0));
        self.socket.send(proto::wl_surface::commit(win.surface_id));
        self.socket.flush()?;
        self.roundtrip(DEFAULT_SYNC_TIMEOUT)?;
        Ok(())
    }

    pub fn create_fractional_scale(
        &mut self,
        surface_id: u32,
    ) -> anyhow::Result<FractionalScaleHandle> {
        let manager_id = self
            .fractional_scale_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_fractional_scale_manager_v1"))?;
        let id = self.socket.alloc_id();
        self.fractional_scales.insert(id, None);
        self.socket
            .send(proto::wp_fractional_scale_manager_v1::get_fractional_scale(
                manager_id, id, surface_id,
            ));
        self.roundtrip(DEFAULT_SYNC_TIMEOUT)?;
        Ok(FractionalScaleHandle { id, surface_id })
    }

    pub fn fractional_scale_v120(&self, handle: &FractionalScaleHandle) -> Option<u32> {
        self.fractional_scales.get(&handle.id).copied().flatten()
    }

    pub fn wait_fractional_scale(
        &mut self,
        handle: &FractionalScaleHandle,
        timeout: Duration,
    ) -> anyhow::Result<u32> {
        self.pump_until(timeout, |c| {
            c.fractional_scales
                .get(&handle.id)
                .copied()
                .flatten()
                .is_some()
        })
        .context("timed out waiting for wp_fractional_scale_v1.preferred_scale")?;
        self.fractional_scale_v120(handle)
            .ok_or_else(|| anyhow::anyhow!("missing wp_fractional_scale_v1 preferred_scale"))
    }

    pub fn destroy_fractional_scale(
        &mut self,
        handle: FractionalScaleHandle,
    ) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_fractional_scale_v1::destroy(handle.id));
        self.fractional_scales.remove(&handle.id);
        self.socket.flush()?;
        Ok(())
    }

    pub fn clear_buffer_released(&mut self, buffer_id: u32) {
        self.released_buffers.remove(&buffer_id);
    }

    pub fn buffer_is_released(&self, buffer_id: u32) -> bool {
        self.released_buffers.contains(&buffer_id)
    }

    pub fn wait_buffer_released(
        &mut self,
        buffer_id: u32,
        timeout: Duration,
    ) -> anyhow::Result<bool> {
        if self.buffer_is_released(buffer_id) {
            return Ok(true);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            match self.socket.recv_msg_timeout(remaining) {
                Ok(msgs) => {
                    for msg in msgs {
                        self.dispatch_message(msg)?;
                    }
                    if self.buffer_is_released(buffer_id) {
                        return Ok(true);
                    }
                }
                Err(super::wire::WireError::Io(ref e))
                    if e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn create_tearing_control(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .tearing_control_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_tearing_control_manager_v1"))?;
        let ctrl_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_tearing_control_manager_v1::get_tearing_control(
                manager_id, ctrl_id, surface_id,
            ));
        self.socket.flush()?;
        Ok(ctrl_id)
    }

    pub fn set_tearing_hint(&mut self, ctrl_id: u32, hint: u32) -> anyhow::Result<()> {
        self.socket
            .send(proto::wp_tearing_control_v1::set_presentation_hint(ctrl_id, hint));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_fifo(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .fifo_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_fifo_manager_v1"))?;
        let fifo_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_fifo_manager_v1::get_fifo(manager_id, fifo_id, surface_id));
        self.socket.flush()?;
        Ok(fifo_id)
    }

    pub fn fifo_set_barrier(&mut self, fifo_id: u32) -> anyhow::Result<()> {
        self.socket.send(proto::wp_fifo_v1::set_barrier(fifo_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn fifo_wait_barrier(&mut self, fifo_id: u32) -> anyhow::Result<()> {
        self.socket.send(proto::wp_fifo_v1::wait_barrier(fifo_id));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_commit_timer(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .commit_timing_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_commit_timing_manager_v1"))?;
        let timer_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_commit_timing_manager_v1::get_timer(manager_id, timer_id, surface_id));
        self.socket.flush()?;
        Ok(timer_id)
    }

    pub fn commit_timer_set_timestamp(
        &mut self,
        timer_id: u32,
        tv_sec: u64,
        tv_nsec: u32,
    ) -> anyhow::Result<()> {
        let tv_sec_hi = (tv_sec >> 32) as u32;
        let tv_sec_lo = tv_sec as u32;
        self.socket.send(proto::wp_commit_timer_v1::set_timestamp(
            timer_id, tv_sec_hi, tv_sec_lo, tv_nsec,
        ));
        self.socket.flush()?;
        Ok(())
    }

    pub fn create_syncobj_surface(&mut self, surface_id: u32) -> anyhow::Result<u32> {
        let manager_id = self
            .syncobj_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_linux_drm_syncobj_manager_v1"))?;
        let sync_surf_id = self.socket.alloc_id();
        self.socket
            .send(proto::wp_linux_drm_syncobj_manager_v1::get_surface(
                manager_id,
                sync_surf_id,
                surface_id,
            ));
        self.socket.flush()?;
        Ok(sync_surf_id)
    }

    pub fn import_syncobj_timeline(&mut self, fd: &impl AsFd) -> anyhow::Result<u32> {
        let manager_id = self
            .syncobj_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks wp_linux_drm_syncobj_manager_v1"))?;
        let timeline_id = self.socket.alloc_id();
        let msg =
            proto::wp_linux_drm_syncobj_manager_v1::import_timeline(manager_id, timeline_id, fd)?;
        self.socket.send(msg);
        self.socket.flush()?;
        Ok(timeline_id)
    }

    pub fn syncobj_set_acquire_point(
        &mut self,
        sync_surf_id: u32,
        timeline_id: u32,
        point: u64,
    ) -> anyhow::Result<()> {
        let point_hi = (point >> 32) as u32;
        let point_lo = point as u32;
        self.socket
            .send(proto::wp_linux_drm_syncobj_surface_v1::set_acquire_point(
                sync_surf_id,
                timeline_id,
                point_hi,
                point_lo,
            ));
        self.socket.flush()?;
        Ok(())
    }

    pub fn syncobj_set_release_point(
        &mut self,
        sync_surf_id: u32,
        timeline_id: u32,
        point: u64,
    ) -> anyhow::Result<()> {
        let point_hi = (point >> 32) as u32;
        let point_lo = point as u32;
        self.socket
            .send(proto::wp_linux_drm_syncobj_surface_v1::set_release_point(
                sync_surf_id,
                timeline_id,
                point_hi,
                point_lo,
            ));
        self.socket.flush()?;
        Ok(())
    }

    pub fn capture_output(
        &mut self,
        output_name: &str,
        timeout: Duration,
    ) -> anyhow::Result<CapturedFrame> {
        let output_id = self.resolve_output_id(output_name)?;

        let frame_id = self.socket.alloc_id();
        self.screencopy_frames
            .insert(frame_id, ScreencopyFrameState::default());
        self.socket
            .send(proto::zwlr_screencopy_manager_v1::capture_output(
                self.screencopy_manager_id,
                frame_id,
                0, // overlay_cursor = 0
                output_id,
            ));
        self.socket.flush()?;

        let deadline = Instant::now() + timeout;
        let screencopy_v3 = self.screencopy_version >= 3;

        let wait_buf = self.pump_until(deadline.saturating_duration_since(Instant::now()), |c| {
            c.screencopy_frames.get(&frame_id).is_some_and(|f| {
                f.failed || if screencopy_v3 { f.buffer_done } else { !f.candidates.is_empty() }
            })
        });
        if let Err(err) = wait_buf {
            self.screencopy_frames.remove(&frame_id);
            self.socket
                .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
            let _ = self.socket.flush();
            return Err(err).context("timed out waiting for screencopy buffer negotiation");
        }

        let candidate = {
            let state = self.screencopy_frames.get(&frame_id).unwrap();
            if state.failed {
                self.screencopy_frames.remove(&frame_id);
                self.socket
                    .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
                let _ = self.socket.flush();
                bail!("screencopy frame failed before copy");
            }
            state
                .candidates
                .iter()
                .copied()
                .find(|c| is_supported_capture_shm_format(c.format))
        };

        let Some(info) = candidate else {
            self.screencopy_frames.remove(&frame_id);
            self.socket
                .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
            let _ = self.socket.flush();
            bail!("compositor offered no supported SHM format for screencopy");
        };

        let shm_buf = ShmPoolBuffer::create(
            &mut self.socket,
            self.shm_id,
            info.width,
            info.height,
            info.stride,
            info.format,
        )?;
        self.socket
            .send(proto::zwlr_screencopy_frame_v1::copy(frame_id, shm_buf.buffer_id));
        self.socket.flush()?;

        let wait_copy = self.pump_until(deadline.saturating_duration_since(Instant::now()), |c| {
            c.screencopy_frames
                .get(&frame_id)
                .is_some_and(|f| f.ready || f.failed)
        });

        let frame_state = self.screencopy_frames.remove(&frame_id).unwrap_or_default();
        self.socket
            .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));

        if let Err(err) = wait_copy {
            shm_buf.destroy(&mut self.socket);
            let _ = self.socket.flush();
            return Err(err).context("timed out waiting for screencopy ready");
        }
        if frame_state.failed {
            shm_buf.destroy(&mut self.socket);
            let _ = self.socket.flush();
            bail!("screencopy copy failed");
        }

        let captured = shm_to_rgba(
            shm_buf.as_bytes(),
            info.format,
            info.width,
            info.height,
            info.stride,
            frame_state.y_invert,
        );
        shm_buf.destroy(&mut self.socket);
        self.socket.flush()?;
        captured
    }

    fn drain_nonblocking(&mut self) -> anyhow::Result<()> {
        for msg in self.socket.read_messages()? {
            self.dispatch_message(msg)?;
        }
        Ok(())
    }

    fn pump_until<F>(&mut self, timeout: Duration, mut done: F) -> anyhow::Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        if done(self) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for Wayland condition");
            }
            for msg in self.socket.recv_msg_timeout(remaining)? {
                self.dispatch_message(msg)?;
            }
            if done(self) {
                return Ok(());
            }
        }
    }

    fn dispatch_message(&mut self, msg: RawMessage) -> anyhow::Result<()> {
        if msg.object_id == WL_DISPLAY_ID {
            match msg.opcode {
                proto::wl_display::evt::ERROR => {
                    let mut r = MsgReader::new(&msg.payload);
                    let obj = r.u32()?;
                    let code = r.u32()?;
                    let message = r.str()?;
                    return Err(super::wire::WireError::ProtocolError {
                        object_id: obj,
                        code,
                        message: message.to_string(),
                    }
                    .into());
                }
                proto::wl_display::evt::DELETE_ID => {
                    let mut r = MsgReader::new(&msg.payload);
                    self.socket.recycle_id(r.u32()?);
                }
                _ => {}
            }
            return Ok(());
        }

        if msg.object_id == self.xdg_wm_base_id && msg.opcode == proto::xdg_wm_base::evt::PING {
            let mut r = MsgReader::new(&msg.payload);
            let serial = r.u32()?;
            self.socket
                .send(proto::xdg_wm_base::pong(self.xdg_wm_base_id, serial));
            self.socket.flush()?;
            return Ok(());
        }

        if let Some(cb) = self.callbacks.get_mut(&msg.object_id) {
            if msg.opcode == proto::wl_callback::evt::DONE {
                let mut r = MsgReader::new(&msg.payload);
                *cb = Some(r.u32()?);
            }
            return Ok(());
        }

        if self.tracked_buffers.contains(&msg.object_id) {
            if msg.opcode == proto::wl_buffer::evt::RELEASE {
                self.released_buffers.insert(msg.object_id);
            }
            return Ok(());
        }

        if let Some(output) = self.outputs.iter_mut().find(|o| o.id == msg.object_id) {
            match msg.opcode {
                proto::wl_output::evt::NAME => {
                    let mut r = MsgReader::new(&msg.payload);
                    output.name = Some(r.str()?.to_string());
                }
                proto::wl_output::evt::GEOMETRY
                | proto::wl_output::evt::MODE
                | proto::wl_output::evt::DONE
                | proto::wl_output::evt::SCALE
                | proto::wl_output::evt::DESCRIPTION => {}
                _ => {}
            }
            return Ok(());
        }

        if let Some(&xdg_surface_id) = self.toplevel_to_xdg.get(&msg.object_id) {
            if msg.opcode == proto::xdg_toplevel::evt::CONFIGURE {
                let mut r = MsgReader::new(&msg.payload);
                let width = r.i32()?;
                let height = r.i32()?;
                let _states = r.array()?;
                if let Some(state) = self.xdg_surfaces.get_mut(&xdg_surface_id) {
                    state.pending_size = Some((width, height));
                }
            }
            return Ok(());
        }

        if let Some(state) = self.xdg_surfaces.get_mut(&msg.object_id) {
            if msg.opcode == proto::xdg_surface::evt::CONFIGURE {
                let mut r = MsgReader::new(&msg.payload);
                let serial = r.u32()?;
                state.configured_serial = Some(serial);
                self.socket
                    .send(proto::xdg_surface::ack_configure(msg.object_id, serial));
                self.socket.flush()?;
            }
            return Ok(());
        }

        if let Some(popup) = self.popups.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::xdg_popup::evt::CONFIGURE => {
                    let mut r = MsgReader::new(&msg.payload);
                    let x = r.i32()?;
                    let y = r.i32()?;
                    let w = r.i32()?;
                    let h = r.i32()?;
                    popup.configured_rect = Some((x, y, w, h));
                }
                proto::xdg_popup::evt::POPUP_DONE => {
                    popup.popup_done = true;
                }
                proto::xdg_popup::evt::REPOSITIONED => {
                    let mut r = MsgReader::new(&msg.payload);
                    let _token = r.u32()?;
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(scale) = self.fractional_scales.get_mut(&msg.object_id) {
            if msg.opcode == proto::wp_fractional_scale_v1::evt::PREFERRED_SCALE {
                let mut r = MsgReader::new(&msg.payload);
                *scale = Some(r.u32()?);
            }
            return Ok(());
        }

        if let Some(state) = self.layer_surfaces.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::zwlr_layer_surface_v1::evt::CONFIGURE => {
                    let mut r = MsgReader::new(&msg.payload);
                    let serial = r.u32()?;
                    let width = r.u32()?;
                    let height = r.u32()?;
                    state.configured_serial = Some(serial);
                    state.configured_size = Some((width, height));
                }
                proto::zwlr_layer_surface_v1::evt::CLOSED => {
                    state.closed = true;
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(desc) = self.image_descriptions.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::wp_image_description_v1::evt::FAILED => {
                    let mut r = MsgReader::new(&msg.payload);
                    let cause = r.u32()?;
                    let message = r.str()?.to_string();
                    *desc = ImageDescriptionState::Failed { cause, msg: message };
                }
                proto::wp_image_description_v1::evt::READY => {
                    let mut r = MsgReader::new(&msg.payload);
                    let identity = r.u32()?;
                    *desc = ImageDescriptionState::Ready(identity);
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(failed) = self.dmabuf_params.get_mut(&msg.object_id) {
            if msg.opcode == proto::zwp_linux_buffer_params_v1::evt::FAILED {
                *failed = true;
            }
            return Ok(());
        }

        if let Some(fb) = self.feedbacks.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::wp_presentation_feedback::evt::SYNC_OUTPUT => {}
                proto::wp_presentation_feedback::evt::PRESENTED => {
                    let mut r = MsgReader::new(&msg.payload);
                    let tv_sec_hi = r.u32()?;
                    let tv_sec_lo = r.u32()?;
                    let tv_nsec = r.u32()?;
                    let refresh_ns = r.u32()?;
                    let seq_hi = r.u32()?;
                    let seq_lo = r.u32()?;
                    let flags = r.u32()?;
                    let tv_sec = ((tv_sec_hi as u64) << 32) | (tv_sec_lo as u64);
                    let tv_ns = tv_sec
                        .saturating_mul(1_000_000_000)
                        .saturating_add(tv_nsec as u64);
                    let seq = ((seq_hi as u64) << 32) | (seq_lo as u64);
                    *fb = Some(PresentResult::Presented { tv_ns, refresh_ns, seq, flags });
                }
                proto::wp_presentation_feedback::evt::DISCARDED => {
                    *fb = Some(PresentResult::Discarded);
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(frame) = self.screencopy_frames.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::zwlr_screencopy_frame_v1::evt::BUFFER => {
                    let mut r = MsgReader::new(&msg.payload);
                    let format = r.u32()?;
                    let width = r.u32()?;
                    let height = r.u32()?;
                    let stride = r.u32()?;
                    frame.candidates.push(ScreencopyBufferCandidate {
                        format,
                        width,
                        height,
                        stride,
                    });
                }
                proto::zwlr_screencopy_frame_v1::evt::FLAGS => {
                    let mut r = MsgReader::new(&msg.payload);
                    let flags = r.u32()?;
                    frame.y_invert = (flags & proto::zwlr_screencopy_frame_v1::FLAG_Y_INVERT) != 0;
                }
                proto::zwlr_screencopy_frame_v1::evt::READY => {
                    frame.ready = true;
                }
                proto::zwlr_screencopy_frame_v1::evt::FAILED => {
                    frame.failed = true;
                }
                proto::zwlr_screencopy_frame_v1::evt::DAMAGE
                | proto::zwlr_screencopy_frame_v1::evt::LINUX_DMABUF => {}
                proto::zwlr_screencopy_frame_v1::evt::BUFFER_DONE => {
                    frame.buffer_done = true;
                }
                _ => {}
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::wayland::shm::SHM_FORMAT_XRGB8888,
        std::{io::Write, os::unix::net::UnixStream, thread},
    };

    fn decode_header(msg: &crate::wayland::wire::EncodedMessage) -> (u32, u16, usize) {
        let object_id = u32::from_ne_bytes(msg.bytes[0..4].try_into().unwrap());
        let word1 = u32::from_ne_bytes(msg.bytes[4..8].try_into().unwrap());
        let len = (word1 >> 16) as usize;
        let opcode = (word1 & 0xFFFF) as u16;
        assert_eq!(msg.bytes.len(), len);
        (object_id, opcode, len)
    }

    #[test]
    fn client_handles_registry_window_presentation_viewport_fullscreen_and_screencopy() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();

        let server_handle = thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_sock);

            // 1. Expect get_registry(2) and sync(3)
            let msgs = server.recv_msg_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(msgs[0].object_id, WL_DISPLAY_ID);
            assert_eq!(msgs[0].opcode, proto::wl_display::req::GET_REGISTRY);
            let registry_id = MsgReader::new(&msgs[0].payload).u32().unwrap();
            assert_eq!(msgs[1].object_id, WL_DISPLAY_ID);
            assert_eq!(msgs[1].opcode, proto::wl_display::req::SYNC);
            let sync1_id = MsgReader::new(&msgs[1].payload).u32().unwrap();

            for (name, iface, ver) in [
                (1u32, proto::wl_compositor::INTERFACE, 4u32),
                (2, proto::wl_shm::INTERFACE, 1),
                (3, proto::xdg_wm_base::INTERFACE, 1),
                (4, proto::wp_presentation::INTERFACE, 1),
                (5, proto::wp_viewporter::INTERFACE, 1),
                (6, proto::zwlr_screencopy_manager_v1::INTERFACE, 3),
                (7, proto::wl_output::INTERFACE, 4),
            ] {
                let mut b = MsgBuilder::new();
                b.u32(name).str(iface).u32(ver);
                server.send(b.finish(registry_id, proto::wl_registry::evt::GLOBAL));
            }
            let mut done1 = MsgBuilder::new();
            done1.u32(0);
            server.send(done1.finish(sync1_id, proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 2. Expect 7 binds + sync2
            let mut bound = HashMap::new();
            let mut sync2_id = None;
            while sync2_id.is_none() {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == registry_id && m.opcode == proto::wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap().to_string();
                        let _ver = r.u32().unwrap();
                        let id = r.u32().unwrap();
                        bound.insert(iface, id);
                    } else if m.object_id == WL_DISPLAY_ID
                        && m.opcode == proto::wl_display::req::SYNC
                    {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let output_id = bound[proto::wl_output::INTERFACE];
            let mut name_evt = MsgBuilder::new();
            name_evt.str("DP-1");
            server.send(name_evt.finish(output_id, proto::wl_output::evt::NAME));
            server.send(MsgBuilder::new().finish(output_id, proto::wl_output::evt::DONE));
            let mut done2 = MsgBuilder::new();
            done2.u32(0);
            server.send(done2.finish(sync2_id.unwrap(), proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 3. Expect create_window requests: create_surface, get_xdg_surface, get_toplevel, set_title, commit
            let mut surface_id = 0;
            let mut xdg_surface_id = 0;
            let mut toplevel_id = 0;
            let mut got_commit = false;
            while !got_commit {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::wl_compositor::INTERFACE]
                        && m.opcode == proto::wl_compositor::req::CREATE_SURFACE
                    {
                        surface_id = MsgReader::new(&m.payload).u32().unwrap();
                    } else if m.object_id == bound[proto::xdg_wm_base::INTERFACE]
                        && m.opcode == proto::xdg_wm_base::req::GET_XDG_SURFACE
                    {
                        let mut r = MsgReader::new(&m.payload);
                        xdg_surface_id = r.u32().unwrap();
                        assert_eq!(r.u32().unwrap(), surface_id);
                    } else if m.object_id == xdg_surface_id
                        && m.opcode == proto::xdg_surface::req::GET_TOPLEVEL
                    {
                        toplevel_id = MsgReader::new(&m.payload).u32().unwrap();
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::COMMIT
                    {
                        got_commit = true;
                    }
                }
            }

            // Send xdg_toplevel.configure(0, 0, []) + xdg_surface.configure(11)
            let mut tl_cfg = MsgBuilder::new();
            tl_cfg.i32(0).i32(0).array(&[]);
            server.send(tl_cfg.finish(toplevel_id, proto::xdg_toplevel::evt::CONFIGURE));
            let mut xs_cfg = MsgBuilder::new();
            xs_cfg.u32(11);
            server.send(xs_cfg.finish(xdg_surface_id, proto::xdg_surface::evt::CONFIGURE));
            server.flush().unwrap();

            // 4. Expect ack_configure(11), 2 shm pools, transform, viewport, attach, damage, feedback, commit
            let mut feedback_id = 0;
            let mut viewport_id = 0;
            let mut got_ack = false;
            let mut got_transform = false;
            let mut got_src = false;
            let mut got_dst = false;
            let mut got_frame_commit = false;
            while !got_frame_commit {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == xdg_surface_id
                        && m.opcode == proto::xdg_surface::req::ACK_CONFIGURE
                    {
                        assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), 11);
                        got_ack = true;
                    } else if m.object_id == bound[proto::wl_shm::INTERFACE] {
                        let mut r = MsgReader::new(&m.payload);
                        let _pool_id = r.u32().unwrap();
                        let _fd = r.fd(server.inbound_fds_mut()).unwrap();
                    } else if m.object_id == bound[proto::wp_viewporter::INTERFACE]
                        && m.opcode == proto::wp_viewporter::req::GET_VIEWPORT
                    {
                        let mut r = MsgReader::new(&m.payload);
                        viewport_id = r.u32().unwrap();
                        assert_eq!(r.u32().unwrap(), surface_id);
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::SET_BUFFER_TRANSFORM
                    {
                        assert_eq!(MsgReader::new(&m.payload).i32().unwrap(), 1);
                        got_transform = true;
                    } else if m.object_id == viewport_id
                        && m.opcode == proto::wp_viewport::req::SET_SOURCE
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert!((r.fixed_f64().unwrap() - 10.0).abs() < 0.01);
                        got_src = true;
                    } else if m.object_id == viewport_id
                        && m.opcode == proto::wp_viewport::req::SET_DESTINATION
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert_eq!(r.i32().unwrap(), 80);
                        assert_eq!(r.i32().unwrap(), 80);
                        got_dst = true;
                    } else if m.object_id == bound[proto::wp_presentation::INTERFACE]
                        && m.opcode == proto::wp_presentation::req::FEEDBACK
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert_eq!(r.u32().unwrap(), surface_id);
                        feedback_id = r.u32().unwrap();
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::COMMIT
                    {
                        got_frame_commit = true;
                    }
                }
            }
            assert!(got_ack && got_transform && got_src && got_dst);

            // Send xdg_wm_base.ping(99), then wp_presentation_feedback.presented
            let mut ping = MsgBuilder::new();
            ping.u32(99);
            server.send(
                ping.finish(bound[proto::xdg_wm_base::INTERFACE], proto::xdg_wm_base::evt::PING),
            );
            let mut presented = MsgBuilder::new();
            presented
                .u32(0)
                .u32(10)
                .u32(500)
                .u32(16_666_666)
                .u32(0)
                .u32(42)
                .u32(0x1);
            server.send(
                presented.finish(feedback_id, proto::wp_presentation_feedback::evt::PRESENTED),
            );
            server.flush().unwrap();

            // 5. Expect pong(99) and capture_output
            let mut got_pong = false;
            let mut frame_id = 0;
            while frame_id == 0 || !got_pong {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::xdg_wm_base::INTERFACE]
                        && m.opcode == proto::xdg_wm_base::req::PONG
                    {
                        assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), 99);
                        got_pong = true;
                    } else if m.object_id == bound[proto::zwlr_screencopy_manager_v1::INTERFACE]
                        && m.opcode == proto::zwlr_screencopy_manager_v1::req::CAPTURE_OUTPUT
                    {
                        let mut r = MsgReader::new(&m.payload);
                        frame_id = r.u32().unwrap();
                        assert_eq!(r.i32().unwrap(), 0);
                        assert_eq!(r.u32().unwrap(), output_id);
                    }
                }
            }

            let mut buf_evt = MsgBuilder::new();
            buf_evt.u32(SHM_FORMAT_XRGB8888).u32(2).u32(1).u32(8);
            server.send(buf_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::BUFFER));
            server.send(
                MsgBuilder::new()
                    .finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::BUFFER_DONE),
            );
            server.flush().unwrap();

            // 6. Expect pool fd + copy(buf_id)
            let mut pool_fd = None;
            let mut got_copy = false;
            while !got_copy {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::wl_shm::INTERFACE] && m.opcode == 0 {
                        let mut r = MsgReader::new(&m.payload);
                        let _pool_id = r.u32().unwrap();
                        pool_fd = Some(r.fd(server.inbound_fds_mut()).unwrap());
                    } else if m.object_id == frame_id
                        && m.opcode == proto::zwlr_screencopy_frame_v1::req::COPY
                    {
                        got_copy = true;
                    }
                }
            }
            // Write two XRGB8888 pixels: (R=1,G=2,B=3), (R=4,G=5,B=6)
            let mut file = std::fs::File::from(pool_fd.unwrap());
            file.write_all(&[3, 2, 1, 0, 6, 5, 4, 0]).unwrap();
            file.flush().unwrap();

            let mut flags_evt = MsgBuilder::new();
            flags_evt.u32(0);
            server.send(flags_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::FLAGS));
            let mut ready_evt = MsgBuilder::new();
            ready_evt.u32(0).u32(1).u32(2);
            server.send(ready_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::READY));
            server.flush().unwrap();

            // 7. Expect screencopy frame destroy + window destroy sequence
            let mut destroyed = Vec::new();
            while destroyed.len() < 4 {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if (m.object_id == viewport_id && m.opcode == proto::wp_viewport::req::DESTROY)
                        || (m.object_id == toplevel_id
                            && m.opcode == proto::xdg_toplevel::req::DESTROY)
                        || (m.object_id == xdg_surface_id
                            && m.opcode == proto::xdg_surface::req::DESTROY)
                        || (m.object_id == surface_id
                            && m.opcode == proto::wl_surface::req::DESTROY)
                    {
                        destroyed.push(m.object_id);
                    }
                }
            }
            assert_eq!(destroyed, vec![viewport_id, toplevel_id, xdg_surface_id, surface_id]);
        });

        let mut client =
            WaylandTestClient::connect_with_socket(WaylandSocket::from_stream(client_sock))
                .unwrap();
        let mut win = client.create_window(200, 100, "test-win").unwrap();
        client.set_buffer_transform(&win, 1).unwrap();
        client
            .set_viewport(&mut win, Some((10.0, 10.0, 40.0, 40.0)), Some((80, 80)))
            .unwrap();
        let pres = client
            .commit_and_wait_presented(
                &win,
                0,
                &[RectU { x: 20, y: 76, width: 6, height: 4 }],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            pres,
            PresentResult::Presented {
                tv_ns: 10_000_000_500,
                refresh_ns: 16_666_666,
                seq: 42,
                flags: 0x1,
            }
        );

        let frame = client
            .capture_output("DP-1", Duration::from_secs(2))
            .unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        client.destroy_window(win).unwrap();
        server_handle.join().unwrap();
    }

    #[test]
    fn client_handles_layer_surface_blur_region_and_color_manager_ready() {
        use std::collections::VecDeque;

        let (client_sock, server_sock) = UnixStream::pair().unwrap();

        let server_handle = thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_sock);
            let mut queue: VecDeque<RawMessage> = VecDeque::new();
            let mut next_msg = |server: &mut WaylandSocket| -> RawMessage {
                while queue.is_empty() {
                    for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                        queue.push_back(m);
                    }
                }
                queue.pop_front().unwrap()
            };

            // 1. Registry + sync1
            let m0 = next_msg(&mut server);
            let m1 = next_msg(&mut server);
            let registry_id = MsgReader::new(&m0.payload).u32().unwrap();
            let sync1_id = MsgReader::new(&m1.payload).u32().unwrap();

            for (name, iface, ver) in [
                (1u32, proto::wl_compositor::INTERFACE, 4u32),
                (2, proto::wl_shm::INTERFACE, 1),
                (3, proto::xdg_wm_base::INTERFACE, 1),
                (4, proto::wp_presentation::INTERFACE, 1),
                (5, proto::wp_viewporter::INTERFACE, 1),
                (6, proto::zwlr_screencopy_manager_v1::INTERFACE, 3),
                (7, proto::wl_output::INTERFACE, 4),
                (8, proto::zwlr_layer_shell_v1::INTERFACE, 5),
                (9, proto::ext_background_effect_manager_v1::INTERFACE, 1),
                (10, proto::wp_single_pixel_buffer_manager_v1::INTERFACE, 1),
                (11, proto::wp_alpha_modifier_v1::INTERFACE, 1),
                (12, proto::wp_color_representation_manager_v1::INTERFACE, 1),
                (13, proto::wp_color_manager_v1::INTERFACE, 3),
            ] {
                let mut b = MsgBuilder::new();
                b.u32(name).str(iface).u32(ver);
                server.send(b.finish(registry_id, proto::wl_registry::evt::GLOBAL));
            }
            let mut done1 = MsgBuilder::new();
            done1.u32(0);
            server.send(done1.finish(sync1_id, proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 2. Expect binds; verify wp_color_manager_v1 is bound at v1 per D1.
            let mut bound = HashMap::new();
            let mut sync2_id = None;
            while sync2_id.is_none() {
                let m = next_msg(&mut server);
                if m.object_id == registry_id && m.opcode == proto::wl_registry::req::BIND {
                    let mut r = MsgReader::new(&m.payload);
                    let _name = r.u32().unwrap();
                    let iface = r.str().unwrap().to_string();
                    let ver = r.u32().unwrap();
                    let id = r.u32().unwrap();
                    if iface == proto::wp_color_manager_v1::INTERFACE {
                        assert_eq!(ver, 1, "wp_color_manager_v1 must bind at v1");
                    }
                    bound.insert(iface, id);
                } else if m.object_id == WL_DISPLAY_ID && m.opcode == proto::wl_display::req::SYNC {
                    sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                }
            }
            let output_id = bound[proto::wl_output::INTERFACE];
            let mut name_evt = MsgBuilder::new();
            name_evt.str("DP-1");
            server.send(name_evt.finish(output_id, proto::wl_output::evt::NAME));
            server.send(MsgBuilder::new().finish(output_id, proto::wl_output::evt::DONE));
            let mut done2 = MsgBuilder::new();
            done2.u32(0);
            server.send(done2.finish(sync2_id.unwrap(), proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 3. Expect create_layer_surface requests and initial commit
            let mut surface_id = 0;
            let mut layer_surface_id = 0;
            let mut got_commit = false;
            while !got_commit {
                let m = next_msg(&mut server);
                if m.object_id == bound[proto::wl_compositor::INTERFACE]
                    && m.opcode == proto::wl_compositor::req::CREATE_SURFACE
                {
                    surface_id = MsgReader::new(&m.payload).u32().unwrap();
                } else if m.object_id == bound[proto::zwlr_layer_shell_v1::INTERFACE]
                    && m.opcode == proto::zwlr_layer_shell_v1::req::GET_LAYER_SURFACE
                {
                    let mut r = MsgReader::new(&m.payload);
                    layer_surface_id = r.u32().unwrap();
                    assert_eq!(r.u32().unwrap(), surface_id);
                    assert_eq!(r.u32().unwrap(), output_id);
                    assert_eq!(r.u32().unwrap(), LAYER_OVERLAY);
                    assert_eq!(r.str().unwrap(), "e2e-layer");
                } else if m.object_id == surface_id && m.opcode == proto::wl_surface::req::COMMIT {
                    got_commit = true;
                }
            }

            // Send configure(serial=77, 800, 600) for a 0x0 requested size.
            let mut cfg = MsgBuilder::new();
            cfg.u32(77).u32(800).u32(600);
            server.send(cfg.finish(layer_surface_id, proto::zwlr_layer_surface_v1::evt::CONFIGURE));
            server.flush().unwrap();

            // 4. Expect ack_configure(77) and 2 SHM pool creations (800x600).
            let mut got_ack = false;
            let mut shm_pools = 0;
            while !got_ack || shm_pools < 2 {
                let m = next_msg(&mut server);
                if m.object_id == layer_surface_id
                    && m.opcode == proto::zwlr_layer_surface_v1::req::ACK_CONFIGURE
                {
                    assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), 77);
                    got_ack = true;
                } else if m.object_id == bound[proto::wl_shm::INTERFACE] && m.opcode == 0 {
                    let mut r = MsgReader::new(&m.payload);
                    let _pool_id = r.u32().unwrap();
                    let _fd = r.fd(server.inbound_fds_mut()).unwrap();
                    assert_eq!(r.i32().unwrap(), 800 * 600 * 4);
                    shm_pools += 1;
                }
            }

            // 5. Expect set_surface_blur_region + destroy_object(effect_surface_id, 0)
            let mut effect_surface_id = 0;
            let mut region_id = 0;
            let mut got_region_add = false;
            let mut got_set_blur = false;
            let mut got_region_destroy = false;
            let mut got_effect_destroy = false;
            while !got_effect_destroy {
                let m = next_msg(&mut server);
                if m.object_id == bound[proto::ext_background_effect_manager_v1::INTERFACE]
                    && m.opcode
                        == proto::ext_background_effect_manager_v1::req::GET_BACKGROUND_EFFECT
                {
                    let mut r = MsgReader::new(&m.payload);
                    effect_surface_id = r.u32().unwrap();
                    assert_eq!(r.u32().unwrap(), surface_id);
                } else if m.object_id == bound[proto::wl_compositor::INTERFACE]
                    && m.opcode == proto::wl_compositor::req::CREATE_REGION
                {
                    region_id = MsgReader::new(&m.payload).u32().unwrap();
                } else if m.object_id == region_id && m.opcode == proto::wl_region::req::ADD {
                    let mut r = MsgReader::new(&m.payload);
                    assert_eq!(r.i32().unwrap(), 0);
                    assert_eq!(r.i32().unwrap(), 0);
                    assert_eq!(r.i32().unwrap(), 800);
                    assert_eq!(r.i32().unwrap(), 600);
                    got_region_add = true;
                } else if m.object_id == effect_surface_id
                    && m.opcode == proto::ext_background_effect_surface_v1::req::SET_BLUR_REGION
                {
                    assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), region_id);
                    got_set_blur = true;
                } else if m.object_id == region_id && m.opcode == proto::wl_region::req::DESTROY {
                    got_region_destroy = true;
                } else if m.object_id == effect_surface_id
                    && m.opcode == proto::ext_background_effect_surface_v1::req::DESTROY
                {
                    got_effect_destroy = true;
                }
            }
            assert!(got_region_add && got_set_blur && got_region_destroy);

            // 6. Expect parametric image description creation -> reply with Ready(42)
            let mut creator_id = 0;
            let mut img_desc_id = 0;
            let mut got_primaries = false;
            let mut got_tf = false;
            while img_desc_id == 0 {
                let m = next_msg(&mut server);
                if m.object_id == bound[proto::wp_color_manager_v1::INTERFACE]
                    && m.opcode == proto::wp_color_manager_v1::req::CREATE_PARAMETRIC_CREATOR
                {
                    creator_id = MsgReader::new(&m.payload).u32().unwrap();
                } else if m.object_id == creator_id
                    && m.opcode
                        == proto::wp_image_description_creator_params_v1::req::SET_PRIMARIES_NAMED
                {
                    assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), PRIMARIES_DISPLAY_P3);
                    got_primaries = true;
                } else if m.object_id == creator_id
                    && m.opcode == proto::wp_image_description_creator_params_v1::req::SET_TF_NAMED
                {
                    assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), TF_GAMMA22);
                    got_tf = true;
                } else if m.object_id == creator_id
                    && m.opcode == proto::wp_image_description_creator_params_v1::req::CREATE
                {
                    img_desc_id = MsgReader::new(&m.payload).u32().unwrap();
                }
            }
            assert!(got_primaries && got_tf);

            let mut ready = MsgBuilder::new();
            ready.u32(42);
            server.send(ready.finish(img_desc_id, proto::wp_image_description_v1::evt::READY));
            server.flush().unwrap();

            // 7. Expect color management surface + set_image_description + destroys
            let mut cm_surface_id = 0;
            let mut got_set_desc = false;
            let mut got_layer_destroy = false;
            while !got_layer_destroy {
                let m = next_msg(&mut server);
                if m.object_id == bound[proto::wp_color_manager_v1::INTERFACE]
                    && m.opcode == proto::wp_color_manager_v1::req::GET_SURFACE
                {
                    let mut r = MsgReader::new(&m.payload);
                    cm_surface_id = r.u32().unwrap();
                    assert_eq!(r.u32().unwrap(), surface_id);
                } else if m.object_id == cm_surface_id
                    && m.opcode == proto::wp_color_management_surface_v1::req::SET_IMAGE_DESCRIPTION
                {
                    let mut r = MsgReader::new(&m.payload);
                    assert_eq!(r.u32().unwrap(), img_desc_id);
                    assert_eq!(r.u32().unwrap(), INTENT_PERCEPTUAL);
                    got_set_desc = true;
                } else if m.object_id == layer_surface_id
                    && m.opcode == proto::zwlr_layer_surface_v1::req::DESTROY
                {
                    got_layer_destroy = true;
                }
            }
            assert!(got_set_desc);
        });

        let mut client =
            WaylandTestClient::connect_with_socket(WaylandSocket::from_stream(client_sock))
                .unwrap();
        assert!(client.has_color_manager());

        let layer = client
            .create_layer_surface(
                Some("DP-1"),
                LAYER_OVERLAY,
                15,
                0,
                0,
                (0, 0, 0, 0),
                -1,
                "e2e-layer",
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(layer.width, 800);
        assert_eq!(layer.height, 600);
        assert_eq!(layer.buffers[0].width, 800);
        assert_eq!(layer.buffers[0].height, 600);

        let effect_id = client
            .set_surface_blur_region(
                layer.surface_id,
                RectU { x: 0, y: 0, width: 800, height: 600 },
            )
            .unwrap();
        client.destroy_object(effect_id, 0).unwrap();

        let img_desc_id = client
            .create_parametric_image_description(
                PRIMARIES_DISPLAY_P3,
                TF_GAMMA22,
                Duration::from_secs(2),
            )
            .unwrap();
        let cm_surf_id = client
            .create_color_management_surface(layer.surface_id)
            .unwrap();
        client
            .set_surface_image_description(cm_surf_id, img_desc_id, INTENT_PERCEPTUAL)
            .unwrap();
        client.destroy_object(img_desc_id, 0).unwrap();
        client.destroy_object(cm_surf_id, 0).unwrap();
        client.destroy_layer_surface(layer).unwrap();

        server_handle.join().unwrap();
    }

    #[test]
    fn proto_subsurface_and_popup_opcodes_encode_expected_headers() {
        let m = proto::wl_subcompositor::get_subsurface(10, 11, 12, 13);
        assert_eq!(decode_header(&m), (10, proto::wl_subcompositor::req::GET_SUBSURFACE, 20));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 11);
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.u32().unwrap(), 13);

        let m = proto::wl_subsurface::place_above(20, 21);
        assert_eq!(decode_header(&m), (20, proto::wl_subsurface::req::PLACE_ABOVE, 12));
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), 21);

        let m = proto::xdg_wm_base::create_positioner(30, 31);
        assert_eq!(decode_header(&m), (30, proto::xdg_wm_base::req::CREATE_POSITIONER, 12));
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), 31);

        let m = proto::xdg_surface::get_popup(40, 41, 42, 43);
        assert_eq!(decode_header(&m), (40, proto::xdg_surface::req::GET_POPUP, 20));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 41);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.u32().unwrap(), 43);

        let m = proto::xdg_positioner::set_anchor_rect(50, -5, 10, 200, 150);
        assert_eq!(decode_header(&m), (50, proto::xdg_positioner::req::SET_ANCHOR_RECT, 24));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.i32().unwrap(), -5);
        assert_eq!(r.i32().unwrap(), 10);
        assert_eq!(r.i32().unwrap(), 200);
        assert_eq!(r.i32().unwrap(), 150);

        let m = proto::wp_fractional_scale_manager_v1::get_fractional_scale(60, 61, 62);
        assert_eq!(
            decode_header(&m),
            (60, proto::wp_fractional_scale_manager_v1::req::GET_FRACTIONAL_SCALE, 16)
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 61);
        assert_eq!(r.u32().unwrap(), 62);
    }

    #[test]
    fn proto_timing_and_syncobj_opcodes_match_wire_spec() {
        fn decode_header(msg: &crate::wayland::wire::EncodedMessage) -> (u32, u16, usize) {
            let object_id = u32::from_ne_bytes(msg.bytes[0..4].try_into().unwrap());
            let word1 = u32::from_ne_bytes(msg.bytes[4..8].try_into().unwrap());
            let len = (word1 >> 16) as usize;
            let opcode = (word1 & 0xFFFF) as u16;
            assert_eq!(msg.bytes.len(), len);
            (object_id, opcode, len)
        }

        // wp_tearing_control_manager_v1 / wp_tearing_control_v1
        let m = proto::wp_tearing_control_manager_v1::get_tearing_control(10, 11, 12);
        assert_eq!(
            decode_header(&m),
            (10, proto::wp_tearing_control_manager_v1::req::GET_TEARING_CONTROL, 16)
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 11);
        assert_eq!(r.u32().unwrap(), 12);

        let m = proto::wp_tearing_control_v1::set_presentation_hint(11, TEARING_HINT_ASYNC);
        assert_eq!(
            decode_header(&m),
            (11, proto::wp_tearing_control_v1::req::SET_PRESENTATION_HINT, 12)
        );
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), TEARING_HINT_ASYNC);

        // wp_fifo_manager_v1 / wp_fifo_v1
        let m = proto::wp_fifo_manager_v1::get_fifo(20, 21, 22);
        assert_eq!(decode_header(&m), (20, proto::wp_fifo_manager_v1::req::GET_FIFO, 16));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 21);
        assert_eq!(r.u32().unwrap(), 22);

        let m = proto::wp_fifo_v1::set_barrier(21);
        assert_eq!(decode_header(&m), (21, proto::wp_fifo_v1::req::SET_BARRIER, 8));

        let m = proto::wp_fifo_v1::wait_barrier(21);
        assert_eq!(decode_header(&m), (21, proto::wp_fifo_v1::req::WAIT_BARRIER, 8));

        // wp_commit_timing_manager_v1 / wp_commit_timer_v1
        let m = proto::wp_commit_timing_manager_v1::get_timer(30, 31, 32);
        assert_eq!(decode_header(&m), (30, proto::wp_commit_timing_manager_v1::req::GET_TIMER, 16));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 31);
        assert_eq!(r.u32().unwrap(), 32);

        let m = proto::wp_commit_timer_v1::set_timestamp(31, 0x1234_5678, 0x9abc_def0, 500_000_000);
        assert_eq!(decode_header(&m), (31, proto::wp_commit_timer_v1::req::SET_TIMESTAMP, 20));
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 0x1234_5678);
        assert_eq!(r.u32().unwrap(), 0x9abc_def0);
        assert_eq!(r.u32().unwrap(), 500_000_000);

        // wp_linux_drm_syncobj_manager_v1 / wp_linux_drm_syncobj_surface_v1
        let m = proto::wp_linux_drm_syncobj_manager_v1::get_surface(40, 41, 42);
        assert_eq!(
            decode_header(&m),
            (40, proto::wp_linux_drm_syncobj_manager_v1::req::GET_SURFACE, 16)
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 41);
        assert_eq!(r.u32().unwrap(), 42);

        let (fd_sock, _) = UnixStream::pair().unwrap();
        let m = proto::wp_linux_drm_syncobj_manager_v1::import_timeline(40, 43, &fd_sock).unwrap();
        assert_eq!(
            decode_header(&m),
            (40, proto::wp_linux_drm_syncobj_manager_v1::req::IMPORT_TIMELINE, 12)
        );
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), 43);
        assert_eq!(m.fds.len(), 1);

        let m = proto::wp_linux_drm_syncobj_surface_v1::set_acquire_point(41, 43, 0x11, 0x22);
        assert_eq!(
            decode_header(&m),
            (41, proto::wp_linux_drm_syncobj_surface_v1::req::SET_ACQUIRE_POINT, 20)
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 43);
        assert_eq!(r.u32().unwrap(), 0x11);
        assert_eq!(r.u32().unwrap(), 0x22);

        let m = proto::wp_linux_drm_syncobj_surface_v1::set_release_point(41, 43, 0x33, 0x44);
        assert_eq!(
            decode_header(&m),
            (41, proto::wp_linux_drm_syncobj_surface_v1::req::SET_RELEASE_POINT, 20)
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 43);
        assert_eq!(r.u32().unwrap(), 0x33);
        assert_eq!(r.u32().unwrap(), 0x44);
    }

    #[test]
    fn client_tracks_wl_buffer_release_and_clears_on_destroy() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();

        let server_handle = thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_sock);

            let msgs = server.recv_msg_timeout(Duration::from_secs(2)).unwrap();
            let registry_id = MsgReader::new(&msgs[0].payload).u32().unwrap();
            let sync1_id = MsgReader::new(&msgs[1].payload).u32().unwrap();

            for (name, iface, ver) in [
                (1u32, proto::wl_compositor::INTERFACE, 4u32),
                (2, proto::wl_shm::INTERFACE, 1),
                (3, proto::xdg_wm_base::INTERFACE, 1),
                (4, proto::wp_presentation::INTERFACE, 1),
                (5, proto::wp_viewporter::INTERFACE, 1),
                (6, proto::zwlr_screencopy_manager_v1::INTERFACE, 3),
                (7, proto::wp_single_pixel_buffer_manager_v1::INTERFACE, 1),
            ] {
                let mut b = MsgBuilder::new();
                b.u32(name).str(iface).u32(ver);
                server.send(b.finish(registry_id, proto::wl_registry::evt::GLOBAL));
            }
            let mut done1 = MsgBuilder::new();
            done1.u32(0);
            server.send(done1.finish(sync1_id, proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            let mut bound = HashMap::new();
            let mut sync2_id = None;
            while sync2_id.is_none() {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == registry_id && m.opcode == proto::wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap().to_string();
                        let _ver = r.u32().unwrap();
                        let id = r.u32().unwrap();
                        bound.insert(iface, id);
                    } else if m.object_id == WL_DISPLAY_ID
                        && m.opcode == proto::wl_display::req::SYNC
                    {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let mut done2 = MsgBuilder::new();
            done2.u32(0);
            server.send(done2.finish(sync2_id.unwrap(), proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // Wait for create_u32_rgba_buffer, then send wl_buffer.release on it.
            let mut buf_id = 0;
            while buf_id == 0 {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::wp_single_pixel_buffer_manager_v1::INTERFACE]
                        && m.opcode
                            == proto::wp_single_pixel_buffer_manager_v1::req::CREATE_U32_RGBA_BUFFER
                    {
                        buf_id = MsgReader::new(&m.payload).u32().unwrap();
                    }
                }
            }
            server.send(MsgBuilder::new().finish(buf_id, proto::wl_buffer::evt::RELEASE));
            server.flush().unwrap();

            // Wait for wl_buffer.destroy.
            let mut destroyed = false;
            while !destroyed {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == buf_id && m.opcode == proto::wl_buffer::req::DESTROY {
                        destroyed = true;
                    }
                }
            }
        });

        let mut client =
            WaylandTestClient::connect_with_socket(WaylandSocket::from_stream(client_sock))
                .unwrap();
        let buf_id = client
            .create_single_pixel_buffer(0, 0, 0, u32::MAX)
            .unwrap();
        assert!(!client.buffer_is_released(buf_id));
        assert!(client
            .wait_buffer_released(buf_id, Duration::from_secs(2))
            .unwrap());
        assert!(client.buffer_is_released(buf_id));
        client.clear_buffer_released(buf_id);
        assert!(!client.buffer_is_released(buf_id));
        client.destroy_buffer(buf_id).unwrap();
        assert!(!client.tracked_buffers.contains(&buf_id));

        server_handle.join().unwrap();
    }

    #[test]
    fn proto_dmabuf_and_virtual_pointer_opcodes_match_wire_spec() {
        let m = proto::zwp_linux_dmabuf_v1::create_params(10, 11);
        assert_eq!(decode_header(&m), (10, proto::zwp_linux_dmabuf_v1::req::CREATE_PARAMS, 12));
        assert_eq!(proto::zwp_linux_dmabuf_v1::req::CREATE_PARAMS, 1);
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), 11);

        let m = proto::zwp_linux_buffer_params_v1::create_immed(11, 12, 1920, 1080, 0x3432_5241, 0);
        assert_eq!(
            decode_header(&m),
            (11, proto::zwp_linux_buffer_params_v1::req::CREATE_IMMED, 28)
        );
        assert_eq!(proto::zwp_linux_buffer_params_v1::req::CREATE_IMMED, 3);
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.i32().unwrap(), 1920);
        assert_eq!(r.i32().unwrap(), 1080);
        assert_eq!(r.u32().unwrap(), 0x3432_5241);
        assert_eq!(r.u32().unwrap(), 0);

        let m = proto::wl_surface::set_opaque_region(20, 21);
        assert_eq!(decode_header(&m), (20, proto::wl_surface::req::SET_OPAQUE_REGION, 12));
        assert_eq!(proto::wl_surface::req::SET_OPAQUE_REGION, 4);
        assert_eq!(MsgReader::new(&m.bytes[8..]).u32().unwrap(), 21);

        let m = proto::zwlr_virtual_pointer_manager_v1::create_virtual_pointer_with_output(
            30, 0, 31, 32,
        );
        assert_eq!(
            decode_header(&m),
            (
                30,
                proto::zwlr_virtual_pointer_manager_v1::req::CREATE_VIRTUAL_POINTER_WITH_OUTPUT,
                20
            )
        );
        assert_eq!(
            proto::zwlr_virtual_pointer_manager_v1::req::CREATE_VIRTUAL_POINTER_WITH_OUTPUT,
            2
        );
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 0);
        assert_eq!(r.u32().unwrap(), 31);
        assert_eq!(r.u32().unwrap(), 32);

        let m = proto::zwlr_virtual_pointer_v1::motion(40, 1234, -20.5, 15.25);
        assert_eq!(decode_header(&m), (40, proto::zwlr_virtual_pointer_v1::req::MOTION, 20));
        assert_eq!(proto::zwlr_virtual_pointer_v1::req::MOTION, 0);
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 1234);
        assert!((r.fixed_f64().unwrap() - (-20.5)).abs() < 0.01);
        assert!((r.fixed_f64().unwrap() - 15.25).abs() < 0.01);

        let m = proto::zwlr_virtual_pointer_v1::motion_absolute(40, 5678, 960, 540, 1920, 1080);
        assert_eq!(
            decode_header(&m),
            (40, proto::zwlr_virtual_pointer_v1::req::MOTION_ABSOLUTE, 28)
        );
        assert_eq!(proto::zwlr_virtual_pointer_v1::req::MOTION_ABSOLUTE, 1);
        let mut r = MsgReader::new(&m.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 5678);
        assert_eq!(r.u32().unwrap(), 960);
        assert_eq!(r.u32().unwrap(), 540);
        assert_eq!(r.u32().unwrap(), 1920);
        assert_eq!(r.u32().unwrap(), 1080);
    }
}
