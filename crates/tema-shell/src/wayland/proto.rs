use std::{
    collections::VecDeque,
    os::fd::{AsFd, OwnedFd},
};

use super::wire::{EncodedMessage, MsgBuilder, MsgReader, WireError};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct Anchor: u32 {
        const TOP = 1;
        const BOTTOM = 2;
        const LEFT = 4;
        const RIGHT = 8;
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct SeatCapabilities: u32 {
        const POINTER = 1;
        const KEYBOARD = 2;
        const TOUCH = 4;
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct OutputModeFlags: u32 {
        const CURRENT = 0x1;
        const PREFERRED = 0x2;
    }
}

pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
pub const DRM_FORMAT_XRGB2101010: u32 = 0x3033_5258;
pub const DRM_FORMAT_ARGB2101010: u32 = 0x3033_5241;
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub mod wl_display {
    use super::*;

    pub const INTERFACE: &str = "wl_display";

    pub mod req {
        pub const SYNC: u16 = 0;
        pub const GET_REGISTRY: u16 = 1;
    }

    pub mod evt {
        pub const ERROR: u16 = 0;
        pub const DELETE_ID: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event<'a> {
        Error { object_id: u32, code: u32, message: &'a str },
        DeleteId { id: u32 },
    }

    pub fn sync(display_id: u32, callback_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(callback_id);
        b.finish(display_id, req::SYNC)
    }

    pub fn get_registry(display_id: u32, registry_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(registry_id);
        b.finish(display_id, req::GET_REGISTRY)
    }

    pub fn decode<'a>(opcode: u16, payload: &'a [u8]) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::ERROR => {
                Ok(Some(Event::Error { object_id: r.u32()?, code: r.u32()?, message: r.str()? }))
            }
            evt::DELETE_ID => Ok(Some(Event::DeleteId { id: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod wl_registry {
    use super::*;

    pub const INTERFACE: &str = "wl_registry";

    pub mod req {
        pub const BIND: u16 = 0;
    }

    pub mod evt {
        pub const GLOBAL: u16 = 0;
        pub const GLOBAL_REMOVE: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event<'a> {
        Global { name: u32, interface: &'a str, version: u32 },
        GlobalRemove { name: u32 },
    }

    /// Untyped `new_id` wire encoding: `name: u32`, `interface: &str`, `version: u32`, `new_id: u32`.
    pub fn bind(
        registry_id: u32,
        name: u32,
        interface: &str,
        version: u32,
        new_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(name).str(interface).u32(version).u32(new_id);
        b.finish(registry_id, req::BIND)
    }

    pub fn decode<'a>(opcode: u16, payload: &'a [u8]) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::GLOBAL => {
                Ok(Some(Event::Global { name: r.u32()?, interface: r.str()?, version: r.u32()? }))
            }
            evt::GLOBAL_REMOVE => Ok(Some(Event::GlobalRemove { name: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod wl_callback {
    use super::*;

    pub const INTERFACE: &str = "wl_callback";

    pub mod evt {
        pub const DONE: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Done { callback_data: u32 },
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::DONE => Ok(Some(Event::Done { callback_data: r.u32()? })),
            _ => Ok(None),
        }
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

pub mod wl_surface {
    use super::*;

    pub const INTERFACE: &str = "wl_surface";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const ATTACH: u16 = 1;
        pub const DAMAGE: u16 = 2;
        pub const FRAME: u16 = 3;
        pub const SET_OPAQUE_REGION: u16 = 4;
        pub const SET_INPUT_REGION: u16 = 5;
        pub const COMMIT: u16 = 6;
        pub const SET_BUFFER_SCALE: u16 = 8;
        pub const DAMAGE_BUFFER: u16 = 9;
    }

    pub mod evt {
        pub const ENTER: u16 = 0;
        pub const LEAVE: u16 = 1;
        pub const PREFERRED_BUFFER_SCALE: u16 = 2;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Enter { output_id: u32 },
        Leave { output_id: u32 },
        PreferredBufferScale { factor: i32 },
    }

    pub fn destroy(surface_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(surface_id, req::DESTROY)
    }

    pub fn attach(surface_id: u32, buffer_id: Option<u32>, x: i32, y: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(buffer_id.unwrap_or(0)).i32(x).i32(y);
        b.finish(surface_id, req::ATTACH)
    }

    pub fn damage(surface_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(surface_id, req::DAMAGE)
    }

    pub fn frame(surface_id: u32, callback_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(callback_id);
        b.finish(surface_id, req::FRAME)
    }

    pub fn set_opaque_region(surface_id: u32, region_id: Option<u32>) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(region_id.unwrap_or(0));
        b.finish(surface_id, req::SET_OPAQUE_REGION)
    }

    pub fn set_input_region(surface_id: u32, region_id: Option<u32>) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(region_id.unwrap_or(0));
        b.finish(surface_id, req::SET_INPUT_REGION)
    }

    pub fn commit(surface_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(surface_id, req::COMMIT)
    }

    pub fn set_buffer_scale(surface_id: u32, scale: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(scale);
        b.finish(surface_id, req::SET_BUFFER_SCALE)
    }

    pub fn damage_buffer(
        surface_id: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(surface_id, req::DAMAGE_BUFFER)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::ENTER => Ok(Some(Event::Enter { output_id: r.u32()? })),
            evt::LEAVE => Ok(Some(Event::Leave { output_id: r.u32()? })),
            evt::PREFERRED_BUFFER_SCALE => {
                Ok(Some(Event::PreferredBufferScale { factor: r.i32()? }))
            }
            _ => Ok(None),
        }
    }
}

pub mod wl_region {
    use super::*;

    pub const INTERFACE: &str = "wl_region";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const ADD: u16 = 1;
        pub const SUBTRACT: u16 = 2;
    }

    pub fn destroy(region_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(region_id, req::DESTROY)
    }

    pub fn add(region_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(region_id, req::ADD)
    }

    pub fn subtract(region_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(region_id, req::SUBTRACT)
    }
}

pub mod wl_shm {
    use super::*;

    pub const INTERFACE: &str = "wl_shm";
    pub const FORMAT_ARGB8888: u32 = 0;
    pub const FORMAT_XRGB8888: u32 = 1;

    pub mod req {
        pub const CREATE_POOL: u16 = 0;
    }

    pub mod evt {
        pub const FORMAT: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Format { format: u32 },
    }

    pub fn create_pool(
        shm_id: u32,
        pool_id: u32,
        fd: &impl AsFd,
        size: i32,
    ) -> Result<EncodedMessage, WireError> {
        let mut b = MsgBuilder::new();
        b.u32(pool_id);
        b.fd(fd)?;
        b.i32(size);
        Ok(b.finish(shm_id, req::CREATE_POOL))
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::FORMAT => Ok(Some(Event::Format { format: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod wl_shm_pool {
    use super::*;

    pub const INTERFACE: &str = "wl_shm_pool";

    pub mod req {
        pub const CREATE_BUFFER: u16 = 0;
        pub const DESTROY: u16 = 1;
        pub const RESIZE: u16 = 2;
    }

    pub fn create_buffer(
        pool_id: u32,
        buffer_id: u32,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(buffer_id)
            .i32(offset)
            .i32(width)
            .i32(height)
            .i32(stride)
            .u32(format);
        b.finish(pool_id, req::CREATE_BUFFER)
    }

    pub fn destroy(pool_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(pool_id, req::DESTROY)
    }

    pub fn resize(pool_id: u32, size: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(size);
        b.finish(pool_id, req::RESIZE)
    }
}

pub mod wl_buffer {
    use super::*;

    pub const INTERFACE: &str = "wl_buffer";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub mod evt {
        pub const RELEASE: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Release,
    }

    pub fn destroy(buffer_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(buffer_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, _payload: &[u8]) -> Result<Option<Event>, WireError> {
        match opcode {
            evt::RELEASE => Ok(Some(Event::Release)),
            _ => Ok(None),
        }
    }
}

pub mod wl_output {
    use super::*;

    pub const INTERFACE: &str = "wl_output";

    pub mod req {
        pub const RELEASE: u16 = 0;
    }

    pub mod evt {
        pub const GEOMETRY: u16 = 0;
        pub const MODE: u16 = 1;
        pub const DONE: u16 = 2;
        pub const SCALE: u16 = 3;
        pub const NAME: u16 = 4;
        pub const DESCRIPTION: u16 = 5;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event<'a> {
        Geometry {
            x: i32,
            y: i32,
            physical_width: i32,
            physical_height: i32,
            subpixel: i32,
            make: &'a str,
            model: &'a str,
            transform: i32,
        },
        Mode {
            flags: OutputModeFlags,
            width: i32,
            height: i32,
            refresh: i32,
        },
        Done,
        Scale {
            factor: i32,
        },
        Name {
            name: &'a str,
        },
        Description {
            description: &'a str,
        },
    }

    pub fn release(output_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(output_id, req::RELEASE)
    }

    pub fn decode<'a>(opcode: u16, payload: &'a [u8]) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::GEOMETRY => Ok(Some(Event::Geometry {
                x: r.i32()?,
                y: r.i32()?,
                physical_width: r.i32()?,
                physical_height: r.i32()?,
                subpixel: r.i32()?,
                make: r.str()?,
                model: r.str()?,
                transform: r.i32()?,
            })),
            evt::MODE => Ok(Some(Event::Mode {
                flags: OutputModeFlags::from_bits_truncate(r.u32()?),
                width: r.i32()?,
                height: r.i32()?,
                refresh: r.i32()?,
            })),
            evt::DONE => Ok(Some(Event::Done)),
            evt::SCALE => Ok(Some(Event::Scale { factor: r.i32()? })),
            evt::NAME => Ok(Some(Event::Name { name: r.str()? })),
            evt::DESCRIPTION => Ok(Some(Event::Description { description: r.str()? })),
            _ => Ok(None),
        }
    }
}

pub mod wl_seat {
    use super::*;

    pub const INTERFACE: &str = "wl_seat";

    pub mod req {
        pub const GET_POINTER: u16 = 0;
        pub const GET_KEYBOARD: u16 = 1;
        pub const GET_TOUCH: u16 = 2;
        pub const RELEASE: u16 = 3;
    }

    pub mod evt {
        pub const CAPABILITIES: u16 = 0;
        pub const NAME: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event<'a> {
        Capabilities { capabilities: SeatCapabilities },
        Name { name: &'a str },
    }

    pub fn get_pointer(seat_id: u32, pointer_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(pointer_id);
        b.finish(seat_id, req::GET_POINTER)
    }

    pub fn get_keyboard(seat_id: u32, keyboard_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(keyboard_id);
        b.finish(seat_id, req::GET_KEYBOARD)
    }

    pub fn release(seat_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(seat_id, req::RELEASE)
    }

    pub fn decode<'a>(opcode: u16, payload: &'a [u8]) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CAPABILITIES => Ok(Some(Event::Capabilities {
                capabilities: SeatCapabilities::from_bits_truncate(r.u32()?),
            })),
            evt::NAME => Ok(Some(Event::Name { name: r.str()? })),
            _ => Ok(None),
        }
    }
}

pub mod wl_pointer {
    use super::*;

    pub const INTERFACE: &str = "wl_pointer";
    pub const BUTTON_RELEASED: u32 = 0;
    pub const BUTTON_PRESSED: u32 = 1;
    pub const AXIS_VERTICAL_SCROLL: u32 = 0;
    pub const BTN_LEFT: u32 = 0x110;
    pub const BTN_RIGHT: u32 = 0x111;

    pub mod req {
        pub const SET_CURSOR: u16 = 0;
        pub const RELEASE: u16 = 1;
    }

    pub mod evt {
        pub const ENTER: u16 = 0;
        pub const LEAVE: u16 = 1;
        pub const MOTION: u16 = 2;
        pub const BUTTON: u16 = 3;
        pub const AXIS: u16 = 4;
        pub const FRAME: u16 = 5;
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum Event {
        Enter { serial: u32, surface_id: u32, surface_x: f64, surface_y: f64 },
        Leave { serial: u32, surface_id: u32 },
        Motion { time: u32, surface_x: f64, surface_y: f64 },
        Button { serial: u32, time: u32, button: u32, state: u32 },
        Axis { time: u32, axis: u32, value: f64 },
        Frame,
    }

    pub fn set_cursor(
        pointer_id: u32,
        serial: u32,
        surface_id: Option<u32>,
        hotspot_x: i32,
        hotspot_y: i32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(serial)
            .u32(surface_id.unwrap_or(0))
            .i32(hotspot_x)
            .i32(hotspot_y);
        b.finish(pointer_id, req::SET_CURSOR)
    }

    pub fn release(pointer_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(pointer_id, req::RELEASE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::ENTER => Ok(Some(Event::Enter {
                serial: r.u32()?,
                surface_id: r.u32()?,
                surface_x: r.fixed_f64()?,
                surface_y: r.fixed_f64()?,
            })),
            evt::LEAVE => Ok(Some(Event::Leave { serial: r.u32()?, surface_id: r.u32()? })),
            evt::MOTION => Ok(Some(Event::Motion {
                time: r.u32()?,
                surface_x: r.fixed_f64()?,
                surface_y: r.fixed_f64()?,
            })),
            evt::BUTTON => Ok(Some(Event::Button {
                serial: r.u32()?,
                time: r.u32()?,
                button: r.u32()?,
                state: r.u32()?,
            })),
            evt::AXIS => {
                Ok(Some(Event::Axis { time: r.u32()?, axis: r.u32()?, value: r.fixed_f64()? }))
            }
            evt::FRAME => Ok(Some(Event::Frame)),
            _ => Ok(None),
        }
    }
}

pub mod wl_keyboard {
    use super::*;

    pub const INTERFACE: &str = "wl_keyboard";
    pub const KEYMAP_FORMAT_NO_KEYMAP: u32 = 0;
    pub const KEYMAP_FORMAT_XKB_V1: u32 = 1;
    pub const KEY_RELEASED: u32 = 0;
    pub const KEY_PRESSED: u32 = 1;
    pub const KEY_REPEATED: u32 = 2;

    pub mod req {
        pub const RELEASE: u16 = 0;
    }

    pub mod evt {
        pub const KEYMAP: u16 = 0;
        pub const ENTER: u16 = 1;
        pub const LEAVE: u16 = 2;
        pub const KEY: u16 = 3;
        pub const MODIFIERS: u16 = 4;
        pub const REPEAT_INFO: u16 = 5;
    }

    #[derive(Debug)]
    pub enum Event<'a> {
        Keymap {
            format: u32,
            fd: OwnedFd,
            size: u32,
        },
        Enter {
            serial: u32,
            surface_id: u32,
            keys: &'a [u8],
        },
        Leave {
            serial: u32,
            surface_id: u32,
        },
        Key {
            serial: u32,
            time: u32,
            key: u32,
            state: u32,
        },
        Modifiers {
            serial: u32,
            mods_depressed: u32,
            mods_latched: u32,
            mods_locked: u32,
            group: u32,
        },
        RepeatInfo {
            rate: i32,
            delay: i32,
        },
    }

    pub fn release(keyboard_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(keyboard_id, req::RELEASE)
    }

    pub fn decode<'a>(
        opcode: u16,
        payload: &'a [u8],
        inbound_fds: &mut VecDeque<OwnedFd>,
    ) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::KEYMAP => {
                Ok(Some(Event::Keymap { format: r.u32()?, fd: r.fd(inbound_fds)?, size: r.u32()? }))
            }
            evt::ENTER => {
                Ok(Some(Event::Enter { serial: r.u32()?, surface_id: r.u32()?, keys: r.array()? }))
            }
            evt::LEAVE => Ok(Some(Event::Leave { serial: r.u32()?, surface_id: r.u32()? })),
            evt::KEY => Ok(Some(Event::Key {
                serial: r.u32()?,
                time: r.u32()?,
                key: r.u32()?,
                state: r.u32()?,
            })),
            evt::MODIFIERS => Ok(Some(Event::Modifiers {
                serial: r.u32()?,
                mods_depressed: r.u32()?,
                mods_latched: r.u32()?,
                mods_locked: r.u32()?,
                group: r.u32()?,
            })),
            evt::REPEAT_INFO => Ok(Some(Event::RepeatInfo { rate: r.i32()?, delay: r.i32()? })),
            _ => Ok(None),
        }
    }
}

pub mod wp_cursor_shape_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "wp_cursor_shape_manager_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_POINTER: u16 = 1;
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }

    pub fn get_pointer(manager_id: u32, device_id: u32, pointer_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(device_id).u32(pointer_id);
        b.finish(manager_id, req::GET_POINTER)
    }
}

pub mod wp_cursor_shape_device_v1 {
    use super::*;

    pub const INTERFACE: &str = "wp_cursor_shape_device_v1";
    pub const SHAPE_DEFAULT: u32 = 1;
    pub const SHAPE_POINTER: u32 = 4;
    pub const SHAPE_CROSSHAIR: u32 = 8;
    pub const SHAPE_TEXT: u32 = 9;
    pub const SHAPE_GRABBING: u32 = 17;

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const SET_SHAPE: u16 = 1;
    }

    pub fn destroy(device_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(device_id, req::DESTROY)
    }

    pub fn set_shape(device_id: u32, serial: u32, shape: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(serial).u32(shape);
        b.finish(device_id, req::SET_SHAPE)
    }
}

