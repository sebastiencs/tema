use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
};

#[cfg(test)]
use crate::kms::types::DumbBufferInfo;
use crate::kms::{
    abi,
    atomic::AtomicReq,
    types::{
        AtomicCommitFlags, BlobId, ClientCap, ConnectorId, ConnectorInfo, ConnectorState, CrtcId,
        CrtcInfo, DriverCap, DriverInfo, EncoderId, EncoderInfo, EnumValue, FbCmd2Flags, FbId,
        FbParams, GemHandle, KmsBlobElement, KmsObject, Mode, PlaneId, PlaneInfo, PropId,
        PropertyInfo, PropertyValueType, ResourceHandles,
    },
};

const MAX_DISCOVERY_RETRIES: usize = 8;

fn discovery_retry_exhausted() -> io::Error {
    io::Error::new(io::ErrorKind::Other, "drm ioctl buffer count kept growing")
}

fn slice_ptr_or_zero<T>(slice: &[T]) -> u64 {
    if slice.is_empty() {
        0
    } else {
        slice.as_ptr() as u64
    }
}

fn mut_slice_ptr_or_zero<T>(slice: &mut [T]) -> u64 {
    if slice.is_empty() {
        0
    } else {
        slice.as_mut_ptr() as u64
    }
}

fn bytes_trim_nul_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |idx| idx + 1);
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn c_char_array_to_string(buf: &[libc::c_char]) -> String {
    let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn decode_property_value_type(
    flags: u32,
    values: &[u64],
    enums: Vec<EnumValue>,
) -> PropertyValueType {
    match flags & (abi::DRM_MODE_PROP_LEGACY_TYPE | abi::DRM_MODE_PROP_EXTENDED_TYPE) {
        abi::DRM_MODE_PROP_RANGE => match (values.first(), values.get(1)) {
            (Some(&min), Some(&max)) => PropertyValueType::Range(min, max),
            _ => PropertyValueType::Unknown(flags),
        },
        abi::DRM_MODE_PROP_SIGNED_RANGE => match (values.first(), values.get(1)) {
            (Some(&min), Some(&max)) => PropertyValueType::SignedRange(min as i64, max as i64),
            _ => PropertyValueType::Unknown(flags),
        },
        abi::DRM_MODE_PROP_ENUM => PropertyValueType::Enum(enums),
        abi::DRM_MODE_PROP_BITMASK => PropertyValueType::Bitmask(enums),
        abi::DRM_MODE_PROP_BLOB => PropertyValueType::Blob,
        abi::DRM_MODE_PROP_OBJECT => match values.first() {
            Some(&obj_type) => PropertyValueType::Object(obj_type as u32),
            None => PropertyValueType::Unknown(flags),
        },
        _ => PropertyValueType::Unknown(flags),
    }
}

fn fb_cmd2_from_params(params: &FbParams) -> abi::drm_mode_fb_cmd2 {
    let flags = params.flags.bits()
        | if params.modifiers.is_some() { FbCmd2Flags::MODIFIERS.bits() } else { 0 };
    abi::drm_mode_fb_cmd2 {
        fb_id: 0,
        width: params.width,
        height: params.height,
        pixel_format: params.fourcc.as_u32(),
        flags,
        handles: params
            .handles
            .map(|handle| handle.map_or(0, GemHandle::raw)),
        pitches: params.pitches,
        offsets: params.offsets,
        modifier: params.modifiers.unwrap_or([0; 4]),
    }
}

/// Lease created by `DRM_IOCTL_MODE_CREATE_LEASE`.
#[derive(Debug)]
pub struct CreatedLease {
    pub lessee_id: u32,
    pub fd: OwnedFd,
}

/// Zero-cost borrowed wrapper around a DRM primary or render node file descriptor.
#[derive(Copy, Clone, Debug)]
pub struct KmsFd<'a>(BorrowedFd<'a>);

impl<'a> KmsFd<'a> {
    pub fn new<F: AsFd + ?Sized>(fd: &'a F) -> Self {
        Self(fd.as_fd())
    }

