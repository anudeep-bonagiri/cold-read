//! Where a thread is inside the kernel, unwound from memory, and what it waits for.

use anyhow::{Context, Result};

use crate::kernel::{Arch, Kernel};
use crate::process::Task;

const STACK: u64 = 16384;

impl Kernel {
    /// The return addresses of a thread that is not on a processor, from the innermost.
    pub fn kernel_stack(&self, thread: &Task) -> Result<Vec<u64>> {
        let bottom = self.get(thread.at, "task_struct", "stack")?;
        let within = |at: u64| at >= bottom && at + 16 <= bottom + STACK;
        match self.arch {
            Arch::Arm64 => {
                // every function of an arm64 kernel keeps a frame record: the caller's, and where it returns to
                let context = |name: &str| self.get(thread.at, "task_struct", &format!("thread.cpu_context.{name}"));
                let mask = self.kernel_signature();
                let (mut frame, mut out) = (context("fp")?, vec![context("pc")?]);
                while within(frame) && out.len() < 64 {
                    let to = self.u64(frame + 8)?;
                    if to == 0 {
                        break;
                    }
                    out.push(to | mask);
                    let next = self.u64(frame)?;
                    if next <= frame {
                        break;
                    }
                    frame = next;
                }
                Ok(out)
            }
            Arch::X86_64 => self.by_orc(self.get(thread.at, "task_struct", "thread.sp")?, within),
        }
    }

    /// The bits of a kernel address an arm64 processor puts its signature in, where it signs them.
    pub fn kernel_signature(&self) -> u64 {
        self.info.lines().find_map(|l| l.strip_prefix("NUMBER(KERNELPACMASK)=0x")).and_then(|v| u64::from_str_radix(v, 16).ok()).unwrap_or(0)
    }

    /// An x86-64 kernel keeps no frame pointers. It carries a table, made when it was built, of where the caller's
    /// frame is from every address of its code (ORC, arch/x86/kernel/unwind_orc.c): this follows it as the kernel does.
    fn by_orc(&self, mut sp: u64, within: impl Fn(u64) -> bool) -> Result<Vec<u64>> {
        let (first, last) = (self.symbol("__start_orc_unwind_ip")?, self.symbol("__stop_orc_unwind_ip")?);
        let rows = self.symbol("__start_orc_unwind")?;
        let count = last.saturating_sub(first) / 4;
        let address = |i: u64| -> Result<u64> {
            let at = first + i * 4;
            Ok(at.wrapping_add(self.u32(at)? as i32 as i64 as u64))
        };
        // what __switch_to_asm leaves: r15 r14 r13 r12 bx bp and the address it returns to (struct inactive_task_frame)
        let mut bp = self.u64(sp + 40)?;
        let mut out = vec![self.u64(sp + 48)?];
        sp += 56;
        while out.len() < 64 {
            let from = out[out.len() - 1] - 1;
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                if address(middle)? <= from { low = middle + 1 } else { high = middle }
            }
            let Some(row) = low.checked_sub(1) else { break };
            let mut raw = [0; 6];
            self.read(rows + row * 6, &mut raw)?;
            let (sp_more, bp_more) = (i64::from(i16::from_le_bytes([raw[0], raw[1]])), i64::from(i16::from_le_bytes([raw[2], raw[3]])));
            let (sp_from, bp_from, kind) = (raw[4] & 15, raw[4] >> 4, raw[5] & 7);
            const CALL: u8 = 2;
            if kind != CALL {
                break; // the end of the stack, or the registers of an interrupted program
            }
            let before = match sp_from {
                4 => bp.wrapping_add_signed(sp_more),
                5 => sp.wrapping_add_signed(sp_more),
                8 => self.u64(bp.wrapping_add_signed(sp_more))?,
                9 => self.u64(sp)?.wrapping_add_signed(sp_more),
                _ => break,
            };
            if !within(before - 8) && !within(before - 16) {
                break;
            }
            let to = self.u64(before - 8)?;
            match bp_from {
                1 => bp = self.u64(before.wrapping_add_signed(bp_more))?,
                4 => bp = self.u64(bp.wrapping_add_signed(bp_more))?,
                _ => {}
            }
            sp = before;
            out.push(to);
        }
        Ok(out)
    }

    /// The name of a call into the kernel, from the table the kernel itself goes by.
    pub fn call_name(&self, call: i64) -> Option<String> {
        let at = self.u64(self.symbol("sys_call_table").ok()? + u64::try_from(call).ok()?.checked_mul(8).filter(|o| *o < 8192)?).ok()?;
        let name = self.name_of(at)?.0;
        Some(["__arm64_sys_", "__x64_sys_", "__do_sys_"].iter().find_map(|p| name.strip_prefix(p)).unwrap_or(name).to_owned())
    }

    pub fn why(&self, process: &Task) -> Result<Vec<Waiting>> {
        let threads = self.threads(process)?;
        let tables = if process.mm == 0 { None } else { Some(self.tables_of(process.mm)?) };
        threads
            .iter()
            .map(|thread| {
                let on = self.on_processor(thread)?;
                let stack = if on.is_some() { Vec::new() } else { self.kernel_stack(thread)? };
                // a thread of the kernel has made no call: what is where a program's registers would be is not one's
                let registers = if process.mm == 0 { None } else { self.registers(thread).ok() };
                let call = registers.as_ref().filter(|r| r.call >= 0 && on.is_none()).and_then(|r| self.call_name(r.call));
                let mut waits = None;
                if let (Some("futex"), Some(registers), Some(tables)) = (call.as_deref(), &registers, tables) {
                    let (word, how) = match self.arch {
                        Arch::Arm64 => (registers.first, registers.general[1]),
                        Arch::X86_64 => (registers.general[14], registers.general[13]),
                    };
                    let mut lock = [0; 20];
                    let owner = self.read_in(tables, word, &mut lock).ok().and_then(|()| owner_of(&lock, how));
                    let owner = owner.and_then(|o| threads.iter().find(|t| t.inside == o && t.pid != thread.pid)).map(|t| t.pid);
                    waits = Some((word, owner));
                }
                Ok(Waiting { thread: thread.clone(), processor: on, call, stack, lock: waits })
            })
            .collect()
    }

    /// The processor a thread was on when the machine was frozen.
    pub fn on_processor(&self, thread: &Task) -> Result<Option<usize>> {
        Ok(self.current()?.iter().position(|at| *at == thread.at))
    }

    /// What each processor was at.
    pub fn current(&self) -> Result<Vec<u64>> {
        let offsets = self.symbol("__per_cpu_offset")?;
        let own = match self.arch {
            Arch::Arm64 => self.symbol("__entry_task")?,
            // 6.2 to 6.14 keep it first in a struct of what a processor needs most
            Arch::X86_64 => self.symbol("current_task").or_else(|_| self.symbol("pcpu_hot"))?,
        };
        let count = self.u32(self.symbol("nr_cpu_ids")?).context("the number of processors")?.min(4096);
        (0..u64::from(count)).map(|cpu| Ok(self.u64(self.u64(offsets + cpu * 8)?.wrapping_add(own)).unwrap_or(0))).collect()
    }
}

