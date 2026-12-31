//! Finds the guest's kernel in nothing but its memory: where it is, its symbols, its page tables.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};

use crate::btf::Btf;
use crate::memory::{Memory, PAGE, Stretch};
use crate::wire;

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

/// Text of the guest's, to be shown in a terminal of the worker's: whatever would steer the terminal is spelt out.
pub fn clean(text: &str) -> String {
    let steers = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if !text.contains(steers) {
        return text.to_owned();
    }
    text.chars().fold(String::new(), |all, c| if steers(c) { all + &c.escape_default().to_string() } else { all + c.encode_utf8(&mut [0; 4]) })
}

/// What a row of a page table says of the addresses it is for.
enum Row {
    Nothing,
    /// The program has a page there, and it is not in memory: it was put on a disk.
    Away,
    Page(u64),
    Table(u64),
}

/// In place of a physical address, for a page that is away.
pub const AWAY: u64 = u64::MAX;

fn line<'a>(info: &'a str, name: &str) -> Option<&'a str> {
    info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
}

/// The lines of a page, each one clean.
fn clean_lines(info: &str) -> String {
    info.lines().map(clean).collect::<Vec<_>>().join("\n")
}

/// Goes over the memory for pages that begin as the kernel's page about itself does.
struct Search {
    left: std::vec::IntoIter<(u64, u64)>,
    /// The part that is looked through: where it is, how far that is done, and its bytes.
    at: u64,
    done: usize,
    bytes: Vec<u8>,
}

impl Search {
    fn new(memory: &Memory) -> Self {
        const AT_ONCE: u64 = 1 << 20;
        let parts: Vec<(u64, u64)> = memory.held().into_iter().flat_map(|(from, size)| (from..from + size).step_by(AT_ONCE as usize).map(move |at| (at, (from + size - at).min(AT_ONCE)))).collect();
        Self { left: parts.into_iter(), at: 0, done: 0, bytes: Vec::new() }
    }

    fn next(&mut self, memory: &Memory) -> Result<Option<(u64, String)>> {
        loop {
            while self.done < self.bytes.len() {
                let (at, page) = (self.at + self.done as u64, &self.bytes[self.done..self.done + PAGE as usize]);
                self.done += PAGE as usize;
                // the kernel's own copy of the words in its image has a format in place of the release
                if page.starts_with(HEAD) && page.get(HEAD.len()).is_some_and(u8::is_ascii_digit) {
                    let end = page.iter().position(|b| *b == 0).unwrap_or(page.len());
                    return Ok(Some((at, String::from_utf8_lossy(&page[..end]).into_owned())));
                }
            }
            let Some((at, size)) = self.left.next() else { return Ok(None) };
            self.bytes.resize((size - size % PAGE) as usize, 0);
            (self.at, self.done) = (at, 0);
            memory.read_offset(at, &mut self.bytes)?;
        }
    }
}

/// Where a kernel's image begins: below are its addresses for all of the machine's memory.
const IMAGE_X86_64: u64 = 0xffff_ffff_8000_0000;
const IMAGE_ARM64: u64 = 0xffff_8000_0000_0000;

fn hex(text: &str) -> Option<u64> {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).ok()
}