    pub fn as_raw_fd(self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn set_client_cap(self, cap: ClientCap, value: bool) -> io::Result<()> {
        let capability = match cap {
            ClientCap::UniversalPlanes => abi::DRM_CLIENT_CAP_UNIVERSAL_PLANES,
            ClientCap::Atomic => abi::DRM_CLIENT_CAP_ATOMIC,
            ClientCap::CursorPlaneHotspot => abi::DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,
            ClientCap::PlaneColorPipeline => abi::DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE,
        };
        let arg = abi::drm_set_client_cap { capability, value: u64::from(value) };
        abi::ioctl_result(unsafe { abi::drm_ioctl_set_client_cap(self.as_raw_fd(), &arg) })
    }

    pub fn get_driver_cap(self, cap: DriverCap) -> io::Result<u64> {
        let capability = match cap {
            DriverCap::CursorWidth => abi::DRM_CAP_CURSOR_WIDTH,
            DriverCap::CursorHeight => abi::DRM_CAP_CURSOR_HEIGHT,
            DriverCap::TimelineSyncObj => abi::DRM_CAP_SYNCOBJ_TIMELINE,
            DriverCap::AtomicAsyncPageFlip => abi::DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP,
        };
        let mut arg = abi::drm_get_cap { capability, value: 0 };
        abi::ioctl_result(unsafe { abi::drm_ioctl_get_cap(self.as_raw_fd(), &mut arg) })?;
        Ok(arg.value)
    }

    pub fn get_driver(self) -> io::Result<DriverInfo> {
        let mut arg = abi::drm_version::default();
        abi::ioctl_result(unsafe { abi::drm_ioctl_version(self.as_raw_fd(), &mut arg) })?;

        let mut name_buf = vec![0u8; arg.name_len];
        let mut date_buf = vec![0u8; arg.date_len];
        let mut desc_buf = vec![0u8; arg.desc_len];

        if !name_buf.is_empty() || !date_buf.is_empty() || !desc_buf.is_empty() {
            arg.name = if name_buf.is_empty() {
                core::ptr::null_mut()
            } else {
                name_buf.as_mut_ptr().cast::<libc::c_char>()
            };
            arg.date = if date_buf.is_empty() {
                core::ptr::null_mut()
            } else {
                date_buf.as_mut_ptr().cast::<libc::c_char>()
            };
            arg.desc = if desc_buf.is_empty() {
                core::ptr::null_mut()
            } else {
                desc_buf.as_mut_ptr().cast::<libc::c_char>()
            };
            abi::ioctl_result(unsafe { abi::drm_ioctl_version(self.as_raw_fd(), &mut arg) })?;
            name_buf.truncate(arg.name_len);
            date_buf.truncate(arg.date_len);
            desc_buf.truncate(arg.desc_len);
        }

        Ok(DriverInfo {
            version_major: arg.version_major,
            version_minor: arg.version_minor,
            version_patchlevel: arg.version_patchlevel,
            name: bytes_trim_nul_to_string(&name_buf),
            date: bytes_trim_nul_to_string(&date_buf),
            desc: bytes_trim_nul_to_string(&desc_buf),
        })
    }

    pub fn resources(self) -> io::Result<ResourceHandles> {
        let mut arg = abi::drm_mode_card_res::default();
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_get_resources(self.as_raw_fd(), &mut arg)
        })?;

