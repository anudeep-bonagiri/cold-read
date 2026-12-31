//! Writes a core file of a process of the frozen machine, in the form the kernel itself writes when a program
//! crashes, so that gdb, lldb, pystack and the rest read it as they read any other.

use std::io::{Seek, SeekFrom, Write};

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
    /// How long the file is: what comes last of it may be zeros that were only passed over.
    pub length: u64,
}

const STACK: u64 = 16384;

impl Kernel {
    /// Where the kernel put a thread's registers when it came in from its program: the top of its kernel stack.
    pub fn registers(&self, thread: &Task) -> Result<Registers> {
        if let (Some(state), Some(processor)) = (&self.state, self.on_processor(thread)?) {
            if let (held, true) = crate::processor::registers(state, processor, self.arch)? {
                return Ok(held);
            }
        }
        let stack = self.get(thread.at, "task_struct", "stack")?;
        let size = self.types.size("pt_regs")?;
        let mut at = stack + STACK - size;
        let mut raw = vec![0; size as usize];
        self.read(at, &mut raw).context("the thread's kernel stack is not mapped")?;
        if self.arch == Arch::X86_64 {
            // an x86-64 kernel built for FRED leaves 16 bytes above them; a program's code segment tells the two apart
            const PROGRAM: [u8; 2] = [0x33, 0];
            const OF_32_BITS: [u8; 2] = [0x23, 0];
            if ![PROGRAM, OF_32_BITS].contains(&[raw[136], raw[137]]) {
                at -= 16;
                self.read(at, &mut raw)?;
            }
            ensure!(raw[136..138] != OF_32_BITS, "a 32-bit program, whose registers this does not read");
            ensure!(raw[136..138] == PROGRAM, "no registers of a program are on the thread's kernel stack");
        } else {
            const TIF_32BIT: u64 = 22;
            ensure!(self.get(thread.at, "task_struct", "thread_info.flags")? >> TIF_32BIT & 1 == 0, "a 32-bit program, whose registers this does not read");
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

    pub fn write_core(&self, process: &Task, out: &mut (impl Write + Seek)) -> Result<Written> {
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
                // which bits of a return address are its signature (NT_ARM_PAC_MASK), where the processor signs them
                if self.kernel_signature() != 0 {
                    let bits = 64 - self.said("NUMBER", "TCR_EL1_T1SZ").unwrap_or(16);
                    let mask = ((1u64 << 55) - 1) & !((1u64 << bits.clamp(1, 55)) - 1);
                    note(&mut notes, "LINUX", 0x406, &[mask.to_le_bytes(), mask.to_le_bytes()].concat());
                }
            }
        }

        // pages that are here are written; a stretch that is not is said to be left out, so that a debugger looks in
        // the program's own file and is never shown zeros in place of code
        struct Part {
            start: u64,
            end: u64,
            flags: u64,
            pages: Vec<u64>,
        }
        let mut parts: Vec<Part> = Vec::new();
        let mut held = 0;
        const NOT_MEMORY: u64 = 0x4000 | 0x400; // VM_IO, VM_PFNMAP
        for area in areas.iter().filter(|a| a.flags & NOT_MEMORY == 0) {
            let first = parts.len();
            let mut at = area.start;
            let pages = if area.flags & 7 == 0 { Vec::new() } else { self.pages_of(tables, area)? };
            held += pages.len() as u64;
            ensure!(held <= self.memory.size() / PAGE * 4 + (1 << 20), "more pages than a process of this machine can have");
            for (address, page) in pages {
                if address > at {
                    parts.push(Part { start: at, end: address, flags: area.flags, pages: Vec::new() });
                }
                match parts[first..].last_mut() {
                    Some(part) if part.end == address && !part.pages.is_empty() => {
                        part.pages.push(page);
                        part.end += PAGE;
                    }
                    _ => parts.push(Part { start: address, end: address + PAGE, flags: area.flags, pages: vec![page] }),
                }
                at = address + PAGE;
            }
            if at < area.end {
                parts.push(Part { start: at, end: area.end, flags: area.flags, pages: Vec::new() });
            }
        }

        // more headers than the ELF header can count are counted in the first section header, as the kernel does it
        const MOST: usize = 0xffff;
        let count = parts.len() + 1;
        let many = count >= MOST;
        let headers = 64 + 56 * count as u64;
        let first = (headers + notes.len() as u64).next_multiple_of(PAGE);
        let end = first + parts.iter().map(|p| p.pages.len() as u64 * PAGE).sum::<u64>();
        out.write_all(&elf(self.arch, count.min(MOST) as u16, if many { end } else { 0 }, u16::from(many)))?;
        out.write_all(&header(4, 0, [headers, 0, 0, notes.len() as u64, 0, 4]))?;
        let (mut at, mut missing) = (first, 0);
        for part in &parts {
            let elf_flags = (if part.flags & READ != 0 { 4 } else { 0 }) | (if part.flags & WRITE != 0 { 2 } else { 0 }) | (if part.flags & EXEC != 0 { 1 } else { 0 });
            let here = part.pages.len() as u64 * PAGE;
            out.write_all(&header(1, elf_flags, [at, part.start, 0, here, part.end - part.start, PAGE]))?;
            at += here;
            missing += if here == 0 && part.flags & 7 != 0 { part.end - part.start } else { 0 };
        }
        out.write_all(&notes)?;
        out.seek(SeekFrom::Start(first))?;
        for page in parts.iter().flat_map(|part| &part.pages) {
            let mut bytes = [0; PAGE as usize];
            self.memory.read(*page, &mut bytes)?;
            if bytes == [0; PAGE as usize] { out.seek_relative(PAGE as i64)? } else { out.write_all(&bytes)? }
        }
        if many {
            let mut section = [0; 64];
            section[32..40].copy_from_slice(&1u64.to_le_bytes());
            section[44..48].copy_from_slice(&(count as u32).to_le_bytes());
            out.write_all(&section)?;
        }
        out.flush()?;
        Ok(Written { threads: threads.len(), bytes: end - first, missing, length: end + if many { 64 } else { 0 } })
    }

