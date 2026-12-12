//! Structured Wave32 shader intermediate representation and safe math builders for GFX1100.

/// Scalar SSA value allocated to an SGPR (`s0..=s105`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SVal(pub u32);

/// Vector value allocated to a VGPR (`v0..=v255`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VVal(pub u32);

/// Contiguous aligned SGPR tuple (`count` in `{2, 4, 8}`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SGroup(pub u32, pub u8);

/// Contiguous VGPR tuple (`count` in `{1, 2, 3, 4}`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VGroup(pub u32, pub u8);

/// Wave32 per-lane predicate bitmask allocated to an SGPR (`s0..=s105`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Pred(pub u32);

/// Hardware shader stage and ABI register configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShaderStage {
    NggGs { user_sgpr_count: u8, pinned_vgpr_count: u8, num_params: u8 },
    Ps { user_sgpr_count: u8, num_params: u8, col_format_fp16_packed: bool },
}

/// Comparison predicate operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CmpOp {
    Lt,
    Eq,
    Le,
    Gt,
    Ge,
    Ne,
}

/// Structured Wave32 IR operations.
#[derive(Clone, Debug, PartialEq)]
pub enum IrOp {
    // Constants & Moves
    SConstU32 {
        dst: SVal,
        val: u32,
    },
    VConstF32 {
        dst: VVal,
        val: f32,
    },
    VConstU32 {
        dst: VVal,
        val: u32,
    },
    VFromS {
        dst: VVal,
        src: SVal,
    },
    VAssign {
        dst: VVal,
        src: VVal,
    },
    PackVGroup {
        dst: VGroup,
        elems: [Option<VVal>; 4],
    },
    UnpackVGroup {
        dst: VVal,
        src: VGroup,
        lane: u8,
    },
    UnpackSGroup {
        dst: SVal,
        src: SGroup,
        lane: u8,
    },

    // Scalar Loads (base: SGroup with count == 2)
    SLoad32 {
        dst: SVal,
        base: SGroup,
        offset: i32,
    },
    SLoadGroup {
        dst: SGroup,
        base: SGroup,
        offset: i32,
    },

    // Scalar ALU
    SAddU32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },
    SSubU32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },
    SAndB32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },
    SOrB32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },
    SXorB32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },
    SLshl {
        dst: SVal,
        val: SVal,
        shift: SVal,
    },
    SLshr {
        dst: SVal,
        val: SVal,
        shift: SVal,
    },
    SMulI32 {
        dst: SVal,
        a: SVal,
        b: SVal,
    },

    // Vector Float ALU
    VAddF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VSubF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VMulF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VFmaF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
        c: VVal,
    },
    VMinF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VMaxF32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VAbsF32 {
        dst: VVal,
        src: VVal,
    },
    VNegF32 {
        dst: VVal,
        src: VVal,
    },
    VClamp01F32 {
        dst: VVal,
        src: VVal,
    },
    VRcpF32 {
        dst: VVal,
        src: VVal,
    },
    VRsqF32 {
        dst: VVal,
        src: VVal,
    },
    VSqrtF32 {
        dst: VVal,
        src: VVal,
    },
    VLog2F32 {
        dst: VVal,
        src: VVal,
    },
    VExp2F32 {
        dst: VVal,
        src: VVal,
    },
    VSinTurnsF32 {
        dst: VVal,
        src: VVal,
    },
    VCosTurnsF32 {
        dst: VVal,
        src: VVal,
    },
    VFloorF32 {
        dst: VVal,
        src: VVal,
    },
    VCeilF32 {
        dst: VVal,
        src: VVal,
    },
    VTruncF32 {
        dst: VVal,
        src: VVal,
    },
    VFractF32 {
        dst: VVal,
        src: VVal,
    },

    // Vector Int/Bit/Conv ALU
    VAddU32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VSubU32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VMulLoU32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VAndB32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VOrB32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VXorB32 {
        dst: VVal,
        a: VVal,
        b: VVal,
    },
    VLshlU32 {
        dst: VVal,
        val: VVal,
        shift: VVal,
    },
    VLshrU32 {
        dst: VVal,
        val: VVal,
        shift: VVal,
    },
    VBfeU32 {
        dst: VVal,
        src: VVal,
        offset: VVal,
        width: VVal,
    },
    VCvtF32U32 {
        dst: VVal,
        src: VVal,
    },
    VCvtF32I32 {
        dst: VVal,
        src: VVal,
    },
    VCvtU32F32 {
        dst: VVal,
        src: VVal,
    },
    VCvtI32F32 {
        dst: VVal,
        src: VVal,
    },
    VCvtPkRtzF16F32 {
        dst: VVal,
        lo: VVal,
        hi: VVal,
    },

    // Comparisons, Predicates & Select
    VCmpF32 {
        dst: Pred,
        op: CmpOp,
        a: VVal,
        b: VVal,
    },
    VCmpI32 {
        dst: Pred,
        op: CmpOp,
        a: VVal,
        b: VVal,
    },
    VCmpU32 {
        dst: Pred,
        op: CmpOp,
        a: VVal,
        b: VVal,
    },
    PredNot {
        dst: Pred,
        src: Pred,
    },
    PredAnd {
        dst: Pred,
        a: Pred,
        b: Pred,
    },
    PredOr {
        dst: Pred,
        a: Pred,
        b: Pred,
    },
    PredFromS {
        dst: Pred,
        src: SVal,
    },
    VSelect {
        dst: VVal,
        cond: Pred,
        if_true: VVal,
        if_false: VVal,
    },

    // Control Flow
    If {
        cond: Pred,
    },
    Else,
    EndIf,
    DiscardIf {
        cond: Pred,
    },

    // Texture Sampling (contiguous VGroups)
    ImageSampleLz {
        dst: VGroup,
        coords: VGroup,
        img_desc: SGroup,
        samp_desc: SGroup,
        dmask: u8,
    },

    // NGG ES-GS Stage Ops
    NggAllocReq {
        num_verts: u32,
        num_prims: u32,
    },
    AttrRingStore32 {
        vsrc: VVal,
        voffset: VVal,
        attr_ring_desc: SGroup,
        soffset: SVal,
        imm_offset: u16,
    },
    AttrRingStore128 {
        vsrc: VGroup,
        voffset: VVal,
        attr_ring_desc: SGroup,
        soffset: SVal,
        imm_offset: u16,
    },
    ExportPrim {
        prim_word: VVal,
        done: bool,
    },
    ExportPos0 {
        xyzw: [VVal; 4],
        done: bool,
    },

    // PS Stage Ops
    InterpParam {
        attr: u8,
        chan: u8,
        dst: VVal,
    },
    ExportMrt0 {
        rgba: [VVal; 4],
    },
}

