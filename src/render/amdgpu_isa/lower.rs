//! GFX1100 (RDNA 3, Wave32) lowering, automatic waitcnt/hazard/WQM pass, and metadata emission.

use crate::render::amdgpu_isa::{
    encode_mem::{
        buffer_store_b128, buffer_store_b32, exp_mrt0, exp_pos0, exp_prim, image_sample_lz_2d,
        lds_param_load, v_interp_p10_f32, v_interp_p2_f32, MubufFlags,
    },
    encode_scalar::{
        pack_waitcnt_gfx11, s_add_u32, s_and_b32, s_and_not1_b32, s_and_saveexec_b32,
        s_cbranch_execz, s_endpgm, s_load_b128, s_load_b256, s_load_b32, s_load_b64, s_lshl_b32,
        s_lshr_b32, s_mov_b32, s_mul_i32, s_not_b32, s_or_b32, s_sendmsg, s_sub_u32, s_waitcnt,
        s_waitcnt_depctr, s_waitcnt_vscnt, s_wqm_b32, s_xor_b32, CodeBuf, DEPCTR_VA_VDST_0,
        DEPCTR_VM_VSRC_0, MSG_GS_ALLOC_REQ,
    },
    encode_vector::{
        encode_vopc_e64, v_add_f32, v_add_f32_e64, v_add_nc_u32, v_and_b32, v_bfe_u32, v_ceil_f32,
        v_cndmask_b32_e64, v_cos_f32, v_cvt_f32_i32, v_cvt_f32_u32, v_cvt_i32_f32,
        v_cvt_pk_rtz_f16_f32, v_cvt_u32_f32, v_exp_f32, v_floor_f32, v_fma_f32, v_fract_f32,
        v_log_f32, v_lshlrev_b32, v_lshrrev_b32, v_max_f32, v_min_f32, v_mov_b32, v_mul_f32,
        v_mul_lo_u32, v_or_b32, v_rcp_f32, v_rsq_f32, v_sin_f32, v_sqrt_f32, v_sub_f32,
        v_sub_nc_u32, v_trunc_f32, v_xor_b32, SrcMod, VopcOp,
    },
    ir::{CmpOp, IrOp, Pred, SGroup, SVal, ShaderIr, ShaderStage, VGroup, VVal},
    operand::{SSrc, VSrc, SREG_EXEC_LO, SREG_M0},
    regalloc::{allocate_registers, CompileError, RegAllocation},
};

/// Compiled GFX1100 Wave32 shader machine code and hardware register metadata.
#[derive(Clone, Debug)]
pub struct CompiledShader {
    pub stage: ShaderStage,
    pub code: Vec<u32>,
    pub num_sgprs: u16,
    pub num_vgprs: u16,
    /// Exact GFX1100 SPI_SHADER_PGM_RSRC1_{GS,PS} (verified against gc_11_0_0_sh_mask.h & llc).
    pub pgm_rsrc1: u32,
    /// Exact GFX1100 SPI_SHADER_PGM_RSRC2_{GS,PS} (verified against gc_11_0_0_sh_mask.h).
    pub pgm_rsrc2: u32,
    pub uses_discard: bool,
    pub num_params: u8,
}

#[derive(Clone, Copy)]
enum CmpType {
    F32,
    I32,
    U32,
}

struct LowerCfFrame {
    save_sgpr: u8,
    else_or_endif_label: usize,
    endif_label: Option<usize>,
}

struct LowerCtx<'a> {
    alloc: &'a RegAllocation,
    buf: CodeBuf,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, usize)>,
    cf_stack: Vec<LowerCfFrame>,
    early_discard_label: Option<usize>,
    has_pending_vscnt: bool,
}

fn s_reg(alloc: &RegAllocation, v: SVal) -> u8 {
    alloc.s_regs[v.0 as usize]
}

fn v_reg(alloc: &RegAllocation, v: VVal) -> u8 {
    alloc.v_regs[v.0 as usize]
}

fn p_reg(alloc: &RegAllocation, p: Pred) -> u8 {
    alloc.pred_regs[p.0 as usize]
}

fn s_grp(alloc: &RegAllocation, g: SGroup) -> (u8, u8) {
    alloc.s_groups[g.0 as usize]
}

fn v_grp(alloc: &RegAllocation, g: VGroup) -> (u8, u8) {
    alloc.v_groups[g.0 as usize]
}

impl<'a> LowerCtx<'a> {
    fn new(alloc: &'a RegAllocation, uses_discard: bool) -> Self {
        let mut labels = Vec::new();
        let early_discard_label = if uses_discard {
            labels.push(None);
            Some(0)
        } else {
            None
        };
        Self {
            alloc,
            buf: CodeBuf::new(),
            labels,
            fixups: Vec::new(),
            cf_stack: Vec::new(),
            early_discard_label,
            has_pending_vscnt: false,
        }
    }

    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    fn bind_label(&mut self, label: usize) {
        self.labels[label] = Some(self.buf.len());
    }

    fn emit_cbranch_execz(&mut self, label: usize) {
        let branch_word = s_cbranch_execz(&mut self.buf, 0);
        self.fixups.push((branch_word, label));
    }

    fn flush_vscnt_if_pending(&mut self) {
        if self.has_pending_vscnt {
            s_waitcnt_vscnt(&mut self.buf, 0);
            // Clear only at top-level control flow so conditional waits never elide later waits.
            if self.cf_stack.is_empty() {
                self.has_pending_vscnt = false;
            }
        }
    }

    fn emit_sop2(&mut self, encode: fn(&mut CodeBuf, u8, SSrc, SSrc), dst: SVal, a: SVal, b: SVal) {
        let alloc = self.alloc;
        encode(
            &mut self.buf,
            s_reg(alloc, dst),
            SSrc::Sgpr(s_reg(alloc, a)),
            SSrc::Sgpr(s_reg(alloc, b)),
        );
    }

    fn emit_vop1(&mut self, encode: fn(&mut CodeBuf, u8, VSrc), dst: VVal, src: VVal) {
        let alloc = self.alloc;
        encode(&mut self.buf, v_reg(alloc, dst), VSrc::Vgpr(v_reg(alloc, src)));
    }

