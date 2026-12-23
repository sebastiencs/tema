use crate::kms::{abi, types::CrtcId};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DrmEvent {
    FlipComplete {
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: Option<CrtcId>,
        user_data: u64,
    },
    Ignored {
        event_type: u32,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EventParseError {
    pub event_type: u32,
    pub length: usize,
}

impl std::fmt::Display for EventParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid DRM event header (type={}, length={})", self.event_type, self.length)
    }
}

impl std::error::Error for EventParseError {}

pub fn parse_event(bytes: &[u8]) -> Result<Option<(DrmEvent, usize)>, EventParseError> {
    let header_len = core::mem::size_of::<abi::drm_event>();
    if bytes.len() < header_len {
        return Ok(None);
    }

    let header: abi::drm_event = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast()) };
    let len = header.length as usize;
    if len < header_len {
        return Err(EventParseError { event_type: header.type_, length: len });
    }
    if bytes.len() < len {
        return Ok(None);
    }

    if header.type_ == abi::DRM_EVENT_FLIP_COMPLETE {
        let vblank_len = core::mem::size_of::<abi::drm_event_vblank>();
        if len < vblank_len {
            return Err(EventParseError { event_type: header.type_, length: len });
        }
        let v: abi::drm_event_vblank = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast()) };
        Ok(Some((
            DrmEvent::FlipComplete {
                sequence: v.sequence,
                tv_sec: v.tv_sec,
                tv_usec: v.tv_usec,
                crtc_id: CrtcId::new(v.crtc_id),
                user_data: v.user_data,
            },
            len,
        )))
    } else {
        Ok(Some((DrmEvent::Ignored { event_type: header.type_ }, len)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_bytes<T: Copy>(value: &T) -> Vec<u8> {
        let slice = unsafe {
            core::slice::from_raw_parts((value as *const T).cast::<u8>(), core::mem::size_of::<T>())
        };
        slice.to_vec()
    }

    #[test]
    fn parse_event_handles_incomplete_flip_ignored_and_corrupt_headers() {
        // Empty and partial headers -> Ok(None)
        assert_eq!(parse_event(&[]), Ok(None));
        assert_eq!(parse_event(&[1, 2, 3, 4, 5, 6, 7]), Ok(None));

        // Corrupt header with length < size_of::<drm_event>()
        let too_short = abi::drm_event { type_: abi::DRM_EVENT_FLIP_COMPLETE, length: 4 };
        let err = parse_event(&to_bytes(&too_short)).unwrap_err();
        assert_eq!(err, EventParseError { event_type: abi::DRM_EVENT_FLIP_COMPLETE, length: 4 });
        assert!(!err.to_string().is_empty());

        // Header valid, body incomplete -> Ok(None)
        let partial_flip = abi::drm_event {
            type_: abi::DRM_EVENT_FLIP_COMPLETE,
            length: core::mem::size_of::<abi::drm_event_vblank>() as u32,
        };
        assert_eq!(parse_event(&to_bytes(&partial_flip)), Ok(None));

        // Corrupt flip event with length >= 8 but < size_of::<drm_event_vblank>()
        let mut short_flip_bytes = vec![0u8; 16];
        let short_flip_hdr = abi::drm_event { type_: abi::DRM_EVENT_FLIP_COMPLETE, length: 16 };
        short_flip_bytes[..8].copy_from_slice(&to_bytes(&short_flip_hdr));
        assert_eq!(
            parse_event(&short_flip_bytes),
            Err(EventParseError { event_type: abi::DRM_EVENT_FLIP_COMPLETE, length: 16 })
        );

        // Valid FlipComplete (also test unaligned start offset and trailing bytes)
        let vblank = abi::drm_event_vblank {
            base: abi::drm_event {
                type_: abi::DRM_EVENT_FLIP_COMPLETE,
                length: core::mem::size_of::<abi::drm_event_vblank>() as u32,
            },
            user_data: 0xdead_beef_cafe_1234,
            tv_sec: 1234,
            tv_usec: 567_890,
            sequence: 99,
            crtc_id: 42,
        };
        let mut unaligned = vec![0xAAu8];
        unaligned.extend_from_slice(&to_bytes(&vblank));
        unaligned.extend_from_slice(&[0xBB, 0xCC]);
        assert_eq!(
            parse_event(&unaligned[1..]),
            Ok(Some((
                DrmEvent::FlipComplete {
                    sequence: 99,
                    tv_sec: 1234,
                    tv_usec: 567_890,
                    crtc_id: CrtcId::new(42),
                    user_data: 0xdead_beef_cafe_1234,
                },
                32,
            )))
        );

        // FlipComplete with crtc_id = 0 maps to None
        let vblank_zero_crtc = abi::drm_event_vblank { crtc_id: 0, ..vblank };
        assert_eq!(
            parse_event(&to_bytes(&vblank_zero_crtc)),
            Ok(Some((
                DrmEvent::FlipComplete {
                    sequence: 99,
                    tv_sec: 1234,
                    tv_usec: 567_890,
                    crtc_id: None,
                    user_data: 0xdead_beef_cafe_1234,
                },
                32,
            )))
        );

        // Ignored event (e.g. VBLANK or CRTC_SEQUENCE)
        let vblank_ignored = abi::drm_event_vblank {
            base: abi::drm_event { type_: abi::DRM_EVENT_VBLANK, length: 32 },
            ..vblank
        };
        assert_eq!(
            parse_event(&to_bytes(&vblank_ignored)),
            Ok(Some((DrmEvent::Ignored { event_type: abi::DRM_EVENT_VBLANK }, 32,)))
        );
    }
}
