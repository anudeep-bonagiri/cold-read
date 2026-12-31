//! Who wrote what between two points.
//!
//! A capture freezes a machine's layers, and what the machine writes afterwards goes to a new one. So the layers two
//! points do not share are, page for page, what was written between them: virtax has the answer to "what changed", and
//! has it in physical pages, which mean nothing to anybody. The kernel has a descriptor of each of its pages, and that
//! says whose it is. This puts the two together.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};

use crate::kernel::{Kernel, clean};
use crate::memory::PAGE;
use crate::process::{Area, Task};

/// What one owner had written.
pub struct Share {
    pub who: String,
    pub what: String,
    /// Pages written, and those of them that are not the same now.
    pub pages: u64,
    pub changed: u64,
}

pub struct Diff {
    pub shares: Vec<Share>,
    pub started: Vec<Task>,
    pub ended: Vec<Task>,
}

const KERNEL: &str = "kernel";

/// Names given once, and a number for each.
#[derive(Default)]
struct Names {
    all: Vec<(String, String)>,
    numbers: HashMap<(String, String), usize>,
}

impl Names {
    fn number(&mut self, who: &str, what: &str) -> usize {
        let name = (who.to_owned(), what.to_owned());
        *self.numbers.entry(name.clone()).or_insert_with(|| {
            self.all.push(name);
            self.all.len() - 1
        })
    }
}

pub fn between(before: &Kernel, after: &Kernel) -> Result<Diff> {
    let written: Vec<u64> = after.memory.written_since(&before.memory).iter().flat_map(|(from, size)| (*from..from + size).step_by(PAGE as usize)).collect();
    let pages: Vec<Option<u64>> = written.iter().map(|at| after.memory.physical_of(*at)).collect();
    let (names, owners) = after.owners(&pages)?;
    let mut shares: Vec<Share> = names.all.into_iter().map(|(who, what)| Share { who, what, pages: 0, changed: 0 }).collect();
    let (mut was, mut is) = ([0; PAGE as usize], [0; PAGE as usize]);
    for (at, owner) in written.iter().zip(owners) {
        // memory the machine was given since was nothing before
        if before.memory.read_offset(*at, &mut was).is_err() {
            was.fill(0);
        }
        after.memory.read_offset(*at, &mut is)?;
        shares[owner].pages += 1;
        shares[owner].changed += u64::from(was != is);
    }
    shares.retain(|share| share.pages > 0);
    shares.sort_by_key(|share| std::cmp::Reverse((share.pages, share.changed)));
    let (old, new) = (before.processes()?, after.processes()?);
    let missing = |of: &[Task], from: &[Task]| -> Vec<Task> {
        let known: HashSet<(u32, u64)> = from.iter().map(|t| (t.pid, t.started)).collect();
        of.iter().filter(|t| !known.contains(&(t.pid, t.started))).cloned().collect()
    };
    Ok(Diff { shares, started: missing(&new, &old), ended: missing(&old, &new) })
}