    fn emit_vop2(&mut self, encode: fn(&mut CodeBuf, u8, VSrc, u8), dst: VVal, a: VVal, b: VVal) {
        let alloc = self.alloc;
        encode(&mut self.buf, v_reg(alloc, dst), VSrc::Vgpr(v_reg(alloc, a)), v_reg(alloc, b));
    }

    fn emit_trans(&mut self, encode: fn(&mut CodeBuf, u8, VSrc), dst: VVal, src: VVal) {
        self.emit_vop1(encode, dst, src);
        s_waitcnt_depctr(&mut self.buf, DEPCTR_VA_VDST_0);
    }

    fn emit_vcmp(&mut self, ty: CmpType, dst: Pred, op: CmpOp, a: VVal, b: VVal) {
        let vopc = match (ty, op) {
            (CmpType::F32, CmpOp::Lt) => VopcOp::LtF32,
            (CmpType::F32, CmpOp::Eq) => VopcOp::EqF32,
            (CmpType::F32, CmpOp::Le) => VopcOp::LeF32,
            (CmpType::F32, CmpOp::Gt) => VopcOp::GtF32,
            (CmpType::F32, CmpOp::Ge) => VopcOp::GeF32,
            (CmpType::F32, CmpOp::Ne) => VopcOp::NeqF32,
            (CmpType::I32, CmpOp::Lt) => VopcOp::LtI32,
            (CmpType::I32, CmpOp::Eq) => VopcOp::EqI32,
            (CmpType::I32, CmpOp::Le) => VopcOp::LeI32,
            (CmpType::I32, CmpOp::Gt) => VopcOp::GtI32,
            (CmpType::I32, CmpOp::Ge) => VopcOp::GeI32,
            (CmpType::I32, CmpOp::Ne) => VopcOp::NeI32,
            (CmpType::U32, CmpOp::Lt) => VopcOp::LtU32,
            (CmpType::U32, CmpOp::Eq) => VopcOp::EqU32,
            (CmpType::U32, CmpOp::Le) => VopcOp::LeU32,
            (CmpType::U32, CmpOp::Gt) => VopcOp::GtU32,
            (CmpType::U32, CmpOp::Ge) => VopcOp::GeU32,
            (CmpType::U32, CmpOp::Ne) => VopcOp::NeU32,
        };
        let alloc = self.alloc;
        encode_vopc_e64(
            &mut self.buf,
            vopc,
            p_reg(alloc, dst),
            VSrc::Vgpr(v_reg(alloc, a)),
            VSrc::Vgpr(v_reg(alloc, b)),
        );
    }

