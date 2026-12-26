use std::collections::HashMap;

use crate::{
    render::gbm::{GbmAllocator, GbmBo},
    wayland::{
        client::{CaptureConstraints, CaptureFrameInfo, ShellEvent, WaylandClient},
        proto,
        shm::ShmCaptureBuffer,
    },
};

pub const DEFAULT_RING_SLOTS: usize = 3;

const PREFERRED_DMABUF_FOURCCS: [u32; 4] = [
    proto::DRM_FORMAT_XRGB8888,
    proto::DRM_FORMAT_ARGB8888,
    proto::DRM_FORMAT_XRGB2101010,
    proto::DRM_FORMAT_ARGB2101010,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Prefer DMABUF with negotiated modifiers, falling back to SHM.
    PreferDmabuf,
    /// Force SHM (used by CPU/ffmpeg fallback path so pixels are mmap-readable without GPU readback).
    ShmOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSourceTarget {
    Output { output_id: u32 },
    Toplevel { toplevel_handle_id: u32 },
}

pub enum CaptureSlotBuffer {
    Dmabuf { bo: GbmBo, wl_buffer_id: u32 },
    Shm(ShmCaptureBuffer),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedFrame {
    pub slot_index: usize,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub info: CaptureFrameInfo,
}

#[derive(Debug)]
pub enum CaptureEngineEvent {
    Configured { width: u32, height: u32, dmabuf: bool },
    Frame(CapturedFrame),
    Stopped,
    Error(String),
}

/// Negotiate a `(fourcc, modifiers)` pair from compositor capture constraints.
///
/// Pass 1 checks `[XRGB8888, ARGB8888, XRGB2101010, ARGB2101010]` in order,
/// intersecting advertised modifiers with `allowed_modifiers` if provided.
/// Pass 2 falls back to `DRM_FORMAT_MOD_LINEAR` when allowed. Returns `None`
/// when no compatible DMABUF format exists so callers can fall back to SHM.
pub fn negotiate_dmabuf_format(
    constraints: &CaptureConstraints,
    allowed_modifiers: Option<&[u64]>,
) -> Option<(u32, Vec<u64>)> {
    for fourcc in PREFERRED_DMABUF_FOURCCS {
        let Some(advertised) = constraints.dmabuf_modifiers_for(fourcc) else {
            continue;
        };
        if advertised.is_empty() {
            continue;
        }
        match allowed_modifiers {
            Some(allowed) => {
                let intersection: Vec<u64> = advertised
                    .iter()
                    .copied()
                    .filter(|modifier| allowed.contains(modifier))
                    .collect();
                if !intersection.is_empty() {
                    return Some((fourcc, intersection));
                }
            }
            None => return Some((fourcc, advertised.to_vec())),
        }
    }

    let linear_allowed =
        allowed_modifiers.is_none_or(|allowed| allowed.contains(&proto::DRM_FORMAT_MOD_LINEAR));
    if linear_allowed {
        for fourcc in PREFERRED_DMABUF_FOURCCS {
            let Some(advertised) = constraints.dmabuf_modifiers_for(fourcc) else {
                continue;
            };
            if advertised.contains(&proto::DRM_FORMAT_MOD_LINEAR) {
                return Some((fourcc, vec![proto::DRM_FORMAT_MOD_LINEAR]));
            }
        }
    }

    None
}

/// Select preferred `wl_shm` capture format (`XRGB8888` then `ARGB8888`).
pub fn select_shm_format(constraints: &CaptureConstraints) -> Option<u32> {
    if constraints
        .shm_formats
        .contains(&proto::wl_shm::FORMAT_XRGB8888)
    {
        Some(proto::wl_shm::FORMAT_XRGB8888)
    } else if constraints
        .shm_formats
        .contains(&proto::wl_shm::FORMAT_ARGB8888)
    {
        Some(proto::wl_shm::FORMAT_ARGB8888)
    } else {
        None
    }
}

fn shm_format_to_drm_fourcc(shm_format: u32) -> Option<u32> {
    match shm_format {
        proto::wl_shm::FORMAT_XRGB8888 => Some(proto::DRM_FORMAT_XRGB8888),
        proto::wl_shm::FORMAT_ARGB8888 => Some(proto::DRM_FORMAT_ARGB8888),
        _ => None,
    }
}

struct CaptureSlot {
    buffer: CaptureSlotBuffer,
    in_use: bool,
    has_captured_once: bool,
}

impl CaptureSlot {
    fn wl_buffer_id(&self) -> u32 {
        match &self.buffer {
            CaptureSlotBuffer::Dmabuf { wl_buffer_id, .. } => *wl_buffer_id,
            CaptureSlotBuffer::Shm(buf) => buf.buffer_id,
        }
    }
}

#[derive(Default)]
pub struct CaptureRing {
    // CRITICAL drop order: `slots` MUST be declared BEFORE `allocator` so all `GbmBo`s
    // drop before `GbmAllocator` calls `gbm_device_destroy`!
    slots: Vec<CaptureSlot>,
    allocator: Option<GbmAllocator>,
    width: u32,
    height: u32,
    fourcc: u32,
}

impl CaptureRing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fourcc(&self) -> u32 {
        self.fourcc
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    pub fn is_dmabuf(&self) -> bool {
        matches!(
            self.slots.first().map(|slot| &slot.buffer),
            Some(CaptureSlotBuffer::Dmabuf { .. })
        )
    }

    pub fn slot_buffer(&self, idx: usize) -> Option<&CaptureSlotBuffer> {
        self.slots.get(idx).map(|slot| &slot.buffer)
    }

    pub fn clear(&mut self, client: &mut WaylandClient) {
        for slot in &self.slots {
            client.destroy_buffer(slot.wl_buffer_id());
        }
        // Drop all slot BOs/buffers before dropping the GBM device allocator.
        self.slots.clear();
        self.allocator = None;
        self.width = 0;
        self.height = 0;
        self.fourcc = 0;
    }

    pub fn reconfigure(
        &mut self,
        client: &mut WaylandClient,
        constraints: &CaptureConstraints,
        mode: CaptureMode,
        slot_count: usize,
        allowed_modifiers: Option<&[u64]>,
    ) -> Result<(), String> {
        self.clear(client);

        if constraints.width == 0 || constraints.height == 0 {
            return Err("capture constraints have zero dimensions".into());
        }

        let count = slot_count.clamp(2, 4);

        if mode == CaptureMode::PreferDmabuf {
            if let (Some(dev), Some((fourcc, mods))) =
                (constraints.dmabuf_device, negotiate_dmabuf_format(constraints, allowed_modifiers))
            {
                match self.try_allocate_dmabuf(
                    client,
                    dev,
                    constraints.width,
                    constraints.height,
                    fourcc,
                    &mods,
                    count,
                ) {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        log::warn!(
                            "DMABUF capture ring allocation failed ({err}); falling back to SHM"
                        );
                        self.clear(client);
                    }
                }
            }
        }

        let shm_format = select_shm_format(constraints)
            .ok_or_else(|| "no supported SHM or DMABUF capture format".to_string())?;
        let drm_fourcc = shm_format_to_drm_fourcc(shm_format)
            .ok_or_else(|| format!("unsupported SHM format {shm_format}"))?;

        for _ in 0..count {
            let buf = match client.create_capture_shm_buffer(
                constraints.width,
                constraints.height,
                shm_format,
            ) {
                Ok(buf) => buf,
                Err(err) => {
                    self.clear(client);
                    return Err(format!("create_capture_shm_buffer failed: {err}"));
                }
            };
            self.slots.push(CaptureSlot {
                buffer: CaptureSlotBuffer::Shm(buf),
                in_use: false,
                has_captured_once: false,
            });
        }

        self.width = constraints.width;
        self.height = constraints.height;
        self.fourcc = drm_fourcc;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_allocate_dmabuf(
        &mut self,
        client: &mut WaylandClient,
        dev: libc::dev_t,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
        count: usize,
    ) -> Result<(), String> {
        let allocator = GbmAllocator::open_device(dev)
            .map_err(|err| format!("open GBM device failed: {err}"))?;
        self.allocator = Some(allocator);

        for _ in 0..count {
            let bo = match self
                .allocator
                .as_ref()
                .expect("allocator initialized")
                .allocate_format(width, height, fourcc, modifiers)
            {
                Ok(bo) => bo,
                Err(err) => {
                    self.clear(client);
                    return Err(format!("GBM allocate_format failed: {err}"));
                }
            };
            let planes = match bo.export_planes() {
                Ok(planes) => planes,
                Err(err) => {
                    drop(bo);
                    self.clear(client);
                    return Err(format!("GBM export_planes failed: {err}"));
                }
            };
            let wl_buffer_id = match client.import_dmabuf_buffer(
                bo.width(),
                bo.height(),
                bo.fourcc(),
                bo.modifier(),
                &planes,
            ) {
                Ok(id) => id,
                Err(err) => {
                    drop(planes);
                    drop(bo);
                    self.clear(client);
                    return Err(format!("import_dmabuf_buffer failed: {err}"));
                }
            };
            self.slots.push(CaptureSlot {
                buffer: CaptureSlotBuffer::Dmabuf { bo, wl_buffer_id },
                in_use: false,
                has_captured_once: false,
            });
        }

        self.width = width;
        self.height = height;
        self.fourcc = fourcc;
        Ok(())
    }

    pub fn acquire_free_slot(&mut self) -> Option<usize> {
        let idx = self.slots.iter().position(|slot| !slot.in_use)?;
        self.slots[idx].in_use = true;
        Some(idx)
    }

    pub fn release_slot(&mut self, idx: usize) {
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.in_use = false;
        }
    }

    pub fn shm_slot_bytes(&self, idx: usize) -> Option<(&[u8], u32)> {
        let slot = self.slots.get(idx)?;
        match &slot.buffer {
            CaptureSlotBuffer::Shm(buf) => Some((buf.as_bytes(), buf.stride())),
            CaptureSlotBuffer::Dmabuf { .. } => None,
        }
    }
}

pub struct CaptureEngine {
    target: CaptureSourceTarget,
    mode: CaptureMode,
    slot_count: usize,
    allowed_modifiers: Option<Vec<u64>>,
    source_id: u32,
    session_id: u32,
    ring: CaptureRing,
    in_flight_frames: HashMap<u32, usize>,
    last_constraints: Option<CaptureConstraints>,
    configured: bool,
    stopped: bool,
    session_destroyed: bool,
}

impl CaptureEngine {
    pub fn start(
        client: &mut WaylandClient,
        target: CaptureSourceTarget,
        mode: CaptureMode,
        paint_cursors: bool,
        slot_count: usize,
        allowed_modifiers: Option<Vec<u64>>,
    ) -> Result<Self, String> {
        let (source_id, session_id) = match &target {
            CaptureSourceTarget::Output { output_id } => client
                .create_output_capture_session(*output_id, paint_cursors)
                .map_err(|err| format!("create_output_capture_session failed: {err}"))?,
            CaptureSourceTarget::Toplevel { toplevel_handle_id } => client
                .create_toplevel_capture_session(*toplevel_handle_id, paint_cursors)
                .map_err(|err| format!("create_toplevel_capture_session failed: {err}"))?,
        };

        Ok(Self {
            target,
            mode,
            slot_count: slot_count.clamp(2, 4),
            allowed_modifiers,
            source_id,
            session_id,
            ring: CaptureRing::new(),
            in_flight_frames: HashMap::new(),
            last_constraints: None,
            configured: false,
            stopped: false,
            session_destroyed: false,
        })
    }

    pub fn target(&self) -> &CaptureSourceTarget {
        &self.target
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn ring(&self) -> &CaptureRing {
        &self.ring
    }

    pub fn set_mode_and_modifiers(
        &mut self,
        mode: CaptureMode,
        allowed_modifiers: Option<Vec<u64>>,
    ) {
        self.mode = mode;
        self.allowed_modifiers = allowed_modifiers;
    }

    /// Cancels any in-flight DMABUF frame, switches to `CaptureMode::ShmOnly`, and
    /// reconfigures the capture ring to SHM using the most recent `CaptureConstraints`.
    pub fn fallback_to_shm(&mut self, client: &mut WaylandClient) -> Result<(), String> {
        for (frame_id, _) in self.in_flight_frames.drain() {
            client.destroy_capture_frame(frame_id);
        }
        self.mode = CaptureMode::ShmOnly;
        self.allowed_modifiers = None;
        let Some(constraints) = self.last_constraints.as_ref() else {
            self.configured = false;
            return Err("missing capture constraints for SHM fallback".to_string());
        };
        if let Err(err) =
            self.ring
                .reconfigure(client, constraints, CaptureMode::ShmOnly, self.slot_count, None)
        {
            self.configured = false;
            return Err(err);
        }
        self.configured = true;
        let _ = self.request_next_frame(client);
        Ok(())
    }

    pub fn handle_event(
        &mut self,
        client: &mut WaylandClient,
        event: &ShellEvent,
    ) -> Option<CaptureEngineEvent> {
        match event {
            ShellEvent::CaptureConstraints { session_id, constraints } => {
                if *session_id != self.session_id {
                    return None;
                }
                self.last_constraints = Some(constraints.clone());
                // Drain and destroy stale in-flight frames before reconfiguring slots so
                // late events from pre-resize frames can never index the new ring.
                for (frame_id, _) in self.in_flight_frames.drain() {
                    client.destroy_capture_frame(frame_id);
                }
                if self.stopped {
                    return None;
                }
                if let Err(err) = self.ring.reconfigure(
                    client,
                    constraints,
                    self.mode,
                    self.slot_count,
                    self.allowed_modifiers.as_deref(),
                ) {
                    self.configured = false;
                    return Some(CaptureEngineEvent::Error(err));
                }
                self.configured = true;
                let _ = self.request_next_frame(client);
                Some(CaptureEngineEvent::Configured {
                    width: self.ring.width(),
                    height: self.ring.height(),
                    dmabuf: self.ring.is_dmabuf(),
                })
            }
            ShellEvent::CaptureFrameReady { frame_id } => {
                let slot_index = self.in_flight_frames.remove(frame_id)?;
                if let Some(slot) = self.ring.slots.get_mut(slot_index) {
                    slot.has_captured_once = true;
                }
                let info = client
                    .take_capture_frame_info(*frame_id)
                    .unwrap_or_default();
                client.destroy_capture_frame(*frame_id);
                Some(CaptureEngineEvent::Frame(CapturedFrame {
                    slot_index,
                    width: self.ring.width(),
                    height: self.ring.height(),
                    fourcc: self.ring.fourcc(),
                    info,
                }))
            }
            ShellEvent::CaptureFrameFailed { frame_id, reason } => {
                let slot_index = self.in_flight_frames.remove(frame_id)?;
                self.ring.release_slot(slot_index);
                client.destroy_capture_frame(*frame_id);
                match *reason {
                    proto::ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS => None,
                    proto::ext_image_copy_capture_frame_v1::FAILURE_STOPPED => {
                        self.stopped = true;
                        Some(CaptureEngineEvent::Stopped)
                    }
                    other => Some(CaptureEngineEvent::Error(format!(
                        "capture frame failed (reason={other})"
                    ))),
                }
            }
            ShellEvent::CaptureSessionStopped { session_id } => {
                if *session_id != self.session_id {
                    return None;
                }
                self.stopped = true;
                for (frame_id, slot_index) in self.in_flight_frames.drain() {
                    self.ring.release_slot(slot_index);
                    client.destroy_capture_frame(frame_id);
                }
                Some(CaptureEngineEvent::Stopped)
            }
            _ => None,
        }
    }

    pub fn request_next_frame(&mut self, client: &mut WaylandClient) -> bool {
        if self.stopped || !self.configured || !self.in_flight_frames.is_empty() {
            return false;
        }
        let Some(slot_index) = self.ring.acquire_free_slot() else {
            return false;
        };
        let slot = &self.ring.slots[slot_index];
        let wl_buffer_id = slot.wl_buffer_id();
        let damage_buffer = !slot.has_captured_once;
        let frame_id = client.start_capture_frame(
            self.session_id,
            wl_buffer_id,
            self.ring.width(),
            self.ring.height(),
            damage_buffer,
        );
        self.in_flight_frames.insert(frame_id, slot_index);
        true
    }

    pub fn release_slot(&mut self, slot_index: usize) {
        self.ring.release_slot(slot_index);
    }

    pub fn shm_slot_bytes(&self, slot_index: usize) -> Option<(&[u8], u32)> {
        self.ring.shm_slot_bytes(slot_index)
    }

    pub fn stop(&mut self, client: &mut WaylandClient) {
        self.stopped = true;
        for (frame_id, slot_index) in self.in_flight_frames.drain() {
            self.ring.release_slot(slot_index);
            client.destroy_capture_frame(frame_id);
        }
        self.ring.clear(client);
        if !self.session_destroyed {
            client.destroy_capture_session(self.source_id, self.session_id);
            self.session_destroyed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use {super::*, crate::wayland::wire::WaylandSocket};

    #[test]
    fn negotiate_dmabuf_prefers_8bit_then_10bit_and_intersects_modifiers() {
        let mod_a = 0x0100_0000_0000_0001u64;
        let mod_b = 0x0100_0000_0000_0002u64;
        let mod_c = 0x0100_0000_0000_0003u64;

        // Prefers 8-bit XRGB8888 over ARGB8888 and 10-bit formats when unconstrained.
        let all_formats = CaptureConstraints {
            width: 1920,
            height: 1080,
            shm_formats: Vec::new(),
            dmabuf_device: None,
            dmabuf_formats: vec![
                (proto::DRM_FORMAT_ARGB2101010, vec![mod_a]),
                (proto::DRM_FORMAT_XRGB2101010, vec![mod_a]),
                (proto::DRM_FORMAT_ARGB8888, vec![mod_a]),
                (proto::DRM_FORMAT_XRGB8888, vec![mod_a, mod_b]),
            ],
        };
        assert_eq!(
            negotiate_dmabuf_format(&all_formats, None),
            Some((proto::DRM_FORMAT_XRGB8888, vec![mod_a, mod_b]))
        );

        // Intersects modifiers and skips fourcc with disjoint modifiers to pick next match.
        let allowed = [mod_b, mod_c];
        let disjoint_xrgb = CaptureConstraints {
            dmabuf_formats: vec![
                (proto::DRM_FORMAT_XRGB8888, vec![mod_a]),
                (proto::DRM_FORMAT_ARGB8888, vec![mod_a, mod_c]),
                (proto::DRM_FORMAT_XRGB2101010, vec![mod_b]),
            ],
            ..all_formats.clone()
        };
        assert_eq!(
            negotiate_dmabuf_format(&disjoint_xrgb, Some(&allowed)),
            Some((proto::DRM_FORMAT_ARGB8888, vec![mod_c]))
        );

        // Falls through 8-bit to 10-bit XRGB2101010 then ARGB2101010.
        let ten_bit = CaptureConstraints {
            dmabuf_formats: vec![
                (proto::DRM_FORMAT_ARGB2101010, vec![mod_b]),
                (proto::DRM_FORMAT_XRGB2101010, vec![mod_a, mod_b]),
            ],
            ..all_formats
        };
        assert_eq!(
            negotiate_dmabuf_format(&ten_bit, Some(&[mod_b])),
            Some((proto::DRM_FORMAT_XRGB2101010, vec![mod_b]))
        );
    }

    #[test]
    fn negotiate_dmabuf_falls_back_to_linear_or_none_for_shm() {
        let mod_tiled = 0x0200_0000_0000_0001u64;
        let mod_other = 0x0200_0000_0000_0002u64;

        let constraints = CaptureConstraints {
            width: 1280,
            height: 720,
            shm_formats: vec![proto::wl_shm::FORMAT_XRGB8888],
            dmabuf_device: None,
            dmabuf_formats: vec![
                (proto::DRM_FORMAT_XRGB8888, vec![mod_tiled]),
                (proto::DRM_FORMAT_ARGB8888, vec![mod_tiled, proto::DRM_FORMAT_MOD_LINEAR]),
            ],
        };

        // When allowed_modifiers includes LINEAR, falls back to ARGB8888 LINEAR.
        assert_eq!(
            negotiate_dmabuf_format(&constraints, Some(&[mod_other, proto::DRM_FORMAT_MOD_LINEAR])),
            Some((proto::DRM_FORMAT_ARGB8888, vec![proto::DRM_FORMAT_MOD_LINEAR]))
        );

        // When allowed_modifiers excludes LINEAR and has no overlap, returns None (SHM fallback).
        assert_eq!(negotiate_dmabuf_format(&constraints, Some(&[mod_other])), None);
        assert_eq!(negotiate_dmabuf_format(&constraints, Some(&[])), None);

        // Empty dmabuf_formats returns None.
        let shm_only = CaptureConstraints { dmabuf_formats: Vec::new(), ..constraints };
        assert_eq!(negotiate_dmabuf_format(&shm_only, None), None);
    }

    #[test]
    fn select_shm_format_prefers_xrgb_then_argb() {
        let both = CaptureConstraints {
            width: 800,
            height: 600,
            shm_formats: vec![proto::wl_shm::FORMAT_ARGB8888, proto::wl_shm::FORMAT_XRGB8888],
            dmabuf_device: None,
            dmabuf_formats: Vec::new(),
        };
        assert_eq!(select_shm_format(&both), Some(proto::wl_shm::FORMAT_XRGB8888));
        assert_eq!(
            shm_format_to_drm_fourcc(proto::wl_shm::FORMAT_XRGB8888),
            Some(proto::DRM_FORMAT_XRGB8888)
        );

        let argb_only = CaptureConstraints {
            shm_formats: vec![proto::wl_shm::FORMAT_ARGB8888],
            ..both.clone()
        };
        assert_eq!(select_shm_format(&argb_only), Some(proto::wl_shm::FORMAT_ARGB8888));
        assert_eq!(
            shm_format_to_drm_fourcc(proto::wl_shm::FORMAT_ARGB8888),
            Some(proto::DRM_FORMAT_ARGB8888)
        );

        let unsupported = CaptureConstraints { shm_formats: vec![0x9999], ..both };
        assert_eq!(select_shm_format(&unsupported), None);
    }

    #[test]
    fn capture_ring_slot_acquire_release_and_damage_flag() {
        let (client_stream, _server_stream) = UnixStream::pair().unwrap();
        let mut socket = WaylandSocket::from_stream(client_stream);

        let mut ring = CaptureRing {
            slots: (0..DEFAULT_RING_SLOTS)
                .map(|_| CaptureSlot {
                    buffer: CaptureSlotBuffer::Shm(
                        ShmCaptureBuffer::create(
                            &mut socket,
                            5,
                            16,
                            8,
                            proto::wl_shm::FORMAT_XRGB8888,
                        )
                        .unwrap(),
                    ),
                    in_use: false,
                    has_captured_once: false,
                })
                .collect(),
            allocator: None,
            width: 16,
            height: 8,
            fourcc: proto::DRM_FORMAT_XRGB8888,
        };

        assert_eq!(ring.slot_count(), 3);
        assert!(!ring.is_dmabuf());
        assert_eq!(ring.fourcc(), proto::DRM_FORMAT_XRGB8888);

        // Acquire all 3 slots; 4th attempt returns None.
        let s0 = ring.acquire_free_slot().unwrap();
        let s1 = ring.acquire_free_slot().unwrap();
        let s2 = ring.acquire_free_slot().unwrap();
        assert_eq!((s0, s1, s2), (0, 1, 2));
        assert_eq!(ring.acquire_free_slot(), None);

        // First capture on slot 0 requires full buffer damage.
        assert!(!ring.slots[s0].has_captured_once);
        assert!(ring
            .shm_slot_bytes(s0)
            .is_some_and(|(bytes, stride)| { bytes.len() == 16 * 8 * 4 && stride == 16 * 4 }));
        assert!(ring.shm_slot_bytes(99).is_none());

        // Mark slot 0 as captured and release it; subsequent acquire skips full damage.
        ring.slots[s0].has_captured_once = true;
        ring.release_slot(s0);
        ring.release_slot(99); // Out-of-bounds release is a safe no-op.

        let reacquired = ring.acquire_free_slot().unwrap();
        assert_eq!(reacquired, s0);
        assert!(ring.slots[reacquired].has_captured_once);
    }
}