impl Kernel {
    /// Whose each of these pages is, as the number of a name.
    fn owners(&self, pages: &[Option<u64>]) -> Result<(Names, Vec<usize>)> {
        let mut names = Names::default();
        let wanted: HashSet<u64> = pages.iter().flatten().copied().collect();
        let mut of: HashMap<u64, usize> = HashMap::new();
        // what the kernel has at addresses of its own, and no descriptor says so
        let (image, end) = (self.symbol("_stext")?, self.symbol("_end")?);
        let image = self.translate(self.tables, image).map(|at| at..at + (end - image));
        let array = self.page_array()?;
        let size = self.types.size("page")?;
        let descriptors = names.number(KERNEL, "its descriptors of pages");
        for stretch in &self.memory.stretches {
            let first = array.wrapping_add(stretch.at / PAGE * size) / PAGE * PAGE;
            let last = array.wrapping_add((stretch.at + stretch.size) / PAGE * size).next_multiple_of(PAGE);
            for (_, at) in self.mapped(self.tables, first, last).unwrap_or_default() {
                of.insert(at, descriptors);
            }
        }
        let stacks = names.number(KERNEL, "stacks of threads");
        let mut seen = HashSet::new();
        for process in self.processes()? {
            for thread in self.threads(&process).unwrap_or_default() {
                let stack = self.get(thread.at, "task_struct", "stack")?;
                of.extend((0..4).filter_map(|i| self.translate(self.tables, stack + i * PAGE)).map(|at| (at, stacks)));
            }
            if process.mm == 0 || !seen.insert(process.mm) {
                continue;
            }
            let who = format!("{} ({})", process.name, process.pid);
            let tables = self.tables_of(process.mm)?;
            for area in self.areas(&process).unwrap_or_default() {
                let name = names.number(&who, &self.kind_of(&process, &area));
                for (_, at) in self.mapped(tables, area.start, area.end)?.into_iter().filter(|(_, at)| wanted.contains(at)) {
                    of.entry(at).or_insert(name);
                }
            }
        }
        let mut files: HashMap<u64, usize> = HashMap::new();
        let mut caches: HashMap<u64, usize> = HashMap::new();
        let kinds = |name: &str, known: u8| self.said("NUMBER", name).map_or(known, |value| (value as u32 >> 24) as u8);
        // include/linux/page-flags.h, enum pagetype: from 6.11 on
        let (slab, table, large) = (kinds("PAGE_SLAB_MAPCOUNT_VALUE", 0xf5), 0xf2, 0xf8);
        let owner = |page: u64, names: &mut Names, files: &mut HashMap<u64, usize>, caches: &mut HashMap<u64, usize>| -> Result<usize> {
            let own = array.wrapping_add(page / PAGE * size);
            let head = self.get(own, "page", "compound_head")?;
            let head = if head & 1 == 1 { head - 1 } else { own };
            let kind = (self.get(head, "page", "page_type")? >> 24) as u8;
            if kind == slab {
                let cache = self.get(head, "slab", "slab_cache")?;
                if let Some(known) = caches.get(&cache) {
                    return Ok(*known);
                }
                let name = self.get(cache, "kmem_cache", "name").and_then(|at| self.text(at, 64)).unwrap_or_else(|_| "?".into());
                let number = names.number(KERNEL, &format!("objects: {name}"));
                caches.insert(cache, number);
                return Ok(number);
            }
            if kind == table {
                return Ok(names.number(KERNEL, "page tables"));
            }
            if kind == large {
                return Ok(names.number(KERNEL, "large buffers"));
            }
            if let Some(known) = of.get(&page).filter(|known| **known == stacks || **known == descriptors) {
                return Ok(*known);
            }
            if self.get(head, "page", "_refcount")? == 0 {
                return Ok(names.number("nobody", "free again"));
            }
            let mapping = self.get(head, "folio", "mapping")?;
            // FOLIO_MAPPING_ANON: a program's own memory, not a file's
            if mapping & 3 != 0 {
                return Ok(of.get(&page).copied().unwrap_or_else(|| names.number("nobody", "memory of a program that is gone, or shared")));
            }
            if mapping == 0 {
                // asked for last: once it has started, the kernel gives parts of its image away as any other memory
                if image.as_ref().is_some_and(|image| image.contains(&page)) {
                    return Ok(names.number(KERNEL, "its own code and data"));
                }
                return Ok(of.get(&page).copied().unwrap_or_else(|| names.number(KERNEL, "other memory")));
            }
            if let Some(known) = files.get(&mapping) {
                return Ok(*known);
            }
            let number = names.number("file", &self.file_of(mapping).unwrap_or_else(|_| "?".into()));
            files.insert(mapping, number);
            Ok(number)
        };
        let unknown = names.number("?", "a page with no descriptor");
        let owners = pages.iter().map(|page| page.and_then(|page| owner(page, &mut names, &mut files, &mut caches).ok()).unwrap_or(unknown)).collect();
        Ok((names, owners))
    }

    fn kind_of(&self, process: &Task, area: &Area) -> String {
        let of = |field: &str| self.get(process.mm, "mm_struct", field).unwrap_or(0);
        match &area.path {
            Some(path) => format!("its own copy of {path}"),
            None if area.start < of("brk") && area.end > of("start_brk") => "heap".into(),
            None if (area.start..area.end).contains(&of("start_stack")) => "stack".into(),
            None => "mapped memory".into(),
        }
    }

    /// The path of the file whose pages `mapping` has, whether or not anybody has it open.
    fn file_of(&self, mapping: u64) -> Result<String> {
        let inode = self.get(mapping, "address_space", "host")?;
        let system = self.get(inode, "inode", "i_sb")?;
        let (id, length) = self.at("super_block", "s_id")?;
        if self.text(system + id, length as usize)? == "bdev" {
            return Ok("the disk's own records (buffer cache)".into());
        }
        let first = self.get(inode, "inode", "i_dentry.first")?;
        if first == 0 {
            return Ok(format!("inode {}, no longer in a directory", self.get(inode, "inode", "i_ino")?));
        }
        let dentry = first - self.at("dentry", "d_u.d_alias")?.0;
        // a pointer to the first of its mounts, and before 6.17 a list of them
        let (mounts, length) = self.at("super_block", "s_mounts")?;
        let mount = self.u64(system + mounts)?;
        let mount = if length == 8 { mount } else { mount - self.at("mount", "mnt_instance")?.0 };
        let path = self.path_from(dentry, mount + self.at("mount", "mnt")?.0, None)?;
        let gone = self.get(dentry, "dentry", "d_hash.pprev")? == 0;
        Ok(if gone { format!("{path} (deleted)") } else { path })
    }
}

/// One stretch of a process's memory that is not as it was.
pub struct Change {
    pub at: u64,
    pub was: Vec<u8>,
    pub is: Vec<u8>,
}

pub struct Changes {
    pub area: Area,
    pub what: String,
    /// Pages the process did not have before.
    pub new: u64,
    pub changes: Vec<Change>,
}

