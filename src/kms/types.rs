use core::ffi::CStr;

use crate::kms::abi;

macro_rules! define_kms_id {
    ($name:ident) => {
        #[repr(transparent)]
        #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(core::num::NonZeroU32);

        impl $name {
            pub const fn new(raw: u32) -> Option<Self> {
                match core::num::NonZeroU32::new(raw) {
                    Some(id) => Some(Self(id)),
                    None => None,
                }
            }

            #[allow(dead_code)]
            pub const fn from_non_zero(id: core::num::NonZeroU32) -> Self {
                Self(id)
            }

            pub const fn raw(self) -> u32 {
                self.0.get()
            }

            #[allow(dead_code)]
            pub const fn as_non_zero(self) -> core::num::NonZeroU32 {
                self.0
            }
        }
    };
}

define_kms_id!(CrtcId);
define_kms_id!(PlaneId);
define_kms_id!(ConnectorId);
define_kms_id!(EncoderId);
define_kms_id!(FbId);
define_kms_id!(PropId);
define_kms_id!(BlobId);
define_kms_id!(SyncobjId);
define_kms_id!(GemHandle);
define_kms_id!(ColoropId);

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KmsObject {
    Crtc(CrtcId),
    Plane(PlaneId),
    Connector(ConnectorId),
    Colorop(ColoropId),
}

impl KmsObject {
    pub const fn id(self) -> u32 {
        match self {
            Self::Crtc(id) => id.raw(),
            Self::Plane(id) => id.raw(),
            Self::Connector(id) => id.raw(),
            Self::Colorop(id) => id.raw(),
        }
    }

    pub const fn object_type(self) -> u32 {
        match self {
            Self::Crtc(_) => abi::DRM_MODE_OBJECT_CRTC,
            Self::Plane(_) => abi::DRM_MODE_OBJECT_PLANE,
            Self::Connector(_) => abi::DRM_MODE_OBJECT_CONNECTOR,
            Self::Colorop(_) => abi::DRM_MODE_OBJECT_COLOROP,
        }
    }
}

impl From<CrtcId> for KmsObject {
    fn from(id: CrtcId) -> Self {
        Self::Crtc(id)
    }
}

impl From<PlaneId> for KmsObject {
    fn from(id: PlaneId) -> Self {
        Self::Plane(id)
    }
}

impl From<ConnectorId> for KmsObject {
    fn from(id: ConnectorId) -> Self {
        Self::Connector(id)
    }
}

impl From<ColoropId> for KmsObject {
    fn from(id: ColoropId) -> Self {
        Self::Colorop(id)
    }
}

pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    u32::from_le_bytes([a, b, c, d])
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UnknownFourcc(pub u32);

impl std::fmt::Display for UnknownFourcc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown DRM fourcc: {:#010x}", self.0)
    }
}

impl std::error::Error for UnknownFourcc {}

#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DrmFourcc {
    Argb8888 = fourcc(b'A', b'R', b'2', b'4'),
    Xrgb8888 = fourcc(b'X', b'R', b'2', b'4'),
    Abgr8888 = fourcc(b'A', b'B', b'2', b'4'),
    Xbgr8888 = fourcc(b'X', b'B', b'2', b'4'),
    Rgba8888 = fourcc(b'R', b'A', b'2', b'4'),
    Argb2101010 = fourcc(b'A', b'R', b'3', b'0'),
    Xrgb2101010 = fourcc(b'X', b'R', b'3', b'0'),
    Abgr2101010 = fourcc(b'A', b'B', b'3', b'0'),
    Xbgr2101010 = fourcc(b'X', b'B', b'3', b'0'),
    Abgr16161616f = fourcc(b'A', b'B', b'4', b'H'),
    Xbgr16161616f = fourcc(b'X', b'B', b'4', b'H'),
    Nv12 = fourcc(b'N', b'V', b'1', b'2'),
    P010 = fourcc(b'P', b'0', b'1', b'0'),
    R8 = fourcc(b'R', b'8', b' ', b' '),
    R16 = fourcc(b'R', b'1', b'6', b' '),
    Gr88 = fourcc(b'G', b'R', b'8', b'8'),
    Gr1616 = fourcc(b'G', b'R', b'3', b'2'),
}

