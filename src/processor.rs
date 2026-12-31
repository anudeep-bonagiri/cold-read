//! What the machine's processors held at the capture, from the state virtax keeps beside a point's memory.
//!
//! A thread that was on a processor then has its registers nowhere in memory: what its kernel stack says is from the
//! last time it entered the kernel, which for a program that only counts may be long before.

use anyhow::{Context, Result, ensure};

use crate::core::Registers;
use crate::kernel::Arch;
use crate::wire;

/// What is behind the words a state begins with (worker/vmm/src/saved.rs): a State of saved.proto. One without
/// processors is not one, and is refused here, where it would otherwise say nothing about anything for ever after.
pub fn opened(raw: &[u8]) -> Result<Vec<u8>> {
    let rest = raw.strip_prefix(b"virtax-s").context("this is not the state of a machine")?;
    let (version, state) = rest.split_first_chunk().context("the state of the machine is cut short")?;
    ensure!(u32::from_le_bytes(*version) == 1, "the state of the machine is of version {}, and this knows 1", u32::from_le_bytes(*version));
    ensure!(processors(state) > 0, "the state of the machine has no processors");
    Ok(state.to_vec())
}

pub fn processors(state: &[u8]) -> usize {
    wire::all(state, 4).count()
}

/// worker/vmm/proto/virtax/vmm/saved.proto: State { processors = 4 }. None for a processor that was in the kernel:
/// the registers of its program are on the kernel stack.
pub fn registers(state: &[u8], processor: usize, arch: Arch) -> Result<Option<Registers>> {
    let held = wire::all(state, 4).nth(processor).with_context(|| format!("nothing was saved of processor {processor}"))?;
    match arch {
        Arch::Arm64 => arm64(held),
        Arch::X86_64 => x86_64(held),
    }
    .with_context(|| format!("what was saved of processor {processor} is not whole"))
}

/// Processor { registers = 12: Register { id = 1, value = 2 } }, by the numbers KVM gives them
/// (Documentation/virt/kvm/api.rst): the core ones by where they are in struct kvm_regs, in steps of 4 bytes.
fn arm64(held: &[u8]) -> Option<Option<Registers>> {
    const CORE: u64 = 0x6000_0000_0010_0000;
    const U64: u64 = 0x0030_0000_0000_0000;
    const U128: u64 = 0x0040_0000_0000_0000;
    const U32: u64 = 0x0020_0000_0000_0000;
    const TPIDR_EL0: u64 = 0x6030_0000_0013_de82;
    let find = |id: u64| wire::all(held, 12).find(|r| wire::number(r, 1) == id).map(|r| wire::bytes(r, 2));
    let word = |id: u64| find(id).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes);
    let general: Vec<u64> = (0..34).map(|i| word(CORE | U64 | i * 2)).collect::<Option<_>>()?;
    if general[33] & 0xf != 0 {
        return Some(None);
    }
    const FLOATING: u64 = 336 / 4;
    let mut floating = Vec::with_capacity(528);
    for i in 0..32 {
        floating.extend(find(CORE | U128 | FLOATING + i * 4).unwrap_or(&[0; 16]));
    }
    for i in 0..2 {
        floating.extend(find(CORE | U32 | FLOATING + 128 + i).unwrap_or(&[0; 4]));
    }
    floating.resize(528, 0);
    Some(Some(Registers { first: general[0], general, call: -1, floating: Some(floating), thread_pointer: word(TPIDR_EL0)? }))
}

/// Processor { regs = 3: struct kvm_regs, sregs = 4: struct kvm_sregs, xsave = 5 }
fn x86_64(held: &[u8]) -> Option<Option<Registers>> {
    let word = |raw: &[u8], at: usize| raw.get(at..at + 8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes);
    let regs: Vec<u64> = (0..18).map(|i| word(wire::bytes(held, 3), i * 8)).collect::<Option<_>>()?;
    let sregs = wire::bytes(held, 4);
    // eight segments of 24 bytes: base, limit, selector
    let segment = |i: usize| Some((word(sregs, i * 24)?, u64::from(u16::from_le_bytes(sregs.get(i * 24 + 12..i * 24 + 14)?.try_into().ok()?))));
    let (cs, ds, es, fs, gs, ss) = (segment(0)?, segment(1)?, segment(2)?, segment(3)?, segment(4)?, segment(5)?);
    if cs.1 & 3 != 3 {
        return Some(None);
    }
    let [ax, bx, cx, dx, si, di, sp, bp, r8, r9, r10, r11, r12, r13, r14, r15, ip, flags] = regs[..].try_into().ok()?;
    let general = vec![r15, r14, r13, r12, bp, bx, r11, r10, r9, r8, ax, cx, dx, si, di, u64::MAX, ip, cs.1, flags, sp, ss.1, fs.0, gs.0, ds.1, es.1, fs.1, gs.1];
    let floating = wire::bytes(held, 5).get(..512).map(<[u8]>::to_vec);
    Some(Some(Registers { first: di, general, call: -1, floating, thread_pointer: fs.0 }))
}

/// Where each processor's page tables were, for the kernel's half of the addresses. arm64: TTBR1_EL1, and what it was
/// before the kernel took its own tables away from it to run a program (KPTI: arch/arm64/kernel/vmlinux.lds.S has the
/// two tables two pages apart). x86-64: CR3 of struct kvm_sregs, and the kernel's half of the same pair.
pub fn tables(state: &[u8], arch: Arch) -> Vec<u64> {
    const TTBR1_EL1: u64 = 0x6030_0000_0013_c101;
    wire::all(state, 4)
        .filter_map(|held| match arch {
            Arch::Arm64 => wire::all(held, 12).find(|r| wire::number(r, 1) == TTBR1_EL1).map(|r| wire::bytes(r, 2)),
            Arch::X86_64 => wire::bytes(held, 4).get(240..248),
        })
        .filter_map(|raw| Some(u64::from_le_bytes(raw.try_into().ok()?)))
        .flat_map(|at| match arch {
            Arch::Arm64 => [at & 0xffff_ffff_f000, (at & 0xffff_ffff_f000) + 0x2000],
            Arch::X86_64 => [at & 0xf_ffff_ffff_f000, at & 0xf_ffff_ffff_e000],
        })
        .collect()
}