impl Kernel {
    /// `types` is asked for the layouts of the kernel found, unless the kernel carries its own.
    ///
    /// Any program can fill a page of its own with what the kernel's page says. So every such page is tried, and is
    /// the kernel's only if the kernel's page tables, as the machine's processors were using them when it was frozen,
    /// lead to what it says, and the kernel's own pointer leads back to it. The processors' registers were saved by
    /// virtax, not by the machine: a program in it reaches neither them nor the tables they point at.
    pub fn find(memory: Memory, state: Option<Vec<u8>>, types: impl Fn(&str, Arch) -> Result<Btf>) -> Result<Self> {
        let mut search = Search::new(&memory);
        let mut kernel = Self {
            memory, state, arch: Arch::Arm64, release: String::new(), info: String::new(), levels: 4, tables: 0,
            types: Btf::parse(&[&[0x9f, 0xeb, 1, 0, 24, 0, 0, 0][..], &[0; 24]].concat())?,
            symbols: HashMap::new(), sorted: Vec::new(), pages: RefCell::default(), fields: RefCell::default(),
        };
        let (mut good, mut refused, mut met) = (None, None, 0);
        while let Some((at, info)) = search.next(&kernel.memory)? {
            met += 1;
            match kernel.try_as(at, &info) {
                // the kernel has one pointer to one page, so no other can be right
                Ok(()) if kernel.state.is_some() => {
                    (good, refused) = (Some((at, info)), None);
                    break;
                }
                Ok(()) => {
                    ensure!(good.is_none(), "two pages of this memory say they are the kernel's, and without the state of the processors nothing tells which is");
                    good = Some((at, info));
                }
                Err(error) => refused = Some(error),
            }
        }
        match (good, refused) {
            (None, None) => bail!("no Linux kernel is found in this memory: the machine has not booted yet, or its kernel was built without CONFIG_VMCORE_INFO"),
            (None, Some(error)) => return Err(error),
            // the last that was tried is another
            (Some((at, info)), Some(_)) => kernel.try_as(at, &info)?,
            (Some(_), None) => {}
        }
        if met > 1 {
            eprintln!("cold-read: {met} pages of this memory say they are the kernel's, and all but one are not");
        }
        kernel.types = match kernel.own_types() {
            Some(own) => own?,
            None => types(&kernel.release, kernel.arch)?,
        };
        Ok(kernel)
    }

    /// Takes the page at `at` for the kernel's, and says what is wrong with that.
    fn try_as(&mut self, at: u64, info: &str) -> Result<()> {
        let symbol = |name: &str| line(info, &format!("SYMBOL({name})")).and_then(hex);
        let number = |name: &str| line(info, &format!("NUMBER({name})")).and_then(|v| if v.starts_with("0x") { hex(v) } else { v.parse::<i64>().ok().map(|v| v as u64) });
        let size = self.memory.size();
        let tables = symbol("swapper_pg_dir").context("the kernel does not say where its page tables are")?;
        // Where virtax puts a machine's memory: worker/vmm/src/vm/arch/*/layout.rs. What a machine was given later is
        // behind what it was made with, from the next whole GiB on (saved.proto: State { memory = 3, growth = 11 }).
        let base = self.state.as_deref().map(|state| (wire::number(state, 3), wire::number(state, 11)));
        let (base, growth) = base.filter(|(base, growth)| *base > 0 && base.checked_add(*growth).is_some_and(|all| all <= size)).unwrap_or((size, 0));
        let (top, stretches);
        if let Some(shift) = number("kimage_voffset") {
            const RAM: u64 = 0x8000_0000;
            let bits = 64 - number("TCR_EL1_T1SZ").filter(|bits| *bits < 64).unwrap_or(16);
            (self.arch, self.levels, self.tables) = (Arch::Arm64, if bits > 48 { 5 } else { 4 }, tables.wrapping_sub(shift));
            (top, stretches) = (RAM + base, vec![Stretch { at: RAM, size: base, offset: 0 }]);
        } else if let Some(shift) = number("phys_base") {
            const HIGH: u64 = 1 << 32;
            let five = line(info, "NUMBER(pgtable_l5_enabled)") == Some("1");
            (self.arch, self.levels, self.tables) = (Arch::X86_64, if five { 5 } else { 4 }, tables.wrapping_sub(IMAGE_X86_64).wrapping_add(shift));
            let low = base.min(0xc000_0000);
            let rest = Stretch { at: HIGH, size: base - low, offset: low };
            (top, stretches) = (HIGH + rest.size, vec![Stretch { at: 0, size: low, offset: 0 }, rest]);
        } else {
            bail!("a kernel of an architecture this does not read");
        }
        self.memory.stretches = stretches;
        self.memory.stretches.push(Stretch { at: top.next_multiple_of(1 << 30), size: growth, offset: base });
        let before = std::mem::replace(&mut self.info, clean_lines(info));
        self.release = clean(line(info, "OSRELEASE").unwrap_or_default());
        self.pages.borrow_mut().clear();
        if let Some(state) = &self.state {
            let roots = crate::processor::tables(state, self.arch);
            let agrees = roots.iter().any(|root| *root == self.tables || self.translate(*root, tables) == Some(self.tables));
            ensure!(agrees, "what says it is the kernel is not where the processors' own page tables lead");
        }
        // the same table is not read twice, however many pages lead to it
        let table = |info: &str| info.lines().filter(|l| ["SYMBOL(kallsyms_", "SYMBOL(_stext)", "SYMBOL(swapper_pg_dir)"].iter().any(|n| l.starts_with(n))).map(str::to_owned).collect::<Vec<_>>();
        if self.symbols.is_empty() || table(&before) != table(&self.info) {
            self.symbols.clear();
            self.read_symbols().context("cannot read the kernel's symbol table")?;
        }
        let back = self.u64(self.symbol("vmcoreinfo_data")?).ok().and_then(|to| self.translate(self.tables, to)).and_then(|to| self.memory.offset_of(to));
        ensure!(back == Some(at), "what says it is the kernel's page is not the one the kernel's own pointer leads to");
        // read where it is, so that a small copy has it
        self.u32(self.u64(self.symbol("vmcoreinfo_data")?)?)?;
        Ok(())
    }