impl DrmFourcc {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

impl TryFrom<u32> for DrmFourcc {
    type Error = UnknownFourcc;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            v if v == Self::Argb8888 as u32 => Ok(Self::Argb8888),
            v if v == Self::Xrgb8888 as u32 => Ok(Self::Xrgb8888),
            v if v == Self::Abgr8888 as u32 => Ok(Self::Abgr8888),
            v if v == Self::Xbgr8888 as u32 => Ok(Self::Xbgr8888),
            v if v == Self::Rgba8888 as u32 => Ok(Self::Rgba8888),
            v if v == Self::Argb2101010 as u32 => Ok(Self::Argb2101010),
            v if v == Self::Xrgb2101010 as u32 => Ok(Self::Xrgb2101010),
            v if v == Self::Abgr2101010 as u32 => Ok(Self::Abgr2101010),
            v if v == Self::Xbgr2101010 as u32 => Ok(Self::Xbgr2101010),
            v if v == Self::Abgr16161616f as u32 => Ok(Self::Abgr16161616f),
            v if v == Self::Xbgr16161616f as u32 => Ok(Self::Xbgr16161616f),
            v if v == Self::Nv12 as u32 => Ok(Self::Nv12),
            v if v == Self::P010 as u32 => Ok(Self::P010),
            v if v == Self::R8 as u32 => Ok(Self::R8),
            v if v == Self::R16 as u32 => Ok(Self::R16),
            v if v == Self::Gr88 as u32 => Ok(Self::Gr88),
            v if v == Self::Gr1616 as u32 => Ok(Self::Gr1616),
            other => Err(UnknownFourcc(other)),
        }
    }
}

pub type ModeInfo = crate::kms::abi::drm_mode_modeinfo;
pub type ColorCtm = crate::kms::abi::drm_color_ctm;
pub type ColorLut = crate::kms::abi::drm_color_lut;
pub type ColorCtm3x4 = crate::kms::abi::drm_color_ctm_3x4;
pub type ColorLut32 = crate::kms::abi::drm_color_lut32;
pub type ModeRect = crate::kms::abi::drm_mode_rect;
pub type FormatModifierBlobHeader = crate::kms::abi::drm_format_modifier_blob;
pub type FormatModifierEntry = crate::kms::abi::drm_format_modifier;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Mode(ModeInfo);

impl Mode {
    pub const fn from_raw(raw: ModeInfo) -> Self {
        Self(raw)
    }

    pub const fn raw(&self) -> &ModeInfo {
        &self.0
    }

    #[allow(dead_code)]
    pub fn as_raw_bytes(&self) -> &[u8] {
        unsafe {
            core::slice::from_raw_parts(
                (&self.0 as *const ModeInfo).cast::<u8>(),
                core::mem::size_of::<ModeInfo>(),
            )
        }
    }

    pub const fn clock(&self) -> u32 {
        self.0.clock
    }

    pub const fn size(&self) -> (u16, u16) {
        (self.0.hdisplay, self.0.vdisplay)
    }

    pub const fn hsync(&self) -> (u16, u16, u16) {
        (self.0.hsync_start, self.0.hsync_end, self.0.htotal)
    }

    pub const fn vsync(&self) -> (u16, u16, u16) {
        (self.0.vsync_start, self.0.vsync_end, self.0.vtotal)
    }

    pub const fn hskew(&self) -> u16 {
        self.0.hskew
    }

    pub const fn vscan(&self) -> u16 {
        self.0.vscan
    }

    #[allow(dead_code)]
    pub const fn vrefresh(&self) -> u32 {
        self.0.vrefresh
    }

    pub const fn flags(&self) -> ModeFlags {
        ModeFlags::from_bits_retain(self.0.flags)
    }

    pub const fn mode_type(&self) -> ModeTypeFlags {
        ModeTypeFlags::from_bits_retain(self.0.type_)
    }