pub mod wp_fractional_scale_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "wp_fractional_scale_manager_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_FRACTIONAL_SCALE: u16 = 1;
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }

    pub fn get_fractional_scale(
        manager_id: u32,
        fractional_scale_id: u32,
        surface_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(fractional_scale_id).u32(surface_id);
        b.finish(manager_id, req::GET_FRACTIONAL_SCALE)
    }
}

pub mod wp_fractional_scale_v1 {
    use super::*;

    pub const INTERFACE: &str = "wp_fractional_scale_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub mod evt {
        pub const PREFERRED_SCALE: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        PreferredScale { scale_120: u32 },
    }

    pub fn destroy(fractional_scale_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(fractional_scale_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::PREFERRED_SCALE => Ok(Some(Event::PreferredScale { scale_120: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod wp_viewporter {
    use super::*;

    pub const INTERFACE: &str = "wp_viewporter";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_VIEWPORT: u16 = 1;
    }

    pub fn destroy(viewporter_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(viewporter_id, req::DESTROY)
    }

    pub fn get_viewport(viewporter_id: u32, viewport_id: u32, surface_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(viewport_id).u32(surface_id);
        b.finish(viewporter_id, req::GET_VIEWPORT)
    }
}

pub mod wp_viewport {
    use super::*;

    pub const INTERFACE: &str = "wp_viewport";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const SET_SOURCE: u16 = 1;
        pub const SET_DESTINATION: u16 = 2;
    }

    pub fn destroy(viewport_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(viewport_id, req::DESTROY)
    }

    pub fn set_source(viewport_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.fixed(x).fixed(y).fixed(width).fixed(height);
        b.finish(viewport_id, req::SET_SOURCE)
    }

    pub fn set_destination(viewport_id: u32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(width).i32(height);
        b.finish(viewport_id, req::SET_DESTINATION)
    }
}

pub mod zwlr_layer_shell_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwlr_layer_shell_v1";
    pub const LAYER_BACKGROUND: u32 = 0;
    pub const LAYER_BOTTOM: u32 = 1;
    pub const LAYER_TOP: u32 = 2;
    pub const LAYER_OVERLAY: u32 = 3;

    pub mod req {
        pub const GET_LAYER_SURFACE: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub fn get_layer_surface(
        shell_id: u32,
        layer_surface_id: u32,
        surface_id: u32,
        output_id: Option<u32>,
        layer: u32,
        namespace: &str,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(layer_surface_id)
            .u32(surface_id)
            .u32(output_id.unwrap_or(0))
            .u32(layer)
            .str(namespace);
        b.finish(shell_id, req::GET_LAYER_SURFACE)
    }

    pub fn destroy(shell_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(shell_id, req::DESTROY)
    }
}

pub mod zwlr_layer_surface_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwlr_layer_surface_v1";
    pub const KB_NONE: u32 = 0;
    pub const KB_EXCLUSIVE: u32 = 1;
    pub const KB_ON_DEMAND: u32 = 2;

    pub mod req {
        pub const SET_SIZE: u16 = 0;
        pub const SET_ANCHOR: u16 = 1;
        pub const SET_EXCLUSIVE_ZONE: u16 = 2;
        pub const SET_MARGIN: u16 = 3;
        pub const SET_KEYBOARD_INTERACTIVITY: u16 = 4;
        pub const GET_POPUP: u16 = 5;
        pub const ACK_CONFIGURE: u16 = 6;
        pub const DESTROY: u16 = 7;
        pub const SET_LAYER: u16 = 8;
    }

    pub mod evt {
        pub const CONFIGURE: u16 = 0;
        pub const CLOSED: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Configure { serial: u32, width: u32, height: u32 },
        Closed,
    }

    pub fn set_size(layer_surface_id: u32, width: u32, height: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(width).u32(height);
        b.finish(layer_surface_id, req::SET_SIZE)
    }

    pub fn set_anchor(layer_surface_id: u32, anchor: Anchor) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(anchor.bits());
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

    pub fn set_keyboard_interactivity(layer_surface_id: u32, interactivity: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(interactivity);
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

    pub fn set_layer(layer_surface_id: u32, layer: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(layer);
        b.finish(layer_surface_id, req::SET_LAYER)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CONFIGURE => {
                Ok(Some(Event::Configure { serial: r.u32()?, width: r.u32()?, height: r.u32()? }))
            }
            evt::CLOSED => Ok(Some(Event::Closed)),
            _ => Ok(None),
        }
    }
}

pub mod zwp_linux_dmabuf_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwp_linux_dmabuf_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const CREATE_PARAMS: u16 = 1;
        pub const GET_DEFAULT_FEEDBACK: u16 = 2;
        pub const GET_SURFACE_FEEDBACK: u16 = 3;
    }

    pub mod evt {
        pub const FORMAT: u16 = 0;
        pub const MODIFIER: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Format { format: u32 },
        Modifier { format: u32, modifier_hi: u32, modifier_lo: u32 },
    }

    pub fn destroy(dmabuf_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(dmabuf_id, req::DESTROY)
    }

    pub fn create_params(dmabuf_id: u32, params_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(params_id);
        b.finish(dmabuf_id, req::CREATE_PARAMS)
    }

    pub fn get_default_feedback(dmabuf_id: u32, feedback_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(feedback_id);
        b.finish(dmabuf_id, req::GET_DEFAULT_FEEDBACK)
    }

    pub fn get_surface_feedback(
        dmabuf_id: u32,
        feedback_id: u32,
        surface_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(feedback_id).u32(surface_id);
        b.finish(dmabuf_id, req::GET_SURFACE_FEEDBACK)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::FORMAT => Ok(Some(Event::Format { format: r.u32()? })),
            evt::MODIFIER => Ok(Some(Event::Modifier {
                format: r.u32()?,
                modifier_hi: r.u32()?,
                modifier_lo: r.u32()?,
            })),
            _ => Ok(None),
        }
    }
}

pub mod zwp_linux_buffer_params_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwp_linux_buffer_params_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const ADD: u16 = 1;
        pub const CREATE: u16 = 2;
        pub const CREATE_IMMED: u16 = 3;
        pub const SET_SAMPLING_DEVICE: u16 = 4;
    }

    pub mod evt {
        pub const CREATED: u16 = 0;
        pub const FAILED: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Created { buffer_id: u32 },
        Failed,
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

    pub fn create(
        params_id: u32,
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(width).i32(height).u32(format).u32(flags);
        b.finish(params_id, req::CREATE)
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

    pub fn set_sampling_device(params_id: u32, device: &[u8]) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.array(device);
        b.finish(params_id, req::SET_SAMPLING_DEVICE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CREATED => Ok(Some(Event::Created { buffer_id: r.u32()? })),
            evt::FAILED => Ok(Some(Event::Failed)),
            _ => Ok(None),
        }
    }
}