    fn lower_op(&mut self, op: &IrOp, col_format_fp16_packed: bool) -> Result<(), CompileError> {
        let alloc = self.alloc;
        match *op {
            IrOp::SConstU32 { dst, val } => {
                s_mov_b32(&mut self.buf, s_reg(alloc, dst), SSrc::from_i32(val as i32));
            }
            IrOp::VConstF32 { dst, val } => {
                v_mov_b32(&mut self.buf, v_reg(alloc, dst), VSrc::Scalar(SSrc::from_f32(val)));
            }
            IrOp::VConstU32 { dst, val } => {
                v_mov_b32(
                    &mut self.buf,
                    v_reg(alloc, dst),
                    VSrc::Scalar(SSrc::from_i32(val as i32)),
                );
            }
            IrOp::VFromS { dst, src } => {
                v_mov_b32(
                    &mut self.buf,
                    v_reg(alloc, dst),
                    VSrc::Scalar(SSrc::Sgpr(s_reg(alloc, src))),
                );
            }
            IrOp::VAssign { dst, src } => self.emit_vop1(v_mov_b32, dst, src),
            IrOp::PackVGroup { dst, elems } => {
                let (dst_base, count) = v_grp(alloc, dst);
                for (lane, elem) in elems.iter().take(usize::from(count)).enumerate() {
                    if let Some(e) = *elem {
                        v_mov_b32(
                            &mut self.buf,
                            dst_base + lane as u8,
                            VSrc::Vgpr(v_reg(alloc, e)),
                        );
                    }
                }
            }
            IrOp::UnpackVGroup { dst, src, lane } => {
                let (src_base, _) = v_grp(alloc, src);
                v_mov_b32(&mut self.buf, v_reg(alloc, dst), VSrc::Vgpr(src_base + lane));
            }
            IrOp::UnpackSGroup { dst, src, lane } => {
                let (src_base, _) = s_grp(alloc, src);
                s_mov_b32(&mut self.buf, s_reg(alloc, dst), SSrc::Sgpr(src_base + lane));
            }
            IrOp::SLoad32 { dst, base, offset } => {
                let (base_sgpr, _) = s_grp(alloc, base);
                s_load_b32(&mut self.buf, s_reg(alloc, dst), base_sgpr, offset);
                s_waitcnt(&mut self.buf, pack_waitcnt_gfx11(63, 7, 0));
            }
            IrOp::SLoadGroup { dst, base, offset } => {
                let (dst_sgpr, count) = s_grp(alloc, dst);
                let (base_sgpr, _) = s_grp(alloc, base);
                match count {
                    2 => s_load_b64(&mut self.buf, dst_sgpr, base_sgpr, offset),
                    4 => s_load_b128(&mut self.buf, dst_sgpr, base_sgpr, offset),
                    8 => s_load_b256(&mut self.buf, dst_sgpr, base_sgpr, offset),
                    _ => return Err(CompileError::InvalidOperand("invalid SLoadGroup count")),
                }
                s_waitcnt(&mut self.buf, pack_waitcnt_gfx11(63, 7, 0));
            }
            IrOp::SAddU32 { dst, a, b } => self.emit_sop2(s_add_u32, dst, a, b),
            IrOp::SSubU32 { dst, a, b } => self.emit_sop2(s_sub_u32, dst, a, b),
            IrOp::SAndB32 { dst, a, b } => self.emit_sop2(s_and_b32, dst, a, b),
            IrOp::SOrB32 { dst, a, b } => self.emit_sop2(s_or_b32, dst, a, b),
            IrOp::SXorB32 { dst, a, b } => self.emit_sop2(s_xor_b32, dst, a, b),
            IrOp::SLshl { dst, val, shift } => self.emit_sop2(s_lshl_b32, dst, val, shift),
            IrOp::SLshr { dst, val, shift } => self.emit_sop2(s_lshr_b32, dst, val, shift),
            IrOp::SMulI32 { dst, a, b } => self.emit_sop2(s_mul_i32, dst, a, b),
            IrOp::VAddF32 { dst, a, b } => self.emit_vop2(v_add_f32, dst, a, b),
            IrOp::VSubF32 { dst, a, b } => self.emit_vop2(v_sub_f32, dst, a, b),
            IrOp::VMulF32 { dst, a, b } => self.emit_vop2(v_mul_f32, dst, a, b),
            IrOp::VFmaF32 { dst, a, b, c } => v_fma_f32(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Vgpr(v_reg(alloc, a)),
                SrcMod::NONE,
                VSrc::Vgpr(v_reg(alloc, b)),
                SrcMod::NONE,
                VSrc::Vgpr(v_reg(alloc, c)),
                SrcMod::NONE,
                false,
            ),
            IrOp::VMinF32 { dst, a, b } => self.emit_vop2(v_min_f32, dst, a, b),
            IrOp::VMaxF32 { dst, a, b } => self.emit_vop2(v_max_f32, dst, a, b),
            IrOp::VAbsF32 { dst, src } => v_and_b32(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Scalar(SSrc::Literal(0x7FFF_FFFF)),
                v_reg(alloc, src),
            ),
            IrOp::VNegF32 { dst, src } => v_xor_b32(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Scalar(SSrc::Literal(0x8000_0000)),
                v_reg(alloc, src),
            ),
            IrOp::VClamp01F32 { dst, src } => v_add_f32_e64(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Vgpr(v_reg(alloc, src)),
                SrcMod::NONE,
                VSrc::Scalar(SSrc::InlineInt(0)),
                SrcMod::NONE,
                true,
            ),
            IrOp::VRcpF32 { dst, src } => self.emit_trans(v_rcp_f32, dst, src),
            IrOp::VRsqF32 { dst, src } => self.emit_trans(v_rsq_f32, dst, src),
            IrOp::VSqrtF32 { dst, src } => self.emit_trans(v_sqrt_f32, dst, src),
            IrOp::VLog2F32 { dst, src } => self.emit_trans(v_log_f32, dst, src),
            IrOp::VExp2F32 { dst, src } => self.emit_trans(v_exp_f32, dst, src),
            IrOp::VSinTurnsF32 { dst, src } => self.emit_trans(v_sin_f32, dst, src),
            IrOp::VCosTurnsF32 { dst, src } => self.emit_trans(v_cos_f32, dst, src),
            IrOp::VFloorF32 { dst, src } => self.emit_vop1(v_floor_f32, dst, src),
            IrOp::VCeilF32 { dst, src } => self.emit_vop1(v_ceil_f32, dst, src),
            IrOp::VTruncF32 { dst, src } => self.emit_vop1(v_trunc_f32, dst, src),
            IrOp::VFractF32 { dst, src } => self.emit_vop1(v_fract_f32, dst, src),
            IrOp::VAddU32 { dst, a, b } => self.emit_vop2(v_add_nc_u32, dst, a, b),
            IrOp::VSubU32 { dst, a, b } => self.emit_vop2(v_sub_nc_u32, dst, a, b),
            IrOp::VMulLoU32 { dst, a, b } => v_mul_lo_u32(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Vgpr(v_reg(alloc, a)),
                VSrc::Vgpr(v_reg(alloc, b)),
            ),
            IrOp::VAndB32 { dst, a, b } => self.emit_vop2(v_and_b32, dst, a, b),
            IrOp::VOrB32 { dst, a, b } => self.emit_vop2(v_or_b32, dst, a, b),
            IrOp::VXorB32 { dst, a, b } => self.emit_vop2(v_xor_b32, dst, a, b),
            IrOp::VLshlU32 { dst, val, shift } => self.emit_vop2(v_lshlrev_b32, dst, shift, val),
            IrOp::VLshrU32 { dst, val, shift } => self.emit_vop2(v_lshrrev_b32, dst, shift, val),
            IrOp::VBfeU32 { dst, src, offset, width } => v_bfe_u32(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Vgpr(v_reg(alloc, src)),
                VSrc::Vgpr(v_reg(alloc, offset)),
                VSrc::Vgpr(v_reg(alloc, width)),
            ),
            IrOp::VCvtF32U32 { dst, src } => self.emit_vop1(v_cvt_f32_u32, dst, src),
            IrOp::VCvtF32I32 { dst, src } => self.emit_vop1(v_cvt_f32_i32, dst, src),
            IrOp::VCvtU32F32 { dst, src } => self.emit_vop1(v_cvt_u32_f32, dst, src),
            IrOp::VCvtI32F32 { dst, src } => self.emit_vop1(v_cvt_i32_f32, dst, src),
            IrOp::VCvtPkRtzF16F32 { dst, lo, hi } => {
                self.emit_vop2(v_cvt_pk_rtz_f16_f32, dst, lo, hi);
            }
            IrOp::VCmpF32 { dst, op, a, b } => self.emit_vcmp(CmpType::F32, dst, op, a, b),
            IrOp::VCmpI32 { dst, op, a, b } => self.emit_vcmp(CmpType::I32, dst, op, a, b),
            IrOp::VCmpU32 { dst, op, a, b } => self.emit_vcmp(CmpType::U32, dst, op, a, b),
            IrOp::PredNot { dst, src } => {
                s_not_b32(&mut self.buf, p_reg(alloc, dst), SSrc::Sgpr(p_reg(alloc, src)));
            }
            IrOp::PredAnd { dst, a, b } => s_and_b32(
                &mut self.buf,
                p_reg(alloc, dst),
                SSrc::Sgpr(p_reg(alloc, a)),
                SSrc::Sgpr(p_reg(alloc, b)),
            ),
            IrOp::PredOr { dst, a, b } => s_or_b32(
                &mut self.buf,
                p_reg(alloc, dst),
                SSrc::Sgpr(p_reg(alloc, a)),
                SSrc::Sgpr(p_reg(alloc, b)),
            ),
            IrOp::PredFromS { dst, src } => {
                s_mov_b32(&mut self.buf, p_reg(alloc, dst), SSrc::Sgpr(s_reg(alloc, src)));
            }
            IrOp::VSelect { dst, cond, if_true, if_false } => v_cndmask_b32_e64(
                &mut self.buf,
                v_reg(alloc, dst),
                VSrc::Vgpr(v_reg(alloc, if_false)),
                VSrc::Vgpr(v_reg(alloc, if_true)),
                SSrc::Sgpr(p_reg(alloc, cond)),
            ),
            IrOp::If { cond } => {
                let save_sgpr = alloc.exec_save_sgprs[self.cf_stack.len()];
                s_and_saveexec_b32(&mut self.buf, save_sgpr, SSrc::Sgpr(p_reg(alloc, cond)));
                let target_label = self.new_label();
                self.emit_cbranch_execz(target_label);
                self.cf_stack.push(LowerCfFrame {
                    save_sgpr,
                    else_or_endif_label: target_label,
                    endif_label: None,
                });
            }
            IrOp::Else => {
                let endif_label = self.new_label();
                let (else_label, save_sgpr) = {
                    let frame = self
                        .cf_stack
                        .last_mut()
                        .ok_or(CompileError::UnbalancedControlFlow)?;
                    if frame.endif_label.is_some() {
                        return Err(CompileError::UnbalancedControlFlow);
                    }
                    frame.endif_label = Some(endif_label);
                    (frame.else_or_endif_label, frame.save_sgpr)
                };
                self.bind_label(else_label);
                s_xor_b32(&mut self.buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(save_sgpr));
                self.emit_cbranch_execz(endif_label);
            }
            IrOp::EndIf => {
                let frame = self
                    .cf_stack
                    .pop()
                    .ok_or(CompileError::UnbalancedControlFlow)?;
                let endif_label = frame.endif_label.unwrap_or(frame.else_or_endif_label);
                self.bind_label(endif_label);
                s_or_b32(&mut self.buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(frame.save_sgpr));
            }
            IrOp::DiscardIf { cond } => {
                let s_scratch = alloc.scratch_sgprs[0];
                s_and_b32(&mut self.buf, s_scratch, SSrc::Sgpr(p_reg(alloc, cond)), SSrc::ExecLo);
                s_and_not1_b32(&mut self.buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(s_scratch));
                for frame in &self.cf_stack {
                    s_and_not1_b32(
                        &mut self.buf,
                        frame.save_sgpr,
                        SSrc::Sgpr(frame.save_sgpr),
                        SSrc::Sgpr(s_scratch),
                    );
                }
                if self.cf_stack.is_empty() {
                    let epilogue = self
                        .early_discard_label
                        .expect("DiscardIf requires early_discard_label");
                    self.emit_cbranch_execz(epilogue);
                }
            }
            IrOp::ImageSampleLz { dst, coords, img_desc, samp_desc, dmask } => {
                let (vdata, _) = v_grp(alloc, dst);
                let (vaddr, _) = v_grp(alloc, coords);
                let (srsrc, _) = s_grp(alloc, img_desc);
                let (ssamp, _) = s_grp(alloc, samp_desc);
                image_sample_lz_2d(&mut self.buf, vdata, vaddr, srsrc, ssamp, dmask);
                s_waitcnt(&mut self.buf, pack_waitcnt_gfx11(0, 7, 63));
            }
            IrOp::NggAllocReq { num_verts, num_prims } => {
                let packed = (num_verts & 0x7FF) | ((num_prims & 0x7FF) << 12);
                s_mov_b32(&mut self.buf, SREG_M0, SSrc::from_i32(packed as i32));
                s_sendmsg(&mut self.buf, MSG_GS_ALLOC_REQ);
            }
            IrOp::AttrRingStore32 { vsrc, voffset, attr_ring_desc, soffset, imm_offset } => {
                let (srsrc, _) = s_grp(alloc, attr_ring_desc);
                buffer_store_b32(
                    &mut self.buf,
                    v_reg(alloc, vsrc),
                    v_reg(alloc, voffset),
                    srsrc,
                    SSrc::Sgpr(s_reg(alloc, soffset)),
                    imm_offset,
                    MubufFlags { glc: true, dlc: false, slc: true, offen: true },
                );
                s_waitcnt_depctr(&mut self.buf, DEPCTR_VM_VSRC_0);
                self.has_pending_vscnt = true;
            }
            IrOp::AttrRingStore128 { vsrc, voffset, attr_ring_desc, soffset, imm_offset } => {
                let (vdata, _) = v_grp(alloc, vsrc);
                let (srsrc, _) = s_grp(alloc, attr_ring_desc);
                buffer_store_b128(
                    &mut self.buf,
                    vdata,
                    v_reg(alloc, voffset),
                    srsrc,
                    SSrc::Sgpr(s_reg(alloc, soffset)),
                    imm_offset,
                    MubufFlags { glc: true, dlc: false, slc: true, offen: true },
                );
                s_waitcnt_depctr(&mut self.buf, DEPCTR_VM_VSRC_0);
                self.has_pending_vscnt = true;
            }
            IrOp::ExportPrim { prim_word, done } => {
                self.flush_vscnt_if_pending();
                exp_prim(&mut self.buf, v_reg(alloc, prim_word), done);
            }
            IrOp::ExportPos0 { xyzw, done } => {
                self.flush_vscnt_if_pending();
                exp_pos0(
                    &mut self.buf,
                    [
                        v_reg(alloc, xyzw[0]),
                        v_reg(alloc, xyzw[1]),
                        v_reg(alloc, xyzw[2]),
                        v_reg(alloc, xyzw[3]),
                    ],
                    done,
                );
            }
            IrOp::InterpParam { attr, chan, dst } => {
                let s_wqm = alloc.scratch_sgprs[1];
                let vtmp = alloc.scratch_vgprs[0];
                let vdst = v_reg(alloc, dst);
                s_mov_b32(&mut self.buf, s_wqm, SSrc::ExecLo);
                s_wqm_b32(&mut self.buf, SREG_EXEC_LO, SSrc::ExecLo);
                lds_param_load(&mut self.buf, vtmp, attr, chan, 0);
                s_mov_b32(&mut self.buf, SREG_EXEC_LO, SSrc::Sgpr(s_wqm));
                v_interp_p10_f32(&mut self.buf, vdst, vtmp, 0, vtmp, 0);
                v_interp_p2_f32(&mut self.buf, vdst, vtmp, 1, vdst, 7);
            }
            IrOp::ExportMrt0 { rgba } => {
                if let Some(epilogue) = self.early_discard_label {
                    self.emit_cbranch_execz(epilogue);
                }
                if col_format_fp16_packed {
                    let v_rg = alloc.scratch_vgprs[0];
                    let v_ba = alloc.scratch_vgprs[1];
                    v_cvt_pk_rtz_f16_f32(
                        &mut self.buf,
                        v_rg,
                        VSrc::Vgpr(v_reg(alloc, rgba[0])),
                        v_reg(alloc, rgba[1]),
                    );
                    v_cvt_pk_rtz_f16_f32(
                        &mut self.buf,
                        v_ba,
                        VSrc::Vgpr(v_reg(alloc, rgba[2])),
                        v_reg(alloc, rgba[3]),
                    );
                    exp_mrt0(&mut self.buf, 0x03, [v_rg, v_ba, 0, 0], true);
                } else {
                    exp_mrt0(
                        &mut self.buf,
                        0x0F,
                        [
                            v_reg(alloc, rgba[0]),
                            v_reg(alloc, rgba[1]),
                            v_reg(alloc, rgba[2]),
                            v_reg(alloc, rgba[3]),
                        ],
                        true,
                    );
                }
                s_endpgm(&mut self.buf);
            }
        }
        Ok(())
    }

