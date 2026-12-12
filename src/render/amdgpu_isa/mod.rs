//! Pure-Rust GFX1100 (RDNA 3, Wave32) shader IR, register allocator, and binary ISA encoder.

#![allow(dead_code)]

pub mod encode_scalar;
pub mod operand;

#[cfg(test)]
pub(crate) fn disassemble_gfx1100(words: &[u32]) -> Option<String> {
    use std::{
        fmt::Write,
        io::{ErrorKind, Write as IoWrite},
        process::{Command, Stdio},
    };

    let mut input = String::new();
    for word in words {
        let [b0, b1, b2, b3] = word.to_le_bytes();
        let _ = writeln!(input, "0x{b0:02x} 0x{b1:02x} 0x{b2:02x} 0x{b3:02x}");
    }

    let mut child = match Command::new("llvm-mc")
        .args(["--disassemble", "-triple=amdgcn-amd-amdpal", "-mcpu=gfx1100"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => panic!("failed to spawn llvm-mc: {err}"),
    };

    {
        let mut stdin = child.stdin.take().expect("llvm-mc stdin piped");
        stdin
            .write_all(input.as_bytes())
            .expect("write llvm-mc stdin");
    }

    let output = child.wait_with_output().expect("wait for llvm-mc");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "llvm-mc failed with status {}\nstderr:\n{stderr}\nstdout:\n{stdout}\ninput:\n{input}",
        output.status
    );
    assert!(
        !stderr.contains("invalid") && !stderr.contains("warning:") && !stderr.contains("error:"),
        "llvm-mc reported warnings/errors:\n{stderr}\nstdout:\n{stdout}\ninput:\n{input}"
    );
    Some(stdout)
}

#[cfg(test)]
mod tests {
    use super::{
        disassemble_gfx1100,
        encode_scalar::{
            encode_sop1, encode_sop2, encode_sopc, pack_waitcnt_gfx11, s_add_u32, s_and_b32,
            s_and_not1_b32, s_and_saveexec_b32, s_branch, s_cbranch_execnz, s_cbranch_execz,
            s_cbranch_scc0, s_cbranch_scc1, s_cbranch_vccnz, s_cbranch_vccz, s_endpgm, s_load_b128,
            s_load_b256, s_load_b32, s_load_b64, s_lshl_b32, s_lshr_b32, s_mov_b32, s_mul_i32,
            s_nop, s_not_b32, s_or_b32, s_sendmsg, s_sub_u32, s_waitcnt, s_waitcnt_depctr,
            s_waitcnt_vscnt, s_wqm_b32, s_xor_b32, CodeBuf, Sop1Op, Sop2Op, SopcOp,
            DEPCTR_VA_VDST_0, DEPCTR_VM_VSRC_0, MSG_GS_ALLOC_REQ,
        },
        operand::{InlineF32, SSrc, SREG_EXEC_LO, SREG_M0, SREG_VCC_LO},
    };

    fn non_empty_lines(disasm: &str) -> Vec<&str> {
        disasm
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    }