pub mod zwp_linux_dmabuf_feedback_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwp_linux_dmabuf_feedback_v1";
    pub const TRANCHE_FLAG_SCANOUT: u32 = 1;
    pub const TRANCHE_FLAG_SAMPLING: u32 = 2;

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub mod evt {
        pub const DONE: u16 = 0;
        pub const FORMAT_TABLE: u16 = 1;
        pub const MAIN_DEVICE: u16 = 2;
        pub const TRANCHE_DONE: u16 = 3;
        pub const TRANCHE_TARGET_DEVICE: u16 = 4;
        pub const TRANCHE_FORMATS: u16 = 5;
        pub const TRANCHE_FLAGS: u16 = 6;
    }

    #[derive(Debug)]
    pub enum Event<'a> {
        Done,
        FormatTable { fd: OwnedFd, size: u32 },
        MainDevice { device: &'a [u8] },
        TrancheDone,
        TrancheTargetDevice { device: &'a [u8] },
        TrancheFormats { indices: &'a [u8] },
        TrancheFlags { flags: u32 },
    }

    pub fn destroy(feedback_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(feedback_id, req::DESTROY)
    }

    pub fn decode<'a>(
        opcode: u16,
        payload: &'a [u8],
        inbound_fds: &mut VecDeque<OwnedFd>,
    ) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::DONE => Ok(Some(Event::Done)),
            evt::FORMAT_TABLE => {
                Ok(Some(Event::FormatTable { fd: r.fd(inbound_fds)?, size: r.u32()? }))
            }
            evt::MAIN_DEVICE => Ok(Some(Event::MainDevice { device: r.array()? })),
            evt::TRANCHE_DONE => Ok(Some(Event::TrancheDone)),
            evt::TRANCHE_TARGET_DEVICE => {
                Ok(Some(Event::TrancheTargetDevice { device: r.array()? }))
            }
            evt::TRANCHE_FORMATS => Ok(Some(Event::TrancheFormats { indices: r.array()? })),
            evt::TRANCHE_FLAGS => Ok(Some(Event::TrancheFlags { flags: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod ext_session_lock_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_session_lock_manager_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const LOCK: u16 = 1;
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }

    pub fn lock(manager_id: u32, lock_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(lock_id);
        b.finish(manager_id, req::LOCK)
    }
}

pub mod ext_session_lock_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_session_lock_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_LOCK_SURFACE: u16 = 1;
        pub const UNLOCK_AND_DESTROY: u16 = 2;
    }

    pub mod evt {
        pub const LOCKED: u16 = 0;
        pub const FINISHED: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Locked,
        Finished,
    }

    pub fn destroy(lock_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(lock_id, req::DESTROY)
    }

    pub fn get_lock_surface(
        lock_id: u32,
        lock_surface_id: u32,
        surface_id: u32,
        output_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(lock_surface_id).u32(surface_id).u32(output_id);
        b.finish(lock_id, req::GET_LOCK_SURFACE)
    }

    pub fn unlock_and_destroy(lock_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(lock_id, req::UNLOCK_AND_DESTROY)
    }

    pub fn decode(opcode: u16, _payload: &[u8]) -> Result<Option<Event>, WireError> {
        match opcode {
            evt::LOCKED => Ok(Some(Event::Locked)),
            evt::FINISHED => Ok(Some(Event::Finished)),
            _ => Ok(None),
        }
    }
}

pub mod ext_session_lock_surface_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_session_lock_surface_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const ACK_CONFIGURE: u16 = 1;
    }

    pub mod evt {
        pub const CONFIGURE: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Configure { serial: u32, width: u32, height: u32 },
    }

    pub fn destroy(lock_surface_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(lock_surface_id, req::DESTROY)
    }

    pub fn ack_configure(lock_surface_id: u32, serial: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(serial);
        b.finish(lock_surface_id, req::ACK_CONFIGURE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CONFIGURE => {
                Ok(Some(Event::Configure { serial: r.u32()?, width: r.u32()?, height: r.u32()? }))
            }
            _ => Ok(None),
        }
    }
}

pub mod ext_foreign_toplevel_list_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_foreign_toplevel_list_v1";

    pub mod req {
        pub const STOP: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub mod evt {
        pub const TOPLEVEL: u16 = 0;
        pub const FINISHED: u16 = 1;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Toplevel { handle_id: u32 },
        Finished,
    }

    pub fn stop(list_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(list_id, req::STOP)
    }

    pub fn destroy(list_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(list_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::TOPLEVEL => Ok(Some(Event::Toplevel { handle_id: r.u32()? })),
            evt::FINISHED => Ok(Some(Event::Finished)),
            _ => Ok(None),
        }
    }
}

pub mod ext_foreign_toplevel_handle_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_foreign_toplevel_handle_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub mod evt {
        pub const CLOSED: u16 = 0;
        pub const DONE: u16 = 1;
        pub const TITLE: u16 = 2;
        pub const APP_ID: u16 = 3;
        pub const IDENTIFIER: u16 = 4;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event<'a> {
        Closed,
        Done,
        Title { title: &'a str },
        AppId { app_id: &'a str },
        Identifier { identifier: &'a str },
    }

    pub fn destroy(handle_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(handle_id, req::DESTROY)
    }

    pub fn decode<'a>(opcode: u16, payload: &'a [u8]) -> Result<Option<Event<'a>>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CLOSED => Ok(Some(Event::Closed)),
            evt::DONE => Ok(Some(Event::Done)),
            evt::TITLE => Ok(Some(Event::Title { title: r.str()? })),
            evt::APP_ID => Ok(Some(Event::AppId { app_id: r.str()? })),
            evt::IDENTIFIER => Ok(Some(Event::Identifier { identifier: r.str()? })),
            _ => Ok(None),
        }
    }
}

pub mod ext_image_capture_source_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_image_capture_source_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub fn destroy(source_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(source_id, req::DESTROY)
    }
}

pub mod ext_foreign_toplevel_image_capture_source_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_foreign_toplevel_image_capture_source_manager_v1";

    pub mod req {
        pub const CREATE_SOURCE: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub fn create_source(
        manager_id: u32,
        source_id: u32,
        toplevel_handle_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(source_id).u32(toplevel_handle_id);
        b.finish(manager_id, req::CREATE_SOURCE)
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }
}

pub mod ext_output_image_capture_source_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_output_image_capture_source_manager_v1";

    pub mod req {
        pub const CREATE_SOURCE: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub fn create_source(manager_id: u32, source_id: u32, output_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(source_id).u32(output_id);
        b.finish(manager_id, req::CREATE_SOURCE)
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }
}

pub mod ext_image_copy_capture_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_image_copy_capture_manager_v1";
    pub const OPTION_PAINT_CURSORS: u32 = 1;

    pub mod req {
        pub const CREATE_SESSION: u16 = 0;
        pub const CREATE_POINTER_CURSOR_SESSION: u16 = 1;
        pub const DESTROY: u16 = 2;
    }

    pub fn create_session(
        manager_id: u32,
        session_id: u32,
        source_id: u32,
        options: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(session_id).u32(source_id).u32(options);
        b.finish(manager_id, req::CREATE_SESSION)
    }

    pub fn create_pointer_cursor_session(
        manager_id: u32,
        id: u32,
        source_id: u32,
        pointer_id: u32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(id).u32(source_id).u32(pointer_id);
        b.finish(manager_id, req::CREATE_POINTER_CURSOR_SESSION)
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }
}

pub mod ext_image_copy_capture_session_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_image_copy_capture_session_v1";

    pub mod req {
        pub const CREATE_FRAME: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub mod evt {
        pub const BUFFER_SIZE: u16 = 0;
        pub const SHM_FORMAT: u16 = 1;
        pub const DMABUF_DEVICE: u16 = 2;
        pub const DMABUF_FORMAT: u16 = 3;
        pub const DONE: u16 = 4;
        pub const STOPPED: u16 = 5;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        BufferSize { width: u32, height: u32 },
        ShmFormat { format: u32 },
        DmabufDevice { device: Vec<u8> },
        DmabufFormat { format: u32, modifiers: Vec<u8> },
        Done,
        Stopped,
    }

    pub fn create_frame(session_id: u32, frame_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(frame_id);
        b.finish(session_id, req::CREATE_FRAME)
    }

    pub fn destroy(session_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(session_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::BUFFER_SIZE => Ok(Some(Event::BufferSize { width: r.u32()?, height: r.u32()? })),
            evt::SHM_FORMAT => Ok(Some(Event::ShmFormat { format: r.u32()? })),
            evt::DMABUF_DEVICE => Ok(Some(Event::DmabufDevice { device: r.array()?.to_vec() })),
            evt::DMABUF_FORMAT => {
                Ok(Some(Event::DmabufFormat { format: r.u32()?, modifiers: r.array()?.to_vec() }))
            }
            evt::DONE => Ok(Some(Event::Done)),
            evt::STOPPED => Ok(Some(Event::Stopped)),
            _ => Ok(None),
        }
    }
}

pub mod ext_image_copy_capture_frame_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_image_copy_capture_frame_v1";
    pub const FAILURE_UNKNOWN: u32 = 0;
    pub const FAILURE_BUFFER_CONSTRAINTS: u32 = 1;
    pub const FAILURE_STOPPED: u32 = 2;

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const ATTACH_BUFFER: u16 = 1;
        pub const DAMAGE_BUFFER: u16 = 2;
        pub const CAPTURE: u16 = 3;
    }

    pub mod evt {
        pub const TRANSFORM: u16 = 0;
        pub const DAMAGE: u16 = 1;
        pub const PRESENTATION_TIME: u16 = 2;
        pub const READY: u16 = 3;
        pub const FAILED: u16 = 4;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Transform { transform: u32 },
        Damage { x: i32, y: i32, width: i32, height: i32 },
        PresentationTime { tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32 },
        Ready,
        Failed { reason: u32 },
    }

    pub fn destroy(frame_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(frame_id, req::DESTROY)
    }

    pub fn attach_buffer(frame_id: u32, buffer_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(buffer_id);
        b.finish(frame_id, req::ATTACH_BUFFER)
    }

    pub fn damage_buffer(frame_id: u32, x: i32, y: i32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(frame_id, req::DAMAGE_BUFFER)
    }

    pub fn capture(frame_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(frame_id, req::CAPTURE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::TRANSFORM => Ok(Some(Event::Transform { transform: r.u32()? })),
            evt::DAMAGE => Ok(Some(Event::Damage {
                x: r.i32()?,
                y: r.i32()?,
                width: r.i32()?,
                height: r.i32()?,
            })),
            evt::PRESENTATION_TIME => Ok(Some(Event::PresentationTime {
                tv_sec_hi: r.u32()?,
                tv_sec_lo: r.u32()?,
                tv_nsec: r.u32()?,
            })),
            evt::READY => Ok(Some(Event::Ready)),
            evt::FAILED => Ok(Some(Event::Failed { reason: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod ext_image_copy_capture_cursor_session_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_image_copy_capture_cursor_session_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_CAPTURE_SESSION: u16 = 1;
    }

    pub mod evt {
        pub const ENTER: u16 = 0;
        pub const LEAVE: u16 = 1;
        pub const POSITION: u16 = 2;
        pub const HOTSPOT: u16 = 3;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Enter,
        Leave,
        Position { x: i32, y: i32 },
        Hotspot { x: i32, y: i32 },
    }

    pub fn destroy(id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(id, req::DESTROY)
    }

    pub fn get_capture_session(id: u32, session_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(session_id);
        b.finish(id, req::GET_CAPTURE_SESSION)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::ENTER => Ok(Some(Event::Enter)),
            evt::LEAVE => Ok(Some(Event::Leave)),
            evt::POSITION => Ok(Some(Event::Position { x: r.i32()?, y: r.i32()? })),
            evt::HOTSPOT => Ok(Some(Event::Hotspot { x: r.i32()?, y: r.i32()? })),
            _ => Ok(None),
        }
    }
}

pub mod xdg_wm_base {
    use super::*;

    pub const INTERFACE: &str = "xdg_wm_base";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const CREATE_POSITIONER: u16 = 1;
        pub const GET_XDG_SURFACE: u16 = 2;
        pub const PONG: u16 = 3;
    }

    pub mod evt {
        pub const PING: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Ping { serial: u32 },
    }

    pub fn destroy(wm_base_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(wm_base_id, req::DESTROY)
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

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::PING => Ok(Some(Event::Ping { serial: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod xdg_surface {
    use super::*;

    pub const INTERFACE: &str = "xdg_surface";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_TOPLEVEL: u16 = 1;
        pub const GET_POPUP: u16 = 2;
        pub const SET_WINDOW_GEOMETRY: u16 = 3;
        pub const ACK_CONFIGURE: u16 = 4;
    }

    pub mod evt {
        pub const CONFIGURE: u16 = 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Configure { serial: u32 },
    }

    pub fn destroy(xdg_surface_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(xdg_surface_id, req::DESTROY)
    }

    pub fn get_toplevel(xdg_surface_id: u32, toplevel_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(toplevel_id);
        b.finish(xdg_surface_id, req::GET_TOPLEVEL)
    }

    pub fn set_window_geometry(
        xdg_surface_id: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(x).i32(y).i32(width).i32(height);
        b.finish(xdg_surface_id, req::SET_WINDOW_GEOMETRY)
    }

    pub fn ack_configure(xdg_surface_id: u32, serial: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(serial);
        b.finish(xdg_surface_id, req::ACK_CONFIGURE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CONFIGURE => Ok(Some(Event::Configure { serial: r.u32()? })),
            _ => Ok(None),
        }
    }
}

pub mod xdg_toplevel {
    use super::*;

    pub const INTERFACE: &str = "xdg_toplevel";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const SET_PARENT: u16 = 1;
        pub const SET_TITLE: u16 = 2;
        pub const SET_APP_ID: u16 = 3;
        pub const SHOW_WINDOW_MENU: u16 = 4;
        pub const MOVE: u16 = 5;
        pub const RESIZE: u16 = 6;
        pub const SET_MAX_SIZE: u16 = 7;
        pub const SET_MIN_SIZE: u16 = 8;
        pub const SET_MAXIMIZED: u16 = 9;
        pub const UNSET_MAXIMIZED: u16 = 10;
        pub const SET_FULLSCREEN: u16 = 11;
        pub const UNSET_FULLSCREEN: u16 = 12;
        pub const SET_MINIMIZED: u16 = 13;
    }

    pub mod evt {
        pub const CONFIGURE: u16 = 0;
        pub const CLOSE: u16 = 1;
        pub const CONFIGURE_BOUNDS: u16 = 2;
        pub const WM_CAPABILITIES: u16 = 3;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        Configure { width: i32, height: i32 },
        Close,
    }

    pub fn destroy(toplevel_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(toplevel_id, req::DESTROY)
    }

    pub fn set_title(toplevel_id: u32, title: &str) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.str(title);
        b.finish(toplevel_id, req::SET_TITLE)
    }

    pub fn set_app_id(toplevel_id: u32, app_id: &str) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.str(app_id);
        b.finish(toplevel_id, req::SET_APP_ID)
    }

    pub fn set_min_size(toplevel_id: u32, width: i32, height: i32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.i32(width).i32(height);
        b.finish(toplevel_id, req::SET_MIN_SIZE)
    }

    pub fn move_surface(toplevel_id: u32, seat_id: u32, serial: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(seat_id).u32(serial);
        b.finish(toplevel_id, req::MOVE)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::CONFIGURE => {
                let width = r.i32()?;
                let height = r.i32()?;
                let _ = r.array()?;
                Ok(Some(Event::Configure { width, height }))
            }
            evt::CLOSE => Ok(Some(Event::Close)),
            evt::CONFIGURE_BOUNDS | evt::WM_CAPABILITIES => Ok(None),
            _ => Ok(None),
        }
    }
}

pub mod zwp_idle_inhibit_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwp_idle_inhibit_manager_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const CREATE_INHIBITOR: u16 = 1;
    }

    pub fn destroy(manager_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(manager_id, req::DESTROY)
    }

    pub fn create_inhibitor(manager_id: u32, inhibitor_id: u32, surface_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(inhibitor_id).u32(surface_id);
        b.finish(manager_id, req::CREATE_INHIBITOR)
    }
}