/// Complete typed Wave32 shader IR program ready for register allocation and lowering.
#[derive(Clone, Debug)]
pub struct ShaderIr {
    pub stage: ShaderStage,
    pub ops: Vec<IrOp>,
    pub num_svals: u32,
    pub num_vvals: u32,
    pub num_preds: u32,
    pub s_group_counts: Vec<u8>,
    pub v_group_counts: Vec<u8>,
    /// Pre-pinned hardware ABI registers (no defining IrOp needed).
    pub pinned_svals: Vec<(SVal, u8)>,
    pub pinned_sgroups: Vec<(SGroup, u8)>,
    pub pinned_vvals: Vec<(VVal, u8)>,
}

/// Ergonomic builder for constructing [`ShaderIr`] programs with safe math helpers.
#[derive(Clone, Debug)]
pub struct IrBuilder {
    ir: ShaderIr,
}

impl IrBuilder {
    /// Creates an empty builder for `stage`.
    pub fn new(stage: ShaderStage) -> Self {
        Self {
            ir: ShaderIr {
                stage,
                ops: Vec::new(),
                num_svals: 0,
                num_vvals: 0,
                num_preds: 0,
                s_group_counts: Vec::new(),
                v_group_counts: Vec::new(),
                pinned_svals: Vec::new(),
                pinned_sgroups: Vec::new(),
                pinned_vvals: Vec::new(),
            },
        }
    }

    /// Consumes the builder and returns the constructed [`ShaderIr`].
    pub fn finish(self) -> ShaderIr {
        self.ir
    }

    fn alloc_sval(&mut self) -> SVal {
        let id = self.ir.num_svals;
        self.ir.num_svals += 1;
        SVal(id)
    }

    fn alloc_vval(&mut self) -> VVal {
        let id = self.ir.num_vvals;
        self.ir.num_vvals += 1;
        VVal(id)
    }

    fn alloc_pred(&mut self) -> Pred {
        let id = self.ir.num_preds;
        self.ir.num_preds += 1;
        Pred(id)
    }

    fn alloc_sgroup(&mut self, count: u8) -> SGroup {
        let id = self.ir.s_group_counts.len() as u32;
        self.ir.s_group_counts.push(count);
        SGroup(id, count)
    }

