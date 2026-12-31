//! Finds the guest's kernel in nothing but its memory: where it is, its symbols, its page tables.

use std::cell::RefCell;
use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};

use crate::btf::Btf;
use crate::memory::{Memory, PAGE, Stretch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Arm64,
}

pub struct Kernel {
    pub memory: Memory,
    /// What virtax saved of the machine's processors, where it is known.
    pub state: Option<Vec<u8>>,
    pub arch: Arch,
    pub release: String,
    pub types: Btf,
    /// The page of `NAME=value` lines a kernel keeps for whoever reads its memory after a crash.
    pub info: String,
    pub tables: u64,
    pub levels: u32,
    symbols: HashMap<String, u64>,
    sorted: Vec<(u64, String)>,
    pages: RefCell<HashMap<(u64, u64), u64>>,
    fields: RefCell<HashMap<(String, String), (u64, u64)>>,
}

const HEAD: &[u8] = b"OSRELEASE=";

fn line<'a>(info: &'a str, name: &str) -> Option<&'a str> {
    info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
}

fn hex(text: &str) -> Option<u64> {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).ok()
}

impl Kernel {
    /// `types` is asked for the layouts of the kernel found, unless the kernel carries its own.
    pub fn find(mut memory: Memory, types: impl Fn(&str, Arch) -> Result<Btf>) -> Result<Self> {
        let info = Self::info(&memory)?;
        let release = line(&info, "OSRELEASE").unwrap_or_default().to_owned();
        let symbol = |name: &str| line(&info, &format!("SYMBOL({name})")).and_then(hex);
        let number = |name: &str| line(&info, &format!("NUMBER({name})")).and_then(|v| if v.starts_with("0x") { hex(v) } else { v.parse::<i64>().ok().map(|v| v as u64) });
        let size = memory.size();
        let tables = symbol("swapper_pg_dir").context("the kernel does not say where its page tables are")?;
        // Where virtax puts a machine's memory: worker/vmm/src/vm/arch/*/layout.rs
        let (arch, stretches, levels, root) = if let Some(shift) = number("kimage_voffset") {
            let ram = 0x8000_0000;
            let bits = 64 - number("TCR_EL1_T1SZ").unwrap_or(16);
            (Arch::Arm64, vec![Stretch { at: ram, size, offset: 0 }], if bits > 48 { 5 } else { 4 }, tables.wrapping_sub(shift))
        } else if let Some(base) = number("phys_base") {
            let low = size.min(0xc000_0000);
            let mut stretches = vec![Stretch { at: 0, size: low, offset: 0 }];
            if size > low {
                stretches.push(Stretch { at: 1 << 32, size: size - low, offset: low });
            }
            let five = line(&info, "NUMBER(pgtable_l5_enabled)") == Some("1");
            (Arch::X86_64, stretches, if five { 5 } else { 4 }, tables.wrapping_sub(0xffff_ffff_8000_0000).wrapping_add(base))
        } else {
            bail!("a kernel of an architecture this does not read");
        };
        memory.stretches = stretches;
        let mut kernel = Self {
            memory, state: None, arch, release, info, levels, tables: root,
            types: Btf::parse(&[&[0x9f, 0xeb, 1, 0, 24, 0, 0, 0][..], &[0; 24]].concat())?,
            symbols: HashMap::new(), sorted: Vec::new(), pages: RefCell::default(), fields: RefCell::default(),
        };
        kernel.read_symbols().context("cannot read the kernel's symbol table")?;
        kernel.types = match kernel.own_types() {
            Some(own) => own?,
            None => types(&kernel.release, arch)?,
        };
        Ok(kernel)
    }

    fn info(memory: &Memory) -> Result<String> {
        const AT_ONCE: usize = 4 << 20;
        let mut bytes = vec![0; AT_ONCE];
        for (from, length) in memory.held() {
            let mut at = from;
            while at < from + length {
                let part = &mut bytes[..(from + length - at).min(AT_ONCE as u64) as usize];
                memory.read_offset(at, part)?;
                for (i, page) in part.chunks(PAGE as usize).enumerate() {
                    // the kernel's own copy of the words in its image has a format in place of the release
                    if page.starts_with(HEAD) && page.get(HEAD.len()).is_some_and(u8::is_ascii_digit) {
                        let end = page.iter().position(|b| *b == 0).unwrap_or(page.len());
                        memory.found.set(Some(at + i as u64 * PAGE));
                        return Ok(String::from_utf8_lossy(&page[..end]).into_owned());
                    }
                }
                at += part.len() as u64;
            }
        }
        bail!("no Linux kernel is found in this memory: the machine has not booted yet, or its kernel was built without CONFIG_VMCORE_INFO")
    }