    /// The whole memory as the crash dump a kernel leaves of itself (/proc/vmcore), which drgn and crash read: a note
    /// with the registers of each processor, one with the kernel's page about itself, and the memory by its physical
    /// addresses. What the machine never wrote takes no room on the disk.
    pub fn write_dump(&self, out: &mut (impl Write + Seek)) -> Result<u64> {
        let mut notes = Vec::new();
        for (cpu, at) in self.current()?.into_iter().enumerate() {
            let Some(state) = self.state.as_deref().filter(|state| cpu < crate::processor::processors(state)) else { break };
            let (registers, _) = crate::processor::registers(state, cpu, self.arch)?;
            let pid = self.get(at, "task_struct", "pid").unwrap_or(0) as u32;
            let mut raw = vec![0; 112];
            raw[32..36].copy_from_slice(&pid.to_le_bytes());
            raw.extend(registers.general.iter().flat_map(|word| word.to_le_bytes()));
            raw.extend(0u64.to_le_bytes());
            note(&mut notes, "CORE", 1, &raw);
        }
        note(&mut notes, "VMCOREINFO", 0, format!("{}\n", self.info).as_bytes());
        // the kernel's own address for all of the machine's memory
        let linear = match self.arch {
            Arch::X86_64 => self.u64(self.symbol("page_offset_base")?)?,
            Arch::Arm64 => {
                let bits = self.said("NUMBER", "VA_BITS").context("the kernel does not say how long its addresses are")?;
                let from = self.info.lines().find_map(|l| l.strip_prefix("NUMBER(PHYS_OFFSET)=0x")).and_then(|v| u64::from_str_radix(v, 16).ok()).context("the kernel does not say where its memory begins")?;
                (u64::MAX << bits.clamp(36, 52)).wrapping_sub(from)
            }
        };
        let mut parts: Vec<_> = self.memory.stretches.iter().filter(|s| s.size > 0).map(|s| (s.offset, linear.wrapping_add(s.at), s.at, s.size)).collect();
        // and the kernel's image, which has addresses of its own: whoever reads the dump needs its page tables first
        let image = self.symbol("_stext")? & !(PAGE - 1);
        let at = self.translate(self.tables, image).context("the kernel's image is not mapped")?;
        parts.insert(0, (self.memory.offset_of(at).context("the kernel's image is not in the memory")?, image, at, (self.symbol("_end")? - image).next_multiple_of(PAGE)));
        let headers = 64 + 56 * (parts.len() as u64 + 1);
        let first = (headers + notes.len() as u64).next_multiple_of(PAGE);
        out.write_all(&elf(self.arch, parts.len() as u16 + 1, 0, 0))?;
        out.write_all(&header(4, 0, [headers, 0, 0, notes.len() as u64, notes.len() as u64, 4]))?;
        for (offset, address, at, size) in parts {
            out.write_all(&header(1, 7, [first + offset, address, at, size, size, PAGE]))?;
        }
        out.write_all(&notes)?;
        let mut bytes = vec![0; 1 << 20];
        for (from, size) in self.memory.held() {
            out.seek(SeekFrom::Start(first + from))?;
            for at in (from..from + size).step_by(bytes.len()) {
                let part = &mut bytes[..(from + size - at).min(1 << 20) as usize];
                self.memory.read_offset(at, part)?;
                out.write_all(part)?;
            }
        }
        out.flush()?;
        Ok(first + self.memory.size())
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

/// The head of an ELF core file with `count` program headers behind it, and with sections, if any, at `sections`.
fn elf(arch: Arch, count: u16, sections: u64, how_many: u16) -> Vec<u8> {
    let machine: u16 = if arch == Arch::Arm64 { 183 } else { 62 };
    let mut head = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    head.extend([4u16, machine].iter().flat_map(|half| half.to_le_bytes()));
    head.extend(1u32.to_le_bytes());
    head.extend([0u64, 64, sections].iter().flat_map(|word| word.to_le_bytes()));
    head.extend(0u32.to_le_bytes());
    head.extend([64u16, 56, count, if how_many > 0 { 64 } else { 0 }, how_many, 0].iter().flat_map(|half| half.to_le_bytes()));
    head
}

/// A program header. `words`: where in the file, address, physical address, size in the file, size, alignment.
fn header(kind: u32, flags: u32, words: [u64; 6]) -> Vec<u8> {
    [kind, flags].iter().flat_map(|half| half.to_le_bytes()).chain(words.iter().flat_map(|word| word.to_le_bytes())).collect()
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
