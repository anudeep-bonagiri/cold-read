//! Signs that a machine is not what it says it is. Each is read from outside, where nothing in the machine can
//! change what is seen.

use anyhow::Result;

use crate::kernel::Kernel;

impl Kernel {
    pub fn check(&self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for task in self.hidden()? {
            found.push(format!("process {} ({}) is not on the kernel's list of processes, and it exists", task.tgid, task.name));
        }
        const THREADS: [&str; 8] = ["kworker/", "ksoftirqd/", "migration/", "kthreadd", "rcu_", "kswapd", "jbd2/", "cpuhp/"];
        for task in self.processes()?.iter().filter(|t| t.mm != 0) {
            let Ok((_, program)) = self.program(task) else { continue };
            if THREADS.iter().any(|name| task.name.starts_with(name)) {
                found.push(format!("process {} calls itself {}, as a thread of the kernel, and runs {program}", task.pid, task.name));
            }
            if program.ends_with(" (deleted)") {
                found.push(format!("process {} ({}) runs a program that is no longer on the disk: {program}", task.pid, task.name));
            }
            for area in self.areas(task)?.iter().filter(|a| a.flags & 6 == 6) {
                found.push(format!("process {} ({}) has memory that is written to and run, at {:#x}", task.pid, task.name, area.start));
            }
        }
        // every call into the kernel goes by one table, and each of its rows is a function of the kernel's own
        let (table, first, last) = (self.symbol("sys_call_table")?, self.symbol("_stext")?, self.symbol("_etext")?);
        let end = self.name_after(table).unwrap_or(table);
        for (call, at) in (table..end).step_by(8).enumerate() {
            let to = self.u64(at)?;
            if to != 0 && !(first..last).contains(&to) {
                found.push(format!("call {call} into the kernel goes to {to:#x}, which is not the kernel's own code"));
            }
        }
        Ok(found)
    }
}
