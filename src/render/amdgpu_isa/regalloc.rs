//! GFX1100 Wave32 validation, liveness analysis, and linear-scan register allocator.

use crate::render::amdgpu_isa::ir::{
    IrOp, Pred, SGroup, SVal, ShaderIr, ShaderStage, VGroup, VVal,
};

const MAX_SGPRS: usize = 106;
const MAX_VGPRS: usize = 256;

/// Errors returned during [`ShaderIr`] validation or register allocation.
#[derive(Debug, Eq, PartialEq)]
pub enum CompileError {
    OutOfSgprs { needed: usize },
    OutOfVgprs { needed: usize },
    UnbalancedControlFlow,
    InvalidStageOp(&'static str),
    InvalidOperand(&'static str),
}

/// Physical GFX1100 SGPR/VGPR assignment for every value, group, predicate, and scratch slot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegAllocation {
    pub s_regs: Vec<u8>,          // indexed by SVal id
    pub v_regs: Vec<u8>,          // indexed by VVal id
    pub pred_regs: Vec<u8>,       // SGPR per Pred id
    pub s_groups: Vec<(u8, u8)>,  // (base_sgpr, count) aligned to 2/4
    pub v_groups: Vec<(u8, u8)>,  // (base_vgpr, count) contiguous
    pub exec_save_sgprs: Vec<u8>, // one SGPR per control-flow nesting depth
    pub scratch_sgprs: [u8; 2],   // [0]=general/discard scratch, [1]=WQM exec save
    pub scratch_vgprs: [u8; 2],   // [0]=lds_param_load temp / FP16 rg, [1]=FP16 ba
    pub num_sgprs: u16,           // max allocated SGPR + 1 (<= 106)
    pub num_vgprs: u16,           // max allocated VGPR + 1 (<= 256)
}

#[derive(Clone, Debug, Default)]
struct LiveInfo {
    first_def: Option<usize>,
    last_def: usize,
    last_use: usize,
    def_sites: Vec<usize>,
    is_pinned: bool,
}

impl LiveInfo {
    fn mark_pinned(&mut self) {
        self.is_pinned = true;
    }

    fn is_defined(&self) -> bool {
        self.is_pinned || self.first_def.is_some()
    }

    fn record_use(&mut self, op_idx: usize) {
        self.last_use = self.last_use.max(op_idx);
    }

    fn record_def(&mut self, op_idx: usize) {
        if self.first_def.is_none() {
            self.first_def = Some(op_idx);
        }
        self.last_def = op_idx;
        self.last_use = self.last_use.max(op_idx);
        self.def_sites.push(op_idx);
    }

    fn extended_interval(&self, cf_blocks: &[(usize, usize)]) -> Option<(usize, usize)> {
        let first_def = self.first_def?;
        let mut start = first_def;
        let mut end = self.last_use.max(self.last_def);
        for &(if_start, endif_end) in cf_blocks {
            let crosses_start = start < if_start && end > if_start;
            let crosses_end = start < endif_end && end > endif_end;
            let written_inside = self
                .def_sites
                .iter()
                .any(|&d| d > if_start && d < endif_end);
            if crosses_start || crosses_end || written_inside {
                start = start.min(if_start);
                end = end.max(endif_end);
            }
        }
        Some((start, end))
    }
}

struct CfFrame {
    if_idx: usize,
    has_else: bool,
}

struct LiveTracker {
    num_svals: u32,
    num_vvals: u32,
    num_preds: u32,
    s_group_counts: Vec<u8>,
    v_group_counts: Vec<u8>,
    s_info: Vec<LiveInfo>,
    v_info: Vec<LiveInfo>,
    p_info: Vec<LiveInfo>,
    sg_info: Vec<LiveInfo>,
    vg_info: Vec<LiveInfo>,
}

impl LiveTracker {
    fn new(prog: &ShaderIr) -> Self {
        Self {
            num_svals: prog.num_svals,
            num_vvals: prog.num_vvals,
            num_preds: prog.num_preds,
            s_group_counts: prog.s_group_counts.clone(),
            v_group_counts: prog.v_group_counts.clone(),
            s_info: vec![LiveInfo::default(); prog.num_svals as usize],
            v_info: vec![LiveInfo::default(); prog.num_vvals as usize],
            p_info: vec![LiveInfo::default(); prog.num_preds as usize],
            sg_info: vec![LiveInfo::default(); prog.s_group_counts.len()],
            vg_info: vec![LiveInfo::default(); prog.v_group_counts.len()],
        }
    }

    fn check_sval_id(&self, s: SVal) -> Result<usize, CompileError> {
        if s.0 >= self.num_svals {
            return Err(CompileError::InvalidOperand("SVal id out of bounds"));
        }
        Ok(s.0 as usize)
    }

    fn check_vval_id(&self, v: VVal) -> Result<usize, CompileError> {
        if v.0 >= self.num_vvals {
            return Err(CompileError::InvalidOperand("VVal id out of bounds"));
        }
        Ok(v.0 as usize)
    }

    fn check_pred_id(&self, p: Pred) -> Result<usize, CompileError> {
        if p.0 >= self.num_preds {
            return Err(CompileError::InvalidOperand("Pred id out of bounds"));
        }
        Ok(p.0 as usize)
    }

    fn check_sgroup(&self, g: SGroup) -> Result<usize, CompileError> {
        let idx = g.0 as usize;
        let Some(&expected) = self.s_group_counts.get(idx) else {
            return Err(CompileError::InvalidOperand("SGroup id out of bounds"));
        };
        if g.1 != expected || !matches!(g.1, 2 | 4 | 8) {
            return Err(CompileError::InvalidOperand("SGroup count mismatch or invalid"));
        }
        Ok(idx)
    }