    fn alloc_vgroup(&mut self, count: u8) -> VGroup {
        let id = self.ir.v_group_counts.len() as u32;
        self.ir.v_group_counts.push(count);
        VGroup(id, count)
    }

    // --- Pinned ABI Inputs ---

    pub fn pinned_sgpr(&mut self, hw_reg: u8) -> SVal {
        let dst = self.alloc_sval();
        self.ir.pinned_svals.push((dst, hw_reg));
        dst
    }

    pub fn pinned_sgroup(&mut self, hw_base: u8, count: u8) -> SGroup {
        let dst = self.alloc_sgroup(count);
        self.ir.pinned_sgroups.push((dst, hw_base));
        dst
    }

    pub fn pinned_vgpr(&mut self, hw_reg: u8) -> VVal {
        let dst = self.alloc_vval();
        self.ir.pinned_vvals.push((dst, hw_reg));
        dst
    }

    // --- Constants, Moves & Tuple Accessors ---

    pub fn sconst_u32(&mut self, val: u32) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SConstU32 { dst, val });
        dst
    }

    pub fn vconst_f32(&mut self, val: f32) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VConstF32 { dst, val });
        dst
    }

    pub fn vconst_u32(&mut self, val: u32) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VConstU32 { dst, val });
        dst
    }

    pub fn vfrom_s(&mut self, src: SVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VFromS { dst, src });
        dst
    }

    /// Allocates a mutable `VVal` initialized with `init` via [`IrOp::VAssign`].
    pub fn new_mut_vval(&mut self, init: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VAssign { dst, src: init });
        dst
    }

    /// Overwrites an existing mutable `VVal` with `src`.
    pub fn vassign(&mut self, dst: VVal, src: VVal) {
        self.ir.ops.push(IrOp::VAssign { dst, src });
    }

    pub fn vgroup_from(&mut self, elems: &[VVal]) -> VGroup {
        assert!(
            (1..=4).contains(&elems.len()),
            "VGroup must have 1..=4 lanes, got {}",
            elems.len()
        );
        let dst = self.alloc_vgroup(elems.len() as u8);
        let mut packed = [None; 4];
        for (slot, &elem) in packed.iter_mut().zip(elems.iter()) {
            *slot = Some(elem);
        }
        self.ir.ops.push(IrOp::PackVGroup { dst, elems: packed });
        dst
    }

    /// Extracts lane `lane` from `group` via a vector move (never an alias).
    pub fn vgroup_lane(&mut self, group: VGroup, lane: u8) -> VVal {
        let dst = self.alloc_vval();
        self.ir
            .ops
            .push(IrOp::UnpackVGroup { dst, src: group, lane });
        dst
    }

    /// Extracts lane `lane` from `group` via a scalar move (never an alias).
    pub fn sgroup_lane(&mut self, group: SGroup, lane: u8) -> SVal {
        let dst = self.alloc_sval();
        self.ir
            .ops
            .push(IrOp::UnpackSGroup { dst, src: group, lane });
        dst
    }

    // --- Scalar Loads ---

    pub fn sload32(&mut self, base: SGroup, offset: i32) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SLoad32 { dst, base, offset });
        dst
    }

    pub fn sload_group(&mut self, base: SGroup, offset: i32, count: u8) -> SGroup {
        let dst = self.alloc_sgroup(count);
        self.ir.ops.push(IrOp::SLoadGroup { dst, base, offset });
        dst
    }

    // --- Scalar ALU ---

    pub fn sadd_u32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SAddU32 { dst, a, b });
        dst
    }

    pub fn ssub_u32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SSubU32 { dst, a, b });
        dst
    }

    pub fn sand_b32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SAndB32 { dst, a, b });
        dst
    }

    pub fn sor_b32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SOrB32 { dst, a, b });
        dst
    }

    pub fn sxor_b32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SXorB32 { dst, a, b });
        dst
    }

    pub fn slshl(&mut self, val: SVal, shift: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SLshl { dst, val, shift });
        dst
    }

    pub fn slshr(&mut self, val: SVal, shift: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SLshr { dst, val, shift });
        dst
    }

    pub fn smul_i32(&mut self, a: SVal, b: SVal) -> SVal {
        let dst = self.alloc_sval();
        self.ir.ops.push(IrOp::SMulI32 { dst, a, b });
        dst
    }

    // --- Vector Float ALU ---

    pub fn vadd_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VAddF32 { dst, a, b });
        dst
    }

    pub fn vsub_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VSubF32 { dst, a, b });
        dst
    }

    pub fn vmul_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VMulF32 { dst, a, b });
        dst
    }

    pub fn vfma_f32(&mut self, a: VVal, b: VVal, c: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VFmaF32 { dst, a, b, c });
        dst
    }

    pub fn vmin_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VMinF32 { dst, a, b });
        dst
    }

    pub fn vmax_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VMaxF32 { dst, a, b });
        dst
    }

    pub fn vabs_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VAbsF32 { dst, src });
        dst
    }

    pub fn vneg_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VNegF32 { dst, src });
        dst
    }

    pub fn vclamp01_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VClamp01F32 { dst, src });
        dst
    }

    pub fn vrcp_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VRcpF32 { dst, src });
        dst
    }

    pub fn vrsq_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VRsqF32 { dst, src });
        dst
    }

    pub fn vsqrt_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VSqrtF32 { dst, src });
        dst
    }

    pub fn vlog2_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VLog2F32 { dst, src });
        dst
    }

    pub fn vexp2_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VExp2F32 { dst, src });
        dst
    }

    pub fn vsin_turns_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VSinTurnsF32 { dst, src });
        dst
    }

    pub fn vcos_turns_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCosTurnsF32 { dst, src });
        dst
    }

    pub fn vfloor_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VFloorF32 { dst, src });
        dst
    }

    pub fn vceil_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCeilF32 { dst, src });
        dst
    }

    pub fn vtrunc_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VTruncF32 { dst, src });
        dst
    }

    pub fn vfract_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VFractF32 { dst, src });
        dst
    }

    // --- Vector Int/Bit/Conv ALU ---

    pub fn vadd_u32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VAddU32 { dst, a, b });
        dst
    }

    pub fn vsub_u32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VSubU32 { dst, a, b });
        dst
    }

    pub fn vmul_lo_u32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VMulLoU32 { dst, a, b });
        dst
    }

    pub fn vand_b32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VAndB32 { dst, a, b });
        dst
    }

    pub fn vor_b32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VOrB32 { dst, a, b });
        dst
    }

    pub fn vxor_b32(&mut self, a: VVal, b: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VXorB32 { dst, a, b });
        dst
    }

    pub fn vlshl_u32(&mut self, val: VVal, shift: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VLshlU32 { dst, val, shift });
        dst
    }

    pub fn vlshr_u32(&mut self, val: VVal, shift: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VLshrU32 { dst, val, shift });
        dst
    }

    pub fn vbfe_u32(&mut self, src: VVal, offset: VVal, width: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VBfeU32 { dst, src, offset, width });
        dst
    }

    pub fn vcvt_f32_u32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCvtF32U32 { dst, src });
        dst
    }

    pub fn vcvt_f32_i32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCvtF32I32 { dst, src });
        dst
    }

    pub fn vcvt_u32_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCvtU32F32 { dst, src });
        dst
    }

    pub fn vcvt_i32_f32(&mut self, src: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCvtI32F32 { dst, src });
        dst
    }

    pub fn vcvt_pk_rtz_f16_f32(&mut self, lo: VVal, hi: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::VCvtPkRtzF16F32 { dst, lo, hi });
        dst
    }

    // --- Comparisons, Predicates & Select ---

    pub fn vcmp_f32(&mut self, op: CmpOp, a: VVal, b: VVal) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::VCmpF32 { dst, op, a, b });
        dst
    }

    pub fn vcmp_i32(&mut self, op: CmpOp, a: VVal, b: VVal) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::VCmpI32 { dst, op, a, b });
        dst
    }

    pub fn vcmp_u32(&mut self, op: CmpOp, a: VVal, b: VVal) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::VCmpU32 { dst, op, a, b });
        dst
    }

    pub fn pred_not(&mut self, src: Pred) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::PredNot { dst, src });
        dst
    }

    pub fn pred_and(&mut self, a: Pred, b: Pred) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::PredAnd { dst, a, b });
        dst
    }

    pub fn pred_or(&mut self, a: Pred, b: Pred) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::PredOr { dst, a, b });
        dst
    }

    pub fn pred_from_s(&mut self, src: SVal) -> Pred {
        let dst = self.alloc_pred();
        self.ir.ops.push(IrOp::PredFromS { dst, src });
        dst
    }

    pub fn vselect(&mut self, cond: Pred, if_true: VVal, if_false: VVal) -> VVal {
        let dst = self.alloc_vval();
        self.ir
            .ops
            .push(IrOp::VSelect { dst, cond, if_true, if_false });
        dst
    }

    // --- Control Flow ---

    pub fn if_(&mut self, cond: Pred) {
        self.ir.ops.push(IrOp::If { cond });
    }

    pub fn else_(&mut self) {
        self.ir.ops.push(IrOp::Else);
    }

    pub fn end_if(&mut self) {
        self.ir.ops.push(IrOp::EndIf);
    }

    pub fn discard_if(&mut self, cond: Pred) {
        self.ir.ops.push(IrOp::DiscardIf { cond });
    }

    // --- Texture Sampling & Stage Ops ---

    pub fn image_sample_lz(
        &mut self,
        coords: VGroup,
        img_desc: SGroup,
        samp_desc: SGroup,
        dmask: u8,
    ) -> VGroup {
        let count = dmask.count_ones() as u8;
        let dst = self.alloc_vgroup(count);
        self.ir
            .ops
            .push(IrOp::ImageSampleLz { dst, coords, img_desc, samp_desc, dmask });
        dst
    }

    pub fn ngg_alloc_req(&mut self, num_verts: u32, num_prims: u32) {
        self.ir.ops.push(IrOp::NggAllocReq { num_verts, num_prims });
    }

    pub fn attr_ring_store32(
        &mut self,
        vsrc: VVal,
        voffset: VVal,
        attr_ring_desc: SGroup,
        soffset: SVal,
        imm_offset: u16,
    ) {
        self.ir.ops.push(IrOp::AttrRingStore32 {
            vsrc,
            voffset,
            attr_ring_desc,
            soffset,
            imm_offset,
        });
    }

    pub fn attr_ring_store128(
        &mut self,
        vsrc: VGroup,
        voffset: VVal,
        attr_ring_desc: SGroup,
        soffset: SVal,
        imm_offset: u16,
    ) {
        self.ir.ops.push(IrOp::AttrRingStore128 {
            vsrc,
            voffset,
            attr_ring_desc,
            soffset,
            imm_offset,
        });
    }

    pub fn export_prim(&mut self, prim_word: VVal, done: bool) {
        self.ir.ops.push(IrOp::ExportPrim { prim_word, done });
    }

    pub fn export_pos0(&mut self, xyzw: [VVal; 4], done: bool) {
        self.ir.ops.push(IrOp::ExportPos0 { xyzw, done });
    }

    pub fn interp_param(&mut self, attr: u8, chan: u8) -> VVal {
        let dst = self.alloc_vval();
        self.ir.ops.push(IrOp::InterpParam { attr, chan, dst });
        dst
    }

    pub fn export_mrt0(&mut self, rgba: [VVal; 4]) {
        self.ir.ops.push(IrOp::ExportMrt0 { rgba });
    }

    // --- Safe Composite Math Helpers ---

    /// Zero-guarded `pow(x, y)`: `select(x <= 0.0, 0.0, exp2(y * log2(max(x, 1e-30))))`.
    pub fn pow_safe(&mut self, x: VVal, y: VVal) -> VVal {
        let zero = self.vconst_f32(0.0);
        let eps = self.vconst_f32(1e-30);
        let is_non_pos = self.vcmp_f32(CmpOp::Le, x, zero);
        let safe_x = self.vmax_f32(x, eps);
        let log_x = self.vlog2_f32(safe_x);
        let prod = self.vmul_f32(y, log_x);
        let exp_val = self.vexp2_f32(prod);
        self.vselect(is_non_pos, zero, exp_val)
    }

    /// FMA-refined floating-point division: `let r0 = rcp(b); let r1 = r0 * fma(-b, r0, 2.0); a * r1`.
    pub fn div_f32(&mut self, a: VVal, b: VVal) -> VVal {
        let r0 = self.vrcp_f32(b);
        let neg_b = self.vneg_f32(b);
        let two = self.vconst_f32(2.0);
        let err = self.vfma_f32(neg_b, r0, two);
        let r1 = self.vmul_f32(r0, err);
        self.vmul_f32(a, r1)
    }

    /// Natural logarithm: `log2(x) * LN_2`.
    pub fn log_e(&mut self, x: VVal) -> VVal {
        let log2_x = self.vlog2_f32(x);
        let ln2 = self.vconst_f32(std::f32::consts::LN_2);
        self.vmul_f32(log2_x, ln2)
    }

    /// Sine of `x` in radians via `sin_turns(fract(x * INV_TWO_PI))`.
    pub fn sin_rad(&mut self, x: VVal) -> VVal {
        let inv_two_pi = self.vconst_f32(f32::from_bits(0x3E22_F983));
        let scaled = self.vmul_f32(x, inv_two_pi);
        let turns = self.vfract_f32(scaled);
        self.vsin_turns_f32(turns)
    }

    /// Cosine of `x` in radians via `cos_turns(fract(x * INV_TWO_PI))`.
    pub fn cos_rad(&mut self, x: VVal) -> VVal {
        let inv_two_pi = self.vconst_f32(f32::from_bits(0x3E22_F983));
        let scaled = self.vmul_f32(x, inv_two_pi);
        let turns = self.vfract_f32(scaled);
        self.vcos_turns_f32(turns)
    }

    /// Clamps `x` to `[lo, hi]`.
    pub fn clamp_f32(&mut self, x: VVal, lo: VVal, hi: VVal) -> VVal {
        let clamped_lo = self.vmax_f32(x, lo);
        self.vmin_f32(clamped_lo, hi)
    }

    /// Linear interpolation `a + t * (b - a)`.
    pub fn mix_f32(&mut self, a: VVal, b: VVal, t: VVal) -> VVal {
        let diff = self.vsub_f32(b, a);
        self.vfma_f32(t, diff, a)
    }

    /// Three-way GLSL `sign(x)`: `x > 0.0 => 1.0`, `x < 0.0 => -1.0`, else `0.0`.
    pub fn sign_f32(&mut self, x: VVal) -> VVal {
        let zero = self.vconst_f32(0.0);
        let one = self.vconst_f32(1.0);
        let neg_one = self.vconst_f32(-1.0);
        let is_pos = self.vcmp_f32(CmpOp::Gt, x, zero);
        let is_neg = self.vcmp_f32(CmpOp::Lt, x, zero);
        let neg_or_zero = self.vselect(is_neg, neg_one, zero);
        self.vselect(is_pos, one, neg_or_zero)
    }

    /// 2D dot product.
    pub fn dot2(&mut self, a: [VVal; 2], b: [VVal; 2]) -> VVal {
        let p0 = self.vmul_f32(a[0], b[0]);
        self.vfma_f32(a[1], b[1], p0)
    }

    /// 3D dot product.
    pub fn dot3(&mut self, a: [VVal; 3], b: [VVal; 3]) -> VVal {
        let p0 = self.vmul_f32(a[0], b[0]);
        let p1 = self.vfma_f32(a[1], b[1], p0);
        self.vfma_f32(a[2], b[2], p1)
    }

    /// 4D dot product.
    pub fn dot4(&mut self, a: [VVal; 4], b: [VVal; 4]) -> VVal {
        let p0 = self.vmul_f32(a[0], b[0]);
        let p1 = self.vfma_f32(a[1], b[1], p0);
        let p2 = self.vfma_f32(a[2], b[2], p1);
        self.vfma_f32(a[3], b[3], p2)
    }

    /// Euclidean length of a 2D vector.
    pub fn length2(&mut self, v: [VVal; 2]) -> VVal {
        let d = self.dot2(v, v);
        self.vsqrt_f32(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_math_builders_produce_valid_ir() {
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 2,
            col_format_fp16_packed: false,
        });
        let x = b.interp_param(0, 0);
        let y = b.interp_param(0, 1);
        let z = b.interp_param(1, 0);
        let w = b.interp_param(1, 1);

        let p = b.pow_safe(x, y);
        let q = b.div_f32(p, z);
        let l = b.log_e(q);
        let s = b.sin_rad(l);
        let c = b.cos_rad(l);
        let cl = b.clamp_f32(s, x, y);
        let mx = b.mix_f32(cl, c, z);
        let sg = b.sign_f32(mx);
        let d2 = b.dot2([x, y], [z, w]);
        let d3 = b.dot3([x, y, z], [w, sg, mx]);
        let d4 = b.dot4([x, y, z, w], [d2, d3, s, c]);
        let len = b.length2([d3, d4]);
        b.export_mrt0([sg, mx, d4, len]);

        let ir = b.finish();
        assert_eq!(ir.v_group_counts.len(), 0);
        assert!(matches!(ir.ops.last(), Some(IrOp::ExportMrt0 { .. })));
        assert_eq!((1.0f32 / std::f32::consts::TAU).to_bits(), 0x3E22_F983);
    }
}