    fn read_symbols(&mut self) -> Result<()> {
        // all of these are in the kernel's image. Its other addresses reach every page there is, a program's too
        let image = if self.arch == Arch::X86_64 { IMAGE_X86_64 } else { IMAGE_ARM64 };
        let at = |name: &str| line(&self.info, &format!("SYMBOL({name})")).and_then(hex).filter(|at| *at >= image).with_context(|| format!("the kernel does not say where its {name} is"));
        let count = self.u32(at("kallsyms_num_syms")?)? as usize;
        ensure!((1000..2_000_000).contains(&count), "{count} symbols cannot be right");
        let base = at("kallsyms_relative_base").and_then(|at| self.u64(at)).or_else(|_| at("_stext"))?;
        let mut offsets = vec![0; count * 4];
        self.read(at("kallsyms_offsets")?, &mut offsets)?;
        let mut index = [0; 512];
        self.read(at("kallsyms_token_index")?, &mut index)?;
        let mut table = vec![0; 1 << 16];
        let table_at = at("kallsyms_token_table")?;
        let last = usize::from(u16::from_le_bytes([index[510], index[511]]));
        self.read(table_at, table.get_mut(..last + 64).context("the table of the names' parts cannot be right")?)?;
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
        let (mut words, mut spent) = (Vec::with_capacity(count), 0);
        for i in 0..count {
            let mut length = *names.get(here).context("the names end too early")? as usize;
            here += 1;
            if length & 0x80 != 0 {
                length = length & 0x7f | usize::from(*names.get(here).context("the names end too early")?) << 7;
                here += 1;
            }
            ensure!(spent < 1 << 27, "names of so many letters cannot be right");
            let word: Vec<u8> = names.get(here..here + length).context("the names end too early")?.iter().flat_map(|t| tokens[*t as usize].iter().copied()).take(512).collect();
            here += length;
            spent += word.len();
            // the first letter is the symbol's kind, as nm says it
            let name = clean(&String::from_utf8_lossy(word.get(1..).unwrap_or(&[])));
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
            ensure!(to - from <= 1 << 26, "type layouts of {} bytes cannot be right", to - from);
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

    /// The symbols whose names begin with `prefix`.
    pub fn names(&self, prefix: &str) -> impl Iterator<Item = (u64, &str)> {
        self.sorted.iter().filter(move |(_, name)| name.starts_with(prefix)).map(|(at, name)| (*at, name.as_str()))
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
            let mut row = [0; 8];
            self.memory.read(table + self.row_of(address, level) * 8, &mut row).ok()?;
            match self.row(u64::from_le_bytes(row), level) {
                Row::Table(next) => table = next,
                Row::Page(start) => return Some(start + (address & ((1 << shift) - 1))),
                Row::Nothing | Row::Away => return None,
            }
        }
        None
    }

    /// Which row of a table is for `address`. The top table of an arm64 kernel with five levels has 16 rows, and the
    /// kernel's addresses have more bits set above them.
    fn row_of(&self, address: u64, level: u32) -> u64 {
        address >> (12 + 9 * level) & if self.arch == Arch::Arm64 && level == 4 { 15 } else { 511 }
    }

    fn row(&self, row: u64, level: u32) -> Row {
        let start = |to: u64| to & !((1 << (12 + 9 * level)) - 1);
        // a page can be kept from its program for now (PROT_NONE) and still be here; anything else that is not nothing
        // and not a page says where on a disk it went
        let other = if row == 0 || level > 0 { Row::Nothing } else { Row::Away };
        match self.arch {
            Arch::Arm64 => {
                let to = if self.levels == 5 { row & 0x3_ffff_ffff_f000 | (row >> 8 & 3) << 50 } else { row & 0xffff_ffff_f000 };
                match (row & 3, level) {
                    // bit 11 of a row that is not valid is PTE_PRESENT_INVALID, from Linux 6.12 on
                    (0 | 2, 0) if row >> 11 & 1 == 1 => Row::Page(to),
                    (0 | 2, _) => other,
                    (_, 0) => Row::Page(to),
                    (1, _) => Row::Page(start(to)),
                    _ => Row::Table(to),
                }
            }
            Arch::X86_64 => {
                const ADDRESS: u64 = 0xf_ffff_ffff_f000;
                match level {
                    // PROT_NONE keeps the address with its bits turned over
                    0 if row & 1 == 0 && row & 1 << 8 != 0 => Row::Page(!row & ADDRESS),
                    _ if row & 1 == 0 => other,
                    0 => Row::Page(row & ADDRESS),
                    _ if row & 1 << 7 != 0 => Row::Page(start(row & ADDRESS)),
                    _ => Row::Table(row & ADDRESS),
                }
            }
        }
    }

    /// Every page mapped from `from` to `to`, in order: its address, and its physical one or `AWAY`. What is not
    /// mapped costs nothing, however large it is.
    pub fn mapped(&self, tables: u64, from: u64, to: u64) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        // as many tables as the machine has pages: more are the same ones again
        let mut left = self.memory.size() / PAGE;
        self.mapped_by(tables, self.levels - 1, from, to, &mut left, &mut out)?;
        Ok(out)
    }

