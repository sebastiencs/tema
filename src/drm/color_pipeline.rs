use std::collections::{BTreeMap, HashSet};

use crate::{
    color::{ColorTransform, TransferFunction},
    kms::{
        AtomicReq, ColorCtm3x4, ColorLut32, ColoropId, PlaneId, PropId, PropertyInfo,
        PropertyValueType,
    },
};

use super::{colorspace_enum, decode_enum_property_name, Drm, DrmFd, PropertyBlobGuard};

const MAX_COLOROP_CHAIN_LEN: usize = 32;
const MATRIX_EPSILON: f64 = 1e-6;
const MAX_LUT3D_SIZE: u32 = 33;

#[derive(Clone, Debug, Default)]
pub(super) struct PlaneColorPipelines {
    pub(super) prop: Option<PropId>,
    pub(super) pipelines: Vec<ColorPipeline>,
}

#[derive(Clone, Debug)]
pub(super) struct ColorPipeline {
    pub(super) head: ColoropId,
    pub(super) ops: Vec<DrmColorop>,
}

#[derive(Clone, Debug)]
pub(super) struct DrmColorop {
    pub(super) id: ColoropId,
    pub(super) bypass_prop: Option<PropId>,
    pub(super) kind: ColoropKind,
}

#[derive(Clone, Debug)]
pub(super) enum ColoropKind {
    Curve1d {
        prop: PropId,
        srgb_eotf: Option<u64>,
        srgb_inv_eotf: Option<u64>,
        pq_125_eotf: Option<u64>,
        pq_125_inv_eotf: Option<u64>,
        gamma22: Option<u64>,
        gamma22_inv: Option<u64>,
    },
    Lut1d {
        size: u32,
        data_prop: PropId,
        interp_prop: Option<PropId>,
        interp_linear: Option<u64>,
    },
    Ctm3x4 {
        data_prop: PropId,
    },
    Multiplier {
        prop: PropId,
    },
    Lut3d {
        size: u32,
        data_prop: PropId,
        interp_prop: Option<PropId>,
        interp_tetrahedral: Option<u64>,
    },
    Unsupported,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedColorPipeline {
    pub(super) head: ColoropId,
    pub(super) ops: Vec<ColoropProgramming>,
}

#[derive(Clone, Debug)]
pub(super) struct ColoropProgramming {
    pub(super) id: ColoropId,
    pub(super) bypass: Option<(PropId, bool)>,
    pub(super) payload: ColoropPayload,
}

#[derive(Clone, Debug)]
pub(super) enum ColoropPayload {
    Bypass,
    Curve1d { prop: PropId, value: u64 },
    Multiplier { prop: PropId, value_s3132: u64 },
    Ctm3x4 { data_prop: PropId, matrix: ColorCtm3x4 },
    Lut1d { interp: Option<(PropId, u64)>, data_prop: PropId, entries: Vec<ColorLut32> },
    Lut3d { interp: Option<(PropId, u64)>, data_prop: PropId, entries: Vec<ColorLut32> },
}

/// Encode an `f64` value into Linux DRM's sign-magnitude S31.32 fixed-point format.
pub(super) fn f64_to_s3132(value: f64) -> u64 {
    let sign_bit = if value < 0.0 { 1u64 << 63 } else { 0 };
    let magnitude = ((value.abs() * (1u64 << 32) as f64).round() as u64) & !(1u64 << 63);
    sign_bit | magnitude
}

fn unit_f64_to_u32(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32
}

fn parse_colorop(id: ColoropId, props: &BTreeMap<String, (u64, PropertyInfo)>) -> DrmColorop {
    let bypass_prop = props.get("BYPASS").map(|(_, info)| info.id);
    let kind = props
        .get("TYPE")
        .and_then(|(value, info)| decode_enum_property_name(*value, info))
        .map(|type_name| match type_name.as_str() {
            "1D Curve" => match props.get("CURVE_1D_TYPE") {
                Some((_, info)) => ColoropKind::Curve1d {
                    prop: info.id,
                    srgb_eotf: colorspace_enum(info, b"sRGB EOTF"),
                    srgb_inv_eotf: colorspace_enum(info, b"sRGB Inverse EOTF"),
                    pq_125_eotf: colorspace_enum(info, b"PQ 125 EOTF"),
                    pq_125_inv_eotf: colorspace_enum(info, b"PQ 125 Inverse EOTF"),
                    gamma22: colorspace_enum(info, b"Gamma 2.2"),
                    gamma22_inv: colorspace_enum(info, b"Gamma 2.2 Inverse"),
                },
                None => ColoropKind::Unsupported,
            },
            "1D LUT" => {
                let size = props
                    .get("SIZE")
                    .and_then(|(value, _)| u32::try_from(*value).ok());
                let data_prop = props.get("DATA").map(|(_, info)| info.id);
                let (interp_prop, interp_linear) = match props.get("LUT1D_INTERPOLATION") {
                    Some((_, info)) if !info.immutable => {
                        (Some(info.id), colorspace_enum(info, b"Linear"))
                    }
                    _ => (None, None),
                };
                match (size, data_prop) {
                    (Some(size), Some(data_prop)) => {
                        ColoropKind::Lut1d { size, data_prop, interp_prop, interp_linear }
                    }
                    _ => ColoropKind::Unsupported,
                }
            }
            "3x4 Matrix" => match props.get("DATA") {
                Some((_, info)) => ColoropKind::Ctm3x4 { data_prop: info.id },
                None => ColoropKind::Unsupported,
            },
            "Multiplier" => match props.get("MULTIPLIER") {
                Some((_, info)) => ColoropKind::Multiplier { prop: info.id },
                None => ColoropKind::Unsupported,
            },
            "3D LUT" => {
                let size = props
                    .get("SIZE")
                    .and_then(|(value, _)| u32::try_from(*value).ok());
                let data_prop = props.get("DATA").map(|(_, info)| info.id);
                let (interp_prop, interp_tetrahedral) = match props.get("LUT3D_INTERPOLATION") {
                    Some((_, info)) if !info.immutable => {
                        (Some(info.id), colorspace_enum(info, b"Tetrahedral"))
                    }
                    _ => (None, None),
                };
                match (size, data_prop) {
                    (Some(size), Some(data_prop)) => {
                        ColoropKind::Lut3d { size, data_prop, interp_prop, interp_tetrahedral }
                    }
                    _ => ColoropKind::Unsupported,
                }
            }
            _ => ColoropKind::Unsupported,
        })
        .unwrap_or(ColoropKind::Unsupported);

    DrmColorop { id, bypass_prop, kind }
}

/// Probe a plane's `COLOR_PIPELINE` enum property and walk each advertised `DrmColorop` chain.
pub(super) fn probe_plane_color_pipelines(
    drm: &DrmFd,
    plane_props: &BTreeMap<String, (u64, PropertyInfo)>,
) -> PlaneColorPipelines {
    let Some((_, pipeline_info)) = plane_props.get("COLOR_PIPELINE") else {
        return PlaneColorPipelines::default();
    };
    let PropertyValueType::Enum(entries) = &pipeline_info.value_type else {
        return PlaneColorPipelines::default();
    };

    let mut pipelines = Vec::new();
    for entry in entries {
        if entry.value == 0 {
            continue;
        }
        let Some(head) = u32::try_from(entry.value).ok().and_then(ColoropId::new) else {
            log::warn!(
                "skipping invalid COLOR_PIPELINE enum value {} ({})",
                entry.value,
                entry.name
            );
            continue;
        };

        let mut ops = Vec::new();
        let mut visited = HashSet::new();
        let mut current = Some(head);
        let mut valid = true;

        while let Some(id) = current {
            if ops.len() >= MAX_COLOROP_CHAIN_LEN {
                log::warn!(
                    "COLOR_PIPELINE {:?} exceeded {MAX_COLOROP_CHAIN_LEN} colorops; skipping",
                    head
                );
                valid = false;
                break;
            }
            if !visited.insert(id) {
                log::warn!("cycle detected in COLOR_PIPELINE {:?} at {:?}; skipping", head, id);
                valid = false;
                break;
            }

            let props = match Drm::readable_properties(drm, id) {
                Ok(props) => props,
                Err(error) => {
                    log::warn!("failed to read properties for colorop {:?}: {error}", id);
                    valid = false;
                    break;
                }
            };

            ops.push(parse_colorop(id, &props));
            current = props
                .get("NEXT")
                .and_then(|(next, _)| u32::try_from(*next).ok())
                .and_then(ColoropId::new);
        }

        if valid && !ops.is_empty() {
            pipelines.push(ColorPipeline { head, ops });
        }
    }

    PlaneColorPipelines { prop: Some(pipeline_info.id), pipelines }
}

struct MatchedTfOp {
    idx: usize,
    scale: f64,
    payload: ColoropPayload,
}

fn is_gamma22(tf: TransferFunction) -> bool {
    match tf {
        TransferFunction::Gamma22 => true,
        TransferFunction::Power(e) => (e - 2.2_f32).abs() < 1e-5,
        _ => false,
    }
}

fn build_lut1d_entries(size: u32, sample: impl Fn(f64) -> f64) -> Vec<ColorLut32> {
    let denom = (size - 1) as f64;
    (0..size)
        .map(|i| {
            let v = unit_f64_to_u32(sample(i as f64 / denom));
            ColorLut32 { red: v, green: v, blue: v, reserved: 0 }
        })
        .collect()
}

fn match_decode_op(op: &DrmColorop, src_tf: TransferFunction) -> Option<(f64, ColoropPayload)> {
    match &op.kind {
        ColoropKind::Curve1d { prop, srgb_eotf, pq_125_eotf, gamma22, .. } => {
            let (value, scale) = match src_tf {
                TransferFunction::CompoundPower24 => ((*srgb_eotf)?, 1.0),
                tf if is_gamma22(tf) => ((*gamma22)?, 1.0),
                TransferFunction::St2084Pq => ((*pq_125_eotf)?, 1.0 / 125.0),
                _ => return None,
            };
            Some((scale, ColoropPayload::Curve1d { prop: *prop, value }))
        }
        ColoropKind::Lut1d { size, data_prop, interp_prop, interp_linear } if *size >= 2 => {
            if matches!(src_tf, TransferFunction::St428) {
                return None;
            }
            let entries = build_lut1d_entries(*size, |x| src_tf.decode(x));
            Some((
                1.0,
                ColoropPayload::Lut1d {
                    interp: interp_prop.zip(*interp_linear),
                    data_prop: *data_prop,
                    entries,
                },
            ))
        }
        _ => None,
    }
}

fn match_encode_op(op: &DrmColorop, dst_tf: TransferFunction) -> Option<(f64, ColoropPayload)> {
    match &op.kind {
        ColoropKind::Curve1d { prop, srgb_inv_eotf, pq_125_inv_eotf, gamma22_inv, .. } => {
            let (value, scale) = match dst_tf {
                TransferFunction::CompoundPower24 => ((*srgb_inv_eotf)?, 1.0),
                tf if is_gamma22(tf) => ((*gamma22_inv)?, 1.0),
                TransferFunction::St2084Pq => ((*pq_125_inv_eotf)?, 125.0),
                _ => return None,
            };
            Some((scale, ColoropPayload::Curve1d { prop: *prop, value }))
        }
        ColoropKind::Lut1d { size, data_prop, interp_prop, interp_linear } if *size >= 2 => {
            let entries = build_lut1d_entries(*size, |x| dst_tf.encode(x));
            Some((
                1.0,
                ColoropPayload::Lut1d {
                    interp: interp_prop.zip(*interp_linear),
                    data_prop: *data_prop,
                    entries,
                },
            ))
        }
        _ => None,
    }
}

fn matrix_is_near_identity(adj: &[[f64; 4]; 3]) -> bool {
    for r in 0..3 {
        for c in 0..4 {
            let expected = if r == c { 1.0 } else { 0.0 };
            if (adj[r][c] - expected).abs() >= MATRIX_EPSILON {
                return false;
            }
        }
    }
    true
}

fn uniform_non_negative_scale(adj: &[[f64; 4]; 3]) -> Option<f64> {
    let s = adj[0][0];
    if !s.is_finite() || s < 0.0 {
        return None;
    }
    for r in 0..3 {
        if (adj[r][r] - s).abs() >= MATRIX_EPSILON {
            return None;
        }
        for c in 0..4 {
            if r != c && adj[r][c].abs() >= MATRIX_EPSILON {
                return None;
            }
        }
    }
    Some(s)
}

fn finalize_planned_pipeline(
    pipeline: &ColorPipeline,
    mut active: Vec<(usize, ColoropPayload)>,
) -> Option<PlannedColorPipeline> {
    let mut programmed = Vec::with_capacity(pipeline.ops.len());
    for (idx, op) in pipeline.ops.iter().enumerate() {
        if let Some(pos) = active.iter().position(|(active_idx, _)| *active_idx == idx) {
            let (_, payload) = active.swap_remove(pos);
            programmed.push(ColoropProgramming {
                id: op.id,
                bypass: op.bypass_prop.map(|p| (p, false)),
                payload,
            });
        } else {
            let bypass_prop = op.bypass_prop?;
            programmed.push(ColoropProgramming {
                id: op.id,
                bypass: Some((bypass_prop, true)),
                payload: ColoropPayload::Bypass,
            });
        }
    }
    Some(PlannedColorPipeline { head: pipeline.head, ops: programmed })
}

fn match_strategy_a(
    pipeline: &ColorPipeline,
    transform: &ColorTransform,
) -> Option<PlannedColorPipeline> {
    if transform.tonemap.is_some() {
        return None;
    }

    // Step 1: Resolve Decode at front and Encode at back first so both input_scale
    // and output_scale are known before computing the adjusted linear matrix.
    let decode = if transform.src_tf == TransferFunction::ExtLinear {
        None
    } else {
        pipeline
            .ops
            .iter()
            .enumerate()
            .find_map(|(idx, op)| {
                match_decode_op(op, transform.src_tf).map(|(scale, payload)| MatchedTfOp {
                    idx,
                    scale,
                    payload,
                })
            })
            .map(Some)?
    };
    let input_scale = decode.as_ref().map_or(1.0, |d| d.scale);
    let decode_idx = decode.as_ref().map(|d| d.idx);

    let after_decode = decode_idx.map_or(0, |i| i + 1);
    let encode = if transform.dst_tf == TransferFunction::ExtLinear {
        None
    } else {
        pipeline
            .ops
            .iter()
            .enumerate()
            .skip(after_decode)
            .rev()
            .find_map(|(idx, op)| {
                match_encode_op(op, transform.dst_tf).map(|(scale, payload)| MatchedTfOp {
                    idx,
                    scale,
                    payload,
                })
            })
            .map(Some)?
    };
    let output_scale = encode.as_ref().map_or(1.0, |e| e.scale);
    let encode_idx = encode.as_ref().map(|e| e.idx);

    // Step 2: Compute adjusted_matrix and select a linear op strictly between decode and encode.
    let mut adj = [[0.0_f64; 4]; 3];
    for r in 0..3 {
        for c in 0..3 {
            adj[r][c] = transform.matrix[r][c] * input_scale * output_scale;
        }
        adj[r][3] = transform.matrix[r][3] * output_scale;
    }
    if !adj.iter().flatten().all(|v| v.is_finite()) {
        return None;
    }

    let linear_end = encode_idx.unwrap_or(pipeline.ops.len());
    let linear_ops = &pipeline.ops[after_decode..linear_end];

    let linear = if matrix_is_near_identity(&adj) {
        None
    } else if let Some(scale) = uniform_non_negative_scale(&adj) {
        if let Some((rel_idx, prop)) =
            linear_ops
                .iter()
                .enumerate()
                .find_map(|(i, op)| match op.kind {
                    ColoropKind::Multiplier { prop } => Some((i, prop)),
                    _ => None,
                })
        {
            Some((
                after_decode + rel_idx,
                ColoropPayload::Multiplier { prop, value_s3132: f64_to_s3132(scale) },
            ))
        } else {
            let (rel_idx, data_prop) =
                linear_ops
                    .iter()
                    .enumerate()
                    .find_map(|(i, op)| match op.kind {
                        ColoropKind::Ctm3x4 { data_prop } => Some((i, data_prop)),
                        _ => None,
                    })?;
            Some((
                after_decode + rel_idx,
                ColoropPayload::Ctm3x4 { data_prop, matrix: encode_ctm_3x4(&adj) },
            ))
        }
    } else {
        let (rel_idx, data_prop) =
            linear_ops
                .iter()
                .enumerate()
                .find_map(|(i, op)| match op.kind {
                    ColoropKind::Ctm3x4 { data_prop } => Some((i, data_prop)),
                    _ => None,
                })?;
        Some((
            after_decode + rel_idx,
            ColoropPayload::Ctm3x4 { data_prop, matrix: encode_ctm_3x4(&adj) },
        ))
    };

    let mut active = Vec::with_capacity(3);
    if let Some(d) = decode {
        active.push((d.idx, d.payload));
    }
    if let Some(l) = linear {
        active.push(l);
    }
    if let Some(e) = encode {
        active.push((e.idx, e.payload));
    }

    finalize_planned_pipeline(pipeline, active)
}

fn encode_ctm_3x4(adj: &[[f64; 4]; 3]) -> ColorCtm3x4 {
    let mut matrix = [0u64; 12];
    for r in 0..3 {
        for c in 0..4 {
            matrix[r * 4 + c] = f64_to_s3132(adj[r][c]);
        }
    }
    ColorCtm3x4 { matrix }
}

fn match_strategy_b(
    pipeline: &ColorPipeline,
    transform: &ColorTransform,
) -> Option<PlannedColorPipeline> {
    let (lut_idx, size, data_prop, interp_prop, interp_tetrahedral) = pipeline
        .ops
        .iter()
        .enumerate()
        .find_map(|(idx, op)| match op.kind {
            ColoropKind::Lut3d { size, data_prop, interp_prop, interp_tetrahedral }
                if (2..=MAX_LUT3D_SIZE).contains(&size) =>
            {
                Some((idx, size, data_prop, interp_prop, interp_tetrahedral))
            }
            _ => None,
        })?;

    // Check bypassability of all other ops before allocating and sampling the 3D LUT.
    if pipeline
        .ops
        .iter()
        .enumerate()
        .any(|(idx, op)| idx != lut_idx && op.bypass_prop.is_none())
    {
        return None;
    }

    let n = size as usize;
    let mut entries = Vec::with_capacity(n * n * n);
    let denom = (size - 1) as f64;
    for b in 0..size {
        let fb = b as f64 / denom;
        for g in 0..size {
            let fg = g as f64 / denom;
            for r in 0..size {
                let fr = r as f64 / denom;
                let mapped = transform.map_rgb([fr, fg, fb]);
                entries.push(ColorLut32 {
                    red: unit_f64_to_u32(mapped[0]),
                    green: unit_f64_to_u32(mapped[1]),
                    blue: unit_f64_to_u32(mapped[2]),
                    reserved: 0,
                });
            }
        }
    }

    finalize_planned_pipeline(
        pipeline,
        vec![(
            lut_idx,
            ColoropPayload::Lut3d {
                interp: interp_prop.zip(interp_tetrahedral),
                data_prop,
                entries,
            },
        )],
    )
}

impl PlaneColorPipelines {
    /// Match a `ColorTransform` against the plane's advertised pipelines in order.
    pub(super) fn match_transform(
        &self,
        transform: &ColorTransform,
    ) -> Option<PlannedColorPipeline> {
        for pipeline in &self.pipelines {
            if let Some(planned) = match_strategy_a(pipeline, transform)
                .or_else(|| match_strategy_b(pipeline, transform))
            {
                return Some(planned);
            }
        }
        None
    }
}

/// Stage a plane's `COLOR_PIPELINE` and all associated `DrmColorop` properties and blobs.
pub(super) fn stage_color_pipeline(
    fd: &DrmFd,
    req: &mut AtomicReq,
    plane_handle: PlaneId,
    color_pipeline_prop: Option<PropId>,
    planned: Option<&PlannedColorPipeline>,
) -> std::io::Result<Vec<PropertyBlobGuard>> {
    let Some(prop) = color_pipeline_prop else {
        return Ok(Vec::new());
    };
    let Some(planned) = planned else {
        req.set(plane_handle, prop, 0u64);
        return Ok(Vec::new());
    };

    req.set(plane_handle, prop, planned.head);
    let mut guards = Vec::new();

    for op in &planned.ops {
        if let Some((bypass_prop, bypass_val)) = op.bypass {
            req.set(op.id, bypass_prop, bypass_val);
        }
        match &op.payload {
            ColoropPayload::Bypass => {}
            ColoropPayload::Curve1d { prop, value } => {
                req.set(op.id, *prop, *value);
            }
            ColoropPayload::Multiplier { prop, value_s3132 } => {
                req.set(op.id, *prop, *value_s3132);
            }
            ColoropPayload::Ctm3x4 { data_prop, matrix } => {
                let blob_id = fd.kms().create_blob_typed(matrix)?;
                guards.push(PropertyBlobGuard::new(fd.clone(), u64::from(blob_id.raw())));
                req.set(op.id, *data_prop, blob_id);
            }
            ColoropPayload::Lut1d { interp, data_prop, entries }
            | ColoropPayload::Lut3d { interp, data_prop, entries } => {
                if let Some((interp_prop, interp_val)) = interp {
                    req.set(op.id, *interp_prop, *interp_val);
                }
                let blob_id = fd.kms().create_blob_slice(entries)?;
                guards.push(PropertyBlobGuard::new(fd.clone(), u64::from(blob_id.raw())));
                req.set(op.id, *data_prop, blob_id);
            }
        }
    }

    Ok(guards)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            color::{ColorManager, ImageDescriptionParams, Luminances, Primaries, RenderIntent},
            kms::EnumValue,
        },
    };

    fn pid(id: u32) -> PropId {
        PropId::new(id).expect("non-zero PropId")
    }

    fn cid(id: u32) -> ColoropId {
        ColoropId::new(id).expect("non-zero ColoropId")
    }

    fn plane_id(id: u32) -> PlaneId {
        PlaneId::new(id).expect("non-zero PlaneId")
    }

    fn full_curve1d_op(id: u32, bypass: Option<u32>, prop: u32) -> DrmColorop {
        DrmColorop {
            id: cid(id),
            bypass_prop: bypass.map(pid),
            kind: ColoropKind::Curve1d {
                prop: pid(prop),
                srgb_eotf: Some(0),
                srgb_inv_eotf: Some(1),
                pq_125_eotf: Some(2),
                pq_125_inv_eotf: Some(3),
                gamma22: Some(4),
                gamma22_inv: Some(5),
            },
        }
    }

    fn prop_info(
        id: u32,
        name: &str,
        immutable: bool,
        value_type: PropertyValueType,
    ) -> PropertyInfo {
        PropertyInfo {
            id: pid(id),
            name: name.to_string(),
            immutable,
            atomic: true,
            value_type,
        }
    }

    #[test]
    fn f64_to_s3132_encodes_positive_negative_and_zero() {
        assert_eq!(f64_to_s3132(0.0), 0);
        assert_eq!(f64_to_s3132(-0.0), 0);
        assert_eq!(f64_to_s3132(1.0), 1u64 << 32);
        assert_eq!(f64_to_s3132(-1.0), (1u64 << 63) | (1u64 << 32));
        assert_eq!(f64_to_s3132(0.5), 1u64 << 31);
        assert_eq!(f64_to_s3132(-0.5), (1u64 << 63) | (1u64 << 31));
        assert_eq!(f64_to_s3132(2.5), (2u64 << 32) | (1u64 << 31));
        assert_eq!(f64_to_s3132(-2.5), (1u64 << 63) | (2u64 << 32) | (1u64 << 31));
    }

    #[test]
    fn parse_colorop_skips_immutable_interpolation_properties() {
        let mut lut1d_props = BTreeMap::new();
        lut1d_props.insert(
            "TYPE".to_string(),
            (
                1,
                prop_info(
                    10,
                    "TYPE",
                    true,
                    PropertyValueType::Enum(vec![EnumValue {
                        value: 1,
                        name: "1D LUT".to_string(),
                    }]),
                ),
            ),
        );
        lut1d_props.insert(
            "SIZE".to_string(),
            (256, prop_info(11, "SIZE", true, PropertyValueType::Range(0, 4096))),
        );
        lut1d_props
            .insert("DATA".to_string(), (0, prop_info(12, "DATA", false, PropertyValueType::Blob)));
        lut1d_props.insert(
            "LUT1D_INTERPOLATION".to_string(),
            (
                0,
                prop_info(
                    13,
                    "LUT1D_INTERPOLATION",
                    true,
                    PropertyValueType::Enum(vec![EnumValue {
                        value: 0,
                        name: "Linear".to_string(),
                    }]),
                ),
            ),
        );
        lut1d_props.insert(
            "BYPASS".to_string(),
            (0, prop_info(14, "BYPASS", false, PropertyValueType::Range(0, 1))),
        );

        let parsed = parse_colorop(cid(50), &lut1d_props);
        assert_eq!(parsed.bypass_prop, Some(pid(14)));
        match parsed.kind {
            ColoropKind::Lut1d { size, data_prop, interp_prop, interp_linear } => {
                assert_eq!(size, 256);
                assert_eq!(data_prop, pid(12));
                assert_eq!(interp_prop, None);
                assert_eq!(interp_linear, None);
            }
            other => panic!("expected Lut1d, got {other:?}"),
        }

        // Mutable LUT3D_INTERPOLATION should be populated.
        let mut lut3d_props = BTreeMap::new();
        lut3d_props.insert(
            "TYPE".to_string(),
            (
                4,
                prop_info(
                    20,
                    "TYPE",
                    true,
                    PropertyValueType::Enum(vec![EnumValue {
                        value: 4,
                        name: "3D LUT".to_string(),
                    }]),
                ),
            ),
        );
        lut3d_props.insert(
            "SIZE".to_string(),
            (17, prop_info(21, "SIZE", true, PropertyValueType::Range(0, 33))),
        );
        lut3d_props
            .insert("DATA".to_string(), (0, prop_info(22, "DATA", false, PropertyValueType::Blob)));
        lut3d_props.insert(
            "LUT3D_INTERPOLATION".to_string(),
            (
                0,
                prop_info(
                    23,
                    "LUT3D_INTERPOLATION",
                    false,
                    PropertyValueType::Enum(vec![EnumValue {
                        value: 0,
                        name: "Tetrahedral".to_string(),
                    }]),
                ),
            ),
        );

        let parsed3d = parse_colorop(cid(51), &lut3d_props);
        match parsed3d.kind {
            ColoropKind::Lut3d { size, data_prop, interp_prop, interp_tetrahedral } => {
                assert_eq!(size, 17);
                assert_eq!(data_prop, pid(22));
                assert_eq!(interp_prop, Some(pid(23)));
                assert_eq!(interp_tetrahedral, Some(0));
            }
            other => panic!("expected Lut3d, got {other:?}"),
        }
    }

    #[test]
    fn match_transform_maps_srgb_ctm_and_pq125_scaling_and_bypasses_unused_ops() {
        let pipelines = PlaneColorPipelines {
            prop: Some(pid(900)),
            pipelines: vec![ColorPipeline {
                head: cid(100),
                ops: vec![
                    full_curve1d_op(100, Some(1000), 1001),
                    DrmColorop {
                        id: cid(101),
                        bypass_prop: Some(pid(1010)),
                        kind: ColoropKind::Multiplier { prop: pid(1011) },
                    },
                    DrmColorop {
                        id: cid(102),
                        bypass_prop: Some(pid(1020)),
                        kind: ColoropKind::Ctm3x4 { data_prop: pid(1021) },
                    },
                    full_curve1d_op(103, Some(1030), 1031),
                ],
            }],
        };

        // Case 1: sRGB -> sRGB with non-uniform 3x4 matrix bypasses Multiplier and uses Ctm3x4.
        let srgb_transform = ColorTransform {
            matrix: [[0.8, 0.2, 0.0, 0.05], [0.1, 0.9, 0.0, 0.0], [0.0, 0.0, 1.0, -0.02]],
            src_tf: TransferFunction::CompoundPower24,
            dst_tf: TransferFunction::CompoundPower24,
            tonemap: None,
        };
        let planned = pipelines
            .match_transform(&srgb_transform)
            .expect("srgb match");
        assert_eq!(planned.head, cid(100));
        assert_eq!(planned.ops.len(), 4);
        assert_eq!(planned.ops[0].bypass, Some((pid(1000), false)));
        assert!(matches!(planned.ops[0].payload, ColoropPayload::Curve1d { value: 0, .. }));
        assert_eq!(planned.ops[1].bypass, Some((pid(1010), true)));
        assert!(matches!(planned.ops[1].payload, ColoropPayload::Bypass));
        assert_eq!(planned.ops[2].bypass, Some((pid(1020), false)));
        match &planned.ops[2].payload {
            ColoropPayload::Ctm3x4 { data_prop, matrix } => {
                assert_eq!(*data_prop, pid(1021));
                assert_eq!(matrix.matrix[0], f64_to_s3132(0.8));
                assert_eq!(matrix.matrix[3], f64_to_s3132(0.05));
                assert_eq!(matrix.matrix[11], f64_to_s3132(-0.02));
            }
            other => panic!("expected Ctm3x4, got {other:?}"),
        }
        assert_eq!(planned.ops[3].bypass, Some((pid(1030), false)));
        assert!(matches!(planned.ops[3].payload, ColoropPayload::Curve1d { value: 1, .. }));

        // Case 2: PQ -> sRGB scales linear 3x3 by 1/125, leaves offset (col 3) unscaled by input_scale.
        let pq_to_srgb = ColorTransform {
            matrix: [[2.0, 0.5, 0.0, 0.05], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            src_tf: TransferFunction::St2084Pq,
            dst_tf: TransferFunction::CompoundPower24,
            tonemap: None,
        };
        let planned_pq_in = pipelines
            .match_transform(&pq_to_srgb)
            .expect("pq->srgb match");
        assert!(matches!(planned_pq_in.ops[0].payload, ColoropPayload::Curve1d { value: 2, .. }));
        match &planned_pq_in.ops[2].payload {
            ColoropPayload::Ctm3x4 { matrix, .. } => {
                assert_eq!(matrix.matrix[0], f64_to_s3132(2.0 / 125.0));
                assert_eq!(matrix.matrix[1], f64_to_s3132(0.5 / 125.0));
                assert_eq!(matrix.matrix[3], f64_to_s3132(0.05));
            }
            other => panic!("expected Ctm3x4, got {other:?}"),
        }
        assert!(matches!(planned_pq_in.ops[3].payload, ColoropPayload::Curve1d { value: 1, .. }));

        // Case 3: sRGB -> PQ scales both linear 3x3 and col 3 offset by output_scale = 125.
        let srgb_to_pq = ColorTransform {
            matrix: [[0.5, 0.25, 0.0, 0.01], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            src_tf: TransferFunction::CompoundPower24,
            dst_tf: TransferFunction::St2084Pq,
            tonemap: None,
        };
        let planned_pq_out = pipelines
            .match_transform(&srgb_to_pq)
            .expect("srgb->pq match");
        match &planned_pq_out.ops[2].payload {
            ColoropPayload::Ctm3x4 { matrix, .. } => {
                assert_eq!(matrix.matrix[0], f64_to_s3132(0.5 * 125.0));
                assert_eq!(matrix.matrix[1], f64_to_s3132(0.25 * 125.0));
                assert_eq!(matrix.matrix[3], f64_to_s3132(0.01 * 125.0));
            }
            other => panic!("expected Ctm3x4, got {other:?}"),
        }
        assert!(matches!(planned_pq_out.ops[3].payload, ColoropPayload::Curve1d { value: 3, .. }));

        // Case 4: PQ -> PQ identity cancels 1/125 * 125 -> bypasses Multiplier & Ctm3x4.
        let pq_to_pq = ColorTransform {
            matrix: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            src_tf: TransferFunction::St2084Pq,
            dst_tf: TransferFunction::St2084Pq,
            tonemap: None,
        };
        let planned_pq_id = pipelines.match_transform(&pq_to_pq).expect("pq->pq match");
        assert!(matches!(planned_pq_id.ops[1].payload, ColoropPayload::Bypass));
        assert!(matches!(planned_pq_id.ops[2].payload, ColoropPayload::Bypass));
    }

    #[test]
    fn match_transform_uses_multiplier_for_uniform_scale_and_1d_lut_for_custom_tf() {
        let pipelines = PlaneColorPipelines {
            prop: Some(pid(900)),
            pipelines: vec![ColorPipeline {
                head: cid(200),
                ops: vec![
                    full_curve1d_op(200, Some(2000), 2001),
                    DrmColorop {
                        id: cid(201),
                        bypass_prop: Some(pid(2010)),
                        kind: ColoropKind::Lut1d {
                            size: 5,
                            data_prop: pid(2011),
                            interp_prop: None,
                            interp_linear: None,
                        },
                    },
                    DrmColorop {
                        id: cid(202),
                        bypass_prop: Some(pid(2020)),
                        kind: ColoropKind::Multiplier { prop: pid(2021) },
                    },
                    DrmColorop {
                        id: cid(203),
                        bypass_prop: Some(pid(2030)),
                        kind: ColoropKind::Ctm3x4 { data_prop: pid(2031) },
                    },
                    DrmColorop {
                        id: cid(204),
                        bypass_prop: Some(pid(2040)),
                        kind: ColoropKind::Lut1d {
                            size: 5,
                            data_prop: pid(2041),
                            interp_prop: Some(pid(2042)),
                            interp_linear: Some(0),
                        },
                    },
                    full_curve1d_op(205, Some(2050), 2051),
                ],
            }],
        };

        // Custom BT.1886 TF with uniform 2.5x scale -> Lut1d decode + Multiplier + Lut1d encode.
        let custom_tf = TransferFunction::Bt1886 { lb_over_lw: 0.01 };
        let transform = ColorTransform {
            matrix: [[2.5, 0.0, 0.0, 0.0], [0.0, 2.5, 0.0, 0.0], [0.0, 0.0, 2.5, 0.0]],
            src_tf: custom_tf,
            dst_tf: TransferFunction::Gamma28,
            tonemap: None,
        };
        let planned = pipelines
            .match_transform(&transform)
            .expect("custom tf + multiplier");
        assert!(matches!(planned.ops[0].payload, ColoropPayload::Bypass));
        match &planned.ops[1].payload {
            ColoropPayload::Lut1d { interp, entries, .. } => {
                assert_eq!(*interp, None);
                assert_eq!(entries.len(), 5);
                assert_eq!(entries[0].red, 0);
                assert_eq!(entries[4].red, u32::MAX);
                let mid = unit_f64_to_u32(custom_tf.decode(0.5));
                assert_eq!(entries[2].red, mid);
            }
            other => panic!("expected Lut1d decode, got {other:?}"),
        }
        assert_eq!(planned.ops[2].bypass, Some((pid(2020), false)));
        match planned.ops[2].payload {
            ColoropPayload::Multiplier { prop, value_s3132 } => {
                assert_eq!(prop, pid(2021));
                assert_eq!(value_s3132, f64_to_s3132(2.5));
            }
            ref other => panic!("expected Multiplier, got {other:?}"),
        }
        assert!(matches!(planned.ops[3].payload, ColoropPayload::Bypass));
        match &planned.ops[4].payload {
            ColoropPayload::Lut1d { interp, entries, .. } => {
                assert_eq!(*interp, Some((pid(2042), 0)));
                assert_eq!(entries.len(), 5);
                let mid = unit_f64_to_u32(TransferFunction::Gamma28.encode(0.5));
                assert_eq!(entries[2].green, mid);
            }
            other => panic!("expected Lut1d encode, got {other:?}"),
        }
        assert!(matches!(planned.ops[5].payload, ColoropPayload::Bypass));

        // St428 decode exceeds 1.0 so Lut1d must reject it.
        let st428 = ColorTransform::transfer(TransferFunction::St428, TransferFunction::Gamma22);
        assert!(pipelines.match_transform(&st428).is_none());
    }

    #[test]
    fn match_transform_uses_3d_lut_for_tonemapped_transform_and_returns_none_when_unmatched() {
        let manager = ColorManager::new();
        let hdr = manager.intern(ImageDescriptionParams {
            tf: TransferFunction::St2084Pq,
            primaries: Primaries::BT2020,
            named_primaries: None,
            luminances: Luminances { min: 0.005, max: 10_000.0, white: 203.0 },
            target_primaries: Primaries::BT2020,
            target_luminances: (0.005, 1_000.0),
            max_cll: Some(1_000.0),
            max_fall: Some(400.0),
        });
        let sdr = manager.intern(ImageDescriptionParams {
            tf: TransferFunction::CompoundPower24,
            primaries: Primaries::SRGB,
            named_primaries: None,
            luminances: Luminances::SRGB,
            target_primaries: Primaries::SRGB,
            target_luminances: (Luminances::SRGB.min, Luminances::SRGB.max),
            max_cll: None,
            max_fall: None,
        });
        let tonemapped = ColorTransform::between(&hdr, &sdr, RenderIntent::Perceptual)
            .transform()
            .expect("hdr->sdr tonemapped");
        assert!(tonemapped.tonemap.is_some());

        // Pipeline without 3D LUT cannot match a tonemapped transform.
        let no_3d = PlaneColorPipelines {
            prop: Some(pid(900)),
            pipelines: vec![ColorPipeline {
                head: cid(300),
                ops: vec![
                    full_curve1d_op(300, Some(3000), 3001),
                    DrmColorop {
                        id: cid(301),
                        bypass_prop: Some(pid(3010)),
                        kind: ColoropKind::Ctm3x4 { data_prop: pid(3011) },
                    },
                    full_curve1d_op(302, Some(3020), 3021),
                ],
            }],
        };
        assert!(no_3d.match_transform(&tonemapped).is_none());

        // Pipeline with non-bypassable Unsupported op returns None.
        let unbypassable = PlaneColorPipelines {
            prop: Some(pid(900)),
            pipelines: vec![ColorPipeline {
                head: cid(310),
                ops: vec![
                    DrmColorop {
                        id: cid(310),
                        bypass_prop: None,
                        kind: ColoropKind::Unsupported,
                    },
                    DrmColorop {
                        id: cid(311),
                        bypass_prop: Some(pid(3110)),
                        kind: ColoropKind::Lut3d {
                            size: 5,
                            data_prop: pid(3111),
                            interp_prop: None,
                            interp_tetrahedral: None,
                        },
                    },
                ],
            }],
        };
        assert!(unbypassable.match_transform(&tonemapped).is_none());

        // Pipeline with valid 3D LUT (size = 5) and bypassable sibling ops succeeds.
        let with_3d = PlaneColorPipelines {
            prop: Some(pid(900)),
            pipelines: vec![ColorPipeline {
                head: cid(320),
                ops: vec![
                    full_curve1d_op(320, Some(3200), 3201),
                    DrmColorop {
                        id: cid(321),
                        bypass_prop: Some(pid(3210)),
                        kind: ColoropKind::Lut3d {
                            size: 5,
                            data_prop: pid(3211),
                            interp_prop: Some(pid(3212)),
                            interp_tetrahedral: Some(0),
                        },
                    },
                    DrmColorop {
                        id: cid(322),
                        bypass_prop: Some(pid(3220)),
                        kind: ColoropKind::Unsupported,
                    },
                ],
            }],
        };
        let planned = with_3d.match_transform(&tonemapped).expect("3d lut match");
        assert_eq!(planned.ops.len(), 3);
        assert!(matches!(planned.ops[0].payload, ColoropPayload::Bypass));
        assert_eq!(planned.ops[0].bypass, Some((pid(3200), true)));
        assert_eq!(planned.ops[1].bypass, Some((pid(3210), false)));
        assert_eq!(planned.ops[2].bypass, Some((pid(3220), true)));
        match &planned.ops[1].payload {
            ColoropPayload::Lut3d { interp, data_prop, entries } => {
                assert_eq!(*interp, Some((pid(3212), 0)));
                assert_eq!(*data_prop, pid(3211));
                assert_eq!(entries.len(), 5 * 5 * 5);
                // Verify (r=1, g=2, b=3) at R + 5 * (G + 5 * B) = 1 + 5 * (2 + 15) = 86.
                let expected = tonemapped.map_rgb([0.25, 0.5, 0.75]);
                let entry = entries[1 + 5 * (2 + 5 * 3)];
                assert_eq!(entry.red, unit_f64_to_u32(expected[0]));
                assert_eq!(entry.green, unit_f64_to_u32(expected[1]));
                assert_eq!(entry.blue, unit_f64_to_u32(expected[2]));
            }
            other => panic!("expected Lut3d, got {other:?}"),
        }
    }

    #[test]
    fn stage_color_pipeline_sets_bypass_zero_when_none() {
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let fd = DrmFd::from_owned(read_fd);
        let plane = plane_id(42);
        let pipeline_prop = pid(900);

        // No COLOR_PIPELINE property -> no-op.
        let mut req_no_prop = AtomicReq::new();
        let guards = stage_color_pipeline(&fd, &mut req_no_prop, plane, None, None).unwrap();
        assert!(guards.is_empty());
        assert!(req_no_prop.is_empty());

        // COLOR_PIPELINE present and planned == None -> sets COLOR_PIPELINE = 0 (Bypass).
        let mut req_bypass = AtomicReq::new();
        let guards =
            stage_color_pipeline(&fd, &mut req_bypass, plane, Some(pipeline_prop), None).unwrap();
        assert!(guards.is_empty());
        assert_eq!(req_bypass.objects(), &[42]);
        assert_eq!(req_bypass.props(), &[900]);
        assert_eq!(req_bypass.values(), &[0]);

        // Blobless active pipeline (Curve1d + Multiplier + Bypass) stages plane head and ops.
        let planned = PlannedColorPipeline {
            head: cid(77),
            ops: vec![
                ColoropProgramming {
                    id: cid(77),
                    bypass: Some((pid(700), false)),
                    payload: ColoropPayload::Curve1d { prop: pid(701), value: 2 },
                },
                ColoropProgramming {
                    id: cid(78),
                    bypass: Some((pid(710), false)),
                    payload: ColoropPayload::Multiplier {
                        prop: pid(711),
                        value_s3132: f64_to_s3132(1.5),
                    },
                },
                ColoropProgramming {
                    id: cid(79),
                    bypass: Some((pid(720), true)),
                    payload: ColoropPayload::Bypass,
                },
            ],
        };
        let mut req_active = AtomicReq::new();
        let guards =
            stage_color_pipeline(&fd, &mut req_active, plane, Some(pipeline_prop), Some(&planned))
                .unwrap();
        assert!(guards.is_empty());
        assert_eq!(req_active.objects(), &[42, 77, 78, 79]);
        assert_eq!(req_active.count_props_per_object(), &[1, 2, 2, 1]);
        assert_eq!(req_active.props(), &[900, 700, 701, 710, 711, 720]);
        assert_eq!(req_active.values(), &[77, 0, 2, 0, f64_to_s3132(1.5), 1]);
    }
}
