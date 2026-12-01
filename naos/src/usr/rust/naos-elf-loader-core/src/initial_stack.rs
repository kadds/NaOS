//! Caller-buffered System V x86-64 initial stack construction.
//!
//! This prepares the kernel-style `argc`, `argv`, `envp`, and auxiliary-vector
//! layout for an image handoff. It does not allocate/map the stack, install TLS,
//! or transfer control; the caller owns those parts of the startup contract.

/// Auxiliary-vector terminator tag. The builder appends this entry itself.
pub const AT_NULL: u64 = 0;

/// One non-terminating auxiliary-vector entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuxvEntry {
    pub tag: u64,
    pub value: u64,
}

/// Failure while constructing a System V initial stack in caller-provided bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitialStackError {
    InvalidStackBase,
    WorkspaceTooSmall,
    EmbeddedNul,
    InvalidAuxv,
    AddressOverflow,
    StackTooSmall,
}

/// Construct a System V initial stack in `stack` and return its virtual RSP.
///
/// `stack_base` is the virtual address corresponding to `stack[0]` and must be
/// 16-byte aligned. `auxv` must omit the `AT_NULL` terminator, which this
/// function appends. `pointer_workspace` needs at least `argv.len() + envp.len()`
/// entries. Arguments, environment strings, and the pointer table are built
/// without allocation. Validation failures leave both output buffers untouched.
pub fn build_sysv_initial_stack(
    stack: &mut [u8],
    stack_base: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
    auxv: &[AuxvEntry],
    pointer_workspace: &mut [u64],
) -> Result<u64, InitialStackError> {
    if stack_base & 0xf != 0 {
        return Err(InitialStackError::InvalidStackBase);
    }
    stack_base
        .checked_add(u64::try_from(stack.len()).map_err(|_| InitialStackError::AddressOverflow)?)
        .ok_or(InitialStackError::AddressOverflow)?;
    let pointer_count = argv
        .len()
        .checked_add(envp.len())
        .ok_or(InitialStackError::AddressOverflow)?;
    if pointer_workspace.len() < pointer_count {
        return Err(InitialStackError::WorkspaceTooSmall);
    }

    let mut string_bytes = 0usize;
    for string in argv.iter().chain(envp) {
        if string.contains(&0) {
            return Err(InitialStackError::EmbeddedNul);
        }
        string_bytes = string_bytes
            .checked_add(string.len())
            .and_then(|length| length.checked_add(1))
            .ok_or(InitialStackError::AddressOverflow)?;
    }
    if auxv.iter().any(|entry| entry.tag == AT_NULL) {
        return Err(InitialStackError::InvalidAuxv);
    }
    let words = 1usize
        .checked_add(argv.len())
        .and_then(|count| count.checked_add(1))
        .and_then(|count| count.checked_add(envp.len()))
        .and_then(|count| count.checked_add(1))
        .and_then(|count| count.checked_add(auxv.len().checked_add(1)?.checked_mul(2)?))
        .ok_or(InitialStackError::AddressOverflow)?;
    let table_bytes = words
        .checked_mul(core::mem::size_of::<u64>())
        .ok_or(InitialStackError::AddressOverflow)?;
    if string_bytes > stack.len() || table_bytes > stack.len() - string_bytes {
        return Err(InitialStackError::StackTooSmall);
    }
    let strings_start = stack.len() - string_bytes;
    let table_unaligned = strings_start - table_bytes;
    let table_address = stack_base
        .checked_add(table_unaligned as u64)
        .ok_or(InitialStackError::AddressOverflow)?;
    let table_start = table_unaligned - (table_address as usize & 0xf);
    if table_start + table_bytes > strings_start {
        return Err(InitialStackError::StackTooSmall);
    }

    // Clear only the live initial-stack area, not the whole mapped stack.
    stack[table_start..].fill(0);
    let mut cursor = stack.len();
    for (index, string) in argv.iter().chain(envp).enumerate() {
        let length = string.len() + 1;
        cursor -= length;
        stack[cursor..cursor + string.len()].copy_from_slice(string);
        pointer_workspace[index] = stack_base
            .checked_add(cursor as u64)
            .ok_or(InitialStackError::AddressOverflow)?;
    }

    let mut word_index = 0usize;
    write_word(stack, table_start, &mut word_index, argv.len() as u64);
    for pointer in &pointer_workspace[..argv.len()] {
        write_word(stack, table_start, &mut word_index, *pointer);
    }
    write_word(stack, table_start, &mut word_index, 0);
    for pointer in &pointer_workspace[argv.len()..pointer_count] {
        write_word(stack, table_start, &mut word_index, *pointer);
    }
    write_word(stack, table_start, &mut word_index, 0);
    for entry in auxv {
        write_word(stack, table_start, &mut word_index, entry.tag);
        write_word(stack, table_start, &mut word_index, entry.value);
    }
    write_word(stack, table_start, &mut word_index, AT_NULL);
    write_word(stack, table_start, &mut word_index, 0);

    stack_base
        .checked_add(table_start as u64)
        .ok_or(InitialStackError::AddressOverflow)
}