    #[allow(dead_code)]
    pub fn name(&self) -> &CStr {
        let bytes = unsafe {
            core::slice::from_raw_parts(self.0.name.as_ptr().cast::<u8>(), self.0.name.len())
        };
        CStr::from_bytes_until_nul(bytes).unwrap_or(c"")
    }
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ModeFlags: u32 {
        const PHSYNC    = abi::DRM_MODE_FLAG_PHSYNC;
        const NHSYNC    = abi::DRM_MODE_FLAG_NHSYNC;
        const PVSYNC    = abi::DRM_MODE_FLAG_PVSYNC;
        const NVSYNC    = abi::DRM_MODE_FLAG_NVSYNC;
        const INTERLACE = abi::DRM_MODE_FLAG_INTERLACE;
        const DBLSCAN   = abi::DRM_MODE_FLAG_DBLSCAN;
        const CSYNC     = abi::DRM_MODE_FLAG_CSYNC;
        const PCSYNC    = abi::DRM_MODE_FLAG_PCSYNC;
        const NCSYNC    = abi::DRM_MODE_FLAG_NCSYNC;
        const HSKEW     = abi::DRM_MODE_FLAG_HSKEW;
        const BCAST     = abi::DRM_MODE_FLAG_BCAST;
        const PIXMUX    = abi::DRM_MODE_FLAG_PIXMUX;
        const DBLCLK    = abi::DRM_MODE_FLAG_DBLCLK;
        const CLKDIV2   = abi::DRM_MODE_FLAG_CLKDIV2;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ModeTypeFlags: u32 {
        const BUILTIN   = abi::DRM_MODE_TYPE_BUILTIN;
        const CLOCK_C   = abi::DRM_MODE_TYPE_CLOCK_C;
        const CRTC_C    = abi::DRM_MODE_TYPE_CRTC_C;
        const PREFERRED = abi::DRM_MODE_TYPE_PREFERRED;
        const DEFAULT   = abi::DRM_MODE_TYPE_DEFAULT;
        const USERDEF   = abi::DRM_MODE_TYPE_USERDEF;
        const DRIVER    = abi::DRM_MODE_TYPE_DRIVER;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AtomicCommitFlags: u32 {
        const PAGE_FLIP_EVENT = abi::DRM_MODE_PAGE_FLIP_EVENT;
        const PAGE_FLIP_ASYNC = abi::DRM_MODE_PAGE_FLIP_ASYNC;
        const TEST_ONLY       = abi::DRM_MODE_ATOMIC_TEST_ONLY;
        const NONBLOCK        = abi::DRM_MODE_ATOMIC_NONBLOCK;
        const ALLOW_MODESET   = abi::DRM_MODE_ATOMIC_ALLOW_MODESET;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct FbCmd2Flags: u32 {
        const INTERLACED = abi::DRM_MODE_FB_INTERLACED;
        const MODIFIERS  = abi::DRM_MODE_FB_MODIFIERS;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SyncobjWaitFlags: u32 {
        const WAIT_ALL        = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL;
        const WAIT_FOR_SUBMIT = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT;
        const WAIT_AVAILABLE  = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE;
        const WAIT_DEADLINE   = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SyncobjHandleFlags: u32 {
        const EXPORT_SYNC_FILE = abi::DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE;
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClientCap {
    UniversalPlanes,
    Atomic,
    CursorPlaneHotspot,
    PlaneColorPipeline,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DriverCap {
    CursorWidth,
    CursorHeight,
    TimelineSyncObj,
    AtomicAsyncPageFlip,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConnectorState {
    Connected,
    Disconnected,
    Unknown,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PlaneType {
    Overlay = 0,
    Primary = 1,
    Cursor = 2,
}

pub fn connector_type_name(connector_type: u32) -> &'static str {
    match connector_type {
        abi::DRM_MODE_CONNECTOR_VGA => "VGA",
        abi::DRM_MODE_CONNECTOR_DVII => "DVI-I",
        abi::DRM_MODE_CONNECTOR_DVID => "DVI-D",
        abi::DRM_MODE_CONNECTOR_DVIA => "DVI-A",
        abi::DRM_MODE_CONNECTOR_COMPOSITE => "Composite",
        abi::DRM_MODE_CONNECTOR_SVIDEO => "SVIDEO",
        abi::DRM_MODE_CONNECTOR_LVDS => "LVDS",
        abi::DRM_MODE_CONNECTOR_COMPONENT => "Component",
        abi::DRM_MODE_CONNECTOR_9PINDIN => "DIN",
        abi::DRM_MODE_CONNECTOR_DISPLAYPORT => "DP",
        abi::DRM_MODE_CONNECTOR_HDMIA => "HDMI-A",
        abi::DRM_MODE_CONNECTOR_HDMIB => "HDMI-B",
        abi::DRM_MODE_CONNECTOR_TV => "TV",
        abi::DRM_MODE_CONNECTOR_EDP => "eDP",
        abi::DRM_MODE_CONNECTOR_VIRTUAL => "Virtual",
        abi::DRM_MODE_CONNECTOR_DSI => "DSI",
        abi::DRM_MODE_CONNECTOR_DPI => "DPI",
        abi::DRM_MODE_CONNECTOR_WRITEBACK => "Writeback",
        abi::DRM_MODE_CONNECTOR_SPI => "SPI",
        abi::DRM_MODE_CONNECTOR_USB => "USB",
        _ => "Unknown",
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverInfo {
    pub version_major: i32,
    pub version_minor: i32,
    pub version_patchlevel: i32,
    pub name: String,
    pub date: String,
    pub desc: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourceHandles {
    pub crtcs: Vec<CrtcId>,
    pub connectors: Vec<ConnectorId>,
    pub encoders: Vec<EncoderId>,
    pub framebuffers: Vec<FbId>,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorInfo {
    pub id: ConnectorId,
    pub connector_type: u32,
    pub interface_id: u32,
    pub state: ConnectorState,
    pub size: Option<(u32, u32)>,
    pub current_encoder: Option<EncoderId>,
    pub encoders: Vec<EncoderId>,
    pub modes: Vec<Mode>,
}

impl ConnectorInfo {
    pub fn interface_name(&self) -> &'static str {
        connector_type_name(self.connector_type)
    }
}

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EncoderInfo {
    pub id: EncoderId,
    pub encoder_type: u32,
    pub crtc: Option<CrtcId>,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CrtcInfo {
    pub id: CrtcId,
    pub fb: Option<FbId>,
    pub position: (u32, u32),
    pub gamma_size: u32,
    pub mode: Option<Mode>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaneInfo {
    pub id: PlaneId,
    pub crtc: Option<CrtcId>,
    pub fb: Option<FbId>,
    pub possible_crtcs: u32,
    pub formats: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumValue {
    pub value: u64,
    pub name: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropertyValueType {
    Range(u64, u64),
    SignedRange(i64, i64),
    Enum(Vec<EnumValue>),
    Bitmask(Vec<EnumValue>),
    Blob,
    Object(u32),
    Unknown(u32),
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropertyInfo {
    pub id: PropId,
    pub name: String,
    pub immutable: bool,
    pub atomic: bool,
    pub value_type: PropertyValueType,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FbParams {
    pub width: u32,
    pub height: u32,
    pub fourcc: DrmFourcc,
    pub handles: [Option<GemHandle>; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifiers: Option<[u64; 4]>,
    pub flags: FbCmd2Flags,
}

#[cfg(test)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DumbBufferInfo {
    pub handle: GemHandle,
    pub pitch: u32,
    pub size: u64,
}

mod sealed {
    pub trait Sealed {}
}

pub trait KmsBlobElement: sealed::Sealed + Copy {}

impl sealed::Sealed for ModeInfo {}
impl KmsBlobElement for ModeInfo {}
impl sealed::Sealed for ColorCtm {}
impl KmsBlobElement for ColorCtm {}
impl sealed::Sealed for ColorLut {}
impl KmsBlobElement for ColorLut {}
impl sealed::Sealed for ColorCtm3x4 {}
impl KmsBlobElement for ColorCtm3x4 {}
impl sealed::Sealed for ColorLut32 {}
impl KmsBlobElement for ColorLut32 {}
impl sealed::Sealed for ModeRect {}
impl KmsBlobElement for ModeRect {}

#[cfg(test)]
mod tests {
    use {super::*, std::collections::BTreeSet};

    #[test]
    fn fourcc_round_trips_all_17_variants_and_rejects_unknown() {
        let variants = [
            (DrmFourcc::Argb8888, fourcc(b'A', b'R', b'2', b'4')),
            (DrmFourcc::Xrgb8888, fourcc(b'X', b'R', b'2', b'4')),
            (DrmFourcc::Abgr8888, fourcc(b'A', b'B', b'2', b'4')),
            (DrmFourcc::Xbgr8888, fourcc(b'X', b'B', b'2', b'4')),
            (DrmFourcc::Rgba8888, fourcc(b'R', b'A', b'2', b'4')),
            (DrmFourcc::Argb2101010, fourcc(b'A', b'R', b'3', b'0')),
            (DrmFourcc::Xrgb2101010, fourcc(b'X', b'R', b'3', b'0')),
            (DrmFourcc::Abgr2101010, fourcc(b'A', b'B', b'3', b'0')),
            (DrmFourcc::Xbgr2101010, fourcc(b'X', b'B', b'3', b'0')),
            (DrmFourcc::Abgr16161616f, fourcc(b'A', b'B', b'4', b'H')),
            (DrmFourcc::Xbgr16161616f, fourcc(b'X', b'B', b'4', b'H')),
            (DrmFourcc::Nv12, fourcc(b'N', b'V', b'1', b'2')),
            (DrmFourcc::P010, fourcc(b'P', b'0', b'1', b'0')),
            (DrmFourcc::R8, fourcc(b'R', b'8', b' ', b' ')),
            (DrmFourcc::R16, fourcc(b'R', b'1', b'6', b' ')),
            (DrmFourcc::Gr88, fourcc(b'G', b'R', b'8', b'8')),
            (DrmFourcc::Gr1616, fourcc(b'G', b'R', b'3', b'2')),
        ];

        for (variant, code) in variants {
            assert_eq!(variant.as_u32(), code);
            assert_eq!(DrmFourcc::try_from(code), Ok(variant));
        }

        let err = DrmFourcc::try_from(0).unwrap_err();
        assert_eq!(err, UnknownFourcc(0));
        assert_eq!(err.to_string(), "unknown DRM fourcc: 0x00000000");

        let bad = fourcc(b'B', b'A', b'D', b'0');
        assert_eq!(DrmFourcc::try_from(bad), Err(UnknownFourcc(bad)));
    }

    #[test]
    fn handle_ids_reject_zero_and_order_deterministically() {
        macro_rules! check_id {
            ($ty:ident) => {{
                assert_eq!($ty::new(0), None);
                let a = $ty::new(10).unwrap();
                let b = $ty::from_non_zero(core::num::NonZeroU32::new(3).unwrap());
                assert_eq!(a.raw(), 10);
                assert_eq!(a.as_non_zero().get(), 10);
                assert!(b < a);
                let set: BTreeSet<$ty> = [a, b, a].into_iter().collect();
                assert_eq!(set.into_iter().collect::<Vec<_>>(), vec![b, a]);
            }};
        }

        check_id!(CrtcId);
        check_id!(PlaneId);
        check_id!(ConnectorId);
        check_id!(EncoderId);
        check_id!(FbId);
        check_id!(PropId);
        check_id!(BlobId);
        check_id!(SyncobjId);
        check_id!(GemHandle);
        check_id!(ColoropId);

        let crtc = CrtcId::new(1).unwrap();
        let plane = PlaneId::new(2).unwrap();
        let conn = ConnectorId::new(3).unwrap();
        let colorop = ColoropId::new(4).unwrap();

        let obj_crtc: KmsObject = crtc.into();
        let obj_plane: KmsObject = plane.into();
        let obj_conn: KmsObject = conn.into();
        let obj_colorop: KmsObject = colorop.into();

        assert_eq!(obj_crtc.id(), 1);
        assert_eq!(obj_crtc.object_type(), abi::DRM_MODE_OBJECT_CRTC);
        assert_eq!(obj_plane.id(), 2);
        assert_eq!(obj_plane.object_type(), abi::DRM_MODE_OBJECT_PLANE);
        assert_eq!(obj_conn.id(), 3);
        assert_eq!(obj_conn.object_type(), abi::DRM_MODE_OBJECT_CONNECTOR);
        assert_eq!(obj_colorop.id(), 4);
        assert_eq!(obj_colorop.object_type(), abi::DRM_MODE_OBJECT_COLOROP);
        assert!(obj_crtc < obj_plane && obj_plane < obj_conn && obj_conn < obj_colorop);
    }

    #[test]
    fn mode_from_raw_exposes_timing_flags_and_nul_safe_name() {
        let mut name = [0 as core::ffi::c_char; abi::DRM_DISPLAY_MODE_LEN];
        for (dst, &src) in name.iter_mut().zip(b"1920x1080".iter()) {
            *dst = src as core::ffi::c_char;
        }

        let raw = ModeInfo {
            clock: 148_500,
            hdisplay: 1920,
            hsync_start: 2008,
            hsync_end: 2052,
            htotal: 2200,
            hskew: 3,
            vdisplay: 1080,
            vsync_start: 1084,
            vsync_end: 1089,
            vtotal: 1125,
            vscan: 1,
            vrefresh: 60,
            flags: abi::DRM_MODE_FLAG_PHSYNC | abi::DRM_MODE_FLAG_PVSYNC | (1 << 30),
            type_: abi::DRM_MODE_TYPE_PREFERRED | abi::DRM_MODE_TYPE_DRIVER,
            name,
        };

        let mode = Mode::from_raw(raw);
        assert_eq!(mode.raw(), &raw);
        assert_eq!(mode.as_raw_bytes().len(), core::mem::size_of::<ModeInfo>());
        assert_eq!(mode.clock(), 148_500);
        assert_eq!(mode.size(), (1920, 1080));
        assert_eq!(mode.hsync(), (2008, 2052, 2200));
        assert_eq!(mode.vsync(), (1084, 1089, 1125));
        assert_eq!(mode.hskew(), 3);
        assert_eq!(mode.vscan(), 1);
        assert_eq!(mode.vrefresh(), 60);
        assert!(mode.flags().contains(ModeFlags::PHSYNC | ModeFlags::PVSYNC));
        assert_eq!(mode.flags().bits(), raw.flags);
        assert_eq!(mode.mode_type(), ModeTypeFlags::PREFERRED | ModeTypeFlags::DRIVER);
        assert_eq!(mode.name(), c"1920x1080");

        let unterminated = Mode::from_raw(ModeInfo {
            name: [b'X' as core::ffi::c_char; abi::DRM_DISPLAY_MODE_LEN],
            ..ModeInfo::default()
        });
        assert_eq!(unterminated.name(), c"");
    }

    #[test]
    fn connector_type_names_match_kernel_convention() {
        let cases = [
            (abi::DRM_MODE_CONNECTOR_UNKNOWN, "Unknown"),
            (abi::DRM_MODE_CONNECTOR_VGA, "VGA"),
            (abi::DRM_MODE_CONNECTOR_DVII, "DVI-I"),
            (abi::DRM_MODE_CONNECTOR_DVID, "DVI-D"),
            (abi::DRM_MODE_CONNECTOR_DVIA, "DVI-A"),
            (abi::DRM_MODE_CONNECTOR_COMPOSITE, "Composite"),
            (abi::DRM_MODE_CONNECTOR_SVIDEO, "SVIDEO"),
            (abi::DRM_MODE_CONNECTOR_LVDS, "LVDS"),
            (abi::DRM_MODE_CONNECTOR_COMPONENT, "Component"),
            (abi::DRM_MODE_CONNECTOR_9PINDIN, "DIN"),
            (abi::DRM_MODE_CONNECTOR_DISPLAYPORT, "DP"),
            (abi::DRM_MODE_CONNECTOR_HDMIA, "HDMI-A"),
            (abi::DRM_MODE_CONNECTOR_HDMIB, "HDMI-B"),
            (abi::DRM_MODE_CONNECTOR_TV, "TV"),
            (abi::DRM_MODE_CONNECTOR_EDP, "eDP"),
            (abi::DRM_MODE_CONNECTOR_VIRTUAL, "Virtual"),
            (abi::DRM_MODE_CONNECTOR_DSI, "DSI"),
            (abi::DRM_MODE_CONNECTOR_DPI, "DPI"),
            (abi::DRM_MODE_CONNECTOR_WRITEBACK, "Writeback"),
            (abi::DRM_MODE_CONNECTOR_SPI, "SPI"),
            (abi::DRM_MODE_CONNECTOR_USB, "USB"),
            (999, "Unknown"),
        ];

        for (ty, expected) in cases {
            assert_eq!(connector_type_name(ty), expected);
        }

        let info = ConnectorInfo {
            id: ConnectorId::new(1).unwrap(),
            connector_type: abi::DRM_MODE_CONNECTOR_DISPLAYPORT,
            interface_id: 2,
            state: ConnectorState::Connected,
            size: Some((600, 340)),
            current_encoder: None,
            encoders: vec![],
            modes: vec![],
        };
        assert_eq!(info.interface_name(), "DP");
    }
}