/// What of a process's memory is not as it was, by its own addresses, area by area.
pub fn inside(before: &Kernel, after: &Kernel, process: &Task) -> Result<Vec<Changes>> {
    let old = before.processes()?.into_iter().find(|t| (t.pid, t.started) == (process.pid, process.started));
    let old = old.with_context(|| format!("{} ({}) was started after the first point: all of it is new", process.name, process.pid))?;
    let mut had: HashMap<u64, u64> = HashMap::new();
    let tables = before.tables_of(old.mm)?;
    for area in before.areas(&old)? {
        had.extend(before.pages_of(tables, &area)?);
    }
    let written: HashSet<u64> = after.memory.written_since(&before.memory).iter().flat_map(|(from, size)| (*from..from + size).step_by(PAGE as usize)).collect();
    let tables = after.tables_of(process.mm)?;
    let mut out = Vec::new();
    for area in after.areas(process)? {
        let (mut new, mut changes): (u64, Vec<Change>) = (0, Vec::new());
        for (address, page) in after.pages_of(tables, &area)? {
            let Some(then) = had.get(&address) else {
                new += 1;
                continue;
            };
            if *then == page && after.memory.offset_of(page).is_some_and(|at| !written.contains(&at)) {
                continue;
            }
            let (mut was, mut is) = ([0; PAGE as usize], [0; PAGE as usize]);
            before.memory.read(*then, &mut was)?;
            after.memory.read(page, &mut is)?;
            for (from, to) in stretches(&was, &is) {
                let (at, was, is) = (address + from as u64, &was[from..to], &is[from..to]);
                match changes.last_mut() {
                    Some(last) if last.at + last.is.len() as u64 == at => {
                        last.was.extend(was);
                        last.is.extend(is);
                    }
                    _ => changes.push(Change { at, was: was.to_vec(), is: is.to_vec() }),
                }
            }
        }
        if new > 0 || !changes.is_empty() {
            out.push(Changes { what: after.kind_of(process, &area), area, new, changes });
        }
    }
    Ok(out)
}

/// Where two pages differ, in words of 8 bytes, with what is less than two words apart taken as one, and with the
/// text around it where it is part of one.
fn stretches(was: &[u8], is: &[u8]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, (a, b)) in was.chunks(8).zip(is.chunks(8)).enumerate().filter(|(_, (a, b))| a != b) {
        let (from, to) = (i * 8, i * 8 + a.len().max(b.len()));
        match out.last_mut() {
            Some((_, end)) if from <= *end + 8 => *end = to,
            _ => out.push((from, to)),
        }
    }
    let text = |i: usize| [was, is].iter().all(|page| page.get(i).is_some_and(|b| (b' '..=b'~').contains(b)));
    for i in 0..out.len() {
        let (first, last) = (if i == 0 { 0 } else { out[i - 1].1 }, out.get(i + 1).map_or(was.len(), |next| next.0));
        let (from, to) = &mut out[i];
        *from = (first.max(from.saturating_sub(40))..*from).rev().take_while(|i| text(*i)).last().unwrap_or(*from);
        *to = (*to..last.min(*to + 40)).take_while(|i| text(*i)).last().map_or(*to, |i| i + 1);
    }
    out
}

/// Bytes as a person reads them: text where they are text, and numbers where not.
pub fn shown(bytes: &[u8], most: usize) -> String {
    let part = &bytes[..bytes.len().min(most)];
    let more = if bytes.len() > most { "..." } else { "" };
    let text = part.split(|b| *b == 0).next().unwrap_or(&[]);
    let rest = &part[text.len()..];
    if text.len() >= 4 && text.iter().all(|b| (b' '..=b'~').contains(b)) && (rest.iter().all(|b| *b == 0) || text.len() >= 8) {
        return format!("\"{}\"{more}", clean(&String::from_utf8_lossy(text)));
    }
    let words: Vec<String> = part.chunks(8).map(|w| w.iter().map(|b| format!("{b:02x}")).collect()).collect();
    format!("{}{more}", words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_differs_is_told_in_as_few_stretches_as_there_are() {
        let was = [0; 64];
        let mut is = was;
        (is[3], is[17], is[48]) = (1, 1, 1);
        assert_eq!(stretches(&was, &is), [(0, 24), (48, 56)]);
        assert_eq!(stretches(&was, &was), []);
        assert_eq!(stretches(b"\x01\x02\x03\x04account 7: balance 1250.00\0\0", b"\x01\x02\x03\x04account 7: balance 0.00\0\0\0\0\0"), [(4, 32)]);
    }

    #[test]
    fn bytes_are_shown_as_text_where_they_are_text() {
        assert_eq!(shown(b"balance=10\0\0\0\0\0\0", 32), "\"balance=10\"");
        assert_eq!(shown(&[1, 0, 0, 0, 0, 0, 0, 0, 0xff], 32), "0100000000000000 ff");
        assert_eq!(shown(b"a line that goes on", 8), "\"a line t\"...");
    }
}
