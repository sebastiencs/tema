const MIN_LOW_ZONE_START: u64 = 0x1000_0000;
const ONE_TIB: u64 = 1u64 << 40;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaZone {
    Low32BitBase,
    Main,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VaRange {
    start: u64,
    end: u64,
}

#[derive(Debug)]
pub struct VaAllocator {
    min_align: u64,
    low_free: Vec<VaRange>,
    main_free: Vec<VaRange>,
}

pub(crate) fn checked_align_up(value: u64, align: u64) -> Option<u64> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    value.checked_add(mask).map(|v| v & !mask)
}

#[allow(dead_code)]
impl VaAllocator {
    pub fn new(va_start: u64, va_end: u64, min_align: u64) -> Result<Self, String> {
        if min_align < 4096 || !min_align.is_power_of_two() {
            return Err(format!("VA min_align ({min_align:#x}) must be a power of two >= 4096"));
        }

        let low_zone_start = checked_align_up(va_start.max(MIN_LOW_ZONE_START), min_align)
            .ok_or_else(|| {
                format!("VA start {va_start:#x} overflows when aligned to {min_align:#x}")
            })?;
        let va_end_aligned = va_end & !(min_align - 1);

        if va_end_aligned <= low_zone_start {
            return Err(format!(
                "invalid VA range: aligned end ({va_end_aligned:#x}) <= low zone start ({low_zone_start:#x})"
            ));
        }

        let (low_free, main_free) = if va_end_aligned > ONE_TIB {
            if low_zone_start >= ONE_TIB {
                return Err(format!(
                    "low VA zone start ({low_zone_start:#x}) >= 1 TiB ({ONE_TIB:#x})"
                ));
            }
            (
                vec![VaRange { start: low_zone_start, end: ONE_TIB }],
                vec![VaRange { start: ONE_TIB, end: va_end_aligned }],
            )
        } else {
            let span = va_end_aligned - low_zone_start;
            let min_span = min_align
                .checked_mul(2)
                .ok_or_else(|| format!("VA min_align ({min_align:#x}) * 2 overflows"))?;
            if span < min_span {
                return Err(format!(
                    "VA span ({span:#x}) too small to split into two zones (need >= {min_span:#x})"
                ));
            }
            let half = (span / 2) & !(min_align - 1);
            let mid = low_zone_start + half;
            (
                vec![VaRange { start: low_zone_start, end: mid }],
                vec![VaRange { start: mid, end: va_end_aligned }],
            )
        };

        Ok(Self { min_align, low_free, main_free })
    }

    fn free_list_mut(&mut self, zone: VaZone) -> &mut Vec<VaRange> {
        match zone {
            VaZone::Low32BitBase => &mut self.low_free,
            VaZone::Main => &mut self.main_free,
        }
    }

    pub fn alloc(&mut self, zone: VaZone, size: u64, align: u64) -> Result<u64, String> {
        if size == 0 {
            return Err("VA allocation size must be > 0".to_string());
        }
        if !align.is_power_of_two() {
            return Err(format!("VA allocation alignment ({align}) must be a power of two"));
        }

        let aligned_size = checked_align_up(size, self.min_align).ok_or_else(|| {
            format!("VA allocation size {size:#x} overflows min_align {:#x}", self.min_align)
        })?;
        let effective_align = align.max(self.min_align);

        let free_list = self.free_list_mut(zone);
        for idx in 0..free_list.len() {
            let range = free_list[idx];
            let Some(aligned_start) = checked_align_up(range.start, effective_align) else {
                continue;
            };
            let Some(alloc_end) = aligned_start.checked_add(aligned_size) else {
                continue;
            };
            if alloc_end <= range.end {
                let has_left = aligned_start > range.start;
                let has_right = alloc_end < range.end;
                match (has_left, has_right) {
                    (true, true) => {
                        free_list[idx] = VaRange { start: range.start, end: aligned_start };
                        free_list.insert(idx + 1, VaRange { start: alloc_end, end: range.end });
                    }
                    (true, false) => {
                        free_list[idx].end = aligned_start;
                    }
                    (false, true) => {
                        free_list[idx].start = alloc_end;
                    }
                    (false, false) => {
                        free_list.remove(idx);
                    }
                }
                return Ok(aligned_start);
            }
        }

        Err(format!(
            "out of GPU VA space in {zone:?} (size={aligned_size:#x}, align={effective_align:#x})"
        ))
    }