        if arg.count_fbs == 0
            && arg.count_crtcs == 0
            && arg.count_connectors == 0
            && arg.count_encoders == 0
        {
            return Ok(ResourceHandles {
                min_width: arg.min_width,
                max_width: arg.max_width,
                min_height: arg.min_height,
                max_height: arg.max_height,
                ..Default::default()
            });
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let mut fbs = vec![0u32; arg.count_fbs as usize];
            let mut crtcs = vec![0u32; arg.count_crtcs as usize];
            let mut connectors = vec![0u32; arg.count_connectors as usize];
            let mut encoders = vec![0u32; arg.count_encoders as usize];

            let mut pass2 = abi::drm_mode_card_res {
                fb_id_ptr: mut_slice_ptr_or_zero(&mut fbs),
                crtc_id_ptr: mut_slice_ptr_or_zero(&mut crtcs),
                connector_id_ptr: mut_slice_ptr_or_zero(&mut connectors),
                encoder_id_ptr: mut_slice_ptr_or_zero(&mut encoders),
                count_fbs: fbs.len() as u32,
                count_crtcs: crtcs.len() as u32,
                count_connectors: connectors.len() as u32,
                count_encoders: encoders.len() as u32,
                ..Default::default()
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_resources(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.count_fbs as usize <= fbs.len()
                && pass2.count_crtcs as usize <= crtcs.len()
                && pass2.count_connectors as usize <= connectors.len()
                && pass2.count_encoders as usize <= encoders.len()
            {
                fbs.truncate(pass2.count_fbs as usize);
                crtcs.truncate(pass2.count_crtcs as usize);
                connectors.truncate(pass2.count_connectors as usize);
                encoders.truncate(pass2.count_encoders as usize);

                return Ok(ResourceHandles {
                    crtcs: crtcs.into_iter().filter_map(CrtcId::new).collect(),
                    connectors: connectors
                        .into_iter()
                        .filter_map(ConnectorId::new)
                        .collect(),
                    encoders: encoders.into_iter().filter_map(EncoderId::new).collect(),
                    framebuffers: fbs.into_iter().filter_map(FbId::new).collect(),
                    min_width: pass2.min_width,
                    max_width: pass2.max_width,
                    min_height: pass2.min_height,
                    max_height: pass2.max_height,
                });
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn planes(self) -> io::Result<Vec<PlaneId>> {
        let mut arg = abi::drm_mode_get_plane_res::default();
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_get_plane_resources(self.as_raw_fd(), &mut arg)
        })?;

        if arg.count_planes == 0 {
            return Ok(Vec::new());
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let mut planes = vec![0u32; arg.count_planes as usize];
            let mut pass2 = abi::drm_mode_get_plane_res {
                plane_id_ptr: mut_slice_ptr_or_zero(&mut planes),
                count_planes: planes.len() as u32,
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_plane_resources(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.count_planes as usize <= planes.len() {
                planes.truncate(pass2.count_planes as usize);
                return Ok(planes.into_iter().filter_map(PlaneId::new).collect());
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn connector(self, id: ConnectorId, force_probe: bool) -> io::Result<ConnectorInfo> {
        let mut dummy_mode = [abi::drm_mode_modeinfo::default(); 1];
        let mut arg = abi::drm_mode_get_connector {
            connector_id: id.raw(),
            modes_ptr: if force_probe { 0 } else { dummy_mode.as_mut_ptr() as u64 },
            count_modes: if force_probe { 0 } else { 1 },
            ..Default::default()
        };

        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_get_connector(self.as_raw_fd(), &mut arg)
        })?;

        let decode = |hdr: &abi::drm_mode_get_connector,
                      encoders: Vec<u32>,
                      modes: Vec<abi::drm_mode_modeinfo>| {
            ConnectorInfo {
                id,
                connector_type: hdr.connector_type,
                interface_id: hdr.connector_type_id,
                state: match hdr.connection {
                    abi::DRM_MODE_CONNECTED => ConnectorState::Connected,
                    abi::DRM_MODE_DISCONNECTED => ConnectorState::Disconnected,
                    _ => ConnectorState::Unknown,
                },
                size: if hdr.mm_width == 0 && hdr.mm_height == 0 {
                    None
                } else {
                    Some((hdr.mm_width, hdr.mm_height))
                },
                current_encoder: EncoderId::new(hdr.encoder_id),
                encoders: encoders.into_iter().filter_map(EncoderId::new).collect(),
                modes: modes.into_iter().map(Mode::from_raw).collect(),
            }
        };

        if arg.count_modes == 0 && arg.count_encoders == 0 {
            return Ok(decode(&arg, Vec::new(), Vec::new()));
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            // Keep at least a 1-element dummy modes buffer so pass 2+ never triggers an EDID probe.
            let mut modes =
                vec![abi::drm_mode_modeinfo::default(); (arg.count_modes as usize).max(1)];
            let mut encoders = vec![0u32; arg.count_encoders as usize];

            let mut pass2 = abi::drm_mode_get_connector {
                encoders_ptr: mut_slice_ptr_or_zero(&mut encoders),
                modes_ptr: modes.as_mut_ptr() as u64,
                props_ptr: 0,
                prop_values_ptr: 0,
                count_modes: modes.len() as u32,
                count_props: 0,
                count_encoders: encoders.len() as u32,
                connector_id: id.raw(),
                ..Default::default()
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_connector(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.count_modes as usize <= modes.len()
                && pass2.count_encoders as usize <= encoders.len()
            {
                modes.truncate(pass2.count_modes as usize);
                encoders.truncate(pass2.count_encoders as usize);
                return Ok(decode(&pass2, encoders, modes));
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn encoder(self, id: EncoderId) -> io::Result<EncoderInfo> {
        let mut arg = abi::drm_mode_get_encoder { encoder_id: id.raw(), ..Default::default() };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_get_encoder(self.as_raw_fd(), &mut arg) })?;

        Ok(EncoderInfo {
            id,
            encoder_type: arg.encoder_type,
            crtc: CrtcId::new(arg.crtc_id),
            possible_crtcs: arg.possible_crtcs,
            possible_clones: arg.possible_clones,
        })
    }

    pub fn crtc(self, id: CrtcId) -> io::Result<CrtcInfo> {
        let mut arg = abi::drm_mode_crtc { crtc_id: id.raw(), ..Default::default() };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_get_crtc(self.as_raw_fd(), &mut arg) })?;

        Ok(CrtcInfo {
            id,
            fb: FbId::new(arg.fb_id),
            position: (arg.x, arg.y),
            gamma_size: arg.gamma_size,
            mode: (arg.mode_valid != 0).then(|| Mode::from_raw(arg.mode)),
        })
    }

    pub fn plane(self, id: PlaneId) -> io::Result<PlaneInfo> {
        let mut arg = abi::drm_mode_get_plane { plane_id: id.raw(), ..Default::default() };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_get_plane(self.as_raw_fd(), &mut arg) })?;

        if arg.count_format_types == 0 {
            return Ok(PlaneInfo {
                id,
                crtc: CrtcId::new(arg.crtc_id),
                fb: FbId::new(arg.fb_id),
                possible_crtcs: arg.possible_crtcs,
                formats: Vec::new(),
            });
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let mut formats = vec![0u32; arg.count_format_types as usize];
            let mut pass2 = abi::drm_mode_get_plane {
                plane_id: id.raw(),
                count_format_types: formats.len() as u32,
                format_type_ptr: mut_slice_ptr_or_zero(&mut formats),
                ..Default::default()
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_plane(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.count_format_types as usize <= formats.len() {
                formats.truncate(pass2.count_format_types as usize);
                return Ok(PlaneInfo {
                    id,
                    crtc: CrtcId::new(pass2.crtc_id),
                    fb: FbId::new(pass2.fb_id),
                    possible_crtcs: pass2.possible_crtcs,
                    formats,
                });
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn properties(self, obj: impl Into<KmsObject>) -> io::Result<Vec<(PropId, u64)>> {
        let obj = obj.into();
        let mut arg = abi::drm_mode_obj_get_properties {
            obj_id: obj.id(),
            obj_type: obj.object_type(),
            ..Default::default()
        };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_obj_get_properties(self.as_raw_fd(), &mut arg)
        })?;

        if arg.count_props == 0 {
            return Ok(Vec::new());
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let mut props = vec![0u32; arg.count_props as usize];
            let mut values = vec![0u64; arg.count_props as usize];
            let mut pass2 = abi::drm_mode_obj_get_properties {
                props_ptr: mut_slice_ptr_or_zero(&mut props),
                prop_values_ptr: mut_slice_ptr_or_zero(&mut values),
                count_props: props.len() as u32,
                obj_id: obj.id(),
                obj_type: obj.object_type(),
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_obj_get_properties(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.count_props as usize <= props.len() {
                let count = pass2.count_props as usize;
                props.truncate(count);
                values.truncate(count);
                return Ok(props
                    .into_iter()
                    .zip(values)
                    .filter_map(|(prop, value)| PropId::new(prop).map(|prop_id| (prop_id, value)))
                    .collect());
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn property(self, id: PropId) -> io::Result<PropertyInfo> {
        let mut arg = abi::drm_mode_get_property { prop_id: id.raw(), ..Default::default() };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_get_property(self.as_raw_fd(), &mut arg) })?;

        let wants_enums = (arg.flags & (abi::DRM_MODE_PROP_ENUM | abi::DRM_MODE_PROP_BITMASK)) != 0;
        let decode = |hdr: &abi::drm_mode_get_property,
                      values: &[u64],
                      enums: Vec<abi::drm_mode_property_enum>| {
            let enum_values = enums
                .into_iter()
                .map(|entry| EnumValue {
                    value: entry.value,
                    name: c_char_array_to_string(&entry.name),
                })
                .collect();
            PropertyInfo {
                id,
                name: c_char_array_to_string(&hdr.name),
                immutable: (hdr.flags & abi::DRM_MODE_PROP_IMMUTABLE) != 0,
                atomic: (hdr.flags & abi::DRM_MODE_PROP_ATOMIC) != 0,
                value_type: decode_property_value_type(hdr.flags, values, enum_values),
            }
        };

        if arg.count_values == 0 && (!wants_enums || arg.count_enum_blobs == 0) {
            return Ok(decode(&arg, &[], Vec::new()));
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let wants_enums =
                (arg.flags & (abi::DRM_MODE_PROP_ENUM | abi::DRM_MODE_PROP_BITMASK)) != 0;
            let mut values = vec![0u64; arg.count_values as usize];
            let mut enums = if wants_enums {
                vec![abi::drm_mode_property_enum::default(); arg.count_enum_blobs as usize]
            } else {
                Vec::new()
            };

            let mut pass2 = abi::drm_mode_get_property {
                values_ptr: mut_slice_ptr_or_zero(&mut values),
                enum_blob_ptr: if wants_enums { mut_slice_ptr_or_zero(&mut enums) } else { 0 },
                prop_id: id.raw(),
                count_values: values.len() as u32,
                count_enum_blobs: if wants_enums { enums.len() as u32 } else { 0 },
                ..Default::default()
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_property(self.as_raw_fd(), &mut pass2)
            })?;

            let wants_enums =
                (pass2.flags & (abi::DRM_MODE_PROP_ENUM | abi::DRM_MODE_PROP_BITMASK)) != 0;
            if pass2.count_values as usize <= values.len()
                && (!wants_enums || pass2.count_enum_blobs as usize <= enums.len())
            {
                values.truncate(pass2.count_values as usize);
                if wants_enums {
                    enums.truncate(pass2.count_enum_blobs as usize);
                } else {
                    enums.clear();
                }
                return Ok(decode(&pass2, &values, enums));
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn property_blob(self, id: BlobId) -> io::Result<Vec<u8>> {
        let mut arg = abi::drm_mode_get_blob { blob_id: id.raw(), ..Default::default() };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_get_prop_blob(self.as_raw_fd(), &mut arg)
        })?;

        if arg.length == 0 {
            return Ok(Vec::new());
        }

        for _ in 0..MAX_DISCOVERY_RETRIES {
            let mut data = vec![0u8; arg.length as usize];
            let mut pass2 = abi::drm_mode_get_blob {
                blob_id: id.raw(),
                length: data.len() as u32,
                data: mut_slice_ptr_or_zero(&mut data),
            };

            abi::ioctl_result(unsafe {
                abi::drm_ioctl_mode_get_prop_blob(self.as_raw_fd(), &mut pass2)
            })?;

            if pass2.length as usize <= data.len() {
                data.truncate(pass2.length as usize);
                return Ok(data);
            }

            arg = pass2;
        }

        Err(discovery_retry_exhausted())
    }

    pub fn create_blob(self, data: &[u8]) -> io::Result<BlobId> {
        let length = u32::try_from(data.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "blob too large"))?;
        let mut arg =
            abi::drm_mode_create_blob { data: slice_ptr_or_zero(data), length, blob_id: 0 };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_create_prop_blob(self.as_raw_fd(), &mut arg)
        })?;
        BlobId::new(arg.blob_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero blob id"))
    }

    pub fn create_blob_typed<T: KmsBlobElement>(self, value: &T) -> io::Result<BlobId> {
        let bytes = unsafe {
            core::slice::from_raw_parts((value as *const T).cast::<u8>(), core::mem::size_of::<T>())
        };
        self.create_blob(bytes)
    }

    pub fn create_blob_slice<T: KmsBlobElement>(self, slice: &[T]) -> io::Result<BlobId> {
        let byte_len = core::mem::size_of_val(slice);
        let bytes = if byte_len == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) }
        };
        self.create_blob(bytes)
    }

    pub fn destroy_blob(self, id: BlobId) -> io::Result<()> {
        let mut arg = abi::drm_mode_destroy_blob { blob_id: id.raw() };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_mode_destroy_prop_blob(self.as_raw_fd(), &mut arg)
        })
    }

    pub fn add_framebuffer(self, params: &FbParams) -> io::Result<FbId> {
        let mut cmd = fb_cmd2_from_params(params);
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_add_fb2(self.as_raw_fd(), &mut cmd) })?;
        FbId::new(cmd.fb_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero framebuffer id"))
    }

    pub fn destroy_framebuffer(self, id: FbId) -> io::Result<()> {
        let mut fb_id = id.raw();
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_rm_fb(self.as_raw_fd(), &mut fb_id) })
    }