    fn check_vgroup(&self, g: VGroup) -> Result<usize, CompileError> {
        let idx = g.0 as usize;
        let Some(&expected) = self.v_group_counts.get(idx) else {
            return Err(CompileError::InvalidOperand("VGroup id out of bounds"));
        };
        if g.1 != expected || !(1..=4).contains(&g.1) {
            return Err(CompileError::InvalidOperand("VGroup count mismatch or invalid"));
        }
        Ok(idx)
    }

    fn use_sval(&mut self, s: SVal, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_sval_id(s)?;
        if !self.s_info[idx].is_defined() {
            return Err(CompileError::InvalidOperand("use of undefined SVal"));
        }
        self.s_info[idx].record_use(op_idx);
        Ok(())
    }

    fn use_vval(&mut self, v: VVal, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_vval_id(v)?;
        if !self.v_info[idx].is_defined() {
            return Err(CompileError::InvalidOperand("use of undefined VVal"));
        }
        self.v_info[idx].record_use(op_idx);
        Ok(())
    }

    fn use_pred(&mut self, p: Pred, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_pred_id(p)?;
        if !self.p_info[idx].is_defined() {
            return Err(CompileError::InvalidOperand("use of undefined Pred"));
        }
        self.p_info[idx].record_use(op_idx);
        Ok(())
    }

    fn use_sgroup(&mut self, g: SGroup, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_sgroup(g)?;
        if !self.sg_info[idx].is_defined() {
            return Err(CompileError::InvalidOperand("use of undefined SGroup"));
        }
        self.sg_info[idx].record_use(op_idx);
        Ok(())
    }

    fn use_vgroup(&mut self, g: VGroup, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_vgroup(g)?;
        if !self.vg_info[idx].is_defined() {
            return Err(CompileError::InvalidOperand("use of undefined VGroup"));
        }
        self.vg_info[idx].record_use(op_idx);
        Ok(())
    }

    fn def_sval(&mut self, s: SVal, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_sval_id(s)?;
        if self.s_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("cannot redefine pinned SVal"));
        }
        self.s_info[idx].record_def(op_idx);
        Ok(())
    }

    fn def_vval(&mut self, v: VVal, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_vval_id(v)?;
        if self.v_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("cannot redefine pinned VVal"));
        }
        self.v_info[idx].record_def(op_idx);
        Ok(())
    }

    fn def_pred(&mut self, p: Pred, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_pred_id(p)?;
        self.p_info[idx].record_def(op_idx);
        Ok(())
    }

    fn def_sgroup(&mut self, g: SGroup, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_sgroup(g)?;
        if self.sg_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("cannot redefine pinned SGroup"));
        }
        self.sg_info[idx].record_def(op_idx);
        Ok(())
    }

    fn def_vgroup(&mut self, g: VGroup, op_idx: usize) -> Result<(), CompileError> {
        let idx = self.check_vgroup(g)?;
        self.vg_info[idx].record_def(op_idx);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ScalarTarget {
    SVal(usize),
    Pred(usize),
    SGroup(usize, u8),
}

#[derive(Clone, Copy)]
enum VectorTarget {
    VVal(usize),
    VGroup(usize, u8),
}

#[derive(Clone, Copy)]
struct ScanInterval<T> {
    target: T,
    kind_rank: u8,
    id: usize,
    start: usize,
    end: usize,
    width: u8,
    align: u8,
}

#[derive(Clone, Copy)]
struct ActiveReg {
    end: usize,
    base: u8,
    width: u8,
}

fn linear_scan<T: Copy>(
    intervals: &mut [ScanInterval<T>],
    first_free: usize,
    limit: usize,
    on_overflow: fn(usize) -> CompileError,
) -> Result<(Vec<(T, u8)>, u16), CompileError> {
    intervals.sort_by_key(|iv| (iv.start, iv.end, iv.kind_rank, iv.id));

    let mut in_use = vec![false; limit];
    in_use[..first_free].fill(true);

    let mut active: Vec<ActiveReg> = Vec::new();
    let mut assigned = Vec::with_capacity(intervals.len());
    let mut max_end = first_free as u16;

    for iv in intervals.iter() {
        // Strict `<` expiration rule: expire `I` only when `I.last_use < current.first_def`.
        active.retain(|a| {
            if a.end < iv.start {
                let start = usize::from(a.base);
                let end = start + usize::from(a.width);
                in_use[start..end].fill(false);
                false
            } else {
                true
            }
        });

        let align = usize::from(iv.align);
        let width = usize::from(iv.width);
        let mut base = first_free;
        let rem = base % align;
        if rem != 0 {
            base += align - rem;
        }

        loop {
            let all_free = (0..width).all(|off| {
                let idx = base + off;
                idx >= limit || !in_use[idx]
            });
            if all_free {
                break;
            }
            base += align;
        }

        if base + width > limit {
            return Err(on_overflow(base + width));
        }

        for slot in &mut in_use[base..base + width] {
            *slot = true;
        }
        active.push(ActiveReg { end: iv.end, base: base as u8, width: iv.width });
        max_end = max_end.max((base + width) as u16);
        assigned.push((iv.target, base as u8));
    }

    Ok((assigned, max_end))
}

fn validate_stage_config(stage: ShaderStage) -> Result<(u8, usize, usize, bool), CompileError> {
    match stage {
        ShaderStage::NggGs { user_sgpr_count, pinned_vgpr_count, num_params } => {
            if user_sgpr_count > 32 {
                return Err(CompileError::InvalidOperand("user_sgpr_count exceeds 32"));
            }
            if num_params > 32 {
                return Err(CompileError::InvalidOperand("num_params exceeds 32"));
            }
            if pinned_vgpr_count < 1 {
                return Err(CompileError::InvalidOperand("NggGs requires pinned_vgpr_count >= 1"));
            }
            Ok((
                num_params,
                8usize + usize::from(user_sgpr_count),
                usize::from(pinned_vgpr_count),
                true,
            ))
        }
        ShaderStage::Ps { user_sgpr_count, num_params, col_format_fp16_packed: _ } => {
            if user_sgpr_count > 32 {
                return Err(CompileError::InvalidOperand("user_sgpr_count exceeds 32"));
            }
            if num_params > 32 {
                return Err(CompileError::InvalidOperand("num_params exceeds 32"));
            }
            Ok((
                num_params,
                usize::from(user_sgpr_count) + usize::from(num_params > 0),
                2usize,
                false,
            ))
        }
    }
}

fn validate_and_register_pins(
    prog: &ShaderIr,
    tracker: &mut LiveTracker,
    pinned_sgpr_end: usize,
    pinned_vgpr_end: usize,
    s_regs: &mut [u8],
    v_regs: &mut [u8],
    s_groups: &mut [(u8, u8)],
) -> Result<(), CompileError> {
    for &c in &prog.s_group_counts {
        if !matches!(c, 2 | 4 | 8) {
            return Err(CompileError::InvalidOperand("invalid SGroup count (expected 2, 4, or 8)"));
        }
    }
    for &c in &prog.v_group_counts {
        if !(1..=4).contains(&c) {
            return Err(CompileError::InvalidOperand("invalid VGroup count (expected 1..=4)"));
        }
    }

    for &(s, hw_reg) in &prog.pinned_svals {
        let idx = tracker.check_sval_id(s)?;
        if tracker.s_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("duplicate pinned SVal id"));
        }
        if usize::from(hw_reg) >= pinned_sgpr_end {
            return Err(CompileError::InvalidOperand(
                "pinned SVal register outside stage ABI range",
            ));
        }
        tracker.s_info[idx].mark_pinned();
        s_regs[idx] = hw_reg;
    }

    for &(v, hw_reg) in &prog.pinned_vvals {
        let idx = tracker.check_vval_id(v)?;
        if tracker.v_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("duplicate pinned VVal id"));
        }
        if usize::from(hw_reg) >= pinned_vgpr_end {
            return Err(CompileError::InvalidOperand(
                "pinned VVal register outside stage ABI range",
            ));
        }
        tracker.v_info[idx].mark_pinned();
        v_regs[idx] = hw_reg;
    }

    for &(g, hw_base) in &prog.pinned_sgroups {
        let idx = tracker.check_sgroup(g)?;
        if tracker.sg_info[idx].is_pinned {
            return Err(CompileError::InvalidOperand("duplicate pinned SGroup id"));
        }
        let align = if g.1 == 2 { 2 } else { 4 };
        if hw_base % align != 0 {
            return Err(CompileError::InvalidOperand("misaligned pinned SGroup base SGPR"));
        }
        if usize::from(hw_base) + usize::from(g.1) > pinned_sgpr_end {
            return Err(CompileError::InvalidOperand("pinned SGroup outside stage ABI range"));
        }
        tracker.sg_info[idx].mark_pinned();
        s_groups[idx] = (hw_base, g.1);
    }

    Ok(())
}

