//! Writes a core file of a process of the frozen machine, in the form the kernel itself writes when a program
//! crashes, so that gdb, lldb, pystack and the rest read it as they read any other.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::kernel::{Arch, Kernel};
use crate::memory::PAGE;
use crate::process::{Area, EXEC, READ, Task, WRITE};

/// A thread's registers as its program last had them.
#[derive(Debug, Clone)]
pub struct Registers {
    /// arm64: x0 to x30, sp, pc, pstate. x86-64: r15 to ss as `struct user_regs_struct` has them.
    pub general: Vec<u64>,
    pub call: i64,
    /// arm64: the first argument of the call, which its answer is written over in `general`.
    pub first: u64,
    pub floating: Option<Vec<u8>>,
    pub thread_pointer: u64,
}

pub struct Written {
    pub threads: usize,
    pub bytes: u64,
    /// Bytes of areas whose pages are nowhere in the machine's memory: never read from their file, or swapped out.
    pub missing: u64,
}

const STACK: u64 = 16384;

impl Kernel {
    /// Where the kernel put a thread's registers when it came in from its program: the top of its kernel stack.
    pub fn registers(&self, thread: &Task) -> Result<Registers> {
        if let (Some(state), Some(processor)) = (&self.state, self.on_processor(thread)?) {
            if let Some(held) = crate::processor::registers(state, processor, self.arch) {
                return Ok(held);
            }
        }
        let stack = self.get(thread.at, "task_struct", "stack")?;
        let size = self.types.size("pt_regs")?;
        let mut at = stack + STACK - size;
        let mut raw = vec![0; size as usize];
        self.read(at, &mut raw).context("the thread's kernel stack is not mapped")?;
        // an x86-64 kernel built for FRED leaves 16 bytes above them; a program's code segment tells the two apart
        if self.arch == Arch::X86_64 && raw[136..144] != 0x33u64.to_le_bytes() {
            at -= 16;
            self.read(at, &mut raw)?;
        }
        let words: Vec<u64> = raw.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or_default())).collect();
        match self.arch {
            Arch::Arm64 => {
                let floating = self.at("task_struct", "thread.uw.fpsimd_state").ok().and_then(|(offset, _)| {
                    let mut state = vec![0; 528];
                    self.read(thread.at + offset, &mut state).ok().map(|()| state)
                });
                Ok(Registers {
                    general: words[..34].to_vec(),
                    call: i64::from(self.get(at, "pt_regs", "syscallno")? as u32 as i32),
                    first: self.get(at, "pt_regs", "orig_x0")?,
                    floating,
                    thread_pointer: self.get(thread.at, "task_struct", "thread.uw.tp_value")?,
                })
            }
            Arch::X86_64 => {
                let mut general = words[..21].to_vec();
                let call = general[15] as i64;
                let base = self.get(thread.at, "task_struct", "thread.fsbase")?;
                general.extend([base, self.get(thread.at, "task_struct", "thread.gsbase")?]);
                for name in ["ds", "es", "fsindex", "gsindex"] {
                    general.push(self.get(thread.at, "task_struct", &format!("thread.{name}")).unwrap_or(0));
                }
                // the state of the floating point unit is after the task itself, behind a pointer
                let floating = self.floating(thread).ok();
                Ok(Registers { first: general[14], general, call, floating, thread_pointer: base })
            }
        }
    }

    fn floating(&self, thread: &Task) -> Result<Vec<u8>> {
        let state = match self.get(thread.at, "task_struct", "thread.fpu.fpstate") {
            Ok(state) => state,
            Err(_) => self.get(thread.at + self.types.size("task_struct")?, "fpu", "fpstate")?,
        };
        let mut raw = vec![0; 512];
        self.read(state + self.at("fpstate", "regs")?.0, &mut raw)?;
        Ok(raw)
    }

    pub fn write_core(&self, process: &Task, to: &Path) -> Result<Written> {
        ensure!(process.mm != 0, "{} ({}) is a thread of the kernel: it has no memory of its own", process.name, process.pid);
        let tables = self.tables_of(process.mm)?;
        let areas = self.areas(process)?;
        let mut threads = self.threads(process)?;
        // a debugger takes the first for the one to look at
        threads.sort_by_key(|t| (t.pid != process.pid, t.pid));

        let mut notes = Vec::new();
        for (i, thread) in threads.iter().enumerate() {
            let registers = self.registers(thread).with_context(|| format!("thread {} ({})", thread.pid, thread.name))?;
            note(&mut notes, "CORE", 1, &self.status(process, thread, &registers));
            if i == 0 {
                note(&mut notes, "CORE", 3, &self.about(process)?);
                note(&mut notes, "CORE", 6, &self.auxiliary(process)?);
                note(&mut notes, "CORE", 0x4649_4c45, &files(&areas));
            }
            if let Some(floating) = &registers.floating {
                note(&mut notes, "CORE", 2, floating);
            }
            if self.arch == Arch::Arm64 {
                note(&mut notes, "LINUX", 0x401, &registers.thread_pointer.to_le_bytes());
            }
        }

        // pages that are here are written; a stretch that is not is said to be left out, so that a debugger looks in
        // the program's own file and is never shown zeros in place of code
        let mut parts: Vec<(u64, u64, u64, bool)> = Vec::new();
        const NOT_MEMORY: u64 = 0x4000 | 0x400; // VM_IO, VM_PFNMAP
        for area in areas.iter().filter(|a| a.flags & NOT_MEMORY == 0) {
            let mut page = area.start;
            while page < area.end {
                let here = area.flags & 7 != 0 && self.has_page(tables, area, page);
                match parts.last_mut() {
                    Some((start, end, flags, had)) if *end == page && *had == here && *flags == area.flags && *start >= area.start => *end += PAGE,
                    _ => parts.push((page, page + PAGE, area.flags, here)),
                }
                page += PAGE;
            }
        }
        ensure!(parts.len() < 0xfff0, "{} parts of memory are more than a core file has room for", parts.len());

        let mut out = BufWriter::with_capacity(1 << 20, File::create(to).with_context(|| format!("cannot write {}", to.display()))?);
        let headers = 64 + 56 * (parts.len() as u64 + 1);
        let machine: u16 = if self.arch == Arch::Arm64 { 183 } else { 62 };
        let mut head = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        for half in [4u16, machine] {
            head.extend(half.to_le_bytes());
        }
        head.extend(1u32.to_le_bytes());
        for word in [0u64, 64, 0] {
            head.extend(word.to_le_bytes());
        }
        head.extend(0u32.to_le_bytes());
        for half in [64u16, 56, parts.len() as u16 + 1, 0, 0, 0] {
            head.extend(half.to_le_bytes());
        }
        out.write_all(&head)?;
        let mut header = |kind: u32, flags: u32, at: u64, address: u64, in_file: u64, size: u64, align: u64| {
            let mut raw = Vec::with_capacity(56);
            raw.extend(kind.to_le_bytes());
            raw.extend(flags.to_le_bytes());
            for word in [at, address, 0, in_file, size, align] {
                raw.extend(word.to_le_bytes());
            }
            out.write_all(&raw)
        };
        header(4, 0, headers, 0, notes.len() as u64, 0, 4)?;
        let first = (headers + notes.len() as u64).next_multiple_of(PAGE);
        let (mut at, mut missing) = (first, 0);
        for (start, end, flags, here) in &parts {
            let elf = (if flags & READ != 0 { 4 } else { 0 }) | (if flags & WRITE != 0 { 2 } else { 0 }) | (if flags & EXEC != 0 { 1 } else { 0 });
            let size = end - start;
            header(1, elf, at, *start, if *here { size } else { 0 }, size, PAGE)?;
            if *here { at += size } else if flags & 7 != 0 { missing += size }
        }
        out.write_all(&notes)?;
        out.seek(SeekFrom::Start(first))?;
        let mut area = areas.iter().peekable();
        for (start, end, _, _) in parts.iter().filter(|(.., here)| *here) {
            while area.peek().is_some_and(|a| a.end <= *start) {
                area.next();
            }
            let area = area.peek().context("a part outside every area")?;
            for page in (*start..*end).step_by(PAGE as usize) {
                let bytes = self.user_page(tables, area, page).with_context(|| format!("the page at {page:#x} is gone"))?;
                if bytes.iter().all(|b| *b == 0) { out.seek_relative(PAGE as i64)? } else { out.write_all(&bytes)? }
            }
        }
        out.into_inner()?.set_len(at)?;
        Ok(Written { threads: threads.len(), bytes: at, missing })
    }

    fn has_page(&self, tables: u64, area: &Area, page: u64) -> bool {
        self.translate(tables, page).is_some() || self.user_page(tables, area, page).is_some()
    }

    /// NT_PRSTATUS: who the thread is, and its registers. Its numbers are those of its own pid namespace, as in a core
    /// file the kernel writes: they are what the program's own memory calls its threads by.
    fn status(&self, process: &Task, thread: &Task, registers: &Registers) -> Vec<u8> {
        let mut raw = vec![0; 112];
        raw[32..36].copy_from_slice(&thread.inside.to_le_bytes());
        raw[40..44].copy_from_slice(&process.inside.to_le_bytes());
        for word in &registers.general {
            raw.extend(word.to_le_bytes());
        }
        raw.extend(u64::from(registers.floating.is_some()).to_le_bytes());
        raw
    }

    fn about(&self, process: &Task) -> Result<Vec<u8>> {
        let mut raw = vec![0; 136];
        raw[1] = process.state as u8;
        raw[2] = u8::from(process.state == 'Z');
        raw[16..20].copy_from_slice(&process.uid.to_le_bytes());
        raw[24..28].copy_from_slice(&process.inside.to_le_bytes());
        let name = process.name.as_bytes();
        raw[40..40 + name.len().min(15)].copy_from_slice(&name[..name.len().min(15)]);
        let command = self.command(process).unwrap_or_default().join(" ");
        let command = command.as_bytes();
        raw[56..56 + command.len().min(79)].copy_from_slice(&command[..command.len().min(79)]);
        Ok(raw)
    }

    fn auxiliary(&self, process: &Task) -> Result<Vec<u8>> {
        let (offset, size) = self.at("mm_struct", "saved_auxv")?;
        let mut raw = vec![0; size as usize];
        self.read(process.mm + offset, &mut raw)?;
        let end = raw.chunks_exact(16).position(|pair| pair[..8] == [0; 8]).map_or(raw.len(), |i| (i + 1) * 16);
        raw.truncate(end);
        Ok(raw)
    }
}

fn files(areas: &[Area]) -> Vec<u8> {
    let named: Vec<(&Area, &str)> = areas.iter().filter_map(|a| Some((a, a.path.as_deref()?))).collect();
    let mut raw = Vec::new();
    for word in [named.len() as u64, PAGE] {
        raw.extend(word.to_le_bytes());
    }
    for (area, _) in &named {
        for word in [area.start, area.end, area.offset / PAGE] {
            raw.extend(word.to_le_bytes());
        }
    }
    for (_, path) in &named {
        raw.extend(path.as_bytes());
        raw.push(0);
    }
    raw
}

fn note(out: &mut Vec<u8>, name: &str, kind: u32, what: &[u8]) {
    for word in [name.len() as u32 + 1, what.len() as u32, kind] {
        out.extend(word.to_le_bytes());
    }
    for part in [name.as_bytes(), what] {
        out.extend(part);
        let end = if part.len() == name.len() && part == name.as_bytes() { 1 } else { 0 };
        out.extend(std::iter::repeat_n(0, end));
        out.resize(out.len().next_multiple_of(4), 0);
    }
}
