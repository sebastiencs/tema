use crate::kms::types::{BlobId, ColoropId, CrtcId, FbId, KmsObject, PropId};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AtomicValue(pub u64);

impl From<u64> for AtomicValue {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<i64> for AtomicValue {
    fn from(value: i64) -> Self {
        Self(value as u64)
    }
}

impl From<bool> for AtomicValue {
    fn from(value: bool) -> Self {
        Self(u64::from(value))
    }
}

impl From<FbId> for AtomicValue {
    fn from(id: FbId) -> Self {
        Self(u64::from(id.raw()))
    }
}

impl From<CrtcId> for AtomicValue {
    fn from(id: CrtcId) -> Self {
        Self(u64::from(id.raw()))
    }
}

impl From<BlobId> for AtomicValue {
    fn from(id: BlobId) -> Self {
        Self(u64::from(id.raw()))
    }
}

impl From<ColoropId> for AtomicValue {
    fn from(id: ColoropId) -> Self {
        Self(u64::from(id.raw()))
    }
}

impl From<Option<FbId>> for AtomicValue {
    fn from(id: Option<FbId>) -> Self {
        Self(id.map_or(0, |id| u64::from(id.raw())))
    }
}

impl From<Option<CrtcId>> for AtomicValue {
    fn from(id: Option<CrtcId>) -> Self {
        Self(id.map_or(0, |id| u64::from(id.raw())))
    }
}

impl From<Option<BlobId>> for AtomicValue {
    fn from(id: Option<BlobId>) -> Self {
        Self(id.map_or(0, |id| u64::from(id.raw())))
    }
}

impl From<Option<ColoropId>> for AtomicValue {
    fn from(id: Option<ColoropId>) -> Self {
        Self(id.map_or(0, |id| u64::from(id.raw())))
    }
}

#[derive(Clone, Debug, Default)]
pub struct AtomicReq {
    objects: Vec<u32>,
    count_props_per_object: Vec<u32>,
    props: Vec<u32>,
    values: Vec<u64>,
}

impl AtomicReq {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, obj: impl Into<KmsObject>, prop: PropId, value: impl Into<AtomicValue>) {
        let obj_id = obj.into().id();
        let prop_id = prop.raw();
        let val = value.into().0;