    fn patch_branches(&mut self) -> Result<(), CompileError> {
        for &(branch_word, label_id) in &self.fixups {
            let target_word = self.labels[label_id].ok_or(CompileError::UnbalancedControlFlow)?;
            let rel = target_word as isize - (branch_word as isize + 1);
            let rel_i16 = i16::try_from(rel)
                .map_err(|_| CompileError::InvalidOperand("branch offset out of i16 range"))?;
            self.buf.patch_branch_offset(branch_word, rel_i16);
        }
        Ok(())
    }
}

fn compute_pgm_rsrc(stage: ShaderStage, num_vgprs: u16) -> (u32, u32, u8, bool, u8, bool) {
    let (user_sgpr_count, num_params, is_gs, col_format_fp16_packed) = match stage {
        ShaderStage::NggGs { user_sgpr_count, pinned_vgpr_count: _, num_params } => {
            (user_sgpr_count, num_params, true, false)
        }
        ShaderStage::Ps { user_sgpr_count, num_params, col_format_fp16_packed } => {
            (user_sgpr_count, num_params, false, col_format_fp16_packed)
        }
    };
    let vgpr_blocks = (u32::from(num_vgprs.max(1)).div_ceil(8) - 1) & 0x3F;
    let pgm_rsrc1 =
        vgpr_blocks | (0xF0 << 12) | (1 << 21) | (1 << 25) | if is_gs { 1 << 27 } else { 0 };
    let pgm_rsrc2 = ((u32::from(user_sgpr_count) & 0x1F) << 1)
        | (((u32::from(user_sgpr_count) >> 5) & 1) << 27);
    (pgm_rsrc1, pgm_rsrc2, num_params, is_gs, user_sgpr_count, col_format_fp16_packed)
}