    fn read_symbols(&mut self) -> Result<()> {
        let at = |name: &str| line(&self.info, &format!("SYMBOL({name})")).and_then(hex).with_context(|| format!("the kernel does not name {name}"));
        let count = self.u32(at("kallsyms_num_syms")?)? as usize;
        ensure!((1000..10_000_000).contains(&count), "{count} symbols cannot be right");
        let base = at("kallsyms_relative_base").and_then(|at| self.u64(at)).or_else(|_| at("_stext"))?;
        let mut offsets = vec![0; count * 4];
        self.read(at("kallsyms_offsets")?, &mut offsets)?;
        let mut index = [0; 512];
        self.read(at("kallsyms_token_index")?, &mut index)?;
        let mut table = vec![0; 1 << 16];
        let table_at = at("kallsyms_token_table")?;
        let last = u16::from_le_bytes([index[510], index[511]]) as usize;
        self.read(table_at, &mut table[..last + 64])?;
        let tokens: Vec<&[u8]> = index
            .chunks(2)
            .map(|i| {
                let rest = &table[u16::from_le_bytes([i[0], i[1]]) as usize..];
                &rest[..rest.iter().position(|b| *b == 0).unwrap_or(0)]
            })
            .collect();
        let mut names = vec![0; count * 40];
        let names_at = at("kallsyms_names")?;
        let room = (at("kallsyms_token_table")?.saturating_sub(names_at) as usize).min(names.len());
        self.read(names_at, &mut names[..room])?;
        let mut here = 0;
        let mut words = Vec::with_capacity(count);
        for i in 0..count {
            let mut length = *names.get(here).context("the names end too early")? as usize;
            here += 1;
            if length & 0x80 != 0 {
                length = length & 0x7f | (names[here] as usize) << 7;
                here += 1;
            }
            let word: Vec<u8> = names.get(here..here + length).context("the names end too early")?.iter().flat_map(|t| tokens[*t as usize].iter().copied()).collect();
            here += length;
            // the first letter is the symbol's kind, as nm says it
            let name = String::from_utf8_lossy(word.get(1..).unwrap_or(&[])).into_owned();
            words.push((u32::from_le_bytes(offsets[i * 4..i * 4 + 4].try_into()?), name));
        }
        // An x86-64 kernel before 6.15 has addresses that are not relative (those of one processor's own data) among
        // the others, and tells them apart by the sign. Which way is right is seen from _stext, which the kernel
        // says a second time: a table read wrong does not agree with it.
        let plain = |offset: u32| base.wrapping_add(u64::from(offset));
        let signed = |offset: u32| if offset as i32 >= 0 { u64::from(offset) } else { base.wrapping_sub(1).wrapping_sub(offset as i32 as i64 as u64) };
        let stext = at("_stext")?;
        let first = words.iter().find(|(_, name)| name == "_stext").context("the symbol table has no _stext")?.0;
        let address: &dyn Fn(u32) -> u64 = if plain(first) == stext { &plain } else { &signed };
        ensure!(address(first) == stext, "the symbol table does not agree with the kernel on _stext");
        let mut sorted: Vec<(u64, String)> = words.into_iter().map(|(offset, name)| (address(offset), name)).collect();
        sorted.sort();
        let mut symbols = HashMap::with_capacity(count);
        for (address, name) in &sorted {
            symbols.entry(name.clone()).or_insert(*address);
        }
        (self.symbols, self.sorted) = (symbols, sorted);
        Ok(())
    }

    fn own_types(&self) -> Option<Result<Btf>> {
        let (from, to) = (self.symbol("__start_BTF").ok()?, self.symbol("__stop_BTF").ok()?);
        (to > from + 24).then(|| {
            let mut raw = vec![0; (to - from) as usize];
            self.read(from, &mut raw)?;
            Btf::parse(&raw)
        })
    }

    pub fn symbol(&self, name: &str) -> Result<u64> {
        self.symbols.get(name).copied().with_context(|| format!("the kernel has no symbol {name}"))
    }

    pub fn symbols(&self) -> usize {
        self.sorted.len()
    }

    /// The symbol an address is in, and how far into it.
    pub fn name_of(&self, address: u64) -> Option<(&str, u64)> {
        let next = self.sorted.partition_point(|(at, _)| *at <= address);
        let (at, name) = self.sorted.get(next.checked_sub(1)?)?;
        (address - at < 1 << 20).then_some((name.as_str(), address - at))
    }

    /// Where the next symbol after an address is.
    pub fn name_after(&self, address: u64) -> Option<u64> {
        self.sorted.get(self.sorted.partition_point(|(at, _)| *at <= address)).map(|(at, _)| *at)
    }

    // ---- addresses ----