pub mod zwp_idle_inhibitor_v1 {
    use super::*;

    pub const INTERFACE: &str = "zwp_idle_inhibitor_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub fn destroy(inhibitor_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(inhibitor_id, req::DESTROY)
    }
}

pub mod ext_data_control_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_data_control_manager_v1";

    pub mod req {
        pub const CREATE_DATA_SOURCE: u16 = 0;
        pub const GET_DATA_DEVICE: u16 = 1;
        pub const DESTROY: u16 = 2;
    }

    pub fn create_data_source(mgr: u32, id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(id);
        b.finish(mgr, req::CREATE_DATA_SOURCE)
    }

    pub fn get_data_device(mgr: u32, id: u32, seat: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(id).u32(seat);
        b.finish(mgr, req::GET_DATA_DEVICE)
    }

    pub fn destroy(mgr: u32) -> EncodedMessage {
        MsgBuilder::new().finish(mgr, req::DESTROY)
    }
}

pub mod ext_data_control_device_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_data_control_device_v1";

    pub mod req {
        pub const SET_SELECTION: u16 = 0;
        pub const DESTROY: u16 = 1;
        pub const SET_PRIMARY_SELECTION: u16 = 2;
    }

    pub mod evt {
        pub const DATA_OFFER: u16 = 0;
        pub const SELECTION: u16 = 1;
        pub const FINISHED: u16 = 2;
        pub const PRIMARY_SELECTION: u16 = 3;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        DataOffer { id: u32 },
        Selection { id: Option<u32> },
        Finished,
        PrimarySelection { id: Option<u32> },
    }

    pub fn set_selection(dev: u32, source: Option<u32>) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(source.unwrap_or(0));
        b.finish(dev, req::SET_SELECTION)
    }

    pub fn destroy(dev: u32) -> EncodedMessage {
        MsgBuilder::new().finish(dev, req::DESTROY)
    }

    pub fn set_primary_selection(dev: u32, source: Option<u32>) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(source.unwrap_or(0));
        b.finish(dev, req::SET_PRIMARY_SELECTION)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::DATA_OFFER => Ok(Some(Event::DataOffer { id: r.u32()? })),
            evt::SELECTION => {
                let raw = r.u32()?;
                Ok(Some(Event::Selection { id: (raw != 0).then_some(raw) }))
            }
            evt::FINISHED => Ok(Some(Event::Finished)),
            evt::PRIMARY_SELECTION => {
                let raw = r.u32()?;
                Ok(Some(Event::PrimarySelection { id: (raw != 0).then_some(raw) }))
            }
            _ => Ok(None),
        }
    }
}

pub mod ext_data_control_offer_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_data_control_offer_v1";

    pub mod req {
        pub const RECEIVE: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub mod evt {
        pub const OFFER: u16 = 0;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        Offer { mime_type: String },
    }

    pub fn receive(
        offer: u32,
        mime_type: &str,
        fd: &impl AsFd,
    ) -> Result<EncodedMessage, WireError> {
        let mut b = MsgBuilder::new();
        b.str(mime_type);
        b.fd(fd)?;
        Ok(b.finish(offer, req::RECEIVE))
    }

    pub fn destroy(offer: u32) -> EncodedMessage {
        MsgBuilder::new().finish(offer, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::OFFER => Ok(Some(Event::Offer { mime_type: r.str()?.to_string() })),
            _ => Ok(None),
        }
    }
}

pub mod ext_data_control_source_v1 {
    use super::*;

    pub const INTERFACE: &str = "ext_data_control_source_v1";

    pub mod req {
        pub const OFFER: u16 = 0;
        pub const DESTROY: u16 = 1;
    }

    pub mod evt {
        pub const SEND: u16 = 0;
        pub const CANCELLED: u16 = 1;
    }

    #[derive(Debug)]
    pub enum Event {
        Send { mime_type: String, fd: OwnedFd },
        Cancelled,
    }

    pub fn offer(source: u32, mime_type: &str) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.str(mime_type);
        b.finish(source, req::OFFER)
    }

    pub fn destroy(source: u32) -> EncodedMessage {
        MsgBuilder::new().finish(source, req::DESTROY)
    }

    pub fn decode(
        opcode: u16,
        payload: &[u8],
        inbound_fds: &mut VecDeque<OwnedFd>,
    ) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::SEND => {
                Ok(Some(Event::Send { mime_type: r.str()?.to_string(), fd: r.fd(inbound_fds)? }))
            }
            evt::CANCELLED => Ok(Some(Event::Cancelled)),
            _ => Ok(None),
        }
    }
}

pub mod xdg_activation_v1 {
    use super::*;

    pub const INTERFACE: &str = "xdg_activation_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_ACTIVATION_TOKEN: u16 = 1;
        pub const ACTIVATE: u16 = 2;
    }

    pub fn destroy(mgr_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(mgr_id, req::DESTROY)
    }

    pub fn get_activation_token(mgr_id: u32, token_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(token_id);
        b.finish(mgr_id, req::GET_ACTIVATION_TOKEN)
    }

    pub fn activate(mgr_id: u32, token: &str, surface_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.str(token);
        b.u32(surface_id);
        b.finish(mgr_id, req::ACTIVATE)
    }
}

pub mod xdg_activation_token_v1 {
    use super::*;

    pub const INTERFACE: &str = "xdg_activation_token_v1";

    pub mod req {
        pub const SET_SERIAL: u16 = 0;
        pub const SET_APP_ID: u16 = 1;
        pub const SET_SURFACE: u16 = 2;
        pub const COMMIT: u16 = 3;
        pub const DESTROY: u16 = 4;
    }

    pub mod evt {
        pub const DONE: u16 = 0;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        Done { token: String },
    }

    pub fn set_serial(token_id: u32, serial: u32, seat_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(serial);
        b.u32(seat_id);
        b.finish(token_id, req::SET_SERIAL)
    }

    pub fn set_app_id(token_id: u32, app_id: &str) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.str(app_id);
        b.finish(token_id, req::SET_APP_ID)
    }

    pub fn set_surface(token_id: u32, surface_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(surface_id);
        b.finish(token_id, req::SET_SURFACE)
    }

    pub fn commit(token_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(token_id, req::COMMIT)
    }

    pub fn destroy(token_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(token_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::DONE => Ok(Some(Event::Done { token: r.str()?.to_string() })),
            _ => Ok(None),
        }
    }
}

pub mod zxdg_output_manager_v1 {
    use super::*;

    pub const INTERFACE: &str = "zxdg_output_manager_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
        pub const GET_XDG_OUTPUT: u16 = 1;
    }

    pub fn destroy(mgr_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(mgr_id, req::DESTROY)
    }

    pub fn get_xdg_output(mgr_id: u32, xdg_output_id: u32, output_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(xdg_output_id);
        b.u32(output_id);
        b.finish(mgr_id, req::GET_XDG_OUTPUT)
    }
}

pub mod zxdg_output_v1 {
    use super::*;

    pub const INTERFACE: &str = "zxdg_output_v1";

    pub mod req {
        pub const DESTROY: u16 = 0;
    }

    pub mod evt {
        pub const LOGICAL_POSITION: u16 = 0;
        pub const LOGICAL_SIZE: u16 = 1;
        pub const DONE: u16 = 2;
        pub const NAME: u16 = 3;
        pub const DESCRIPTION: u16 = 4;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        LogicalPosition { x: i32, y: i32 },
        LogicalSize { width: i32, height: i32 },
        Done,
        Name { name: String },
        Description { description: String },
    }