/// Compiles and lowers a [`ShaderIr`] program into GFX1100 machine code and hardware metadata.
pub fn compile_shader(prog: &ShaderIr) -> Result<CompiledShader, CompileError> {
    let alloc = allocate_registers(prog)?;
    let uses_discard = prog
        .ops
        .iter()
        .any(|op| matches!(op, IrOp::DiscardIf { .. }));
    let (pgm_rsrc1, pgm_rsrc2, num_params, is_gs, user_sgpr_count, col_format_fp16_packed) =
        compute_pgm_rsrc(prog.stage, alloc.num_vgprs);

    let mut ctx = LowerCtx::new(&alloc, uses_discard);

    if is_gs {
        // GFX1100 NGG ES-GS waves enter with exec_lo = 1; enable all lanes before If masking.
        s_mov_b32(&mut ctx.buf, SREG_EXEC_LO, SSrc::InlineInt(-1));
    } else if num_params > 0 {
        s_mov_b32(&mut ctx.buf, SREG_M0, SSrc::Sgpr(user_sgpr_count));
    }

    for op in &prog.ops {
        ctx.lower_op(op, col_format_fp16_packed)?;
    }

    if is_gs {
        ctx.flush_vscnt_if_pending();
        s_endpgm(&mut ctx.buf);
    } else if let Some(epilogue) = ctx.early_discard_label {
        ctx.bind_label(epilogue);
        exp_mrt0(&mut ctx.buf, 0x00, [0, 0, 0, 0], true);
        s_endpgm(&mut ctx.buf);
    }

    ctx.patch_branches()?;

    Ok(CompiledShader {
        stage: prog.stage,
        code: ctx.buf.into_words(),
        num_sgprs: alloc.num_sgprs,
        num_vgprs: alloc.num_vgprs,
        pgm_rsrc1,
        pgm_rsrc2,
        uses_discard,
        num_params,
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::amdgpu_isa::{disassemble_gfx1100, ir::IrBuilder},
    };

    #[test]
    fn compile_sample_ngg_quad_gs_passes_llvm_mc() {
        let mut b = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 8,
            pinned_vgpr_count: 1,
            num_params: 2,
        });
        let ubo_ptr = b.pinned_sgroup(8, 2);
        let soffset = b.pinned_sgpr(10);
        let attr_ring_desc = b.pinned_sgroup(12, 4);
        let tid = b.pinned_vgpr(0);

        let scale = b.sload32(ubo_ptr, 0);
        let _vec4 = b.sload_group(ubo_ptr, 16, 4);
        let scale_v = b.vfrom_s(scale);

        b.ngg_alloc_req(4, 2);

        let tid_f = b.vcvt_f32_u32(tid);
        let x = b.vmul_f32(tid_f, scale_v);
        let y = b.vclamp01_f32(x);
        let z = b.vconst_f32(0.0);
        let w = b.vconst_f32(1.0);
        let attr_vec = b.vgroup_from(&[x, y, z, w]);

        let zero_u = b.vconst_u32(0);
        let stride = b.vconst_u32(16);
        let voff = b.vmul_lo_u32(tid, stride);
        b.attr_ring_store32(x, voff, attr_ring_desc, soffset, 0);
        b.attr_ring_store128(attr_vec, zero_u, attr_ring_desc, soffset, 16);

        let prim_word = b.vconst_u32(0x0002_0100);
        b.export_prim(prim_word, false);
        b.export_pos0([x, y, z, w], true);

        let compiled = compile_shader(&b.finish()).expect("NGG GS compile_shader should succeed");
        assert!(!compiled.uses_discard);
        assert_eq!(compiled.num_params, 2);

        // Verify pgm_rsrc1 and pgm_rsrc2 bits.
        let expected_vgpr_blocks = (u32::from(compiled.num_vgprs.max(1)).div_ceil(8) - 1) & 0x3F;
        assert_eq!(compiled.pgm_rsrc1 & 0x3F, expected_vgpr_blocks);
        assert_eq!((compiled.pgm_rsrc1 >> 12) & 0xFF, 0xF0);
        assert_ne!(compiled.pgm_rsrc1 & (1 << 21), 0); // DX10_CLAMP
        assert_ne!(compiled.pgm_rsrc1 & (1 << 25), 0); // MEM_ORDERED
        assert_ne!(compiled.pgm_rsrc1 & (1 << 27), 0); // WGP_MODE (NggGs)
        assert_eq!(compiled.pgm_rsrc2, 8 << 1); // USER_SGPR << 1

        let Some(disasm) = disassemble_gfx1100(&compiled.code) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };

        assert!(disasm.contains("s_waitcnt lgkmcnt(0)"), "missing lgkmcnt(0):\n{disasm}");
        assert!(
            disasm.contains("s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)"),
            "missing GS_ALLOC_REQ:\n{disasm}"
        );
        assert!(disasm.contains("buffer_store_b32"), "missing buffer_store_b32:\n{disasm}");
        assert!(disasm.contains("buffer_store_b128"), "missing buffer_store_b128:\n{disasm}");
        assert!(
            disasm.contains("s_waitcnt_depctr depctr_vm_vsrc(0)"),
            "missing depctr_vm_vsrc(0):\n{disasm}"
        );
        assert!(disasm.contains("s_waitcnt_vscnt null, 0x0"), "missing s_waitcnt_vscnt:\n{disasm}");
        assert!(disasm.contains("exp prim"), "missing exp prim:\n{disasm}");
        assert!(disasm.contains("exp pos0"), "missing exp pos0:\n{disasm}");
        assert!(disasm.trim_end().ends_with("s_endpgm"), "missing trailing s_endpgm:\n{disasm}");
    }

    fn build_sample_textured_ps(col_format_fp16_packed: bool) -> ShaderIr {
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 16,
            num_params: 2,
            col_format_fp16_packed,
        });
        let ubo_ptr = b.pinned_sgroup(0, 2);
        let img_desc = b.pinned_sgroup(4, 8);
        let samp_desc = b.pinned_sgroup(12, 4);

        let u_alpha = b.sload32(ubo_ptr, 0);
        let alpha = b.vfrom_s(u_alpha);

        let u = b.interp_param(0, 0);
        let v = b.interp_param(0, 1);
        let gain = b.interp_param(1, 0);

        let coords = b.vgroup_from(&[u, v]);
        let texel = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        let r0 = b.vgroup_lane(texel, 0);
        let g0 = b.vgroup_lane(texel, 1);
        let b0 = b.vgroup_lane(texel, 2);
        let a0 = b.vgroup_lane(texel, 3);

        let p = b.pow_safe(r0, gain);
        let s = b.sin_rad(g0);
        let d = b.div_f32(p, a0);

        let out_r = b.new_mut_vval(d);
        let out_g = b.new_mut_vval(s);

        let zero = b.vconst_f32(0.0);
        let half = b.vconst_f32(0.5);
        let is_low = b.vcmp_f32(CmpOp::Lt, a0, half);
        let is_zero = b.vcmp_f32(CmpOp::Le, a0, zero);

        b.if_(is_low);
        b.discard_if(is_zero);
        let boosted = b.vadd_f32(d, half);
        b.vassign(out_r, boosted);
        b.else_();
        let nested_cond = b.vcmp_f32(CmpOp::Gt, b0, half);
        b.if_(nested_cond);
        let scaled = b.vmul_f32(s, alpha);
        b.vassign(out_g, scaled);
        b.end_if();
        b.end_if();

        let clamped_a = b.vclamp01_f32(a0);
        b.export_mrt0([out_r, out_g, b0, clamped_a]);
        b.finish()
    }

    #[test]
    fn compile_sample_textured_ps_with_discard_and_if_else_passes_llvm_mc() {
        for packed in [false, true] {
            let ir = build_sample_textured_ps(packed);
            let compiled = compile_shader(&ir).expect("PS compile_shader should succeed");
            assert!(compiled.uses_discard);
            assert_eq!(compiled.num_params, 2);
            assert_eq!(compiled.pgm_rsrc1 & (1 << 27), 0); // WGP_MODE = 0 for Ps
            assert_ne!(compiled.pgm_rsrc1 & (1 << 25), 0); // MEM_ORDERED
            assert_eq!(compiled.pgm_rsrc2, 16 << 1);

            let Some(disasm) = disassemble_gfx1100(&compiled.code) else {
                eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
                return;
            };
            let lines: Vec<&str> = disasm
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();

            assert!(lines.iter().any(|l| *l == "s_mov_b32 m0, s16"), "missing PS m0:\n{disasm}");
            assert!(
                lines.iter().any(|l| *l == "s_wqm_b32 exec_lo, exec_lo"),
                "missing WQM:\n{disasm}"
            );
            assert!(
                lines.iter().any(|l| l.starts_with("lds_param_load")),
                "missing lds_param_load:\n{disasm}"
            );
            assert!(
                lines.iter().any(|l| l.starts_with("v_interp_p10_f32")),
                "missing v_interp_p10_f32:\n{disasm}"
            );
            assert!(
                lines.iter().any(|l| l.starts_with("v_interp_p2_f32")),
                "missing v_interp_p2_f32:\n{disasm}"
            );
            assert!(
                lines.iter().any(|l| l.starts_with("image_sample_lz")),
                "missing image_sample_lz:\n{disasm}"
            );
            assert!(
                lines.iter().any(|l| *l == "s_waitcnt vmcnt(0)"),
                "missing vmcnt(0):\n{disasm}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| *l == "s_waitcnt_depctr depctr_va_vdst(0)"),
                "missing depctr_va_vdst(0):\n{disasm}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| *l == "exp mrt0 off, off, off, off done"),
                "missing early discard epilogue:\n{disasm}"
            );
            if packed {
                assert!(
                    lines.iter().any(|l| l.starts_with("v_cvt_pk_rtz_f16_f32")),
                    "missing fp16 pack:\n{disasm}"
                );
                assert!(
                    lines
                        .iter()
                        .any(|l| l.starts_with("exp mrt0 v") && l.ends_with(", off, off done")),
                    "missing packed exp mrt0:\n{disasm}"
                );
            } else {
                assert!(
                    lines
                        .iter()
                        .any(|l| l.starts_with("exp mrt0 v") && !l.contains("off")),
                    "missing f32 exp mrt0:\n{disasm}"
                );
            }
            assert_eq!(lines.last().copied(), Some("s_endpgm"));
        }
    }

    #[test]
    fn discard_inside_if_else_clears_enclosing_exec_save() {
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let a = b.vconst_f32(1.0);
        let zero = b.vconst_f32(0.0);
        let outer_cond = b.vcmp_f32(CmpOp::Gt, a, zero);
        let inner_cond = b.vcmp_f32(CmpOp::Eq, a, zero);
        let kill_cond = b.vcmp_f32(CmpOp::Lt, a, zero);

        b.if_(outer_cond);
        b.if_(inner_cond);
        b.discard_if(kill_cond);
        b.else_();
        let _x = b.vadd_f32(a, a);
        b.end_if();
        b.end_if();
        b.export_mrt0([a, a, a, a]);

        let compiled = compile_shader(&b.finish()).expect("compile_shader should succeed");
        let Some(disasm) = disassemble_gfx1100(&compiled.code) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };
        let lines: Vec<&str> = disasm
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();

        // Find the two s_and_saveexec_b32 instructions -> save_0, save_1.
        let save_lines: Vec<(usize, &str)> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("s_and_saveexec_b32"))
            .map(|(i, l)| (i, *l))
            .collect();
        assert_eq!(save_lines.len(), 2, "expected 2 nested If frames:\n{disasm}");

        let save0 = save_lines[0]
            .1
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(',');
        let save1 = save_lines[1]
            .1
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(',');

        // DiscardIf must mask with exec_lo, clear exec_lo, and clear BOTH save0 and save1.
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("s_and_b32 ") && l.ends_with(", exec_lo")),
            "missing s_and_b32 with exec_lo:\n{disasm}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("s_and_not1_b32 exec_lo, exec_lo,")),
            "missing exec_lo clear:\n{disasm}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("s_and_not1_b32 {save0}, {save0},"))),
            "DiscardIf failed to clear outer {save0}:\n{disasm}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("s_and_not1_b32 {save1}, {save1},"))),
            "DiscardIf failed to clear inner {save1}:\n{disasm}"
        );

        let code = &compiled.code;
        let is_cbranch_execz = |w: u32| (w & 0xFFFF_0000) == 0xBFA5_0000;
        let branch_target = |idx: usize| -> usize {
            let simm16 = (code[idx] & 0xFFFF) as i16 as isize;
            (idx as isize + 1 + simm16) as usize
        };

        let cbranch_indices: Vec<usize> = (0..code.len())
            .filter(|&i| is_cbranch_execz(code[i]))
            .collect();
        // Order: outer_if, inner_if, inner_else, final_export_discard_guard.
        assert_eq!(cbranch_indices.len(), 4, "expected 4 s_cbranch_execz words");
        let outer_if_br = cbranch_indices[0];
        let inner_if_br = cbranch_indices[1];
        let inner_else_br = cbranch_indices[2];

        // SOP2 S_XOR_B32 (0x1A) writing EXEC_LO (126): 0x8000_0000 | (0x1A << 23) | (126 << 16)
        let inner_else_target = branch_target(inner_if_br);
        assert_eq!(
            code[inner_else_target] & 0xFFFF_0000,
            0x8000_0000 | (0x1A << 23) | (126 << 16),
            "inner If branch must target s_xor_b32 exec_lo, exec_lo, save1"
        );

        // SOP2 S_OR_B32 (0x18) writing EXEC_LO (126): 0x8000_0000 | (0x18 << 23) | (126 << 16)
        let inner_endif_target = branch_target(inner_else_br);
        assert_eq!(
            code[inner_endif_target] & 0xFFFF_0000,
            0x8000_0000 | (0x18 << 23) | (126 << 16),
            "inner Else branch must target s_or_b32 exec_lo, exec_lo, save1"
        );

        let outer_endif_target = branch_target(outer_if_br);
        assert_eq!(
            code[outer_endif_target] & 0xFFFF_0000,
            0x8000_0000 | (0x18 << 23) | (126 << 16),
            "outer If branch (no Else) must target s_or_b32 exec_lo, exec_lo, save0"
        );
    }

    #[test]
    fn vscnt_wait_inside_if_does_not_suppress_post_endif_wait() {
        let mut b = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 4,
            pinned_vgpr_count: 1,
            num_params: 0,
        });
        let attr_ring_desc = b.pinned_sgroup(8, 4);
        let soffset = b.pinned_sgpr(8);
        let tid = b.pinned_vgpr(0);
        let zero = b.vconst_u32(0);
        let cond = b.vcmp_u32(CmpOp::Eq, tid, zero);

        b.if_(cond);
        b.attr_ring_store32(tid, zero, attr_ring_desc, soffset, 0);
        b.export_prim(zero, false);
        b.end_if();
        b.export_pos0([tid, tid, tid, tid], true);

        let compiled = compile_shader(&b.finish()).expect("compile_shader should succeed");
        let vscnt_count = compiled.code.iter().filter(|&&w| w == 0xBC7C_0000).count();
        assert_eq!(
            vscnt_count, 2,
            "expected s_waitcnt_vscnt before both conditional ExportPrim and post-EndIf ExportPos0"
        );
    }

    #[test]
    fn shift_and_select_operand_order_matches_gfx1100() {
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 2,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let s_val = b.sconst_u32(0x1234);
        let s_shift = b.sconst_u32(4);
        let s_l = b.slshl(s_val, s_shift);
        let s_r = b.slshr(s_l, s_shift);

        let v_val = b.vfrom_s(s_r);
        let v_shift = b.vconst_u32(3);
        let v_l = b.vlshl_u32(v_val, v_shift);
        let v_r = b.vlshr_u32(v_l, v_shift);
        let v_true = b.vconst_f32(1.0);
        let v_false = b.vconst_f32(2.0);
        let cond = b.vcmp_u32(CmpOp::Ne, v_r, v_shift);
        let sel = b.vselect(cond, v_true, v_false);
        b.export_mrt0([sel, v_r, v_true, v_false]);

        let ir = b.finish();
        let alloc = allocate_registers(&ir).unwrap();
        let compiled = compile_shader(&ir).expect("compile_shader should succeed");
        let Some(disasm) = disassemble_gfx1100(&compiled.code) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };
        assert!(
            disasm.contains(&format!(
                "s_lshl_b32 s{}, s{}, s{}",
                s_reg(&alloc, s_l),
                s_reg(&alloc, s_val),
                s_reg(&alloc, s_shift)
            )),
            "wrong s_lshl_b32 order:\n{disasm}"
        );
        assert!(
            disasm.contains(&format!(
                "s_lshr_b32 s{}, s{}, s{}",
                s_reg(&alloc, s_r),
                s_reg(&alloc, s_l),
                s_reg(&alloc, s_shift)
            )),
            "wrong s_lshr_b32 order:\n{disasm}"
        );
        assert!(
            disasm.contains(&format!(
                "v_lshlrev_b32_e32 v{}, v{}, v{}",
                v_reg(&alloc, v_l),
                v_reg(&alloc, v_shift),
                v_reg(&alloc, v_val)
            )),
            "wrong v_lshlrev_b32 order:\n{disasm}"
        );
        assert!(
            disasm.contains(&format!(
                "v_lshrrev_b32_e32 v{}, v{}, v{}",
                v_reg(&alloc, v_r),
                v_reg(&alloc, v_shift),
                v_reg(&alloc, v_l)
            )),
            "wrong v_lshrrev_b32 order:\n{disasm}"
        );
        assert!(
            disasm.contains(&format!(
                "v_cndmask_b32_e64 v{}, v{}, v{}, s{}",
                v_reg(&alloc, sel),
                v_reg(&alloc, v_false),
                v_reg(&alloc, v_true),
                p_reg(&alloc, cond)
            )),
            "wrong v_cndmask_b32_e64 order:\n{disasm}"
        );
    }

    #[test]
    fn branch_offset_out_of_i16_range_returns_error() {
        let mut b = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 2,
            pinned_vgpr_count: 1,
            num_params: 0,
        });
        let tid = b.pinned_vgpr(0);
        let zero = b.vconst_u32(0);
        let cond = b.vcmp_u32(CmpOp::Eq, tid, zero);
        let acc = b.new_mut_vval(tid);
        b.if_(cond);
        for _ in 0..33_000 {
            b.vassign(acc, tid);
        }
        b.end_if();
        b.export_pos0([acc, acc, acc, acc], true);

        let err = compile_shader(&b.finish()).unwrap_err();
        assert_eq!(err, CompileError::InvalidOperand("branch offset out of i16 range"));
    }

    #[test]
    fn pred_from_s_compiles_and_disassembles_on_gfx1100() {
        let mut b = IrBuilder::new(ShaderStage::NggGs {
            user_sgpr_count: 2,
            pinned_vgpr_count: 1,
            num_params: 0,
        });
        let merged_wave_info = b.pinned_sgpr(3);
        let prim_id = b.pinned_vgpr(0);
        let mask = b.sconst_u32(0x0000_000F);
        let masked = b.sand_b32(merged_wave_info, mask);
        let pred = b.pred_from_s(masked);
        let out = b.new_mut_vval(prim_id);
        let zero = b.vconst_u32(0);
        b.if_(pred);
        b.vassign(out, zero);
        b.end_if();
        b.export_pos0([out, out, out, out], true);

        let ir = b.finish();
        let alloc = allocate_registers(&ir).expect("PredFromS regalloc");
        let compiled = compile_shader(&ir).expect("PredFromS compile_shader");

        let p_hw = p_reg(&alloc, pred);
        let s_hw = s_reg(&alloc, masked);
        // SOP1 S_MOV_B32 (0): 0xBE80_0000 | (sdst << 16) | ssrc0
        let expected_mov = 0xBE80_0000 | (u32::from(p_hw) << 16) | u32::from(s_hw);
        // SOP1 S_AND_SAVEEXEC_B32 (0x20): 0xBE80_2000 | (save << 16) | p_hw
        let expected_saveexec =
            0xBE80_2000 | (u32::from(alloc.exec_save_sgprs[0]) << 16) | u32::from(p_hw);
        assert!(compiled.code.contains(&expected_mov));
        assert!(compiled.code.contains(&expected_saveexec));
        assert!(compiled
            .code
            .iter()
            .any(|&w| (w & 0xFFFF_0000) == 0xBFA5_0000));

        let Some(disasm) = disassemble_gfx1100(&compiled.code) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };
        assert!(
            disasm.contains(&format!("s_mov_b32 s{p_hw}, s{s_hw}")),
            "missing s_mov_b32:\n{disasm}"
        );
        assert!(
            disasm.contains(&format!("s_and_saveexec_b32 s{}, s{p_hw}", alloc.exec_save_sgprs[0])),
            "missing s_and_saveexec_b32:\n{disasm}"
        );
        assert!(disasm.contains("s_cbranch_execz"), "missing s_cbranch_execz:\n{disasm}");
    }
}
