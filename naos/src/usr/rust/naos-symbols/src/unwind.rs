//! x86-64 DWARF `.eh_frame` CFI stack unwinder with frame-pointer fallback.

use gimli::{
    BaseAddresses, CfaRule, EhFrame, LittleEndian, Register, RegisterRule, UnwindContext,
    UnwindSection as GimliUnwindSection,
};
use object::{Object, ObjectSection};

const MAX_EH_FRAME_BYTES: usize = 32 * 1024 * 1024;

// DWARF x86-64 register numbers (System V AMD64 ABI).
const REG_RBX: u16 = 3;
const REG_RBP: u16 = 6;
const REG_RSP: u16 = 7;
const REG_R12: u16 = 12;
const REG_R13: u16 = 13;
const REG_R14: u16 = 14;
const REG_R15: u16 = 15;
const REG_RA: u16 = 16;

#[derive(Clone, Default)]
pub(crate) struct UnwindData {
    pub eh_frame: Vec<u8>,
    pub eh_frame_addr: u64,
    pub text_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UnwindRegs {
    pub rip: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

impl UnwindRegs {
    fn get(&self, reg: Register) -> Option<u64> {
        match reg.0 {
            REG_RBX => Some(self.rbx),
            REG_RBP => Some(self.rbp),
            REG_RSP => Some(self.rsp),
            REG_R12 => Some(self.r12),
            REG_R13 => Some(self.r13),
            REG_R14 => Some(self.r14),
            REG_R15 => Some(self.r15),
            REG_RA => Some(self.rip),
            _ => None,
        }
    }

    fn set(&mut self, reg: u16, val: u64) {
        match reg {
            REG_RBX => self.rbx = val,
            REG_RBP => self.rbp = val,
            REG_RSP => self.rsp = val,
            REG_R12 => self.r12 = val,
            REG_R13 => self.r13 = val,
            REG_R14 => self.r14 = val,
            REG_R15 => self.r15 = val,
            REG_RA => self.rip = val,
            _ => {}
        }
    }
}

pub(crate) fn extract_unwind_data(primary: &object::File<'_>, fallback: &object::File<'_>) -> UnwindData {
    let pick = |file: &object::File<'_>| -> Option<UnwindData> {
        let sec = file.section_by_name(".eh_frame")?;
        let bytes = sec.data().ok()?;
        if bytes.is_empty() || bytes.len() > MAX_EH_FRAME_BYTES {
            return None;
        }
        let text_addr = file
            .section_by_name(".text")
            .map(|s| s.address())
            .unwrap_or(0);
        Some(UnwindData {
            eh_frame: bytes.to_vec(),
            eh_frame_addr: sec.address(),
            text_addr,
        })
    };
    pick(primary)
        .or_else(|| pick(fallback))
        .unwrap_or_default()
}

fn read_stack_u64(stack_addr: u64, stack: &[u8], addr: u64) -> Option<u64> {
    if addr < stack_addr {
        return None;
    }
    let off = usize::try_from(addr - stack_addr).ok()?;
    let end = off.checked_add(8)?;
    let slice = stack.get(off..end)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn eval_reg_rule(
    rule: RegisterRule<usize>,
    cfa: u64,
    cur: &UnwindRegs,
    reg: u16,
    stack_addr: u64,
    stack: &[u8],
) -> Result<Option<u64>, bool> {
    match rule {
        RegisterRule::Undefined => Ok(None),
        RegisterRule::SameValue => Ok(cur.get(Register(reg))),
        RegisterRule::Offset(off) => {
            let addr = cfa.wrapping_add_signed(off);
            match read_stack_u64(stack_addr, stack, addr) {
                Some(v) => Ok(Some(v)),
                None => Err(true),
            }
        }
        RegisterRule::ValOffset(off) => Ok(Some(cfa.wrapping_add_signed(off))),
        RegisterRule::Register(src) => Ok(cur.get(src)),
        _ => Ok(None),
    }
}

fn step_dwarf(
    data: &UnwindData,
    load_bias: u64,
    cur: &UnwindRegs,
    lookup_pc: u64,
    stack_addr: u64,
    stack: &[u8],
    ctx: &mut UnwindContext<usize>,
) -> Option<Result<UnwindRegs, bool>> {
    if data.eh_frame.is_empty() {
        return None;
    }
    let elf_pc = lookup_pc.checked_sub(load_bias)?;
    let eh = EhFrame::new(&data.eh_frame, LittleEndian);
    let bases = BaseAddresses::default()
        .set_eh_frame(data.eh_frame_addr)
        .set_text(data.text_addr);
    let row = eh
        .unwind_info_for_address(&bases, ctx, elf_pc, EhFrame::cie_from_offset)
        .ok()?;

    let cfa = match row.cfa() {
        CfaRule::RegisterAndOffset { register, offset } => {
            let base = cur.get(*register)?;
            base.wrapping_add_signed(*offset)
        }
        _ => return None,
    };

    let mut next = UnwindRegs {
        rsp: cfa,
        ..*cur
    };

    let ra_rule = row.register(Register(REG_RA));
    let ra_val = match eval_reg_rule(ra_rule, cfa, cur, REG_RA, stack_addr, stack) {
        Ok(Some(v)) if v != 0 => v,
        Ok(_) => return Some(Err(false)),
        Err(trunc) => return Some(Err(trunc)),
    };
    next.rip = ra_val;

    for &reg in &[REG_RBX, REG_RBP, REG_R12, REG_R13, REG_R14, REG_R15] {
        let rule = row.register(Register(reg));
        if let Ok(Some(v)) = eval_reg_rule(rule, cfa, cur, reg, stack_addr, stack) {
            next.set(reg, v);
        }
    }
    Some(Ok(next))
}

fn step_fp(cur: &UnwindRegs, stack_addr: u64, stack: &[u8]) -> Result<Option<UnwindRegs>, bool> {
    if cur.rbp == 0 || (cur.rbp & 7) != 0 {
        return Ok(None);
    }
    let Some(next_rbp) = read_stack_u64(stack_addr, stack, cur.rbp) else {
        return Err(cur.rbp >= stack_addr);
    };
    let Some(ret_ip) = read_stack_u64(stack_addr, stack, cur.rbp.wrapping_add(8)) else {
        return Err(true);
    };
    if ret_ip == 0 || next_rbp <= cur.rbp {
        return Ok(None);
    }
    Ok(Some(UnwindRegs {
        rip: ret_ip,
        rsp: cur.rbp.wrapping_add(16),
        rbp: next_rbp,
        ..*cur
    }))
}

/// Unwind up to `out_pcs.len()` user frames (leaf-to-root) using DWARF `.eh_frame`
/// CFI with automatic frame-pointer fallback. Returns `(count, truncated)`.
pub(crate) fn unwind_x86_64(
    data: &UnwindData,
    load_bias: u64,
    initial: UnwindRegs,
    stack_addr: u64,
    stack: &[u8],
    out_pcs: &mut [u64],
) -> (usize, bool) {
    if out_pcs.is_empty() || initial.rip == 0 {
        return (0, false);
    }
    let mut count = 0usize;
    let mut cur = initial;
    let mut truncated = false;
    let mut ctx = UnwindContext::new();

    out_pcs[count] = cur.rip;
    count += 1;

    if stack.is_empty() {
        return (count, false);
    }

    while count < out_pcs.len() {
        let lookup_pc = if count == 1 {
            cur.rip
        } else {
            cur.rip.saturating_sub(1)
        };
        let next = match step_dwarf(data, load_bias, &cur, lookup_pc, stack_addr, stack, &mut ctx) {
            Some(Ok(n)) => Some(n),
            Some(Err(trunc)) => {
                truncated |= trunc;
                None
            }
            None => match step_fp(&cur, stack_addr, stack) {
                Ok(n) => n,
                Err(trunc) => {
                    truncated |= trunc;
                    None
                }
            },
        };
        let Some(next) = next else {
            break;
        };
        if next.rip == 0 || (next.rsp <= cur.rsp && next.rip == cur.rip) {
            break;
        }
        out_pcs[count] = next.rip;
        count += 1;
        cur = next;
    }

    (count, truncated)
}
