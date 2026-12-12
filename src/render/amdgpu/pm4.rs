#![allow(dead_code)]

pub const PKT3_NOP: u8 = 0x10;
pub const PKT3_WRITE_DATA: u8 = 0x37;
pub const PKT3_INDIRECT_BUFFER: u8 = 0x3F;
pub const PKT3_RELEASE_MEM: u8 = 0x49;
pub const PKT3_PROTECTED_FENCE_SIGNAL: u8 = 0xD0; // Mesa sid.h:291, GFX11 USERQ seq64 signal
pub const PKT3_FENCE_WAIT_MULTI: u8 = 0xD1; // Mesa sid.h:292, GFX11 USERQ multi-fence wait
pub const GFX11_NOP_EMPTY: u32 = 0xFFFF_1000; // 1-dword Type-3 NOP (count = 0x3FFF, 0 body dwords)

const MAX_PKT3_BODY_DWORDS: usize = 0x3FFF;
const MAX_FENCE_WAIT_MULTI_PER_PACKET: usize = 32;

#[inline]
pub const fn pkt3_header(opcode: u8, body_dwords: usize) -> u32 {
    debug_assert!(body_dwords >= 1 && body_dwords <= 0x3FFF);
    (3u32 << 30) | (((body_dwords - 1) as u32 & 0x3FFF) << 16) | ((opcode as u32) << 8)
}

#[derive(Clone, Debug, Default)]
pub struct Pm4Builder {
    dwords: Vec<u32>,
}

impl Pm4Builder {
    pub fn new() -> Self {
        Self { dwords: Vec::new() }
    }

    pub fn with_capacity(dwords: usize) -> Self {
        Self { dwords: Vec::with_capacity(dwords) }
    }

    pub fn len(&self) -> usize {
        self.dwords.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dwords.is_empty()
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.dwords
    }

    pub fn clear(&mut self) {
        self.dwords.clear();
    }

    pub fn nop(&mut self, body_dwords: usize) {
        assert!(
            (1..=MAX_PKT3_BODY_DWORDS).contains(&body_dwords),
            "PM4 NOP body_dwords must be in 1..={MAX_PKT3_BODY_DWORDS:#x}, got {body_dwords}"
        );
        self.dwords.push(pkt3_header(PKT3_NOP, body_dwords));
        self.dwords.resize(self.dwords.len() + body_dwords, 0);
    }

    pub fn pad_to_dwords(&mut self, align_dw: usize) {
        if align_dw <= 1 {
            return;
        }
        let mut rem = (align_dw - (self.dwords.len() % align_dw)) % align_dw;
        while rem >= 2 {
            let chunk = (rem - 1).min(MAX_PKT3_BODY_DWORDS);
            self.nop(chunk);
            rem -= 1 + chunk;
        }
        if rem == 1 {
            self.dwords.push(GFX11_NOP_EMPTY);
        }
    }

    pub fn write_data_mem(&mut self, dst_va: u64, data: &[u32]) {
        debug_assert_eq!(dst_va & 3, 0, "PKT3_WRITE_DATA dst_va must be 4-byte aligned");
        if data.is_empty() {
            return;
        }
        let body_dwords = 3 + data.len();
        assert!(
            body_dwords <= MAX_PKT3_BODY_DWORDS,
            "PKT3_WRITE_DATA body too large: {body_dwords} dwords"
        );
        // DST_SEL_MEMORY (5) | WR_CONFIRM (1 << 20)
        let dw1 = (5u32 << 8) | (1u32 << 20);
        self.dwords.reserve(1 + body_dwords);
        self.dwords.push(pkt3_header(PKT3_WRITE_DATA, body_dwords));
        self.dwords.push(dw1);
        self.dwords.push(dst_va as u32);
        self.dwords.push((dst_va >> 32) as u32);
        self.dwords.extend_from_slice(data);
    }

    pub fn indirect_buffer(&mut self, ib_va: u64, ib_dwords: u32, valid_bit: bool) {
        self.dwords.push(pkt3_header(PKT3_INDIRECT_BUFFER, 3));
        self.dwords.push(ib_va as u32);
        self.dwords.push((ib_va >> 32) as u32);
        self.dwords
            .push((ib_dwords & 0xFFFFF) | if valid_bit { 1 << 23 } else { 0 });
    }