        if let Some(pos) = self.objects.iter().position(|&id| id == obj_id) {
            let prop_offset: usize = self.count_props_per_object[..=pos]
                .iter()
                .map(|&c| c as usize)
                .sum();
            let start = prop_offset - self.count_props_per_object[pos] as usize;
            if let Some(existing) = self.props[start..prop_offset]
                .iter()
                .position(|&p| p == prop_id)
            {
                self.values[start + existing] = val;
                return;
            }
            self.props.insert(prop_offset, prop_id);
            self.values.insert(prop_offset, val);
            self.count_props_per_object[pos] += 1;
        } else {
            self.objects.push(obj_id);
            self.count_props_per_object.push(1);
            self.props.push(prop_id);
            self.values.push(val);
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    pub fn objects(&self) -> &[u32] {
        &self.objects
    }

    pub fn count_props_per_object(&self) -> &[u32] {
        &self.count_props_per_object
    }

    pub fn props(&self) -> &[u32] {
        &self.props
    }

    pub fn values(&self) -> &[u64] {
        &self.values
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::kms::types::{ConnectorId, PlaneId},
    };

    #[test]
    fn atomic_req_groups_by_object_and_deduplicates_last_write_wins() {
        let mut req = AtomicReq::new();
        assert!(req.is_empty());
        assert!(req.objects().is_empty());
        assert!(req.count_props_per_object().is_empty());
        assert!(req.props().is_empty());
        assert!(req.values().is_empty());

        let plane = PlaneId::new(31).unwrap();
        let crtc = CrtcId::new(42).unwrap();
        let conn = ConnectorId::new(53).unwrap();

        let p_fb = PropId::new(100).unwrap();
        let p_crtc = PropId::new(101).unwrap();
        let p_active = PropId::new(200).unwrap();
        let p_mode = PropId::new(201).unwrap();
        let p_crtc_id = PropId::new(300).unwrap();

        req.set(plane, p_fb, FbId::new(1).unwrap());
        req.set(crtc, p_active, false);
        req.set(plane, p_crtc, Some(crtc));
        // Overwrite existing (plane, p_fb) and (crtc, p_active)
        req.set(plane, p_fb, FbId::new(9).unwrap());
        req.set(crtc, p_active, true);
        req.set(crtc, p_mode, Some(BlobId::new(77).unwrap()));
        req.set(conn, p_crtc_id, None::<CrtcId>);

        assert!(!req.is_empty());
        assert_eq!(req.objects(), &[31, 42, 53]);
        assert_eq!(req.count_props_per_object(), &[2, 2, 1]);
        assert_eq!(req.props(), &[100, 101, 200, 201, 300]);
        assert_eq!(req.values(), &[9, 42, 1, 77, 0]);
    }

    #[test]
    fn atomic_value_encodes_signed_negative_and_optional_handles() {
        assert_eq!(AtomicValue::from(123u64), AtomicValue(123));
        assert_eq!(AtomicValue::from(-1i64), AtomicValue(u64::MAX));
        assert_eq!(AtomicValue::from(-42i64), AtomicValue((-42i64) as u64));
        assert_eq!(AtomicValue::from(false), AtomicValue(0));
        assert_eq!(AtomicValue::from(true), AtomicValue(1));

        let fb = FbId::new(7).unwrap();
        let crtc = CrtcId::new(8).unwrap();
        let blob = BlobId::new(9).unwrap();

        assert_eq!(AtomicValue::from(fb), AtomicValue(7));
        assert_eq!(AtomicValue::from(crtc), AtomicValue(8));
        assert_eq!(AtomicValue::from(blob), AtomicValue(9));

        assert_eq!(AtomicValue::from(Some(fb)), AtomicValue(7));
        assert_eq!(AtomicValue::from(None::<FbId>), AtomicValue(0));
        assert_eq!(AtomicValue::from(Some(crtc)), AtomicValue(8));
        assert_eq!(AtomicValue::from(None::<CrtcId>), AtomicValue(0));
        assert_eq!(AtomicValue::from(Some(blob)), AtomicValue(9));
        assert_eq!(AtomicValue::from(None::<BlobId>), AtomicValue(0));
    }

    #[test]
    fn atomic_req_stages_colorop_object_and_optional_colorop_id_bypass() {
        let mut req = AtomicReq::new();
        let plane = PlaneId::new(10).unwrap();
        let colorop = ColoropId::new(77).unwrap();
        let p_pipeline = PropId::new(200).unwrap();
        let p_bypass = PropId::new(300).unwrap();
        let p_data = PropId::new(301).unwrap();
        let blob = BlobId::new(88).unwrap();

        let obj: KmsObject = colorop.into();
        assert_eq!(obj, KmsObject::Colorop(colorop));
        assert_eq!(obj.id(), 77);
        assert_eq!(obj.object_type(), crate::kms::abi::DRM_MODE_OBJECT_COLOROP);

        req.set(plane, p_pipeline, colorop);
        req.set(colorop, p_bypass, false);
        req.set(colorop, p_data, blob);
        assert_eq!(req.objects(), &[10, 77]);
        assert_eq!(req.count_props_per_object(), &[1, 2]);
        assert_eq!(req.props(), &[200, 300, 301]);
        assert_eq!(req.values(), &[77, 0, 88]);

        // Overwrite plane COLOR_PIPELINE with bypass (None::<ColoropId> -> 0) and Some(colorop)
        req.set(plane, p_pipeline, None::<ColoropId>);
        assert_eq!(req.values(), &[0, 0, 88]);
        req.set(plane, p_pipeline, Some(colorop));
        assert_eq!(req.values(), &[77, 0, 88]);
    }
}