fn write_word(stack: &mut [u8], start: usize, index: &mut usize, value: u64) {
    let offset = start + *index * core::mem::size_of::<u64>();
    stack[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    *index += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    const STACK_BASE: u64 = 0x7000_0000;

    fn word(stack: &[u8], stack_pointer: u64, index: usize) -> u64 {
        let offset = (stack_pointer - STACK_BASE) as usize + index * 8;
        u64::from_le_bytes(stack[offset..offset + 8].try_into().unwrap())
    }

    fn c_string(stack: &[u8], pointer: u64) -> &[u8] {
        let offset = (pointer - STACK_BASE) as usize;
        let end = stack[offset..].iter().position(|byte| *byte == 0).unwrap() + offset;
        &stack[offset..end]
    }

    #[test]
    fn builds_aligned_arg_env_and_auxv_layout() {
        let mut stack = vec![0xa5; 1024];
        let mut pointers = [0u64; 3];
        let auxv = [
            AuxvEntry {
                tag: 3,
                value: 0x401040,
            }, // AT_PHDR
            AuxvEntry {
                tag: 9,
                value: 0x400000,
            }, // AT_ENTRY
            AuxvEntry {
                tag: 25,
                value: 0x7000_0100,
            }, // AT_RANDOM
        ];
        let rsp = build_sysv_initial_stack(
            &mut stack,
            STACK_BASE,
            &[b"/bin/app", b"--mode"],
            &[b"K=V"],
            &auxv,
            &mut pointers,
        )
        .unwrap();

        assert_eq!(rsp & 0xf, 0);
        assert_eq!(word(&stack, rsp, 0), 2);
        assert_eq!(c_string(&stack, word(&stack, rsp, 1)), b"/bin/app");
        assert_eq!(c_string(&stack, word(&stack, rsp, 2)), b"--mode");
        assert_eq!(word(&stack, rsp, 3), 0);
        assert_eq!(c_string(&stack, word(&stack, rsp, 4)), b"K=V");
        assert_eq!(word(&stack, rsp, 5), 0);
        assert_eq!(word(&stack, rsp, 6), 3);
        assert_eq!(word(&stack, rsp, 7), 0x401040);
        assert_eq!(word(&stack, rsp, 8), 9);
        assert_eq!(word(&stack, rsp, 9), 0x400000);
        assert_eq!(word(&stack, rsp, 10), 25);
        assert_eq!(word(&stack, rsp, 11), 0x7000_0100);
        assert_eq!(word(&stack, rsp, 12), AT_NULL);
        assert_eq!(word(&stack, rsp, 13), 0);
    }

    #[test]
    fn rejects_invalid_inputs_without_mutating_outputs() {
        let mut stack = [0xa5; 128];
        let mut pointers = [0xdead_beef; 1];
        let stack_before = stack;
        let pointers_before = pointers;
        assert_eq!(
            build_sysv_initial_stack(
                &mut stack,
                STACK_BASE,
                &[b"bad\0arg"],
                &[],
                &[],
                &mut pointers,
            ),
            Err(InitialStackError::EmbeddedNul)
        );
        assert_eq!(stack, stack_before);
        assert_eq!(pointers, pointers_before);
    }

    #[test]
    fn rejects_overflow_and_incomplete_pointer_workspace() {
        let mut stack = [0u8; 64];
        let mut pointers = [];
        assert_eq!(
            build_sysv_initial_stack(&mut stack, STACK_BASE, &[b"arg"], &[], &[], &mut pointers,),
            Err(InitialStackError::WorkspaceTooSmall)
        );
        let mut pointers = [0u64; 1];
        assert_eq!(
            build_sysv_initial_stack(&mut stack, u64::MAX & !0xf, &[], &[], &[], &mut pointers,),
            Err(InitialStackError::AddressOverflow)
        );
    }
}
