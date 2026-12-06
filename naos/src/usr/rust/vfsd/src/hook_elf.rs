//! ELF admission checks for the optional shell hook interpreter.

const PAGE_SIZE: u64 = 4096;
const USER_ADDRESS_LIMIT: u64 = 0x0000_8000_0000_0000;

#[derive(Clone, Copy)]
struct LoadRange {
    start: u64,
    end: u64,
    object_offset: u64,
    flags: u32,
}

pub(crate) fn kernel_accepts_hook_elf(image: &[u8]) -> bool {
    const ELF_HEADER_BYTES: usize = 64;
    const PROGRAM_HEADER_BYTES: usize = 56;

    let u16_at = |offset: usize| -> Option<u16> {
        Some(u16::from_le_bytes(
            image.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
        ))
    };
    let u32_at = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            image.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let u64_at = |offset: usize| -> Option<u64> {
        Some(u64::from_le_bytes(
            image.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
        ))
    };

    if !(128..=64 * 1024 * 1024).contains(&image.len())
        || image.get(..7) != Some(b"\x7fELF\x02\x01\x01")
        || !matches!(u16_at(16), Some(2 | 3))
        || u16_at(18) != Some(62)
        || u32_at(20) != Some(1)
        || u16_at(52) != Some(ELF_HEADER_BYTES as u16)
        || u16_at(54) != Some(PROGRAM_HEADER_BYTES as u16)
    {
        return false;
    }

    let image_type = match u16_at(16) {
        Some(value) => value,
        None => return false,
    };
    let entry = match u64_at(24) {
        Some(value) => value,
        None => return false,
    };
    let program_offset = match u64_at(32).and_then(|value| usize::try_from(value).ok()) {
        Some(value) if value >= ELF_HEADER_BYTES => value,
        _ => return false,
    };
    let section_offset = match u64_at(40).and_then(|value| usize::try_from(value).ok()) {
        Some(value) => value,
        None => return false,
    };
    let program_count = match u16_at(56) {
        Some(value @ 1..=128) => value as usize,
        _ => return false,
    };
    let section_entry_size = match u16_at(58) {
        Some(value) => value as usize,
        None => return false,
    };
    let section_count = match u16_at(60) {
        Some(value) => value as usize,
        None => return false,
    };
    if (section_count == 0 && section_entry_size != 0 && section_entry_size != 64)
        || (section_count != 0 && section_entry_size != 64)
    {
        return false;
    }
    if section_count != 0
        && section_offset
            .checked_add(section_entry_size.saturating_mul(section_count))
            .is_none_or(|end| end > image.len())
    {
        return false;
    }
    let program_bytes = match program_count.checked_mul(PROGRAM_HEADER_BYTES) {
        Some(value) => value,
        None => return false,
    };
    let program_end = match program_offset.checked_add(program_bytes) {
        Some(value) if value <= image.len() => value,
        _ => return false,
    };
    let program_headers = &image[program_offset..program_end];
    let mut has_dynamic = false;
    let mut entry_executable = false;
    let mut program_headers_mapped = false;
    let mut image_start = u64::MAX;
    let mut image_end = 0u64;
    let mut max_alignment = PAGE_SIZE;
    let mut load_ranges = Vec::new();

    for header in program_headers.chunks_exact(PROGRAM_HEADER_BYTES) {
        let read_u32 = |offset: usize| -> u32 {
            u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap())
        };
        let read_u64 = |offset: usize| -> u64 {
            u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap())
        };
        let kind = read_u32(0);
        let flags = read_u32(4);
        let file_offset = read_u64(8);
        let virtual_address = read_u64(16);
        let file_size = read_u64(32);
        let memory_size = read_u64(40);
        let alignment = read_u64(48);
        let file_end = match file_offset.checked_add(file_size) {
            Some(value) if value <= image.len() as u64 => value,
            _ => return false,
        };

        if kind == 3 || (image_type == 3 && matches!(kind, 7 | 0x6474_e552)) {
            return false;
        }
        if kind == 2 {
            has_dynamic = true;
        }
        if kind != 1 {
            continue;
        }

        if flags & !7 != 0
            || flags & 3 == 3
            || file_size > memory_size
            || (alignment > 1
                && (!alignment.is_power_of_two()
                    || virtual_address % alignment != file_offset % alignment))
        {
            return false;
        }

        let memory_end = match virtual_address.checked_add(memory_size) {
            Some(value) => value,
            None => return false,
        };
        if image_type == 3 && virtual_address % PAGE_SIZE != file_offset % PAGE_SIZE {
            return false;
        }
        let page_offset = virtual_address & (PAGE_SIZE - 1);
        if file_offset < page_offset {
            return false;
        }
        let start = virtual_address & !(PAGE_SIZE - 1);
        let object_offset = file_offset - page_offset;
        let covered_memory = match memory_size.checked_add(page_offset) {
            Some(value) => value,
            None => return false,
        };
        let covered_file = match file_size.checked_add(page_offset) {
            Some(value) if value <= covered_memory => value,
            _ => return false,
        };
        let unrounded_end = match start.checked_add(covered_memory) {
            Some(value) => value,
            None => return false,
        };
        let rounded_end_input = match unrounded_end.checked_add(PAGE_SIZE - 1) {
            Some(value) => value,
            None => return false,
        };
        let end = rounded_end_input & !(PAGE_SIZE - 1);
        if start >= USER_ADDRESS_LIMIT
            || object_offset >= USER_ADDRESS_LIMIT
            || end > USER_ADDRESS_LIMIT
        {
            return false;
        }
        if image_type == 3 {
            if alignment > max_alignment {
                max_alignment = alignment;
            }
            let plan_memory_end = memory_end;
            let plan_rounded_input = match plan_memory_end.checked_add(PAGE_SIZE - 1) {
                Some(value) => value,
                None => return false,
            };
            let plan_end = plan_rounded_input & !(PAGE_SIZE - 1);
            if start >= USER_ADDRESS_LIMIT || plan_end > USER_ADDRESS_LIMIT {
                return false;
            }
            image_start = image_start.min(start);
            image_end = image_end.max(plan_end);
            if flags & 1 != 0 && entry >= virtual_address && entry < memory_end {
                entry_executable = true;
            }
            let program_table_end = match (program_offset as u64)
                .checked_add((program_count * PROGRAM_HEADER_BYTES) as u64)
            {
                Some(value) => value,
                None => return false,
            };
            if program_offset as u64 >= file_offset && program_table_end <= file_end {
                program_headers_mapped = true;
            }
        } else if flags & 1 != 0 && entry >= virtual_address && entry < memory_end {
            entry_executable = true;
        }
        if image_type == 2 && covered_file > image.len() as u64 {
            return false;
        }
        load_ranges.push(LoadRange {
            start,
            end,
            object_offset,
            flags,
        });
    }

    if load_ranges.is_empty() || !entry_executable {
        return false;
    }

    // The kernel coalesces page-rounded PT_LOAD ranges. Separate non-WX
    // segments can still produce a writable executable mapping when their
    // page windows overlap, so validate the combined rights as well.
    for current in 0..load_ranges.len() {
        for next in current + 1..load_ranges.len() {
            let left = load_ranges[current];
            let right = load_ranges[next];
            if left.start < right.end
                && right.start < left.end
                && (left.flags | right.flags) & 3 == 3
            {
                return false;
            }
        }
    }
    for pair in load_ranges.windows(2) {
        let current = pair[0];
        let next = pair[1];
        if current.end <= next.start {
            continue;
        }
        if current.start > next.start
            || current.end > next.end
            || current.start as i64 - current.object_offset as i64
                != next.start as i64 - next.object_offset as i64
        {
            return false;
        }
    }

    if image_type == 3 {
        if !has_dynamic || !program_headers_mapped || image_start >= image_end || max_alignment == 0
        {
            return false;
        }
        let bias = match 0x4000_0000u64.checked_add(max_alignment - 1) {
            Some(value) => value & !(max_alignment - 1),
            None => return false,
        };
        if bias
            .checked_add(image_end)
            .is_none_or(|end| end > USER_ADDRESS_LIMIT)
        {
            return false;
        }
    } else if has_dynamic {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::kernel_accepts_hook_elf;

    fn static_elf() -> Vec<u8> {
        let mut image = vec![0u8; 128];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[16..18].copy_from_slice(&2u16.to_le_bytes());
        image[18..20].copy_from_slice(&62u16.to_le_bytes());
        image[20..24].copy_from_slice(&1u32.to_le_bytes());
        image[24..32].copy_from_slice(&0x400040u64.to_le_bytes());
        image[32..40].copy_from_slice(&64u64.to_le_bytes());
        image[52..54].copy_from_slice(&64u16.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
        image[56..58].copy_from_slice(&1u16.to_le_bytes());
        image[64..68].copy_from_slice(&1u32.to_le_bytes());
        image[68..72].copy_from_slice(&5u32.to_le_bytes());
        image[72..80].copy_from_slice(&0u64.to_le_bytes());
        image[80..88].copy_from_slice(&0x400000u64.to_le_bytes());
        image[96..104].copy_from_slice(&128u64.to_le_bytes());
        image[104..112].copy_from_slice(&128u64.to_le_bytes());
        image[112..120].copy_from_slice(&4096u64.to_le_bytes());
        image
    }

    #[test]
    fn hook_interpreter_preflight_rejects_kernel_wx_elf_segments() {
        let mut image = static_elf();
        assert!(kernel_accepts_hook_elf(&image));

        image[68..72].copy_from_slice(&7u32.to_le_bytes());
        assert!(!kernel_accepts_hook_elf(&image));
    }

    #[test]
    fn hook_interpreter_preflight_rejects_page_overlap_that_combines_to_wx() {
        let mut image = static_elf();
        image.resize(4096, 0);
        image[56..58].copy_from_slice(&2u16.to_le_bytes());

        let second = 64 + 56;
        image[second..second + 4].copy_from_slice(&1u32.to_le_bytes());
        image[second + 4..second + 8].copy_from_slice(&6u32.to_le_bytes());
        image[second + 8..second + 16].copy_from_slice(&0x800u64.to_le_bytes());
        image[second + 16..second + 24].copy_from_slice(&0x400800u64.to_le_bytes());
        image[second + 32..second + 40].copy_from_slice(&0x100u64.to_le_bytes());
        image[second + 40..second + 48].copy_from_slice(&0x800u64.to_le_bytes());
        image[second + 48..second + 56].copy_from_slice(&4096u64.to_le_bytes());

        assert!(!kernel_accepts_hook_elf(&image));
    }

    #[test]
    fn hook_interpreter_preflight_rejects_bad_ident() {
        let mut image = static_elf();
        image[0] = 0;
        assert!(!kernel_accepts_hook_elf(&image));
    }
}