/// Validates `prog` and allocates non-overlapping GFX1100 SGPRs, VGPRs, predicates, and groups.
pub fn allocate_registers(prog: &ShaderIr) -> Result<RegAllocation, CompileError> {
    let (num_params, pinned_sgpr_end, pinned_vgpr_end, is_ngg_gs) =
        validate_stage_config(prog.stage)?;

    let mut s_regs = vec![0u8; prog.num_svals as usize];
    let mut v_regs = vec![0u8; prog.num_vvals as usize];
    let mut pred_regs = vec![0u8; prog.num_preds as usize];
    let mut s_groups: Vec<(u8, u8)> = prog.s_group_counts.iter().map(|&c| (0u8, c)).collect();
    let mut v_groups: Vec<(u8, u8)> = prog.v_group_counts.iter().map(|&c| (0u8, c)).collect();

    let mut tracker = LiveTracker::new(prog);
    validate_and_register_pins(
        prog,
        &mut tracker,
        pinned_sgpr_end,
        pinned_vgpr_end,
        &mut s_regs,
        &mut v_regs,
        &mut s_groups,
    )?;

    let mut cf_stack: Vec<CfFrame> = Vec::new();
    let mut cf_blocks: Vec<(usize, usize)> = Vec::new();
    let mut max_if_depth: usize = 0;

    let last_idx = prog.ops.len().saturating_sub(1);
    for (op_idx, op) in prog.ops.iter().enumerate() {
        match *op {
            IrOp::SConstU32 { dst, val: _ } => tracker.def_sval(dst, op_idx)?,
            IrOp::VConstF32 { dst, val: _ } | IrOp::VConstU32 { dst, val: _ } => {
                tracker.def_vval(dst, op_idx)?
            }
            IrOp::VFromS { dst, src } => {
                tracker.use_sval(src, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VAssign { dst, src } => {
                tracker.use_vval(src, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::PackVGroup { dst, elems } => {
                tracker.check_vgroup(dst)?;
                let n = usize::from(dst.1);
                if elems[..n].iter().any(Option::is_none) || elems[n..].iter().any(Option::is_some)
                {
                    return Err(CompileError::InvalidOperand(
                        "PackVGroup elems must be prefix-contiguous",
                    ));
                }
                for elem in elems[..n].iter().flatten() {
                    tracker.use_vval(*elem, op_idx)?;
                }
                tracker.def_vgroup(dst, op_idx)?;
            }
            IrOp::UnpackVGroup { dst, src, lane } => {
                tracker.check_vgroup(src)?;
                if lane >= src.1 {
                    return Err(CompileError::InvalidOperand("UnpackVGroup lane out of bounds"));
                }
                tracker.use_vgroup(src, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::UnpackSGroup { dst, src, lane } => {
                tracker.check_sgroup(src)?;
                if lane >= src.1 {
                    return Err(CompileError::InvalidOperand("UnpackSGroup lane out of bounds"));
                }
                tracker.use_sgroup(src, op_idx)?;
                tracker.def_sval(dst, op_idx)?;
            }
            IrOp::SLoad32 { dst, base, offset } => {
                tracker.check_sgroup(base)?;
                if base.1 != 2 || !(-0x10_0000..=0x0F_FFFF).contains(&offset) {
                    return Err(CompileError::InvalidOperand(
                        "invalid SLoad32 base or 21-bit offset",
                    ));
                }
                tracker.use_sgroup(base, op_idx)?;
                tracker.def_sval(dst, op_idx)?;
            }
            IrOp::SLoadGroup { dst, base, offset } => {
                tracker.check_sgroup(base)?;
                tracker.check_sgroup(dst)?;
                if base.1 != 2
                    || !(-0x10_0000..=0x0F_FFFF).contains(&offset)
                    || !matches!(dst.1, 2 | 4 | 8)
                {
                    return Err(CompileError::InvalidOperand("invalid SLoadGroup operands"));
                }
                tracker.use_sgroup(base, op_idx)?;
                tracker.def_sgroup(dst, op_idx)?;
            }
            IrOp::SAddU32 { dst, a, b }
            | IrOp::SSubU32 { dst, a, b }
            | IrOp::SAndB32 { dst, a, b }
            | IrOp::SOrB32 { dst, a, b }
            | IrOp::SXorB32 { dst, a, b }
            | IrOp::SMulI32 { dst, a, b } => {
                tracker.use_sval(a, op_idx)?;
                tracker.use_sval(b, op_idx)?;
                tracker.def_sval(dst, op_idx)?;
            }
            IrOp::SLshl { dst, val, shift } | IrOp::SLshr { dst, val, shift } => {
                tracker.use_sval(val, op_idx)?;
                tracker.use_sval(shift, op_idx)?;
                tracker.def_sval(dst, op_idx)?;
            }
            IrOp::VAddF32 { dst, a, b }
            | IrOp::VSubF32 { dst, a, b }
            | IrOp::VMulF32 { dst, a, b }
            | IrOp::VMinF32 { dst, a, b }
            | IrOp::VMaxF32 { dst, a, b }
            | IrOp::VAddU32 { dst, a, b }
            | IrOp::VSubU32 { dst, a, b }
            | IrOp::VMulLoU32 { dst, a, b }
            | IrOp::VAndB32 { dst, a, b }
            | IrOp::VOrB32 { dst, a, b }
            | IrOp::VXorB32 { dst, a, b } => {
                tracker.use_vval(a, op_idx)?;
                tracker.use_vval(b, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VLshlU32 { dst, val, shift } | IrOp::VLshrU32 { dst, val, shift } => {
                tracker.use_vval(val, op_idx)?;
                tracker.use_vval(shift, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VFmaF32 { dst, a, b, c } => {
                tracker.use_vval(a, op_idx)?;
                tracker.use_vval(b, op_idx)?;
                tracker.use_vval(c, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VBfeU32 { dst, src, offset, width } => {
                tracker.use_vval(src, op_idx)?;
                tracker.use_vval(offset, op_idx)?;
                tracker.use_vval(width, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VAbsF32 { dst, src }
            | IrOp::VNegF32 { dst, src }
            | IrOp::VClamp01F32 { dst, src }
            | IrOp::VRcpF32 { dst, src }
            | IrOp::VRsqF32 { dst, src }
            | IrOp::VSqrtF32 { dst, src }
            | IrOp::VLog2F32 { dst, src }
            | IrOp::VExp2F32 { dst, src }
            | IrOp::VSinTurnsF32 { dst, src }
            | IrOp::VCosTurnsF32 { dst, src }
            | IrOp::VFloorF32 { dst, src }
            | IrOp::VCeilF32 { dst, src }
            | IrOp::VTruncF32 { dst, src }
            | IrOp::VFractF32 { dst, src }
            | IrOp::VCvtF32U32 { dst, src }
            | IrOp::VCvtF32I32 { dst, src }
            | IrOp::VCvtU32F32 { dst, src }
            | IrOp::VCvtI32F32 { dst, src } => {
                tracker.use_vval(src, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VCvtPkRtzF16F32 { dst, lo, hi } => {
                tracker.use_vval(lo, op_idx)?;
                tracker.use_vval(hi, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::VCmpF32 { dst, op: _, a, b }
            | IrOp::VCmpI32 { dst, op: _, a, b }
            | IrOp::VCmpU32 { dst, op: _, a, b } => {
                tracker.use_vval(a, op_idx)?;
                tracker.use_vval(b, op_idx)?;
                tracker.def_pred(dst, op_idx)?;
            }
            IrOp::PredNot { dst, src } => {
                tracker.use_pred(src, op_idx)?;
                tracker.def_pred(dst, op_idx)?;
            }
            IrOp::PredAnd { dst, a, b } | IrOp::PredOr { dst, a, b } => {
                tracker.use_pred(a, op_idx)?;
                tracker.use_pred(b, op_idx)?;
                tracker.def_pred(dst, op_idx)?;
            }
            IrOp::PredFromS { dst, src } => {
                tracker.use_sval(src, op_idx)?;
                tracker.def_pred(dst, op_idx)?;
            }
            IrOp::VSelect { dst, cond, if_true, if_false } => {
                tracker.use_pred(cond, op_idx)?;
                tracker.use_vval(if_true, op_idx)?;
                tracker.use_vval(if_false, op_idx)?;
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::If { cond } => {
                tracker.use_pred(cond, op_idx)?;
                cf_stack.push(CfFrame { if_idx: op_idx, has_else: false });
                max_if_depth = max_if_depth.max(cf_stack.len());
            }
            IrOp::Else => {
                let Some(top) = cf_stack.last_mut() else {
                    return Err(CompileError::UnbalancedControlFlow);
                };
                if top.has_else {
                    return Err(CompileError::UnbalancedControlFlow);
                }
                top.has_else = true;
            }
            IrOp::EndIf => {
                let Some(top) = cf_stack.pop() else {
                    return Err(CompileError::UnbalancedControlFlow);
                };
                cf_blocks.push((top.if_idx, op_idx));
            }
            IrOp::DiscardIf { cond } => {
                if is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("DiscardIf is forbidden in NggGs"));
                }
                tracker.use_pred(cond, op_idx)?;
            }
            IrOp::ImageSampleLz { dst, coords, img_desc, samp_desc, dmask } => {
                tracker.check_vgroup(coords)?;
                tracker.check_sgroup(img_desc)?;
                tracker.check_sgroup(samp_desc)?;
                tracker.check_vgroup(dst)?;
                if coords.1 != 2
                    || img_desc.1 != 8
                    || samp_desc.1 != 4
                    || !(1..=0xF).contains(&dmask)
                    || dst.1 != dmask.count_ones() as u8
                {
                    return Err(CompileError::InvalidOperand(
                        "invalid ImageSampleLz group sizes or dmask",
                    ));
                }
                tracker.use_vgroup(coords, op_idx)?;
                tracker.use_sgroup(img_desc, op_idx)?;
                tracker.use_sgroup(samp_desc, op_idx)?;
                tracker.def_vgroup(dst, op_idx)?;
            }
            IrOp::NggAllocReq { num_verts, num_prims } => {
                if !is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("NggAllocReq is forbidden in Ps"));
                }
                if num_verts > 0x7FF || num_prims > 0x7FF {
                    return Err(CompileError::InvalidOperand(
                        "NggAllocReq count exceeds 11-bit limit",
                    ));
                }
            }
            IrOp::AttrRingStore32 { vsrc, voffset, attr_ring_desc, soffset, imm_offset } => {
                if !is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("AttrRingStore32 is forbidden in Ps"));
                }
                tracker.check_sgroup(attr_ring_desc)?;
                if attr_ring_desc.1 != 4 || imm_offset > 0xFFF {
                    return Err(CompileError::InvalidOperand(
                        "invalid AttrRingStore32 descriptor or offset",
                    ));
                }
                tracker.use_vval(vsrc, op_idx)?;
                tracker.use_vval(voffset, op_idx)?;
                tracker.use_sgroup(attr_ring_desc, op_idx)?;
                tracker.use_sval(soffset, op_idx)?;
            }
            IrOp::AttrRingStore128 { vsrc, voffset, attr_ring_desc, soffset, imm_offset } => {
                if !is_ngg_gs {
                    return Err(CompileError::InvalidStageOp(
                        "AttrRingStore128 is forbidden in Ps",
                    ));
                }
                tracker.check_vgroup(vsrc)?;
                tracker.check_sgroup(attr_ring_desc)?;
                if attr_ring_desc.1 != 4 || imm_offset > 0xFFF || vsrc.1 != 4 {
                    return Err(CompileError::InvalidOperand("invalid AttrRingStore128 operands"));
                }
                tracker.use_vgroup(vsrc, op_idx)?;
                tracker.use_vval(voffset, op_idx)?;
                tracker.use_sgroup(attr_ring_desc, op_idx)?;
                tracker.use_sval(soffset, op_idx)?;
            }
            IrOp::ExportPrim { prim_word, done: _ } => {
                if !is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("ExportPrim is forbidden in Ps"));
                }
                tracker.use_vval(prim_word, op_idx)?;
            }
            IrOp::ExportPos0 { xyzw, done: _ } => {
                if !is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("ExportPos0 is forbidden in Ps"));
                }
                for v in xyzw {
                    tracker.use_vval(v, op_idx)?;
                }
            }
            IrOp::InterpParam { attr, chan, dst } => {
                if is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("InterpParam is forbidden in NggGs"));
                }
                if attr >= num_params || chan >= 4 {
                    return Err(CompileError::InvalidOperand(
                        "InterpParam attr or chan out of range",
                    ));
                }
                tracker.def_vval(dst, op_idx)?;
            }
            IrOp::ExportMrt0 { rgba } => {
                if is_ngg_gs {
                    return Err(CompileError::InvalidStageOp("ExportMrt0 is forbidden in NggGs"));
                }
                if op_idx != last_idx {
                    return Err(CompileError::InvalidStageOp(
                        "Ps forbids ExportMrt0 before final instruction",
                    ));
                }
                for v in rgba {
                    tracker.use_vval(v, op_idx)?;
                }
            }
        }
    }

    if !cf_stack.is_empty() {
        return Err(CompileError::UnbalancedControlFlow);
    }
    if !is_ngg_gs && !matches!(prog.ops.last(), Some(IrOp::ExportMrt0 { .. })) {
        return Err(CompileError::InvalidStageOp("Ps shader must end with ExportMrt0"));
    }

    // Reserved SGPR / VGPR overflow check in `usize`.
    let first_free_sgpr = pinned_sgpr_end
        .saturating_add(max_if_depth)
        .saturating_add(2);
    if first_free_sgpr > MAX_SGPRS {
        return Err(CompileError::OutOfSgprs { needed: first_free_sgpr });
    }
    let first_free_vgpr = pinned_vgpr_end.saturating_add(2);
    if first_free_vgpr > MAX_VGPRS {
        return Err(CompileError::OutOfVgprs { needed: first_free_vgpr });
    }

    let exec_save_sgprs: Vec<u8> = (0..max_if_depth)
        .map(|k| (pinned_sgpr_end + k) as u8)
        .collect();
    let scratch_sgprs =
        [(pinned_sgpr_end + max_if_depth) as u8, (pinned_sgpr_end + max_if_depth + 1) as u8];
    let scratch_vgprs = [pinned_vgpr_end as u8, (pinned_vgpr_end + 1) as u8];

    // Collect and extend scalar intervals.
    let mut scalar_intervals = Vec::new();
    for (id, info) in tracker.s_info.iter().enumerate() {
        if info.is_pinned {
            continue;
        }
        if let Some((start, end)) = info.extended_interval(&cf_blocks) {
            scalar_intervals.push(ScanInterval {
                target: ScalarTarget::SVal(id),
                kind_rank: 0,
                id,
                start,
                end,
                width: 1,
                align: 1,
            });
        }
    }
    for (id, info) in tracker.p_info.iter().enumerate() {
        if let Some((start, end)) = info.extended_interval(&cf_blocks) {
            scalar_intervals.push(ScanInterval {
                target: ScalarTarget::Pred(id),
                kind_rank: 1,
                id,
                start,
                end,
                width: 1,
                align: 1,
            });
        }
    }
    for (id, info) in tracker.sg_info.iter().enumerate() {
        if info.is_pinned {
            continue;
        }
        if let Some((start, end)) = info.extended_interval(&cf_blocks) {
            let count = prog.s_group_counts[id];
            let align = if count == 2 { 2 } else { 4 };
            scalar_intervals.push(ScanInterval {
                target: ScalarTarget::SGroup(id, count),
                kind_rank: 2,
                id,
                start,
                end,
                width: count,
                align,
            });
        }
    }

    let (scalar_assigned, num_sgprs) =
        linear_scan(&mut scalar_intervals, first_free_sgpr, MAX_SGPRS, |needed| {
            CompileError::OutOfSgprs { needed }
        })?;
    for (target, base) in scalar_assigned {
        match target {
            ScalarTarget::SVal(id) => s_regs[id] = base,
            ScalarTarget::Pred(id) => pred_regs[id] = base,
            ScalarTarget::SGroup(id, count) => s_groups[id] = (base, count),
        }
    }

    // Collect and extend vector intervals.
    let mut vector_intervals = Vec::new();
    for (id, info) in tracker.v_info.iter().enumerate() {
        if info.is_pinned {
            continue;
        }
        if let Some((start, end)) = info.extended_interval(&cf_blocks) {
            vector_intervals.push(ScanInterval {
                target: VectorTarget::VVal(id),
                kind_rank: 0,
                id,
                start,
                end,
                width: 1,
                align: 1,
            });
        }
    }
    for (id, info) in tracker.vg_info.iter().enumerate() {
        if let Some((start, end)) = info.extended_interval(&cf_blocks) {
            let count = prog.v_group_counts[id];
            vector_intervals.push(ScanInterval {
                target: VectorTarget::VGroup(id, count),
                kind_rank: 1,
                id,
                start,
                end,
                width: count,
                align: 1,
            });
        }
    }

    let (vector_assigned, num_vgprs) =
        linear_scan(&mut vector_intervals, first_free_vgpr, MAX_VGPRS, |needed| {
            CompileError::OutOfVgprs { needed }
        })?;
    for (target, base) in vector_assigned {
        match target {
            VectorTarget::VVal(id) => v_regs[id] = base,
            VectorTarget::VGroup(id, count) => v_groups[id] = (base, count),
        }
    }

    Ok(RegAllocation {
        s_regs,
        v_regs,
        pred_regs,
        s_groups,
        v_groups,
        exec_save_sgprs,
        scratch_sgprs,
        scratch_vgprs,
        num_sgprs,
        num_vgprs,
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::amdgpu_isa::ir::{CmpOp, IrBuilder},
    };

    #[test]
    fn regalloc_respects_abi_pins_group_alignment_and_pred_sgprs() {
        // NggGs pins SGPRs 0..10 (8 + 2) and VGPR 0..1
        let mut gs = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 2,
            pinned_vgpr_count: 1,
            num_params: 0,
        });
        let user_ptr = gs.pinned_sgroup(8, 2);
        let prim_id = gs.pinned_vgpr(0);
        let desc4 = gs.sload_group(user_ptr, 0, 4);
        let desc8 = gs.sload_group(user_ptr, 16, 8);
        let s_lane = gs.sgroup_lane(desc4, 0);
        let v_from_s = gs.vfrom_s(s_lane);
        let pred = gs.vcmp_u32(CmpOp::Eq, prim_id, v_from_s);
        let s_extra = gs.sgroup_lane(desc8, 7);
        let v_extra = gs.vfrom_s(s_extra);
        let selected = gs.vselect(pred, v_from_s, v_extra);
        // Dying elements in PackVGroup must NOT overlap dst VGroup!
        let e0 = gs.vconst_f32(1.0);
        let e1 = gs.vconst_f32(2.0);
        let e2 = gs.vconst_f32(3.0);
        let e3 = gs.vconst_f32(4.0);
        let vg = gs.vgroup_from(&[e0, e1, e2, e3]);
        let off_s = gs.sconst_u32(0);
        gs.attr_ring_store128(vg, selected, desc4, off_s, 0);
        gs.export_pos0([selected, selected, selected, selected], true);

        let gs_ir = gs.finish();
        let gs_alloc = allocate_registers(&gs_ir).expect("gs regalloc");
        assert_eq!(gs_alloc.s_groups[user_ptr.0 as usize], (8, 2));
        assert_eq!(gs_alloc.v_regs[prim_id.0 as usize], 0);
        assert_eq!(gs_alloc.scratch_sgprs, [10, 11]);
        assert_eq!(gs_alloc.scratch_vgprs, [1, 2]);
        assert_eq!(gs_alloc.s_groups[desc4.0 as usize].0 % 4, 0);
        assert_eq!(gs_alloc.s_groups[desc8.0 as usize].0 % 4, 0);
        assert!(gs_alloc.s_groups[desc4.0 as usize].0 >= 12);
        assert!(gs_alloc.s_groups[desc8.0 as usize].0 >= 12);
        assert!(gs_alloc.pred_regs[pred.0 as usize] >= 12);
        // Verify pred doesn't overlap live desc4 / desc8
        let p_reg = gs_alloc.pred_regs[pred.0 as usize];
        let d4_base = gs_alloc.s_groups[desc4.0 as usize].0;
        let d8_base = gs_alloc.s_groups[desc8.0 as usize].0;
        assert!(!(d4_base..d4_base + 4).contains(&p_reg));
        assert!(!(d8_base..d8_base + 8).contains(&p_reg));
        // Verify PackVGroup dst doesn't overlap any dying element e0..e3
        let vg_base = gs_alloc.v_groups[vg.0 as usize].0;
        let vg_range = vg_base..vg_base + 4;
        for elem in [e0, e1, e2, e3] {
            assert!(!vg_range.contains(&gs_alloc.v_regs[elem.0 as usize]));
        }
        assert!(gs_alloc.num_vgprs >= u16::from(vg_base + 4));
        assert!(gs_alloc.num_sgprs >= u16::from(d8_base + 8));

        // Ps pins SGPRs 0..3 when user_sgpr_count == 2 && num_params > 0, and VGPRs 0..2
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 1,
            col_format_fp16_packed: false,
        });
        let ps_ptr = ps.pinned_sgroup(0, 2);
        let prim_mask = ps.pinned_sgpr(2);
        let bary_i = ps.pinned_vgpr(0);
        let bary_j = ps.pinned_vgpr(1);
        let img_desc = ps.sload_group(ps_ptr, 0, 8);
        let samp_desc = ps.sload_group(ps_ptr, 32, 4);
        let coords = ps.vgroup_from(&[bary_i, bary_j]);
        let sampled = ps.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        let r = ps.vgroup_lane(sampled, 0);
        let g = ps.vgroup_lane(sampled, 1);
        let b = ps.vgroup_lane(sampled, 2);
        let pm_v = ps.vfrom_s(prim_mask);
        let a_lane = ps.vgroup_lane(sampled, 3);
        let a = ps.vmul_f32(a_lane, pm_v);
        ps.export_mrt0([r, g, b, a]);

        let ps_ir = ps.finish();
        let ps_alloc = allocate_registers(&ps_ir).expect("ps regalloc");
        assert_eq!(ps_alloc.s_groups[ps_ptr.0 as usize], (0, 2));
        assert_eq!(ps_alloc.s_regs[prim_mask.0 as usize], 2);
        assert_eq!(ps_alloc.v_regs[bary_i.0 as usize], 0);
        assert_eq!(ps_alloc.v_regs[bary_j.0 as usize], 1);
        assert_eq!(ps_alloc.scratch_sgprs, [3, 4]);
        assert_eq!(ps_alloc.scratch_vgprs, [2, 3]);
        assert!(ps_alloc.s_groups[img_desc.0 as usize].0 >= 5);
        assert_eq!(ps_alloc.s_groups[img_desc.0 as usize].0 % 4, 0);
        assert_eq!(ps_alloc.s_groups[samp_desc.0 as usize].0 % 4, 0);
        let c_base = ps_alloc.v_groups[coords.0 as usize].0;
        let s_base = ps_alloc.v_groups[sampled.0 as usize].0;
        assert!(c_base >= 4 && s_base >= 4);
        // Sampled dst must not overlap dying coords
        assert!(s_base >= c_base + 2 || s_base + 4 <= c_base);
    }

    #[test]
    fn regalloc_extends_liveness_across_nested_if_else_and_vassign() {
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 1,
            col_format_fp16_packed: false,
        });
        let p0 = b.interp_param(0, 0);
        let p1 = b.interp_param(0, 1);
        let zero = b.vconst_f32(0.0);
        let one = b.vconst_f32(1.0);
        let acc = b.new_mut_vval(zero);

        let c_outer = b.vcmp_f32(CmpOp::Gt, p0, zero);
        let c_inner = b.vcmp_f32(CmpOp::Gt, p1, zero);
        b.if_(c_outer);
        {
            b.if_(c_inner);
            {
                let tmp_in = b.vadd_f32(p0, one);
                b.vassign(acc, tmp_in);
            }
            b.else_();
            {
                let tmp_in_else = b.vsub_f32(p1, one);
                b.vassign(acc, tmp_in_else);
            }
            b.end_if();
        }
        b.else_();
        {
            let tmp_else = b.vmul_f32(p0, p1);
            b.vassign(acc, tmp_else);
        }
        b.end_if();

        // Another temporary created after EndIf must still not clobber acc before ExportMrt0
        let post_tmp = b.vadd_f32(acc, one);
        b.export_mrt0([acc, post_tmp, zero, one]);

        let ir = b.finish();
        let alloc = allocate_registers(&ir).expect("nested if/else regalloc");
        assert_eq!(alloc.exec_save_sgprs.len(), 2);

        let acc_reg = alloc.v_regs[acc.0 as usize];
        // Every value live or written inside the outer If/Else/EndIf must not share acc_reg
        assert_ne!(acc_reg, alloc.v_regs[p0.0 as usize]);
        assert_ne!(acc_reg, alloc.v_regs[p1.0 as usize]);
        assert_ne!(acc_reg, alloc.v_regs[zero.0 as usize]);
        assert_ne!(acc_reg, alloc.v_regs[one.0 as usize]);
        assert_ne!(acc_reg, alloc.v_regs[post_tmp.0 as usize]);
        // Also check all temporaries created inside the branches
        for op in &ir.ops {
            match *op {
                IrOp::VAddF32 { dst, .. }
                | IrOp::VSubF32 { dst, .. }
                | IrOp::VMulF32 { dst, .. } => {
                    assert_ne!(alloc.v_regs[dst.0 as usize], acc_reg);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn regalloc_rejects_unbalanced_cf_wrong_stage_invalid_operands_and_overflow() {
        // 1. UnbalancedControlFlow: unclosed If, duplicate Else, unmatched EndIf
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let a = b.vconst_f32(1.0);
        let cond = b.vcmp_f32(CmpOp::Eq, a, a);
        b.if_(cond);
        b.export_mrt0([a, a, a, a]);
        assert_eq!(allocate_registers(&b.finish()), Err(CompileError::UnbalancedControlFlow));

        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let a = b.vconst_f32(1.0);
        let cond = b.vcmp_f32(CmpOp::Eq, a, a);
        b.if_(cond);
        b.else_();
        b.else_();
        b.end_if();
        b.export_mrt0([a, a, a, a]);
        assert_eq!(allocate_registers(&b.finish()), Err(CompileError::UnbalancedControlFlow));

        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let a = b.vconst_f32(1.0);
        b.end_if();
        b.export_mrt0([a, a, a, a]);
        assert_eq!(allocate_registers(&b.finish()), Err(CompileError::UnbalancedControlFlow));

        // 2. InvalidStageOp: cross-stage ops and missing / duplicate ExportMrt0
        let mut gs = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 0,
            pinned_vgpr_count: 1,
            num_params: 0,
        });
        let x = gs.vconst_f32(0.0);
        let c = gs.vcmp_f32(CmpOp::Eq, x, x);
        gs.discard_if(c);
        assert!(matches!(allocate_registers(&gs.finish()), Err(CompileError::InvalidStageOp(_))));

        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        ps.ngg_alloc_req(4, 2);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidStageOp(_))));

        // Missing ExportMrt0
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let _ = ps.vconst_f32(1.0);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidStageOp(_))));

        // Duplicate ExportMrt0
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let v = ps.vconst_f32(1.0);
        ps.export_mrt0([v, v, v, v]);
        ps.export_mrt0([v, v, v, v]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidStageOp(_))));

        // 3. InvalidOperand cases
        // InterpParam when num_params == 0
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let iv = ps.interp_param(0, 0);
        ps.export_mrt0([iv, iv, iv, iv]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidOperand(_))));

        // Bad SLoad offset (> 0x0F_FFFF)
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let ptr = ps.pinned_sgroup(0, 2);
        let _ = ps.sload32(ptr, 0x10_0000);
        let v = ps.vconst_f32(0.0);
        ps.export_mrt0([v, v, v, v]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidOperand(_))));

        // Bad ImageSampleLz dmask (0)
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let ptr = ps.pinned_sgroup(0, 2);
        let img = ps.sload_group(ptr, 0, 8);
        let samp = ps.sload_group(ptr, 32, 4);
        let u = ps.vconst_f32(0.5);
        let coords = ps.vgroup_from(&[u, u]);
        let _ = ps.image_sample_lz(coords, img, samp, 0);
        ps.export_mrt0([u, u, u, u]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidOperand(_))));

        // Non-prefix-contiguous PackVGroup [Some, None, Some, None]
        let ir_non_contig = ShaderIr {
            stage: ShaderStage::Ps {
                user_sgpr_count: 0,
                num_params: 0,
                col_format_fp16_packed: false,
            },
            ops: vec![
                IrOp::VConstF32 { dst: VVal(0), val: 1.0 },
                IrOp::PackVGroup {
                    dst: VGroup(0, 2),
                    elems: [Some(VVal(0)), None, Some(VVal(0)), None],
                },
                IrOp::ExportMrt0 { rgba: [VVal(0); 4] },
            ],
            num_svals: 0,
            num_vvals: 1,
            num_preds: 0,
            s_group_counts: vec![],
            v_group_counts: vec![2],
            pinned_svals: vec![],
            pinned_sgroups: vec![],
            pinned_vvals: vec![],
        };
        assert!(matches!(allocate_registers(&ir_non_contig), Err(CompileError::InvalidOperand(_))));

        // Misaligned pinned_sgroup (count 4 at base 2)
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 6,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let _ = ps.pinned_sgroup(2, 4);
        let v = ps.vconst_f32(0.0);
        ps.export_mrt0([v, v, v, v]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidOperand(_))));

        // 4. OutOfVgprs & OutOfSgprs (reserved overflow + linear-scan overflow)
        let mut gs = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 0,
            pinned_vgpr_count: 255,
            num_params: 0,
        });
        let v = gs.vconst_f32(0.0);
        gs.export_pos0([v, v, v, v], true);
        assert_eq!(allocate_registers(&gs.finish()), Err(CompileError::OutOfVgprs { needed: 257 }));

        // Linear-scan VGPR overflow: > 256 simultaneously live VGPRs
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let mut acc = ps.vconst_f32(0.0);
        let mut live = Vec::new();
        for i in 0..255 {
            live.push(ps.vconst_f32(i as f32));
        }
        for v in live {
            acc = ps.vadd_f32(acc, v);
        }
        ps.export_mrt0([acc, acc, acc, acc]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::OutOfVgprs { .. })));

        // Linear-scan SGPR overflow: > 106 simultaneously live SGPRs
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let mut s_acc = ps.sconst_u32(0);
        let mut s_live = Vec::new();
        for i in 0..106 {
            s_live.push(ps.sconst_u32(i));
        }
        for s in s_live {
            s_acc = ps.sadd_u32(s_acc, s);
        }
        let v = ps.vfrom_s(s_acc);
        ps.export_mrt0([v, v, v, v]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::OutOfSgprs { .. })));

        // Redefining a pinned VGPR via VAssign is rejected
        let mut ps = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 0,
            num_params: 1,
            col_format_fp16_packed: false,
        });
        let v0 = ps.pinned_vgpr(0);
        let one = ps.vconst_f32(1.0);
        ps.vassign(v0, one);
        ps.export_mrt0([v0, v0, v0, v0]);
        assert!(matches!(allocate_registers(&ps.finish()), Err(CompileError::InvalidOperand(_))));

        // Use of undefined VVal is rejected
        let ir_undef = ShaderIr {
            stage: ShaderStage::Ps {
                user_sgpr_count: 0,
                num_params: 0,
                col_format_fp16_packed: false,
            },
            ops: vec![IrOp::ExportMrt0 { rgba: [VVal(0); 4] }],
            num_svals: 0,
            num_vvals: 1,
            num_preds: 0,
            s_group_counts: vec![],
            v_group_counts: vec![],
            pinned_svals: vec![],
            pinned_sgroups: vec![],
            pinned_vvals: vec![],
        };
        assert!(matches!(allocate_registers(&ir_undef), Err(CompileError::InvalidOperand(_))));
    }
}