    #[test]
    fn waitcnt_packing_matches_gfx1100() {
        assert_eq!(pack_waitcnt_gfx11(0, 0, 0), 0x0000);
        assert_eq!(pack_waitcnt_gfx11(1, 0, 0), 0x0400);
        assert_eq!(pack_waitcnt_gfx11(0, 1, 0), 0x0001);
        assert_eq!(pack_waitcnt_gfx11(0, 0, 1), 0x0010);
        assert_eq!(pack_waitcnt_gfx11(63, 7, 63), 0xFFF7);

        let mut buf = CodeBuf::new();
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(0, 0, 0));
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(1, 7, 63));
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(63, 0, 7));
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(63, 7, 1));
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(63, 7, 63));

        let Some(disasm) = disassemble_gfx1100(buf.words()) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };
        assert_eq!(
            non_empty_lines(&disasm),
            vec![
                "s_waitcnt vmcnt(0) expcnt(0) lgkmcnt(0)",
                "s_waitcnt vmcnt(1)",
                "s_waitcnt expcnt(0) lgkmcnt(7)",
                "s_waitcnt lgkmcnt(1)",
                "s_waitcnt vmcnt(63) expcnt(7) lgkmcnt(63)",
            ]
        );
    }

    #[test]
    fn encode_scalar_matches_llvm_mc_gfx1100() {
        let mut buf = CodeBuf::new();

        // SOPP (including branch patching with negative offset)
        s_nop(&mut buf, 0);
        s_waitcnt_depctr(&mut buf, DEPCTR_VA_VDST_0);
        s_waitcnt_depctr(&mut buf, DEPCTR_VM_VSRC_0);
        s_waitcnt(&mut buf, pack_waitcnt_gfx11(0, 7, 0));
        let branch_idx = s_branch(&mut buf, 0);
        buf.patch_branch_offset(branch_idx, -2);
        s_cbranch_scc0(&mut buf, 1);
        s_cbranch_scc1(&mut buf, 2);
        s_cbranch_vccz(&mut buf, 3);
        s_cbranch_vccnz(&mut buf, -1);
        s_cbranch_execz(&mut buf, 4);
        s_cbranch_execnz(&mut buf, -3);
        s_sendmsg(&mut buf, MSG_GS_ALLOC_REQ);
        s_endpgm(&mut buf);

        // SOPK
        s_waitcnt_vscnt(&mut buf, 0);
        s_waitcnt_vscnt(&mut buf, 3);

        // SOP1 + inline ints, inline floats, literals, special regs
        s_mov_b32(&mut buf, 0, SSrc::InlineInt(0));
        s_mov_b32(&mut buf, 1, SSrc::InlineInt(64));
        s_mov_b32(&mut buf, 2, SSrc::InlineInt(-1));
        s_mov_b32(&mut buf, 3, SSrc::InlineInt(-16));
        s_mov_b32(&mut buf, 4, SSrc::from_f32(0.0));
        s_mov_b32(&mut buf, 5, SSrc::from_f32(0.5));
        s_mov_b32(&mut buf, 6, SSrc::from_f32(-0.5));
        s_mov_b32(&mut buf, 7, SSrc::from_f32(1.0));
        s_mov_b32(&mut buf, 8, SSrc::from_f32(-1.0));
        s_mov_b32(&mut buf, 9, SSrc::from_f32(2.0));
        s_mov_b32(&mut buf, 10, SSrc::from_f32(-2.0));
        s_mov_b32(&mut buf, 11, SSrc::from_f32(4.0));
        s_mov_b32(&mut buf, 12, SSrc::from_f32(-4.0));
        s_mov_b32(&mut buf, 13, SSrc::InlineFloat(InlineF32::InvTwoPi));
        s_mov_b32(&mut buf, 14, SSrc::from_i32(0x1234_5678));
        s_mov_b32(&mut buf, SREG_M0, SSrc::VccLo);
        s_mov_b32(&mut buf, SREG_VCC_LO, SSrc::ExecLo);
        s_mov_b32(&mut buf, SREG_EXEC_LO, SSrc::M0);
        s_wqm_b32(&mut buf, SREG_EXEC_LO, SSrc::ExecLo);
        s_not_b32(&mut buf, 15, SSrc::Sgpr(1));
        s_and_saveexec_b32(&mut buf, 16, SSrc::Sgpr(2));
        encode_sop1(&mut buf, Sop1Op::MovB32, 17, SSrc::from_f32(-0.0));

        // SOP2
        s_add_u32(&mut buf, 20, SSrc::Sgpr(1), SSrc::Sgpr(2));
        s_sub_u32(&mut buf, 21, SSrc::Sgpr(3), SSrc::InlineInt(8));
        s_lshl_b32(&mut buf, 22, SSrc::Sgpr(4), SSrc::InlineInt(4));
        s_lshr_b32(&mut buf, 23, SSrc::Sgpr(5), SSrc::InlineInt(2));
        s_and_b32(&mut buf, 24, SSrc::Sgpr(6), SSrc::ExecLo);
        s_or_b32(&mut buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(7));
        s_xor_b32(&mut buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(8));
        s_and_not1_b32(&mut buf, SREG_EXEC_LO, SSrc::ExecLo, SSrc::Sgpr(9));
        s_mul_i32(&mut buf, 25, SSrc::Sgpr(10), SSrc::Literal(0xDEAD_BEEF));
        encode_sop2(
            &mut buf,
            Sop2Op::XorB32,
            26,
            SSrc::Literal(0xCAFE_BABE),
            SSrc::Literal(0xCAFE_BABE),
        );

        // SOPC
        let sopc_ops = [
            SopcOp::CmpEqI32,
            SopcOp::CmpLgI32,
            SopcOp::CmpGtI32,
            SopcOp::CmpGeI32,
            SopcOp::CmpLtI32,
            SopcOp::CmpLeI32,
            SopcOp::CmpEqU32,
            SopcOp::CmpLgU32,
            SopcOp::CmpGtU32,
            SopcOp::CmpGeU32,
            SopcOp::CmpLtU32,
            SopcOp::CmpLeU32,
        ];
        for op in sopc_ops {
            encode_sopc(&mut buf, op, SSrc::Sgpr(1), SSrc::Sgpr(2));
        }
        encode_sopc(&mut buf, SopcOp::CmpEqU32, SSrc::Sgpr(3), SSrc::Literal(0x1122_3344));

        // SMEM
        s_load_b32(&mut buf, 30, 0, 0);
        s_load_b64(&mut buf, 32, 2, 0x100);
        s_load_b128(&mut buf, 36, 4, -0x10_0000);
        s_load_b256(&mut buf, 40, 6, 0x0F_FFFF);

        let Some(disasm) = disassemble_gfx1100(buf.words()) else {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
            return;
        };

        assert_eq!(
            non_empty_lines(&disasm),
            vec![
                "s_nop 0",
                "s_waitcnt_depctr depctr_va_vdst(0)",
                "s_waitcnt_depctr depctr_vm_vsrc(0)",
                "s_waitcnt vmcnt(0) lgkmcnt(0)",
                "s_branch 65534",
                "s_cbranch_scc0 1",
                "s_cbranch_scc1 2",
                "s_cbranch_vccz 3",
                "s_cbranch_vccnz 65535",
                "s_cbranch_execz 4",
                "s_cbranch_execnz 65533",
                "s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)",
                "s_endpgm",
                "s_waitcnt_vscnt null, 0x0",
                "s_waitcnt_vscnt null, 0x3",
                "s_mov_b32 s0, 0",
                "s_mov_b32 s1, 64",
                "s_mov_b32 s2, -1",
                "s_mov_b32 s3, -16",
                "s_mov_b32 s4, 0",
                "s_mov_b32 s5, 0.5",
                "s_mov_b32 s6, -0.5",
                "s_mov_b32 s7, 1.0",
                "s_mov_b32 s8, -1.0",
                "s_mov_b32 s9, 2.0",
                "s_mov_b32 s10, -2.0",
                "s_mov_b32 s11, 4.0",
                "s_mov_b32 s12, -4.0",
                "s_mov_b32 s13, 0.15915494",
                "s_mov_b32 s14, 0x12345678",
                "s_mov_b32 m0, vcc_lo",
                "s_mov_b32 vcc_lo, exec_lo",
                "s_mov_b32 exec_lo, m0",
                "s_wqm_b32 exec_lo, exec_lo",
                "s_not_b32 s15, s1",
                "s_and_saveexec_b32 s16, s2",
                "s_mov_b32 s17, 0x80000000",
                "s_add_u32 s20, s1, s2",
                "s_sub_u32 s21, s3, 8",
                "s_lshl_b32 s22, s4, 4",
                "s_lshr_b32 s23, s5, 2",
                "s_and_b32 s24, s6, exec_lo",
                "s_or_b32 exec_lo, exec_lo, s7",
                "s_xor_b32 exec_lo, exec_lo, s8",
                "s_and_not1_b32 exec_lo, exec_lo, s9",
                "s_mul_i32 s25, s10, 0xdeadbeef",
                "s_xor_b32 s26, 0xcafebabe, 0xcafebabe",
                "s_cmp_eq_i32 s1, s2",
                "s_cmp_lg_i32 s1, s2",
                "s_cmp_gt_i32 s1, s2",
                "s_cmp_ge_i32 s1, s2",
                "s_cmp_lt_i32 s1, s2",
                "s_cmp_le_i32 s1, s2",
                "s_cmp_eq_u32 s1, s2",
                "s_cmp_lg_u32 s1, s2",
                "s_cmp_gt_u32 s1, s2",
                "s_cmp_ge_u32 s1, s2",
                "s_cmp_lt_u32 s1, s2",
                "s_cmp_le_u32 s1, s2",
                "s_cmp_eq_u32 s3, 0x11223344",
                "s_load_b32 s30, s[0:1], null",
                "s_load_b64 s[32:33], s[2:3], 0x100",
                "s_load_b128 s[36:39], s[4:5], -0x100000",
                "s_load_b256 s[40:47], s[6:7], 0xfffff",
            ]
        );
    }

    #[test]
    #[should_panic(expected = "at most one distinct 32-bit literal")]
    fn sop2_rejects_two_distinct_literals() {
        let mut buf = CodeBuf::new();
        s_add_u32(&mut buf, 0, SSrc::Literal(100), SSrc::Literal(200));
    }
}