/// Who holds the lock that a thread sleeps on, where what it sleeps on is a mutex of glibc's (struct
/// __pthread_mutex_s: lock, count, owner, users, kind). A word that is something else has other numbers around it, so
/// all of them have to be what they are in a mutex that is held and waited for.
fn owner_of(mutex: &[u8; 20], how: u64) -> Option<u32> {
    const WAIT: u64 = 0;
    const WAIT_BITSET: u64 = 9;
    let word = |i: usize| u32::from_le_bytes([mutex[i], mutex[i + 1], mutex[i + 2], mutex[i + 3]]);
    let (lock, count, owner, users, kind) = (word(0), word(4), word(8), word(12), word(16));
    // normal, recursive, error-checking or adaptive, and whether it may be elided or is shared
    let kinds = kind & !(0x100 | 0x200 | 0x80);
    let counted = if kinds == 1 { count >= 1 } else { count == 0 };
    let waits = [WAIT, WAIT_BITSET].contains(&(how & 0x7f));
    (waits && lock == 2 && owner != 0 && (1..1 << 16).contains(&users) && kinds <= 3 && counted).then_some(owner)
}

pub struct Waiting {
    pub thread: Task,
    pub processor: Option<usize>,
    pub call: Option<String>,
    pub stack: Vec<u64>,
    /// The futex it sleeps on, and the thread that holds the lock it is part of, where that is a glibc mutex.
    pub lock: Option<(u64, Option<u32>)>,
}

/// Threads that wait for each other in a ring.
pub fn ring(waiting: &[Waiting]) -> Option<Vec<&Waiting>> {
    let next = |of: &Waiting| of.lock.and_then(|(_, owner)| waiting.iter().find(|w| Some(w.thread.pid) == owner));
    waiting.iter().find_map(|first| {
        let mut ring = vec![first];
        while let Some(more) = next(ring[ring.len() - 1]) {
            if more.thread.pid == first.thread.pid {
                return Some(ring);
            }
            if ring.len() > waiting.len() {
                return None;
            }
            ring.push(more);
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::owner_of;

    fn words(all: [u32; 5]) -> [u8; 20] {
        all.map(u32::to_le_bytes).concat().try_into().expect("20 bytes")
    }

    #[test]
    fn only_a_mutex_has_an_owner() {
        assert_eq!(owner_of(&words([2, 0, 74, 1, 0]), 128), Some(74));
        assert_eq!(owner_of(&words([2, 3, 74, 1, 1]), 128), Some(74), "held three times over by one thread");
        assert_eq!(owner_of(&words([0, 0, 74, 1, 0]), 128), None, "a word that is not a lock somebody waits for");
        assert_eq!(owner_of(&words([2, 9, 74, 1, 0]), 128), None, "a counter where a mutex has none");
        assert_eq!(owner_of(&words([2, 0, 74, 1, 0x7000]), 128), None, "no kind of mutex");
        assert_eq!(owner_of(&words([2, 0, 74, 1, 0]), 128 | 1), None, "a call that wakes and does not wait");
    }
}