    pub fn fence_wait_multi(&mut self, fences: &[(u64, u64)]) {
        for chunk in fences.chunks(MAX_FENCE_WAIT_MULTI_PER_PACKET) {
            let body_dwords = 1 + 4 * chunk.len();
            // S_D10_ENGINE_SEL(1) | S_D10_PREEMPTABLE(1) | S_D10_POLL_INTERVAL(4)
            let dw1 = 1u32 | (1u32 << 1) | (4u32 << 16);
            self.dwords.reserve(1 + body_dwords);
            self.dwords
                .push(pkt3_header(PKT3_FENCE_WAIT_MULTI, body_dwords));
            self.dwords.push(dw1);
            for &(va, val) in chunk {
                self.dwords.push(va as u32);
                self.dwords.push((va >> 32) as u32);
                self.dwords.push(val as u32);
                self.dwords.push((val >> 32) as u32);
            }
        }
    }

    pub fn release_mem_fence64(&mut self, dst_va: u64, seq: u64, flush_all_caches: bool) {
        debug_assert_eq!(
            dst_va & 7,
            0,
            "PKT3_RELEASE_MEM 64-bit fence dst_va must be 8-byte aligned"
        );
        // CACHE_FLUSH_AND_INV_TS_EVENT (0x14) | EVENT_INDEX(5) | GLM_WB | GLM_INV
        // | GL2_WB | GCR_SEQ | CACHE_POLICY(3)
        let mut dw1 =
            0x14u32 | (5 << 8) | (1 << 12) | (1 << 13) | (1 << 21) | (1 << 22) | (3 << 25);
        if flush_all_caches {
            // GLV_INV | GL1_INV | GL2_INV
            dw1 |= (1 << 14) | (1 << 15) | (1 << 20);
        }
        // DATA_SEL = 2 (64-bit immediate write); INT_SEL = 0
        let dw2 = 2u32 << 29;
        self.dwords.extend_from_slice(&[
            pkt3_header(PKT3_RELEASE_MEM, 7),
            dw1,
            dw2,
            dst_va as u32,
            (dst_va >> 32) as u32,
            seq as u32,
            (seq >> 32) as u32,
            0,
        ]);
    }