    /// The physical address of `address` in the space whose top table is at `tables`; None where nothing is mapped.
    pub fn translate(&self, tables: u64, address: u64) -> Option<u64> {
        let page = address & !(PAGE - 1);
        if let Some(found) = self.pages.borrow().get(&(tables, page)) {
            return Some(found + address - page);
        }
        let physical = self.walk(tables, page)?;
        let mut pages = self.pages.borrow_mut();
        if pages.len() > 1 << 20 {
            pages.clear();
        }
        pages.insert((tables, page), physical);
        Some(physical + address - page)
    }

    fn walk(&self, tables: u64, address: u64) -> Option<u64> {
        let mut table = tables;
        for level in (0..self.levels).rev() {
            let shift = 12 + 9 * level;
            let mut entry = [0; 8];
            self.memory.read(table + (address >> shift & 511) * 8, &mut entry).ok()?;
            let entry = u64::from_le_bytes(entry);
            let within = address & ((1 << shift) - 1);
            let next = match self.arch {
                Arch::Arm64 => {
                    // bit 59 without bit 0 is a page kept from its program for now (PROT_NONE), with its address
                    if entry & 1 == 0 && !(level == 0 && entry >> 59 & 1 == 1) {
                        return None;
                    }
                    let to = if self.levels == 5 { entry & 0x3_ffff_ffff_f000 | (entry >> 8 & 3) << 50 } else { entry & 0xffff_ffff_f000 };
                    if level > 0 && entry & 2 == 0 {
                        return Some((to & !((1 << shift) - 1)) + within);
                    }
                    to
                }
                Arch::X86_64 => {
                    const ADDRESS: u64 = 0xf_ffff_ffff_f000;
                    if entry & 1 == 0 {
                        // PROT_NONE keeps the address with its bits turned over
                        if entry & 1 << 8 == 0 || level > 0 {
                            return None;
                        }
                        return Some(!entry & ADDRESS);
                    }
                    if level > 0 && entry & 1 << 7 != 0 {
                        return Some((entry & ADDRESS & !((1 << shift) - 1)) + within);
                    }
                    entry & ADDRESS
                }
            };
            if level == 0 {
                return Some(next);
            }
            table = next;
        }
        None
    }

    /// Reads in the address space of `tables`.
    pub fn read_in(&self, tables: u64, mut address: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let length = into.len().min((PAGE - address % PAGE) as usize);
            let physical = self.translate(tables, address).with_context(|| format!("{address:#x} is not mapped"))?;
            self.memory.read(physical, &mut into[..length])?;
            address += length as u64;
            into = &mut into[length..];
        }
        Ok(())
    }

    /// Reads at an address of the kernel's.
    pub fn read(&self, address: u64, into: &mut [u8]) -> Result<()> {
        self.read_in(self.tables, address, into)
    }

    pub fn u64(&self, address: u64) -> Result<u64> {
        let mut bytes = [0; 8];
        self.read(address, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn u32(&self, address: u64) -> Result<u32> {
        let mut bytes = [0; 4];
        self.read(address, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn text(&self, address: u64, most: usize) -> Result<String> {
        let mut bytes = Vec::new();
        while bytes.len() < most {
            let mut byte = [0];
            self.read(address + bytes.len() as u64, &mut byte)?;
            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    // ---- fields of structs ----

    pub fn at(&self, of: &str, path: &str) -> Result<(u64, u64)> {
        if let Some(found) = self.fields.borrow().get(&(of.to_owned(), path.to_owned())) {
            return Ok(*found);
        }
        let found = self.types.field(of, path)?;
        self.fields.borrow_mut().insert((of.to_owned(), path.to_owned()), found);
        Ok(found)
    }

    /// The number in a field of the struct at `address`, whatever its width.
    pub fn get(&self, address: u64, of: &str, path: &str) -> Result<u64> {
        let (offset, size) = self.at(of, path)?;
        ensure!((1..=8).contains(&size), "{of}.{path} is not a number: {size} bytes");
        let mut bytes = [0; 8];
        self.read(address + offset, &mut bytes[..size as usize]).with_context(|| format!("{of}.{path} at {address:#x}"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// The structs on a list, by the field `path` that links them, without the head at `head`.
    pub fn list(&self, head: u64, of: &str, path: &str) -> Result<Vec<u64>> {
        let (offset, _) = self.at(of, path)?;
        let mut out = Vec::new();
        let mut at = self.u64(head)?;
        while at != head {
            ensure!(at != 0 && out.len() < 1 << 22, "a broken list of {of}.{path} at {at:#x}, after {}", out.len());
            out.push(at - offset);
            at = self.u64(at)?;
        }
        Ok(out)
    }
}