    pub fn prime_fd_to_handle(self, fd: BorrowedFd<'_>) -> io::Result<GemHandle> {
        let mut arg = abi::drm_prime_handle { handle: 0, flags: 0, fd: fd.as_raw_fd() };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_prime_fd_to_handle(self.as_raw_fd(), &mut arg)
        })?;
        GemHandle::new(arg.handle)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero gem handle"))
    }

    #[allow(dead_code)]
    pub fn prime_handle_to_fd(self, handle: GemHandle, flags: u32) -> io::Result<OwnedFd> {
        let mut arg = abi::drm_prime_handle { handle: handle.raw(), flags, fd: -1 };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_prime_handle_to_fd(self.as_raw_fd(), &mut arg)
        })?;
        if arg.fd < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "negative prime fd"));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
    }

    pub fn gem_close(self, handle: GemHandle) -> io::Result<()> {
        let arg = abi::drm_gem_close { handle: handle.raw(), pad: 0 };
        abi::ioctl_result(unsafe { abi::drm_ioctl_gem_close(self.as_raw_fd(), &arg) })
    }

    #[cfg(test)]
    pub fn create_dumb(self, width: u32, height: u32, bpp: u32) -> io::Result<DumbBufferInfo> {
        let mut arg = abi::drm_mode_create_dumb {
            height,
            width,
            bpp,
            flags: 0,
            handle: 0,
            pitch: 0,
            size: 0,
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_create_dumb(self.as_raw_fd(), &mut arg) })?;
        let handle = GemHandle::new(arg.handle)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero gem handle"))?;
        Ok(DumbBufferInfo { handle, pitch: arg.pitch, size: arg.size })
    }

    #[cfg(test)]
    pub fn map_dumb(self, handle: GemHandle) -> io::Result<u64> {
        let mut arg = abi::drm_mode_map_dumb { handle: handle.raw(), pad: 0, offset: 0 };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_map_dumb(self.as_raw_fd(), &mut arg) })?;
        Ok(arg.offset)
    }

    #[cfg(test)]
    pub fn destroy_dumb(self, handle: GemHandle) -> io::Result<()> {
        let mut arg = abi::drm_mode_destroy_dumb { handle: handle.raw() };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_destroy_dumb(self.as_raw_fd(), &mut arg) })
    }

    pub fn atomic_commit(
        self,
        req: &AtomicReq,
        flags: AtomicCommitFlags,
        user_data: u64,
    ) -> io::Result<()> {
        let count_objs = u32::try_from(req.objects().len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many atomic objects"))?;
        let mut arg = abi::drm_mode_atomic {
            flags: flags.bits(),
            count_objs,
            objs_ptr: slice_ptr_or_zero(req.objects()),
            count_props_ptr: slice_ptr_or_zero(req.count_props_per_object()),
            props_ptr: slice_ptr_or_zero(req.props()),
            prop_values_ptr: slice_ptr_or_zero(req.values()),
            reserved: 0,
            user_data,
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_atomic(self.as_raw_fd(), &mut arg) })
    }

    pub fn create_lease_with_id(self, objects: &[u32], flags: u32) -> io::Result<CreatedLease> {
        let object_count = u32::try_from(objects.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many lease objects"))?;
        let mut arg = abi::drm_mode_create_lease {
            object_ids: slice_ptr_or_zero(objects),
            object_count,
            flags,
            lessee_id: 0,
            fd: 0,
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_create_lease(self.as_raw_fd(), &mut arg) })?;
        let fd = i32::try_from(arg.fd)
            .ok()
            .filter(|&fd| fd >= 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid lease fd"))?;
        Ok(CreatedLease {
            lessee_id: arg.lessee_id,
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub fn create_lease(self, objects: &[u32], flags: u32) -> io::Result<OwnedFd> {
        self.create_lease_with_id(objects, flags)
            .map(|lease| lease.fd)
    }

    pub fn revoke_lease(self, lessee_id: u32) -> io::Result<()> {
        let mut arg = abi::drm_mode_revoke_lease { lessee_id };
        abi::ioctl_result(unsafe { abi::drm_ioctl_mode_revoke_lease(self.as_raw_fd(), &mut arg) })
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::kms::types::DrmFourcc};

    #[test]
    fn decode_property_value_type_handles_all_drm_prop_kinds() {
        let range_flags =
            abi::DRM_MODE_PROP_RANGE | abi::DRM_MODE_PROP_ATOMIC | abi::DRM_MODE_PROP_IMMUTABLE;
        assert_eq!(
            decode_property_value_type(range_flags, &[10, 200], Vec::new()),
            PropertyValueType::Range(10, 200)
        );
        assert_eq!(
            decode_property_value_type(range_flags, &[10], Vec::new()),
            PropertyValueType::Unknown(range_flags)
        );

        let signed_flags = abi::DRM_MODE_PROP_SIGNED_RANGE | abi::DRM_MODE_PROP_ATOMIC;
        assert_eq!(
            decode_property_value_type(signed_flags, &[(-64i64) as u64, 64], Vec::new()),
            PropertyValueType::SignedRange(-64, 64)
        );
        assert_eq!(
            decode_property_value_type(signed_flags, &[], Vec::new()),
            PropertyValueType::Unknown(signed_flags)
        );

        let enums = vec![
            EnumValue { value: 0, name: "Overlay".to_owned() },
            EnumValue { value: 1, name: "Primary".to_owned() },
        ];
        assert_eq!(
            decode_property_value_type(abi::DRM_MODE_PROP_ENUM, &[], enums.clone()),
            PropertyValueType::Enum(enums.clone())
        );
        assert_eq!(
            decode_property_value_type(abi::DRM_MODE_PROP_BITMASK, &[], enums.clone()),
            PropertyValueType::Bitmask(enums)
        );

        assert_eq!(
            decode_property_value_type(
                abi::DRM_MODE_PROP_BLOB | abi::DRM_MODE_PROP_IMMUTABLE,
                &[],
                Vec::new()
            ),
            PropertyValueType::Blob
        );

        assert_eq!(
            decode_property_value_type(
                abi::DRM_MODE_PROP_OBJECT | abi::DRM_MODE_PROP_ATOMIC,
                &[u64::from(abi::DRM_MODE_OBJECT_CRTC)],
                Vec::new()
            ),
            PropertyValueType::Object(abi::DRM_MODE_OBJECT_CRTC)
        );
        assert_eq!(
            decode_property_value_type(abi::DRM_MODE_PROP_OBJECT, &[], Vec::new()),
            PropertyValueType::Unknown(abi::DRM_MODE_PROP_OBJECT)
        );

        let unknown_flags = 1 << 9;
        assert_eq!(
            decode_property_value_type(unknown_flags, &[], Vec::new()),
            PropertyValueType::Unknown(unknown_flags)
        );
    }

    #[test]
    fn fb_params_builds_fb_cmd2_with_and_without_modifiers() {
        let h0 = GemHandle::new(11).unwrap();
        let h1 = GemHandle::new(22).unwrap();

        let without_mod = FbParams {
            width: 1920,
            height: 1080,
            fourcc: DrmFourcc::Nv12,
            handles: [Some(h0), Some(h1), None, None],
            pitches: [1920, 1920, 0, 0],
            offsets: [0, 1920 * 1080, 0, 0],
            modifiers: None,
            flags: FbCmd2Flags::INTERLACED,
        };
        let cmd_no_mod = fb_cmd2_from_params(&without_mod);
        assert_eq!(cmd_no_mod.fb_id, 0);
        assert_eq!(cmd_no_mod.width, 1920);
        assert_eq!(cmd_no_mod.height, 1080);
        assert_eq!(cmd_no_mod.pixel_format, DrmFourcc::Nv12.as_u32());
        assert_eq!(cmd_no_mod.flags, abi::DRM_MODE_FB_INTERLACED);
        assert_eq!(cmd_no_mod.handles, [11, 22, 0, 0]);
        assert_eq!(cmd_no_mod.pitches, [1920, 1920, 0, 0]);
        assert_eq!(cmd_no_mod.offsets, [0, 1920 * 1080, 0, 0]);
        assert_eq!(cmd_no_mod.modifier, [0; 4]);

        let mods = [0x0100_0000_0000_0001, 0x0100_0000_0000_0002, 0, 0];
        let with_mod = FbParams { modifiers: Some(mods), ..without_mod };
        let cmd_with_mod = fb_cmd2_from_params(&with_mod);
        assert_eq!(cmd_with_mod.flags, abi::DRM_MODE_FB_INTERLACED | abi::DRM_MODE_FB_MODIFIERS);
        assert_eq!(cmd_with_mod.modifier, mods);
    }

    #[test]
    fn c_char_array_to_string_handles_nul_and_full_buffers() {
        let empty = [0 as libc::c_char; abi::DRM_PROP_NAME_LEN];
        assert_eq!(c_char_array_to_string(&empty), "");

        let mut nul_terminated = [b'Z' as libc::c_char; abi::DRM_PROP_NAME_LEN];
        for (dst, &src) in nul_terminated.iter_mut().zip(b"CRTC_ID\0ignored".iter()) {
            *dst = src as libc::c_char;
        }
        assert_eq!(c_char_array_to_string(&nul_terminated), "CRTC_ID");

        let full = [b'A' as libc::c_char; abi::DRM_PROP_NAME_LEN];
        assert_eq!(c_char_array_to_string(&full), "A".repeat(abi::DRM_PROP_NAME_LEN));

        let mut invalid_utf8 = [0 as libc::c_char; 8];
        invalid_utf8[0] = b'a' as libc::c_char;
        invalid_utf8[1] = 0xffu8 as libc::c_char;
        invalid_utf8[2] = b'b' as libc::c_char;
        assert_eq!(c_char_array_to_string(&invalid_utf8), "a\u{FFFD}b");
    }
}