    fn mapped_by(&self, table: u64, level: u32, from: u64, to: u64, left: &mut u64, out: &mut Vec<(u64, u64)>) -> Result<()> {
        *left = left.checked_sub(1).context("page tables that lead back into themselves")?;
        let mut rows = [0; PAGE as usize];
        self.memory.read(table, &mut rows).context("cannot read a page table")?;
        let size = 1 << (12 + 9 * level);
        let mut at = from;
        while at < to {
            let end = (at - at % size + size).min(to);
            let row = self.row_of(at, level) as usize * 8;
            match self.row(u64::from_le_bytes(rows[row..row + 8].try_into()?), level) {
                Row::Nothing => {}
                Row::Away => out.push((at, AWAY)),
                Row::Page(start) => out.extend((at..end).step_by(PAGE as usize).map(|page| (page, start + page % size))),
                Row::Table(next) => self.mapped_by(next, level - 1, at, end, left, out)?,
            }
            ensure!(out.len() as u64 <= self.memory.size() / PAGE * 4 + (1 << 20), "a process with more pages mapped than can be right");
            at = end;
        }
        Ok(())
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
        Ok(clean(&String::from_utf8_lossy(&bytes)))
    }

    /// A number the kernel's page about itself has.
    pub fn said(&self, kind: &str, name: &str) -> Option<i64> {
        line(&self.info, &format!("{kind}({name})"))?.parse().ok()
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
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        let mut at = self.u64(head)?;
        while at != head {
            ensure!(at != 0 && seen.insert(at) && out.len() < 1 << 22, "a broken list of {of}.{path} at {at:#x}, after {}", out.len());
            out.push(at - offset);
            at = self.u64(at)?;
        }
        Ok(out)
    }
}
