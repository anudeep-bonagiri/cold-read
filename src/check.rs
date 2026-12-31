//! Signs that a machine is not what it says it is. Each is read from outside: no program in the machine can change
//! what is seen here, and a kernel that was taken over can lie only by changing its own memory, which is what is read.

use anyhow::{Context, Result};

use crate::kernel::{Arch, Kernel};
use crate::process::Task;

impl Kernel {
    pub fn check(&self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        match self.hidden() {
            Ok(hidden) => found.extend(hidden.iter().map(|task| format!("process {} ({}) is not on the kernel's list of processes, and it exists", task.tgid, task.name))),
            Err(error) => found.push(format!("the kernel's processes by number do not hold together: {error:#}")),
        }
        for task in self.processes()?.iter().filter(|t| t.mm != 0) {
            // one that is broken is a sign itself, and the rest are still looked at
            if let Err(error) = self.look_at(task, &mut found) {
                found.push(format!("process {} ({}) cannot be read whole: {error:#}", task.pid, task.name));
            }
        }
        match self.diverted() {
            Ok(calls) => found.extend(calls),
            Err(error) => found.push(format!("the kernel's calls cannot be read: {error:#}")),
        }
        Ok(found)
    }

    fn look_at(&self, task: &Task, found: &mut Vec<String>) -> Result<()> {
        const THREADS: [&str; 8] = ["kworker/", "ksoftirqd/", "migration/", "kthreadd", "rcu_", "kswapd", "jbd2/", "cpuhp/"];
        if self.get(task.mm, "mm_struct", "exe_file")? != 0 {
            let (_, program) = self.program(task)?;
            if THREADS.iter().any(|name| task.name.starts_with(name)) {
                found.push(format!("process {} calls itself {}, as a thread of the kernel, and runs {program}", task.pid, task.name));
            }
            if program.ends_with(" (deleted)") {
                found.push(format!("process {} ({}) runs a program that is no longer on the disk: {program}", task.pid, task.name));
            }
        }
        for area in self.areas(task)?.iter().filter(|a| a.flags & 6 == 6) {
            found.push(format!("process {} ({}) has memory that is written to and run, at {:#x}", task.pid, task.name, area.start));
        }
        Ok(())
    }

    /// Calls into the kernel that go somewhere else than to the kernel's own function for them.
    fn diverted(&self) -> Result<Vec<String>> {
        let (first, last) = (self.symbol("_stext")?, self.symbol("_etext")?);
        let mut found = Vec::new();
        // arm64 goes by a table. x86-64 has one too and no longer uses it (arch/x86/entry/syscall_64.c, from 6.9 on)
        if self.arch == Arch::Arm64 || self.symbol("x64_sys_call").is_err() {
            let table = self.symbol("sys_call_table")?;
            let end = self.name_after(table).unwrap_or(table).min(table + 8192);
            for (call, at) in (table..end).step_by(8).enumerate() {
                let to = self.u64(at)?;
                if to != 0 && !(first..last).contains(&to) {
                    found.push(format!("call {call} into the kernel goes to {to:#x}, which is not the kernel's own code"));
                }
            }
        }
        // and either way a function can be made to jump away at its first instruction, as the kernel's tracer does it
        let prefix = if self.arch == Arch::Arm64 { "__arm64_sys_" } else { "__x64_sys_" };
        for (at, name) in self.names(prefix) {
            let mut code = [0; 16];
            self.read(at, &mut code).with_context(|| format!("{name} is not mapped"))?;
            let Some(to) = jump(self.arch, at, &code) else { continue };
            let known = self.name_of(to).map_or("?", |(name, _)| name);
            if !(first..last).contains(&to) || known.starts_with("ftrace_") {
                found.push(format!("the kernel's call {} is diverted to {known} at {to:#x}: something traces it, or stands in for it", name.trim_start_matches(prefix)));
            }
        }
        Ok(found)
    }
}

/// Where the first instructions of a function jump to, before it does anything of its own.
fn jump(arch: Arch, at: u64, code: &[u8; 16]) -> Option<u64> {
    match arch {
        // endbr64, then a call or a jump: e8 or e9 and how far from the next instruction
        Arch::X86_64 => {
            let skip = if code[..4] == [0xf3, 0x0f, 0x1e, 0xfa] { 4 } else { 0 };
            let far = i32::from_le_bytes(code[skip + 1..skip + 5].try_into().ok()?);
            matches!(code[skip], 0xe8 | 0xe9).then(|| (at + skip as u64 + 5).wrapping_add_signed(i64::from(far)))
        }
        // mov x9, x30 and bl, where the compiler left room for the two
        Arch::Arm64 => {
            let words: Vec<u32> = code.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
            let i = words.windows(2).position(|w| w[0] == 0xaa1e_03e9 && w[1] >> 26 == 0b10_0101)?;
            let far = i64::from((words[i + 1] << 6) as i32 >> 4);
            Some((at + (i as u64 + 1) * 4).wrapping_add_signed(far))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_that_was_made_to_jump_away_is_told_from_one_that_was_not() {
        let traced = [0xf3, 0x0f, 0x1e, 0xfa, 0xe8, 0x10, 0, 0, 0, 0x55, 0, 0, 0, 0, 0, 0];
        assert_eq!(jump(Arch::X86_64, 0x1000, &traced), Some(0x1019));
        let left = [0xf3, 0x0f, 0x1e, 0xfa, 0x0f, 0x1f, 0x44, 0, 0, 0x55, 0, 0, 0, 0, 0, 0];
        assert_eq!(jump(Arch::X86_64, 0x1000, &left), None);
        let words = |w: [u32; 4]| -> [u8; 16] { w.map(u32::to_le_bytes).concat().try_into().expect("16 bytes") };
        assert_eq!(jump(Arch::Arm64, 0x1000, &words([0xd503_245f, 0xaa1e_03e9, 0x97ff_ffff, 0])), Some(0x1004));
        assert_eq!(jump(Arch::Arm64, 0x1000, &words([0xd503_245f, 0xd503_201f, 0xd503_201f, 0])), None);
    }
}