    pub fn destroy(xdg_output_id: u32) -> EncodedMessage {
        MsgBuilder::new().finish(xdg_output_id, req::DESTROY)
    }

    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Option<Event>, WireError> {
        let mut r = MsgReader::new(payload);
        match opcode {
            evt::LOGICAL_POSITION => Ok(Some(Event::LogicalPosition { x: r.i32()?, y: r.i32()? })),
            evt::LOGICAL_SIZE => Ok(Some(Event::LogicalSize { width: r.i32()?, height: r.i32()? })),
            evt::DONE => Ok(Some(Event::Done)),
            evt::NAME => Ok(Some(Event::Name { name: r.str()?.to_string() })),
            evt::DESCRIPTION => Ok(Some(Event::Description { description: r.str()?.to_string() })),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_encodes_registry_bind_layer_surface_fractional_scale_and_cursor_shape() {
        // wl_registry::bind untyped new_id wire encoding:
        // name: u32, interface: &str, version: u32, new_id: u32
        let bind_msg = wl_registry::bind(2, 7, "wl_compositor", 4, 10);
        assert_eq!(u32::from_ne_bytes(bind_msg.bytes[0..4].try_into().unwrap()), 2);
        let word1 = u32::from_ne_bytes(bind_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, wl_registry::req::BIND);
        let mut r = MsgReader::new(&bind_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 7);
        assert_eq!(r.str().unwrap(), "wl_compositor");
        assert_eq!(r.u32().unwrap(), 4);
        assert_eq!(r.u32().unwrap(), 10);
        assert_eq!(r.remaining(), 0);

        // zwlr_layer_shell_v1::get_layer_surface & zwlr_layer_surface_v1 requests
        let layer_msg = zwlr_layer_shell_v1::get_layer_surface(
            11,
            12,
            13,
            Some(14),
            zwlr_layer_shell_v1::LAYER_TOP,
            "tema-shell-bar",
        );
        let word1 = u32::from_ne_bytes(layer_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        let mut r = MsgReader::new(&layer_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.u32().unwrap(), 13);
        assert_eq!(r.u32().unwrap(), 14);
        assert_eq!(r.u32().unwrap(), 2);
        assert_eq!(r.str().unwrap(), "tema-shell-bar");
        assert_eq!(r.remaining(), 0);

        let anchor_msg =
            zwlr_layer_surface_v1::set_anchor(12, Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        let word1 = u32::from_ne_bytes(anchor_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwlr_layer_surface_v1::req::SET_ANCHOR);
        let mut r = MsgReader::new(&anchor_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 2 | 4 | 8);

        let ack_msg = zwlr_layer_surface_v1::ack_configure(12, 999);
        let word1 = u32::from_ne_bytes(ack_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, 6);
        let mut r = MsgReader::new(&ack_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 999);

        // wp_fractional_scale_manager_v1::get_fractional_scale
        let fs_msg = wp_fractional_scale_manager_v1::get_fractional_scale(15, 16, 13);
        let word1 = u32::from_ne_bytes(fs_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&fs_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 16);
        assert_eq!(r.u32().unwrap(), 13);

        // wp_cursor_shape_device_v1::set_shape & SHAPE_POINTER == 4
        assert_eq!(wp_cursor_shape_device_v1::SHAPE_DEFAULT, 1);
        assert_eq!(wp_cursor_shape_device_v1::SHAPE_POINTER, 4);
        assert_eq!(wp_cursor_shape_device_v1::SHAPE_TEXT, 9);
        assert_eq!(wp_cursor_shape_device_v1::SHAPE_GRABBING, 17);
        let cs_msg =
            wp_cursor_shape_device_v1::set_shape(17, 555, wp_cursor_shape_device_v1::SHAPE_POINTER);
        let word1 = u32::from_ne_bytes(cs_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&cs_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 555);
        assert_eq!(r.u32().unwrap(), 4);
    }

    #[test]
    fn proto_decodes_events_and_ignores_unknown_opcodes() {
        let mut b = MsgBuilder::new();
        b.u32(42).u32(1920).u32(38);
        let cfg = b.finish(12, zwlr_layer_surface_v1::evt::CONFIGURE);
        assert_eq!(
            zwlr_layer_surface_v1::decode(0, &cfg.bytes[8..]).unwrap(),
            Some(zwlr_layer_surface_v1::Event::Configure { serial: 42, width: 1920, height: 38 })
        );
        assert_eq!(zwlr_layer_surface_v1::decode(99, &[]).unwrap(), None);

        let mut b = MsgBuilder::new();
        b.u32(180);
        let fs = b.finish(16, wp_fractional_scale_v1::evt::PREFERRED_SCALE);
        assert_eq!(
            wp_fractional_scale_v1::decode(0, &fs.bytes[8..]).unwrap(),
            Some(wp_fractional_scale_v1::Event::PreferredScale { scale_120: 180 })
        );
    }

    #[test]
    fn proto_encodes_dmabuf_feedback_and_buffer_params() {
        use {
            nix::sys::memfd::{memfd_create, MFdFlags},
            std::ffi::CStr,
        };

        // zwp_linux_dmabuf_v1 requests
        let cp = zwp_linux_dmabuf_v1::create_params(20, 21);
        let word1 = u32::from_ne_bytes(cp.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_dmabuf_v1::req::CREATE_PARAMS);
        let mut r = MsgReader::new(&cp.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 21);
        assert_eq!(r.remaining(), 0);

        let gdf = zwp_linux_dmabuf_v1::get_default_feedback(20, 22);
        let word1 = u32::from_ne_bytes(gdf.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_dmabuf_v1::req::GET_DEFAULT_FEEDBACK);
        let mut r = MsgReader::new(&gdf.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 22);
        assert_eq!(r.remaining(), 0);

        let gsf = zwp_linux_dmabuf_v1::get_surface_feedback(20, 23, 9);
        let word1 = u32::from_ne_bytes(gsf.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_dmabuf_v1::req::GET_SURFACE_FEEDBACK);
        let mut r = MsgReader::new(&gsf.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 23);
        assert_eq!(r.u32().unwrap(), 9);
        assert_eq!(r.remaining(), 0);

        // zwp_linux_buffer_params_v1::add & create_immed & set_sampling_device
        let fd = memfd_create(
            CStr::from_bytes_with_nul(b"dmabuf-proto\0").unwrap(),
            MFdFlags::MFD_CLOEXEC,
        )
        .unwrap();
        let add_msg =
            zwp_linux_buffer_params_v1::add(21, &fd, 0, 64, 4096, 0x0200_0000, 0x0000_0001)
                .unwrap();
        assert_eq!(add_msg.fds.len(), 1);
        let word1 = u32::from_ne_bytes(add_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_buffer_params_v1::req::ADD);
        let mut r = MsgReader::new(&add_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 0);
        assert_eq!(r.u32().unwrap(), 64);
        assert_eq!(r.u32().unwrap(), 4096);
        assert_eq!(r.u32().unwrap(), 0x0200_0000);
        assert_eq!(r.u32().unwrap(), 0x0000_0001);
        assert_eq!(r.remaining(), 0);

        let ci = zwp_linux_buffer_params_v1::create_immed(21, 24, 1920, 38, DRM_FORMAT_ARGB8888, 0);
        let word1 = u32::from_ne_bytes(ci.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_buffer_params_v1::req::CREATE_IMMED);
        let mut r = MsgReader::new(&ci.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 24);
        assert_eq!(r.i32().unwrap(), 1920);
        assert_eq!(r.i32().unwrap(), 38);
        assert_eq!(r.u32().unwrap(), DRM_FORMAT_ARGB8888);
        assert_eq!(r.u32().unwrap(), 0);
        assert_eq!(r.remaining(), 0);

        let dev_bytes = (0xE200_u64 as libc::dev_t).to_ne_bytes();
        let ssd = zwp_linux_buffer_params_v1::set_sampling_device(21, &dev_bytes);
        let word1 = u32::from_ne_bytes(ssd.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_linux_buffer_params_v1::req::SET_SAMPLING_DEVICE);
        let mut r = MsgReader::new(&ssd.bytes[8..]);
        assert_eq!(r.array().unwrap(), &dev_bytes);
        assert_eq!(r.remaining(), 0);

        // zwp_linux_buffer_params_v1::decode
        let mut b = MsgBuilder::new();
        b.u32(24);
        let created = b.finish(21, zwp_linux_buffer_params_v1::evt::CREATED);
        assert_eq!(
            zwp_linux_buffer_params_v1::decode(
                zwp_linux_buffer_params_v1::evt::CREATED,
                &created.bytes[8..],
            )
            .unwrap(),
            Some(zwp_linux_buffer_params_v1::Event::Created { buffer_id: 24 })
        );
        assert_eq!(
            zwp_linux_buffer_params_v1::decode(zwp_linux_buffer_params_v1::evt::FAILED, &[])
                .unwrap(),
            Some(zwp_linux_buffer_params_v1::Event::Failed)
        );
        assert_eq!(zwp_linux_buffer_params_v1::decode(99, &[]).unwrap(), None);

        // zwp_linux_dmabuf_feedback_v1::decode
        let mut inbound_fds = VecDeque::new();
        inbound_fds.push_back(fd);
        let mut ft = MsgBuilder::new();
        ft.u32(32);
        let ft_msg = ft.finish(22, zwp_linux_dmabuf_feedback_v1::evt::FORMAT_TABLE);
        match zwp_linux_dmabuf_feedback_v1::decode(
            zwp_linux_dmabuf_feedback_v1::evt::FORMAT_TABLE,
            &ft_msg.bytes[8..],
            &mut inbound_fds,
        )
        .unwrap()
        {
            Some(zwp_linux_dmabuf_feedback_v1::Event::FormatTable { size, .. }) => {
                assert_eq!(size, 32);
            }
            other => panic!("unexpected format_table decode: {other:?}"),
        }
        assert!(inbound_fds.is_empty());

        let mut flags_msg = MsgBuilder::new();
        flags_msg.u32(zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SAMPLING);
        let flags_msg = flags_msg.finish(22, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FLAGS);
        assert!(matches!(
            zwp_linux_dmabuf_feedback_v1::decode(
                zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FLAGS,
                &flags_msg.bytes[8..],
                &mut inbound_fds,
            )
            .unwrap(),
            Some(zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags {
                flags: zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SAMPLING
            })
        ));
    }

    #[test]
    fn proto_encodes_ext_session_lock_requests() {
        let destroy_mgr = ext_session_lock_manager_v1::destroy(30);
        let word1 = u32::from_ne_bytes(destroy_mgr.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_manager_v1::req::DESTROY);
        assert_eq!(destroy_mgr.bytes.len(), 8);

        let lock_msg = ext_session_lock_manager_v1::lock(30, 31);
        assert_eq!(u32::from_ne_bytes(lock_msg.bytes[0..4].try_into().unwrap()), 30);
        let word1 = u32::from_ne_bytes(lock_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_manager_v1::req::LOCK);
        let mut r = MsgReader::new(&lock_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 31);
        assert_eq!(r.remaining(), 0);

        let destroy_lock = ext_session_lock_v1::destroy(31);
        let word1 = u32::from_ne_bytes(destroy_lock.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_v1::req::DESTROY);

        let gls = ext_session_lock_v1::get_lock_surface(31, 32, 33, 34);
        assert_eq!(u32::from_ne_bytes(gls.bytes[0..4].try_into().unwrap()), 31);
        let word1 = u32::from_ne_bytes(gls.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_v1::req::GET_LOCK_SURFACE);
        let mut r = MsgReader::new(&gls.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 32);
        assert_eq!(r.u32().unwrap(), 33);
        assert_eq!(r.u32().unwrap(), 34);
        assert_eq!(r.remaining(), 0);

        let unlock = ext_session_lock_v1::unlock_and_destroy(31);
        let word1 = u32::from_ne_bytes(unlock.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_v1::req::UNLOCK_AND_DESTROY);

        assert_eq!(
            ext_session_lock_v1::decode(0, &[]).unwrap(),
            Some(ext_session_lock_v1::Event::Locked)
        );
        assert_eq!(
            ext_session_lock_v1::decode(1, &[]).unwrap(),
            Some(ext_session_lock_v1::Event::Finished)
        );
        assert_eq!(ext_session_lock_v1::decode(99, &[]).unwrap(), None);

        let ack = ext_session_lock_surface_v1::ack_configure(32, 777);
        let word1 = u32::from_ne_bytes(ack.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_surface_v1::req::ACK_CONFIGURE);
        let mut r = MsgReader::new(&ack.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 777);
        assert_eq!(r.remaining(), 0);

        let destroy_ls = ext_session_lock_surface_v1::destroy(32);
        let word1 = u32::from_ne_bytes(destroy_ls.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_session_lock_surface_v1::req::DESTROY);

        let mut cfg = MsgBuilder::new();
        cfg.u32(888).u32(1920).u32(1080);
        let cfg_msg = cfg.finish(32, ext_session_lock_surface_v1::evt::CONFIGURE);
        assert_eq!(
            ext_session_lock_surface_v1::decode(0, &cfg_msg.bytes[8..]).unwrap(),
            Some(ext_session_lock_surface_v1::Event::Configure {
                serial: 888,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(ext_session_lock_surface_v1::decode(99, &[]).unwrap(), None);
    }

    #[test]
    fn proto_encodes_and_decodes_foreign_toplevel_and_copy_capture() {
        // ext_foreign_toplevel_list_v1 requests & events
        let stop_msg = ext_foreign_toplevel_list_v1::stop(40);
        let word1 = u32::from_ne_bytes(stop_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_foreign_toplevel_list_v1::req::STOP);
        let destroy_list = ext_foreign_toplevel_list_v1::destroy(40);
        let word1 = u32::from_ne_bytes(destroy_list.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_foreign_toplevel_list_v1::req::DESTROY);

        let mut b = MsgBuilder::new();
        b.u32(0xff00_0001);
        let top_evt = b.finish(40, ext_foreign_toplevel_list_v1::evt::TOPLEVEL);
        assert_eq!(
            ext_foreign_toplevel_list_v1::decode(
                ext_foreign_toplevel_list_v1::evt::TOPLEVEL,
                &top_evt.bytes[8..],
            )
            .unwrap(),
            Some(ext_foreign_toplevel_list_v1::Event::Toplevel { handle_id: 0xff00_0001 })
        );
        assert_eq!(
            ext_foreign_toplevel_list_v1::decode(ext_foreign_toplevel_list_v1::evt::FINISHED, &[],)
                .unwrap(),
            Some(ext_foreign_toplevel_list_v1::Event::Finished)
        );
        assert_eq!(ext_foreign_toplevel_list_v1::decode(99, &[]).unwrap(), None);

        // ext_foreign_toplevel_handle_v1 requests & events
        let destroy_handle = ext_foreign_toplevel_handle_v1::destroy(0xff00_0001);
        let word1 = u32::from_ne_bytes(destroy_handle.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_foreign_toplevel_handle_v1::req::DESTROY);

        assert_eq!(
            ext_foreign_toplevel_handle_v1::decode(
                ext_foreign_toplevel_handle_v1::evt::CLOSED,
                &[],
            )
            .unwrap(),
            Some(ext_foreign_toplevel_handle_v1::Event::Closed)
        );
        assert_eq!(
            ext_foreign_toplevel_handle_v1::decode(ext_foreign_toplevel_handle_v1::evt::DONE, &[],)
                .unwrap(),
            Some(ext_foreign_toplevel_handle_v1::Event::Done)
        );

        let mut b = MsgBuilder::new();
        b.str("Alacritty");
        let title_evt = b.finish(0xff00_0001, ext_foreign_toplevel_handle_v1::evt::TITLE);
        assert_eq!(
            ext_foreign_toplevel_handle_v1::decode(
                ext_foreign_toplevel_handle_v1::evt::TITLE,
                &title_evt.bytes[8..],
            )
            .unwrap(),
            Some(ext_foreign_toplevel_handle_v1::Event::Title { title: "Alacritty" })
        );

        let mut b = MsgBuilder::new();
        b.str("org.alacritty.Alacritty");
        let app_evt = b.finish(0xff00_0001, ext_foreign_toplevel_handle_v1::evt::APP_ID);
        assert_eq!(
            ext_foreign_toplevel_handle_v1::decode(
                ext_foreign_toplevel_handle_v1::evt::APP_ID,
                &app_evt.bytes[8..],
            )
            .unwrap(),
            Some(ext_foreign_toplevel_handle_v1::Event::AppId {
                app_id: "org.alacritty.Alacritty",
            })
        );

        let mut b = MsgBuilder::new();
        b.str("win-42-gen-1");
        let id_evt = b.finish(0xff00_0001, ext_foreign_toplevel_handle_v1::evt::IDENTIFIER);
        assert_eq!(
            ext_foreign_toplevel_handle_v1::decode(
                ext_foreign_toplevel_handle_v1::evt::IDENTIFIER,
                &id_evt.bytes[8..],
            )
            .unwrap(),
            Some(ext_foreign_toplevel_handle_v1::Event::Identifier { identifier: "win-42-gen-1" })
        );
        assert_eq!(ext_foreign_toplevel_handle_v1::decode(99, &[]).unwrap(), None);

        // ext_foreign_toplevel_image_capture_source_manager_v1 & ext_image_capture_source_v1
        let cs_msg = ext_foreign_toplevel_image_capture_source_manager_v1::create_source(
            41,
            42,
            0xff00_0001,
        );
        let word1 = u32::from_ne_bytes(cs_msg.bytes[4..8].try_into().unwrap());
        assert_eq!(
            (word1 & 0xFFFF) as u16,
            ext_foreign_toplevel_image_capture_source_manager_v1::req::CREATE_SOURCE
        );
        let mut r = MsgReader::new(&cs_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.u32().unwrap(), 0xff00_0001);
        assert_eq!(r.remaining(), 0);

        let destroy_src_mgr = ext_foreign_toplevel_image_capture_source_manager_v1::destroy(41);
        assert_eq!(
            (u32::from_ne_bytes(destroy_src_mgr.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_foreign_toplevel_image_capture_source_manager_v1::req::DESTROY
        );
        let destroy_src = ext_image_capture_source_v1::destroy(42);
        assert_eq!(
            (u32::from_ne_bytes(destroy_src.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_capture_source_v1::req::DESTROY
        );

        // ext_image_copy_capture_manager_v1
        let sess_msg = ext_image_copy_capture_manager_v1::create_session(43, 44, 42, 0);
        let word1 = u32::from_ne_bytes(sess_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_image_copy_capture_manager_v1::req::CREATE_SESSION);
        let mut r = MsgReader::new(&sess_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 44);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.u32().unwrap(), 0);
        assert_eq!(r.remaining(), 0);

        let destroy_cap_mgr = ext_image_copy_capture_manager_v1::destroy(43);
        assert_eq!(
            (u32::from_ne_bytes(destroy_cap_mgr.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_manager_v1::req::DESTROY
        );

        // ext_image_copy_capture_session_v1 requests & events
        let cf_msg = ext_image_copy_capture_session_v1::create_frame(44, 45);
        assert_eq!(
            (u32::from_ne_bytes(cf_msg.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_session_v1::req::CREATE_FRAME
        );
        assert_eq!(MsgReader::new(&cf_msg.bytes[8..]).u32().unwrap(), 45);

        let destroy_sess = ext_image_copy_capture_session_v1::destroy(44);
        assert_eq!(
            (u32::from_ne_bytes(destroy_sess.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_session_v1::req::DESTROY
        );

        let mut b = MsgBuilder::new();
        b.u32(640).u32(360);
        let bs = b.finish(44, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE);
        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::BUFFER_SIZE,
                &bs.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::BufferSize { width: 640, height: 360 })
        );

        let mut b = MsgBuilder::new();
        b.u32(wl_shm::FORMAT_ARGB8888);
        let sf = b.finish(44, ext_image_copy_capture_session_v1::evt::SHM_FORMAT);
        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::SHM_FORMAT,
                &sf.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: wl_shm::FORMAT_ARGB8888,
            })
        );

        let mut b = MsgBuilder::new();
        b.array(&[1, 2, 3, 4]);
        let dd = b.finish(44, ext_image_copy_capture_session_v1::evt::DMABUF_DEVICE);
        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::DMABUF_DEVICE,
                &dd.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::DmabufDevice {
                device: vec![1, 2, 3, 4],
            })
        );

        let mut b = MsgBuilder::new();
        b.u32(DRM_FORMAT_ARGB8888).array(&[0, 0, 0, 0, 0, 0, 0, 0]);
        let df = b.finish(44, ext_image_copy_capture_session_v1::evt::DMABUF_FORMAT);
        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::DMABUF_FORMAT,
                &df.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::DmabufFormat {
                format: DRM_FORMAT_ARGB8888,
                modifiers: vec![0; 8],
            })
        );

        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::DONE,
                &[],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::Done)
        );
        assert_eq!(
            ext_image_copy_capture_session_v1::decode(
                ext_image_copy_capture_session_v1::evt::STOPPED,
                &[],
            )
            .unwrap(),
            Some(ext_image_copy_capture_session_v1::Event::Stopped)
        );
        assert_eq!(ext_image_copy_capture_session_v1::decode(99, &[]).unwrap(), None);

        // ext_image_copy_capture_frame_v1 requests & events
        let ab = ext_image_copy_capture_frame_v1::attach_buffer(45, 46);
        assert_eq!(
            (u32::from_ne_bytes(ab.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_frame_v1::req::ATTACH_BUFFER
        );
        assert_eq!(MsgReader::new(&ab.bytes[8..]).u32().unwrap(), 46);

        let db = ext_image_copy_capture_frame_v1::damage_buffer(45, 1, 2, 638, 356);
        assert_eq!(
            (u32::from_ne_bytes(db.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_frame_v1::req::DAMAGE_BUFFER
        );
        let mut r = MsgReader::new(&db.bytes[8..]);
        assert_eq!(
            (r.i32().unwrap(), r.i32().unwrap(), r.i32().unwrap(), r.i32().unwrap()),
            (1, 2, 638, 356)
        );

        let cap = ext_image_copy_capture_frame_v1::capture(45);
        assert_eq!(
            (u32::from_ne_bytes(cap.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_frame_v1::req::CAPTURE
        );
        let destroy_frame = ext_image_copy_capture_frame_v1::destroy(45);
        assert_eq!(
            (u32::from_ne_bytes(destroy_frame.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_image_copy_capture_frame_v1::req::DESTROY
        );

        let mut b = MsgBuilder::new();
        b.u32(3);
        let tr = b.finish(45, ext_image_copy_capture_frame_v1::evt::TRANSFORM);
        assert_eq!(
            ext_image_copy_capture_frame_v1::decode(
                ext_image_copy_capture_frame_v1::evt::TRANSFORM,
                &tr.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_frame_v1::Event::Transform { transform: 3 })
        );

        let mut b = MsgBuilder::new();
        b.i32(4).i32(8).i32(100).i32(200);
        let dmg = b.finish(45, ext_image_copy_capture_frame_v1::evt::DAMAGE);
        assert_eq!(
            ext_image_copy_capture_frame_v1::decode(
                ext_image_copy_capture_frame_v1::evt::DAMAGE,
                &dmg.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_frame_v1::Event::Damage {
                x: 4,
                y: 8,
                width: 100,
                height: 200,
            })
        );

        let mut b = MsgBuilder::new();
        b.u32(1).u32(2).u32(3456);
        let pt = b.finish(45, ext_image_copy_capture_frame_v1::evt::PRESENTATION_TIME);
        assert_eq!(
            ext_image_copy_capture_frame_v1::decode(
                ext_image_copy_capture_frame_v1::evt::PRESENTATION_TIME,
                &pt.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi: 1,
                tv_sec_lo: 2,
                tv_nsec: 3456,
            })
        );

        assert_eq!(
            ext_image_copy_capture_frame_v1::decode(
                ext_image_copy_capture_frame_v1::evt::READY,
                &[],
            )
            .unwrap(),
            Some(ext_image_copy_capture_frame_v1::Event::Ready)
        );

        let mut b = MsgBuilder::new();
        b.u32(ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS);
        let failed = b.finish(45, ext_image_copy_capture_frame_v1::evt::FAILED);
        assert_eq!(
            ext_image_copy_capture_frame_v1::decode(
                ext_image_copy_capture_frame_v1::evt::FAILED,
                &failed.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_frame_v1::Event::Failed {
                reason: ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS,
            })
        );
        assert_eq!(ext_image_copy_capture_frame_v1::decode(99, &[]).unwrap(), None);
    }

    #[test]
    fn proto_encodes_output_image_capture_source_manager() {
        assert_eq!(wl_pointer::BTN_RIGHT, 0x111);
        assert_eq!(wp_cursor_shape_device_v1::SHAPE_CROSSHAIR, 8);
        assert_eq!(
            ext_output_image_capture_source_manager_v1::INTERFACE,
            "ext_output_image_capture_source_manager_v1"
        );

        let cs_msg = ext_output_image_capture_source_manager_v1::create_source(51, 52, 7);
        let word1 = u32::from_ne_bytes(cs_msg.bytes[4..8].try_into().unwrap());
        assert_eq!(
            (word1 & 0xFFFF) as u16,
            ext_output_image_capture_source_manager_v1::req::CREATE_SOURCE
        );
        let mut r = MsgReader::new(&cs_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 52);
        assert_eq!(r.u32().unwrap(), 7);
        assert_eq!(r.remaining(), 0);

        let destroy_msg = ext_output_image_capture_source_manager_v1::destroy(51);
        let word1 = u32::from_ne_bytes(destroy_msg.bytes[4..8].try_into().unwrap());
        assert_eq!(
            (word1 & 0xFFFF) as u16,
            ext_output_image_capture_source_manager_v1::req::DESTROY
        );
        assert_eq!(MsgReader::new(&destroy_msg.bytes[8..]).remaining(), 0);
    }

    #[test]
    fn xdg_shell_roundtrip_wire_encoding() {
        // xdg_wm_base::ping decode & xdg_wm_base::pong encode
        let mut b = MsgBuilder::new();
        b.u32(42);
        let ping_msg = b.finish(10, xdg_wm_base::evt::PING);
        assert_eq!(
            xdg_wm_base::decode(xdg_wm_base::evt::PING, &ping_msg.bytes[8..]).unwrap(),
            Some(xdg_wm_base::Event::Ping { serial: 42 })
        );
        assert_eq!(xdg_wm_base::decode(99, &[]).unwrap(), None);

        let pong_msg = xdg_wm_base::pong(10, 42);
        let word1 = u32::from_ne_bytes(pong_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_wm_base::req::PONG);
        let mut r = MsgReader::new(&pong_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.remaining(), 0);

        let get_surf_msg = xdg_wm_base::get_xdg_surface(10, 11, 12);
        let word1 = u32::from_ne_bytes(get_surf_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_wm_base::req::GET_XDG_SURFACE);
        let mut r = MsgReader::new(&get_surf_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 11);
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.remaining(), 0);

        // xdg_surface::configure decode & ack_configure / get_toplevel / set_window_geometry / destroy encode
        let mut b = MsgBuilder::new();
        b.u32(77);
        let surf_cfg = b.finish(11, xdg_surface::evt::CONFIGURE);
        assert_eq!(
            xdg_surface::decode(xdg_surface::evt::CONFIGURE, &surf_cfg.bytes[8..]).unwrap(),
            Some(xdg_surface::Event::Configure { serial: 77 })
        );
        assert_eq!(xdg_surface::decode(99, &[]).unwrap(), None);

        let ack_msg = xdg_surface::ack_configure(11, 77);
        let word1 = u32::from_ne_bytes(ack_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_surface::req::ACK_CONFIGURE);
        let mut r = MsgReader::new(&ack_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 77);
        assert_eq!(r.remaining(), 0);

        let get_tl_msg = xdg_surface::get_toplevel(11, 13);
        let word1 = u32::from_ne_bytes(get_tl_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_surface::req::GET_TOPLEVEL);
        let mut r = MsgReader::new(&get_tl_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 13);
        assert_eq!(r.remaining(), 0);

        let geom_msg = xdg_surface::set_window_geometry(11, 10, 20, 920, 640);
        let word1 = u32::from_ne_bytes(geom_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_surface::req::SET_WINDOW_GEOMETRY);
        let mut r = MsgReader::new(&geom_msg.bytes[8..]);
        assert_eq!(r.i32().unwrap(), 10);
        assert_eq!(r.i32().unwrap(), 20);
        assert_eq!(r.i32().unwrap(), 920);
        assert_eq!(r.i32().unwrap(), 640);
        assert_eq!(r.remaining(), 0);

        // xdg_toplevel::configure (with non-empty states array) & close
        let mut states = Vec::new();
        states.extend_from_slice(&4u32.to_ne_bytes()); // activated
        states.extend_from_slice(&1u32.to_ne_bytes()); // maximized
        let mut b = MsgBuilder::new();
        b.i32(920).i32(640).array(&states);
        let tl_cfg = b.finish(13, xdg_toplevel::evt::CONFIGURE);
        assert_eq!(
            xdg_toplevel::decode(xdg_toplevel::evt::CONFIGURE, &tl_cfg.bytes[8..]).unwrap(),
            Some(xdg_toplevel::Event::Configure { width: 920, height: 640 })
        );

        let tl_close = MsgBuilder::new().finish(13, xdg_toplevel::evt::CLOSE);
        assert_eq!(
            xdg_toplevel::decode(xdg_toplevel::evt::CLOSE, &tl_close.bytes[8..]).unwrap(),
            Some(xdg_toplevel::Event::Close)
        );
        assert_eq!(xdg_toplevel::decode(xdg_toplevel::evt::CONFIGURE_BOUNDS, &[]).unwrap(), None);
        assert_eq!(xdg_toplevel::decode(xdg_toplevel::evt::WM_CAPABILITIES, &[]).unwrap(), None);
        assert_eq!(xdg_toplevel::decode(99, &[]).unwrap(), None);

        let title_msg = xdg_toplevel::set_title(13, "Tema Settings");
        let word1 = u32::from_ne_bytes(title_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_toplevel::req::SET_TITLE);
        let mut r = MsgReader::new(&title_msg.bytes[8..]);
        assert_eq!(r.str().unwrap(), "Tema Settings");
        assert_eq!(r.remaining(), 0);

        let app_msg = xdg_toplevel::set_app_id(13, "tema-settings");
        let word1 = u32::from_ne_bytes(app_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_toplevel::req::SET_APP_ID);
        let mut r = MsgReader::new(&app_msg.bytes[8..]);
        assert_eq!(r.str().unwrap(), "tema-settings");
        assert_eq!(r.remaining(), 0);

        let min_msg = xdg_toplevel::set_min_size(13, 720, 480);
        let word1 = u32::from_ne_bytes(min_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_toplevel::req::SET_MIN_SIZE);
        let mut r = MsgReader::new(&min_msg.bytes[8..]);
        assert_eq!(r.i32().unwrap(), 720);
        assert_eq!(r.i32().unwrap(), 480);
        assert_eq!(r.remaining(), 0);

        let move_msg = xdg_toplevel::move_surface(13, 5, 88);
        let word1 = u32::from_ne_bytes(move_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_toplevel::req::MOVE);
        let mut r = MsgReader::new(&move_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 5);
        assert_eq!(r.u32().unwrap(), 88);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn cursor_session_decodes_enter_leave_position_and_hotspot() {
        let create_msg =
            ext_image_copy_capture_manager_v1::create_pointer_cursor_session(43, 60, 42, 9);
        assert_eq!(u32::from_ne_bytes(create_msg.bytes[0..4].try_into().unwrap()), 43);
        let word1 = u32::from_ne_bytes(create_msg.bytes[4..8].try_into().unwrap());
        assert_eq!(
            (word1 & 0xFFFF) as u16,
            ext_image_copy_capture_manager_v1::req::CREATE_POINTER_CURSOR_SESSION
        );
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&create_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 60);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.u32().unwrap(), 9);
        assert_eq!(r.remaining(), 0);

        let get_sess_msg = ext_image_copy_capture_cursor_session_v1::get_capture_session(60, 61);
        assert_eq!(u32::from_ne_bytes(get_sess_msg.bytes[0..4].try_into().unwrap()), 60);
        let word1 = u32::from_ne_bytes(get_sess_msg.bytes[4..8].try_into().unwrap());
        assert_eq!(
            (word1 & 0xFFFF) as u16,
            ext_image_copy_capture_cursor_session_v1::req::GET_CAPTURE_SESSION
        );
        let mut r = MsgReader::new(&get_sess_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 61);
        assert_eq!(r.remaining(), 0);

        let destroy_msg = ext_image_copy_capture_cursor_session_v1::destroy(60);
        let word1 = u32::from_ne_bytes(destroy_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, ext_image_copy_capture_cursor_session_v1::req::DESTROY);
        assert_eq!(destroy_msg.bytes.len(), 8);

        assert_eq!(
            ext_image_copy_capture_cursor_session_v1::decode(
                ext_image_copy_capture_cursor_session_v1::evt::ENTER,
                &[],
            )
            .unwrap(),
            Some(ext_image_copy_capture_cursor_session_v1::Event::Enter)
        );
        assert_eq!(
            ext_image_copy_capture_cursor_session_v1::decode(
                ext_image_copy_capture_cursor_session_v1::evt::LEAVE,
                &[],
            )
            .unwrap(),
            Some(ext_image_copy_capture_cursor_session_v1::Event::Leave)
        );

        let mut b = MsgBuilder::new();
        b.i32(-12).i32(345);
        let pos_msg = b.finish(60, ext_image_copy_capture_cursor_session_v1::evt::POSITION);
        assert_eq!(
            ext_image_copy_capture_cursor_session_v1::decode(
                ext_image_copy_capture_cursor_session_v1::evt::POSITION,
                &pos_msg.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_cursor_session_v1::Event::Position { x: -12, y: 345 })
        );

        let mut b = MsgBuilder::new();
        b.i32(4).i32(8);
        let hs_msg = b.finish(60, ext_image_copy_capture_cursor_session_v1::evt::HOTSPOT);
        assert_eq!(
            ext_image_copy_capture_cursor_session_v1::decode(
                ext_image_copy_capture_cursor_session_v1::evt::HOTSPOT,
                &hs_msg.bytes[8..],
            )
            .unwrap(),
            Some(ext_image_copy_capture_cursor_session_v1::Event::Hotspot { x: 4, y: 8 })
        );

        assert_eq!(ext_image_copy_capture_cursor_session_v1::decode(99, &[]).unwrap(), None);
        assert!(ext_image_copy_capture_cursor_session_v1::decode(
            ext_image_copy_capture_cursor_session_v1::evt::POSITION,
            &[1, 2, 3, 4],
        )
        .is_err());
        assert!(ext_image_copy_capture_cursor_session_v1::decode(
            ext_image_copy_capture_cursor_session_v1::evt::HOTSPOT,
            &[1, 2, 3, 4],
        )
        .is_err());
    }

    #[test]
    fn proto_encodes_idle_inhibit_manager_and_inhibitor() {
        assert_eq!(zwp_idle_inhibit_manager_v1::INTERFACE, "zwp_idle_inhibit_manager_v1");
        assert_eq!(zwp_idle_inhibitor_v1::INTERFACE, "zwp_idle_inhibitor_v1");

        let mgr_destroy = zwp_idle_inhibit_manager_v1::destroy(30);
        assert_eq!(u32::from_ne_bytes(mgr_destroy.bytes[0..4].try_into().unwrap()), 30);
        let word1 = u32::from_ne_bytes(mgr_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_idle_inhibit_manager_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        assert_eq!(mgr_destroy.bytes.len(), 8);

        let create_msg = zwp_idle_inhibit_manager_v1::create_inhibitor(30, 31, 15);
        assert_eq!(u32::from_ne_bytes(create_msg.bytes[0..4].try_into().unwrap()), 30);
        let word1 = u32::from_ne_bytes(create_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_idle_inhibit_manager_v1::req::CREATE_INHIBITOR);
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&create_msg.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 31);
        assert_eq!(r.u32().unwrap(), 15);
        assert_eq!(r.remaining(), 0);

        let inh_destroy = zwp_idle_inhibitor_v1::destroy(31);
        assert_eq!(u32::from_ne_bytes(inh_destroy.bytes[0..4].try_into().unwrap()), 31);
        let word1 = u32::from_ne_bytes(inh_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zwp_idle_inhibitor_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        assert_eq!(inh_destroy.bytes.len(), 8);
    }

    #[test]
    fn ext_data_control_encode_and_decode_round_trip() {
        use {
            nix::sys::memfd::{memfd_create, MFdFlags},
            std::ffi::CStr,
        };

        // ext_data_control_manager_v1 requests
        let cds = ext_data_control_manager_v1::create_data_source(60, 61);
        assert_eq!(u32::from_ne_bytes(cds.bytes[0..4].try_into().unwrap()), 60);
        assert_eq!(
            (u32::from_ne_bytes(cds.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_manager_v1::req::CREATE_DATA_SOURCE
        );
        let mut r = MsgReader::new(&cds.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 61);
        assert_eq!(r.remaining(), 0);

        let gdd = ext_data_control_manager_v1::get_data_device(60, 62, 5);
        assert_eq!(
            (u32::from_ne_bytes(gdd.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_manager_v1::req::GET_DATA_DEVICE
        );
        let mut r = MsgReader::new(&gdd.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 62);
        assert_eq!(r.u32().unwrap(), 5);
        assert_eq!(r.remaining(), 0);

        let destroy_mgr = ext_data_control_manager_v1::destroy(60);
        assert_eq!(
            (u32::from_ne_bytes(destroy_mgr.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_manager_v1::req::DESTROY
        );
        assert_eq!(destroy_mgr.bytes.len(), 8);

        // ext_data_control_device_v1 requests & events
        let set_sel = ext_data_control_device_v1::set_selection(62, Some(61));
        assert_eq!(
            (u32::from_ne_bytes(set_sel.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_device_v1::req::SET_SELECTION
        );
        assert_eq!(MsgReader::new(&set_sel.bytes[8..]).u32().unwrap(), 61);

        let clear_sel = ext_data_control_device_v1::set_selection(62, None);
        assert_eq!(MsgReader::new(&clear_sel.bytes[8..]).u32().unwrap(), 0);

        let set_pri = ext_data_control_device_v1::set_primary_selection(62, Some(61));
        assert_eq!(
            (u32::from_ne_bytes(set_pri.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_device_v1::req::SET_PRIMARY_SELECTION
        );
        assert_eq!(MsgReader::new(&set_pri.bytes[8..]).u32().unwrap(), 61);

        let clear_pri = ext_data_control_device_v1::set_primary_selection(62, None);
        assert_eq!(MsgReader::new(&clear_pri.bytes[8..]).u32().unwrap(), 0);

        let destroy_dev = ext_data_control_device_v1::destroy(62);
        assert_eq!(
            (u32::from_ne_bytes(destroy_dev.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_device_v1::req::DESTROY
        );
        assert_eq!(destroy_dev.bytes.len(), 8);

        let mut b = MsgBuilder::new();
        b.u32(0xff00_0001);
        let offer_msg = b.finish(62, ext_data_control_device_v1::evt::DATA_OFFER);
        assert_eq!(
            ext_data_control_device_v1::decode(
                ext_data_control_device_v1::evt::DATA_OFFER,
                &offer_msg.bytes[8..],
            )
            .unwrap(),
            Some(ext_data_control_device_v1::Event::DataOffer { id: 0xff00_0001 })
        );

        let mut b = MsgBuilder::new();
        b.u32(0xff00_0001);
        let sel_msg = b.finish(62, ext_data_control_device_v1::evt::SELECTION);
        assert_eq!(
            ext_data_control_device_v1::decode(
                ext_data_control_device_v1::evt::SELECTION,
                &sel_msg.bytes[8..],
            )
            .unwrap(),
            Some(ext_data_control_device_v1::Event::Selection { id: Some(0xff00_0001) })
        );

        let mut b = MsgBuilder::new();
        b.u32(0);
        let sel_null = b.finish(62, ext_data_control_device_v1::evt::SELECTION);
        assert_eq!(
            ext_data_control_device_v1::decode(
                ext_data_control_device_v1::evt::SELECTION,
                &sel_null.bytes[8..],
            )
            .unwrap(),
            Some(ext_data_control_device_v1::Event::Selection { id: None })
        );

        assert_eq!(
            ext_data_control_device_v1::decode(ext_data_control_device_v1::evt::FINISHED, &[])
                .unwrap(),
            Some(ext_data_control_device_v1::Event::Finished)
        );

        let mut b = MsgBuilder::new();
        b.u32(0xff00_0002);
        let pri_msg = b.finish(62, ext_data_control_device_v1::evt::PRIMARY_SELECTION);
        assert_eq!(
            ext_data_control_device_v1::decode(
                ext_data_control_device_v1::evt::PRIMARY_SELECTION,
                &pri_msg.bytes[8..],
            )
            .unwrap(),
            Some(ext_data_control_device_v1::Event::PrimarySelection { id: Some(0xff00_0002) })
        );
        assert_eq!(ext_data_control_device_v1::decode(99, &[]).unwrap(), None);

        // ext_data_control_offer_v1 requests & events
        let fd = memfd_create(
            CStr::from_bytes_with_nul(b"data-control-proto\0").unwrap(),
            MFdFlags::MFD_CLOEXEC,
        )
        .unwrap();
        let recv_msg =
            ext_data_control_offer_v1::receive(0xff00_0001, "text/plain;charset=utf-8", &fd)
                .unwrap();
        assert_eq!(
            (u32::from_ne_bytes(recv_msg.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_offer_v1::req::RECEIVE
        );
        assert_eq!(recv_msg.fds.len(), 1);
        let mut r = MsgReader::new(&recv_msg.bytes[8..]);
        assert_eq!(r.str().unwrap(), "text/plain;charset=utf-8");
        assert_eq!(r.remaining(), 0);

        let destroy_offer = ext_data_control_offer_v1::destroy(0xff00_0001);
        assert_eq!(
            (u32::from_ne_bytes(destroy_offer.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_offer_v1::req::DESTROY
        );
        assert_eq!(destroy_offer.bytes.len(), 8);

        let mut b = MsgBuilder::new();
        b.str("image/png");
        let mime_evt = b.finish(0xff00_0001, ext_data_control_offer_v1::evt::OFFER);
        assert_eq!(
            ext_data_control_offer_v1::decode(
                ext_data_control_offer_v1::evt::OFFER,
                &mime_evt.bytes[8..],
            )
            .unwrap(),
            Some(ext_data_control_offer_v1::Event::Offer { mime_type: "image/png".to_string() })
        );
        assert_eq!(ext_data_control_offer_v1::decode(99, &[]).unwrap(), None);

        // ext_data_control_source_v1 requests & events
        let offer_req = ext_data_control_source_v1::offer(61, "text/plain;charset=utf-8");
        assert_eq!(
            (u32::from_ne_bytes(offer_req.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_source_v1::req::OFFER
        );
        let mut r = MsgReader::new(&offer_req.bytes[8..]);
        assert_eq!(r.str().unwrap(), "text/plain;charset=utf-8");
        assert_eq!(r.remaining(), 0);

        let destroy_src = ext_data_control_source_v1::destroy(61);
        assert_eq!(
            (u32::from_ne_bytes(destroy_src.bytes[4..8].try_into().unwrap()) & 0xFFFF) as u16,
            ext_data_control_source_v1::req::DESTROY
        );
        assert_eq!(destroy_src.bytes.len(), 8);

        let mut inbound_fds = VecDeque::new();
        inbound_fds.push_back(fd);
        let mut b = MsgBuilder::new();
        b.str("text/plain;charset=utf-8");
        let send_evt = b.finish(61, ext_data_control_source_v1::evt::SEND);
        match ext_data_control_source_v1::decode(
            ext_data_control_source_v1::evt::SEND,
            &send_evt.bytes[8..],
            &mut inbound_fds,
        )
        .unwrap()
        {
            Some(ext_data_control_source_v1::Event::Send { mime_type, .. }) => {
                assert_eq!(mime_type, "text/plain;charset=utf-8");
            }
            other => panic!("unexpected source send decode: {other:?}"),
        }
        assert!(inbound_fds.is_empty());

        assert!(matches!(
            ext_data_control_source_v1::decode(
                ext_data_control_source_v1::evt::CANCELLED,
                &[],
                &mut inbound_fds,
            )
            .unwrap(),
            Some(ext_data_control_source_v1::Event::Cancelled)
        ));
        assert!(matches!(
            ext_data_control_source_v1::decode(99, &[], &mut inbound_fds).unwrap(),
            None
        ));
    }

    #[test]
    fn xdg_activation_v1_encodes_requests_and_decodes_done() {
        assert_eq!(xdg_activation_v1::INTERFACE, "xdg_activation_v1");
        assert_eq!(xdg_activation_token_v1::INTERFACE, "xdg_activation_token_v1");

        let get_tok = xdg_activation_v1::get_activation_token(50, 51);
        assert_eq!(u32::from_ne_bytes(get_tok.bytes[0..4].try_into().unwrap()), 50);
        let word1 = u32::from_ne_bytes(get_tok.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_v1::req::GET_ACTIVATION_TOKEN);
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&get_tok.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 51);
        assert_eq!(r.remaining(), 0);

        let activate_msg = xdg_activation_v1::activate(50, "tok-abc", 12);
        assert_eq!(u32::from_ne_bytes(activate_msg.bytes[0..4].try_into().unwrap()), 50);
        let word1 = u32::from_ne_bytes(activate_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_v1::req::ACTIVATE);
        assert_eq!((word1 & 0xFFFF) as u16, 2);
        let mut r = MsgReader::new(&activate_msg.bytes[8..]);
        assert_eq!(r.str().unwrap(), "tok-abc");
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.remaining(), 0);

        let mgr_destroy = xdg_activation_v1::destroy(50);
        assert_eq!(u32::from_ne_bytes(mgr_destroy.bytes[0..4].try_into().unwrap()), 50);
        let word1 = u32::from_ne_bytes(mgr_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        assert_eq!(mgr_destroy.bytes.len(), 8);

        let set_ser = xdg_activation_token_v1::set_serial(51, 999, 5);
        assert_eq!(u32::from_ne_bytes(set_ser.bytes[0..4].try_into().unwrap()), 51);
        let word1 = u32::from_ne_bytes(set_ser.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_token_v1::req::SET_SERIAL);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        let mut r = MsgReader::new(&set_ser.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 999);
        assert_eq!(r.u32().unwrap(), 5);
        assert_eq!(r.remaining(), 0);

        let set_app = xdg_activation_token_v1::set_app_id(51, "firefox");
        assert_eq!(u32::from_ne_bytes(set_app.bytes[0..4].try_into().unwrap()), 51);
        let word1 = u32::from_ne_bytes(set_app.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_token_v1::req::SET_APP_ID);
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&set_app.bytes[8..]);
        assert_eq!(r.str().unwrap(), "firefox");
        assert_eq!(r.remaining(), 0);

        let set_surf = xdg_activation_token_v1::set_surface(51, 10);
        assert_eq!(u32::from_ne_bytes(set_surf.bytes[0..4].try_into().unwrap()), 51);
        let word1 = u32::from_ne_bytes(set_surf.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_token_v1::req::SET_SURFACE);
        assert_eq!((word1 & 0xFFFF) as u16, 2);
        let mut r = MsgReader::new(&set_surf.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 10);
        assert_eq!(r.remaining(), 0);

        let commit_msg = xdg_activation_token_v1::commit(51);
        assert_eq!(u32::from_ne_bytes(commit_msg.bytes[0..4].try_into().unwrap()), 51);
        let word1 = u32::from_ne_bytes(commit_msg.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_token_v1::req::COMMIT);
        assert_eq!((word1 & 0xFFFF) as u16, 3);
        assert_eq!(commit_msg.bytes.len(), 8);

        let tok_destroy = xdg_activation_token_v1::destroy(51);
        assert_eq!(u32::from_ne_bytes(tok_destroy.bytes[0..4].try_into().unwrap()), 51);
        let word1 = u32::from_ne_bytes(tok_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, xdg_activation_token_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 4);
        assert_eq!(tok_destroy.bytes.len(), 8);

        let mut b = MsgBuilder::new();
        b.str("activation-tok-123");
        let done_evt = b.finish(51, xdg_activation_token_v1::evt::DONE);
        assert_eq!(
            xdg_activation_token_v1::decode(
                xdg_activation_token_v1::evt::DONE,
                &done_evt.bytes[8..],
            )
            .unwrap(),
            Some(xdg_activation_token_v1::Event::Done { token: "activation-tok-123".to_string() })
        );
        assert_eq!(xdg_activation_token_v1::decode(99, &[]).unwrap(), None);
        assert!(xdg_activation_token_v1::decode(xdg_activation_token_v1::evt::DONE, &[]).is_err());
    }

    #[test]
    fn zxdg_output_v1_encodes_requests_and_decodes_events() {
        assert_eq!(zxdg_output_manager_v1::INTERFACE, "zxdg_output_manager_v1");
        assert_eq!(zxdg_output_v1::INTERFACE, "zxdg_output_v1");

        let get_out = zxdg_output_manager_v1::get_xdg_output(40, 41, 12);
        assert_eq!(u32::from_ne_bytes(get_out.bytes[0..4].try_into().unwrap()), 40);
        let word1 = u32::from_ne_bytes(get_out.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zxdg_output_manager_v1::req::GET_XDG_OUTPUT);
        assert_eq!((word1 & 0xFFFF) as u16, 1);
        let mut r = MsgReader::new(&get_out.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 41);
        assert_eq!(r.u32().unwrap(), 12);
        assert_eq!(r.remaining(), 0);

        let mgr_destroy = zxdg_output_manager_v1::destroy(40);
        assert_eq!(u32::from_ne_bytes(mgr_destroy.bytes[0..4].try_into().unwrap()), 40);
        let word1 = u32::from_ne_bytes(mgr_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zxdg_output_manager_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        assert_eq!(mgr_destroy.bytes.len(), 8);

        let out_destroy = zxdg_output_v1::destroy(41);
        assert_eq!(u32::from_ne_bytes(out_destroy.bytes[0..4].try_into().unwrap()), 41);
        let word1 = u32::from_ne_bytes(out_destroy.bytes[4..8].try_into().unwrap());
        assert_eq!((word1 & 0xFFFF) as u16, zxdg_output_v1::req::DESTROY);
        assert_eq!((word1 & 0xFFFF) as u16, 0);
        assert_eq!(out_destroy.bytes.len(), 8);

        let mut b = MsgBuilder::new();
        b.i32(-1920).i32(1080);
        let pos_evt = b.finish(41, zxdg_output_v1::evt::LOGICAL_POSITION);
        assert_eq!(
            zxdg_output_v1::decode(zxdg_output_v1::evt::LOGICAL_POSITION, &pos_evt.bytes[8..])
                .unwrap(),
            Some(zxdg_output_v1::Event::LogicalPosition { x: -1920, y: 1080 })
        );

        let mut b = MsgBuilder::new();
        b.i32(2560).i32(1440);
        let size_evt = b.finish(41, zxdg_output_v1::evt::LOGICAL_SIZE);
        assert_eq!(
            zxdg_output_v1::decode(zxdg_output_v1::evt::LOGICAL_SIZE, &size_evt.bytes[8..])
                .unwrap(),
            Some(zxdg_output_v1::Event::LogicalSize { width: 2560, height: 1440 })
        );

        assert_eq!(
            zxdg_output_v1::decode(zxdg_output_v1::evt::DONE, &[]).unwrap(),
            Some(zxdg_output_v1::Event::Done)
        );

        let mut b = MsgBuilder::new();
        b.str("DP-1");
        let name_evt = b.finish(41, zxdg_output_v1::evt::NAME);
        assert_eq!(
            zxdg_output_v1::decode(zxdg_output_v1::evt::NAME, &name_evt.bytes[8..]).unwrap(),
            Some(zxdg_output_v1::Event::Name { name: "DP-1".to_string() })
        );

        let mut b = MsgBuilder::new();
        b.str("Dell U2723QE");
        let desc_evt = b.finish(41, zxdg_output_v1::evt::DESCRIPTION);
        assert_eq!(
            zxdg_output_v1::decode(zxdg_output_v1::evt::DESCRIPTION, &desc_evt.bytes[8..]).unwrap(),
            Some(zxdg_output_v1::Event::Description { description: "Dell U2723QE".to_string() })
        );

        assert_eq!(zxdg_output_v1::decode(99, &[]).unwrap(), None);
        assert!(zxdg_output_v1::decode(zxdg_output_v1::evt::LOGICAL_SIZE, &[]).is_err());
    }
}