    pub fn protected_fence_signal(&mut self) {
        self.dwords
            .push(pkt3_header(PKT3_PROTECTED_FENCE_SIGNAL, 1));
        self.dwords.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pm4_packet_headers_and_payloads_match_gfx11_spec() {
        assert_eq!(GFX11_NOP_EMPTY, 0xFFFF_1000);
        assert_eq!(pkt3_header(PKT3_NOP, 1), 0xC000_1000);
        assert_eq!(pkt3_header(PKT3_NOP, 0x3FFF), 0xFFFE_1000);
        assert_eq!(pkt3_header(PKT3_PROTECTED_FENCE_SIGNAL, 1), 0xC000_D000);
        assert_eq!(pkt3_header(PKT3_RELEASE_MEM, 7), 0xC006_4900);

        let mut b = Pm4Builder::new();
        b.nop(1);
        b.nop(3);
        assert_eq!(b.as_slice(), &[0xC000_1000, 0, 0xC002_1000, 0, 0, 0]);

        for initial_rem in 0..8 {
            let mut pad = Pm4Builder::new();
            for i in 0..initial_rem {
                pad.dwords.push(0xA000_0000 + i as u32);
            }
            pad.pad_to_dwords(8);
            assert_eq!(pad.len() % 8, 0, "initial_rem={initial_rem}");
            let expected_len = if initial_rem == 0 { 0 } else { 8 };
            assert_eq!(pad.len(), expected_len, "initial_rem={initial_rem}");
            if initial_rem == 7 {
                assert_eq!(pad.as_slice()[7], GFX11_NOP_EMPTY);
            } else if initial_rem >= 1 {
                let added = 8 - initial_rem;
                assert_eq!(pad.as_slice()[initial_rem], pkt3_header(PKT3_NOP, added - 1));
                assert!(pad.as_slice()[initial_rem + 1..].iter().all(|&dw| dw == 0));
            }
        }

        let mut wd = Pm4Builder::new();
        wd.write_data_mem(0x1234_5678_9ABC_DEF0, &[]);
        assert!(wd.is_empty());
        wd.write_data_mem(0x0000_0123_4567_89AC, &[0xDEAD_BEEF, 0xCAFE_BABE]);
        assert_eq!(
            wd.as_slice(),
            &[
                pkt3_header(PKT3_WRITE_DATA, 5),
                (5 << 8) | (1 << 20),
                0x4567_89AC,
                0x0000_0123,
                0xDEAD_BEEF,
                0xCAFE_BABE,
            ]
        );

        let mut ib = Pm4Builder::new();
        ib.indirect_buffer(0x0000_0400_1000_2000, 16, true);
        ib.indirect_buffer(0x0000_0400_3000_4000, 0x10_0008, false);
        assert_eq!(
            ib.as_slice(),
            &[
                pkt3_header(PKT3_INDIRECT_BUFFER, 3),
                0x1000_2000,
                0x0000_0400,
                16 | (1 << 23),
                pkt3_header(PKT3_INDIRECT_BUFFER, 3),
                0x3000_4000,
                0x0000_0400,
                8,
            ]
        );

        let mut empty_wait = Pm4Builder::new();
        empty_wait.fence_wait_multi(&[]);
        assert!(empty_wait.is_empty());

        let fences: Vec<(u64, u64)> = (0..35)
            .map(|i| (0x0001_0000_0000_0000 + (i as u64) * 8, 100 + (i as u64)))
            .collect();
        let mut wait = Pm4Builder::new();
        wait.fence_wait_multi(&fences);
        let pkt1_len = 1 + (1 + 4 * 32);
        let pkt2_len = 1 + (1 + 4 * 3);
        assert_eq!(wait.len(), pkt1_len + pkt2_len);
        let dw = wait.as_slice();
        assert_eq!(dw[0], pkt3_header(PKT3_FENCE_WAIT_MULTI, 1 + 4 * 32));
        assert_eq!(dw[1], 1 | (1 << 1) | (4 << 16));
        assert_eq!(dw[2], 0x0000_0000);
        assert_eq!(dw[3], 0x0001_0000);
        assert_eq!(dw[4], 100);
        assert_eq!(dw[5], 0);
        assert_eq!(dw[pkt1_len], pkt3_header(PKT3_FENCE_WAIT_MULTI, 1 + 4 * 3));
        assert_eq!(dw[pkt1_len + 1], 1 | (1 << 1) | (4 << 16));
        assert_eq!(dw[pkt1_len + 2], 32 * 8);
        assert_eq!(dw[pkt1_len + 3], 0x0001_0000);
        assert_eq!(dw[pkt1_len + 4], 132);
        assert_eq!(dw[pkt1_len + 5], 0);
        assert_eq!(dw[pkt1_len + 10], 34 * 8);
        assert_eq!(dw[pkt1_len + 11], 0x0001_0000);
        assert_eq!(dw[pkt1_len + 12], 134);
        assert_eq!(dw[pkt1_len + 13], 0);

        let mut rm_no_flush = Pm4Builder::new();
        rm_no_flush.release_mem_fence64(0x0000_0200_1122_3348, 0x0123_4567_89AB_CDEF, false);
        assert_eq!(
            rm_no_flush.as_slice(),
            &[
                pkt3_header(PKT3_RELEASE_MEM, 7),
                0x14 | (5 << 8) | (1 << 12) | (1 << 13) | (1 << 21) | (1 << 22) | (3 << 25),
                2 << 29,
                0x1122_3348,
                0x0000_0200,
                0x89AB_CDEF,
                0x0123_4567,
                0,
            ]
        );

        let mut rm_flush = Pm4Builder::new();
        rm_flush.release_mem_fence64(0x0000_0200_1122_3348, 42, true);
        assert_eq!(
            rm_flush.as_slice(),
            &[
                pkt3_header(PKT3_RELEASE_MEM, 7),
                0x14 | (5 << 8)
                    | (1 << 12)
                    | (1 << 13)
                    | (1 << 14)
                    | (1 << 15)
                    | (1 << 20)
                    | (1 << 21)
                    | (1 << 22)
                    | (3 << 25),
                2 << 29,
                0x1122_3348,
                0x0000_0200,
                42,
                0,
                0,
            ]
        );

        let mut pfs = Pm4Builder::new();
        pfs.protected_fence_signal();
        assert_eq!(pfs.as_slice(), &[pkt3_header(PKT3_PROTECTED_FENCE_SIGNAL, 1), 0]);
    }
}