    pub fn free(&mut self, zone: VaZone, addr: u64, size: u64) {
        if size == 0 {
            return;
        }
        let Some(aligned_size) = checked_align_up(size, self.min_align) else {
            return;
        };
        let Some(end) = addr.checked_add(aligned_size) else {
            return;
        };

        let free_list = self.free_list_mut(zone);
        let idx = free_list.partition_point(|r| r.start < addr);

        if idx > 0 {
            debug_assert!(
                free_list[idx - 1].end <= addr,
                "VA double-free or overlap with left range: {:?} vs [{addr:#x}, {end:#x})",
                free_list[idx - 1]
            );
        }
        if idx < free_list.len() {
            debug_assert!(
                end <= free_list[idx].start,
                "VA double-free or overlap with right range: [{addr:#x}, {end:#x}) vs {:?}",
                free_list[idx]
            );
        }

        let merge_left = idx > 0 && free_list[idx - 1].end == addr;
        let merge_right = idx < free_list.len() && end == free_list[idx].start;

        match (merge_left, merge_right) {
            (true, true) => {
                let right_end = free_list[idx].end;
                free_list[idx - 1].end = right_end;
                free_list.remove(idx);
            }
            (true, false) => {
                free_list[idx - 1].end = end;
            }
            (false, true) => {
                free_list[idx].start = addr;
            }
            (false, false) => {
                free_list.insert(idx, VaRange { start: addr, end });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn va_allocator_zones_alignment_coalescing_and_validation() {
        // Invalid min_align
        assert!(VaAllocator::new(0x1000_0000, ONE_TIB * 2, 2048).is_err());
        assert!(VaAllocator::new(0x1000_0000, ONE_TIB * 2, 6144).is_err());
        assert!(VaAllocator::new(0x1000_0000, ONE_TIB * 2, 0).is_err());

        // End <= start
        assert!(VaAllocator::new(0x2000_0000, 0x2000_0000, 4096).is_err());
        assert!(VaAllocator::new(0x2000_0000, 0x1000_0000, 4096).is_err());

        // Checked align-up overflow in VaAllocator::new
        assert!(VaAllocator::new(u64::MAX - 10, u64::MAX, 4096).is_err());

        // LOW_ZONE_START >= ONE_TIB when va_end_aligned > ONE_TIB
        assert!(VaAllocator::new(ONE_TIB, ONE_TIB * 2, 4096).is_err());
        assert!(VaAllocator::new(ONE_TIB - 4096, ONE_TIB * 2, 8192).is_err());

        // Sub-1 TiB range too small to split (< 2 * min_align)
        assert!(VaAllocator::new(0x1000_0000, 0x1000_0000 + 4096, 4096).is_err());
        // Minimum splittable sub-1 TiB range succeeds with two non-empty zones
        let mut small_sub_1tib =
            VaAllocator::new(0x1000_0000, 0x1000_0000 + 8192, 4096).expect("2 pages splits");
        let a_low = small_sub_1tib
            .alloc(VaZone::Low32BitBase, 4096, 4096)
            .unwrap();
        let a_main = small_sub_1tib.alloc(VaZone::Main, 4096, 4096).unwrap();
        assert_eq!(a_low, 0x1000_0000);
        assert_eq!(a_main, 0x1000_1000);
        assert!(small_sub_1tib
            .alloc(VaZone::Low32BitBase, 4096, 4096)
            .is_err());
        assert!(small_sub_1tib.alloc(VaZone::Main, 4096, 4096).is_err());

        // Standard 48-bit partition: Low32BitBase < 1 TiB, Main >= 1 TiB
        let mut alloc = VaAllocator::new(0x10_0000, 0x8000_0000_0000, 4096).unwrap();

        // Invalid alloc arguments
        assert!(alloc.alloc(VaZone::Main, 0, 4096).is_err());
        assert!(alloc.alloc(VaZone::Main, 4096, 0).is_err());
        assert!(alloc.alloc(VaZone::Main, 4096, 3).is_err());
        assert!(alloc.alloc(VaZone::Main, 4096, 6144).is_err());
        assert!(alloc.alloc(VaZone::Main, u64::MAX, 4096).is_err());

        // Alignment: 256B clamps to 4096, 64 KiB, 2 MiB
        let low1 = alloc.alloc(VaZone::Low32BitBase, 512, 256).unwrap();
        assert_eq!(low1, 0x1000_0000);
        assert!(low1 + 4096 <= ONE_TIB);

        let low2 = alloc.alloc(VaZone::Low32BitBase, 4096, 65536).unwrap();
        assert_eq!(low2 % 65536, 0);
        assert!(low2 >= low1 + 4096);
        assert!(low2 + 4096 <= ONE_TIB);

        let low3 = alloc.alloc(VaZone::Low32BitBase, 4096, 2 << 20).unwrap();
        assert_eq!(low3 % (2 << 20), 0);
        assert!(low3 + 4096 <= ONE_TIB);

        let main1 = alloc.alloc(VaZone::Main, 1, 256).unwrap();
        assert_eq!(main1, ONE_TIB);
        let main2 = alloc.alloc(VaZone::Main, 65536, 2 << 20).unwrap();
        assert!(main2 >= ONE_TIB);
        assert_eq!(main2 % (2 << 20), 0);

        // Coalescing & OOM in a tightly bounded zone:
        // Total Low32BitBase capacity = 16 KiB (4 pages)
        let mut coalescing = VaAllocator::new(0x1000_0000, ONE_TIB + 4096, 4096).unwrap();
        // Actually low zone is [0x1000_0000, ONE_TIB), so test Main zone with 4 pages:
        let b0 = coalescing.alloc(VaZone::Main, 4096, 4096).unwrap();
        assert_eq!(b0, ONE_TIB);
        assert!(coalescing.alloc(VaZone::Main, 4096, 4096).is_err());
        coalescing.free(VaZone::Main, b0, 4096);
        assert_eq!(coalescing.alloc(VaZone::Main, 4096, 4096).unwrap(), ONE_TIB);

        // Multi-fragment coalescing across 4 pages in sub-1 TiB split
        let mut tight = VaAllocator::new(0x1000_0000, 0x1000_8000, 4096).unwrap();
        // Low32BitBase = [0x1000_0000, 0x1000_4000) -> 4 pages
        let p0 = tight.alloc(VaZone::Low32BitBase, 4096, 4096).unwrap();
        let p1 = tight.alloc(VaZone::Low32BitBase, 4096, 4096).unwrap();
        let p2 = tight.alloc(VaZone::Low32BitBase, 4096, 4096).unwrap();
        let p3 = tight.alloc(VaZone::Low32BitBase, 4096, 4096).unwrap();
        assert!(tight.alloc(VaZone::Low32BitBase, 4096, 4096).is_err());

        // Free out of order to exercise left-merge, right-merge, and bridge-merge
        tight.free(VaZone::Low32BitBase, p0, 4096);
        tight.free(VaZone::Low32BitBase, p2, 4096);
        tight.free(VaZone::Low32BitBase, p1, 4096); // bridges p0 and p2
        tight.free(VaZone::Low32BitBase, p3, 4096); // merges onto right

        // Full 16 KiB contiguous block must now succeed
        let full = tight.alloc(VaZone::Low32BitBase, 16384, 4096).unwrap();
        assert_eq!(full, 0x1000_0000);
        assert!(tight.alloc(VaZone::Low32BitBase, 4096, 4096).is_err());
    }
}
