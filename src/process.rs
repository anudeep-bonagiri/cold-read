//! What the kernel knows of its processes, followed from `init_task` through its own structs.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};

use crate::kernel::{AWAY, Arch, Kernel, clean};
use crate::memory::PAGE;

#[derive(Debug, Clone)]
pub struct Task {
    pub at: u64,
    pub pid: u32,
    pub tgid: u32,
    pub parent: u32,
    pub name: String,
    pub state: char,
    pub uid: u32,
    /// Nanoseconds of the machine's when it was started: with its number, which process it is.
    pub started: u64,
    pub mm: u64,
    /// Its number inside its own pid namespace, which is what programs in a container see.
    pub inside: u32,
}

#[derive(Debug, Clone)]
pub struct Area {
    pub start: u64,
    pub end: u64,
    pub flags: u64,
    pub offset: u64,
    pub file: u64,
    pub path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Open {
    pub number: u32,
    pub what: String,
}

pub const READ: u64 = 1;
pub const WRITE: u64 = 2;
pub const EXEC: u64 = 4;
/// VM_MAYSHARE: a shared mapping that may not be written has no VM_SHARED, and is said to be shared all the same.
pub const SHARED: u64 = 0x80;

impl Kernel {
    /// Every process: the first thread of each.
    pub fn processes(&self) -> Result<Vec<Task>> {
        let init = self.symbol("init_task")?;
        let (tasks, _) = self.at("task_struct", "tasks")?;
        let mut all: Vec<Task> = self.list(init + tasks, "task_struct", "tasks")?.into_iter().map(|at| self.task(at)).collect::<Result<_>>()?;
        all.sort_by_key(|task| task.pid);
        Ok(all)
    }

    pub fn threads(&self, process: &Task) -> Result<Vec<Task>> {
        let signal = self.get(process.at, "task_struct", "signal")?;
        let (head, _) = self.at("signal_struct", "thread_head")?;
        let mut all: Vec<Task> = self.list(signal + head, "task_struct", "thread_node")?.into_iter().map(|at| self.task(at)).collect::<Result<_>>()?;
        all.sort_by_key(|task| task.pid);
        Ok(all)
    }

    /// Every thread the kernel can still find by its number (`init_pid_ns`), which is another way to all of them than
    /// the list of processes. A process taken off the list to hide it is still here, or it could not be signalled.
    pub fn by_number(&self) -> Result<Vec<Task>> {
        let namespace = self.symbol("init_pid_ns")?;
        let (root, _) = self.at("pid_namespace", "idr.idr_rt")?;
        let (tasks, _) = self.at("pid", "tasks")?;
        let (link, _) = self.at("task_struct", "pid_links")?;
        let mut all = Vec::new();
        for (_, pid) in self.array(namespace + root)? {
            // the first of its tasks as PIDTYPE_PID
            let first = self.u64(pid + tasks)?;
            if first != 0 {
                all.push(self.task(first - link)?);
            }
        }
        all.sort_by_key(|task| task.pid);
        Ok(all)
    }

    fn task(&self, at: u64) -> Result<Task> {
        let number = |path: &str| self.get(at, "task_struct", path);
        let (name, size) = self.at("task_struct", "comm")?;
        let parent = number("real_parent")?;
        let state = number("__state")? as u32;
        let exit = number("exit_state")? as u32;
        // as fs/proc/array.c says it: the highest of the bits it reports (TASK_REPORT, 0x7f), and idle for its own case
        let state = match state & 0x7f | exit {
            2 if state & 0x402 == 0x402 => 'I',
            bits => ['R', 'S', 'D', 'T', 't', 'X', 'Z', 'P'].get(32 - bits.leading_zeros() as usize).copied().unwrap_or('?'),
        };
        let tasks = number("thread_pid")?;
        let inside = if tasks == 0 {
            0
        } else {
            let level = self.get(tasks, "pid", "level")?;
            let (numbers, _) = self.at("pid", "numbers")?;
            self.u32(tasks + numbers + level * self.types.size("upid")? + self.at("upid", "nr")?.0)?
        };
        Ok(Task {
            at,
            pid: number("pid")? as u32,
            tgid: number("tgid")? as u32,
            parent: if parent == 0 { 0 } else { self.get(parent, "task_struct", "tgid")? as u32 },
            name: self.text(at + name, size as usize)?,
            state,
            uid: self.get(number("cred")?, "cred", "uid.val").or_else(|_| self.get(number("cred")?, "cred", "uid"))? as u32,
            mm: number("mm")?,
            started: number("start_time")?,
            inside,
        })
    }

    /// The entries of an xarray or an IDR: (index, entry).
    pub fn array(&self, root: u64) -> Result<Vec<(u64, u64)>> {
        let head = self.get(root, "xarray", "xa_head")?;
        let mut out = Vec::new();
        if head & 3 == 2 && head > 4096 {
            self.array_node(head - 2, 0, 64, &mut HashSet::new(), &mut out)?;
        } else if head != 0 {
            out.push((0, head));
        }
        Ok(out)
    }

    fn array_node(&self, node: u64, index: u64, above: u64, seen: &mut HashSet<u64>, out: &mut Vec<(u64, u64)>) -> Result<()> {
        let shift = self.get(node, "xa_node", "shift")?;
        let (slots, size) = self.at("xa_node", "slots")?;
        ensure!(shift < above && seen.insert(node) && out.len() < 1 << 24, "a broken xarray at {node:#x}");
        for slot in 0..size / 8 {
            let entry = self.u64(node + slots + slot * 8)?;
            let index = index + (slot << shift);
            if entry & 3 == 2 && entry > 4096 && shift > 0 {
                self.array_node(entry - 2, index, shift, seen, out)?;
            } else if entry != 0 && entry & 3 != 2 {
                out.push((index, entry));
            }
        }
        Ok(())
    }

    // ---- memory maps ----

    /// The areas of a process's memory, in order (`/proc/PID/maps`), from the maple tree the kernel keeps them in.
    pub fn areas(&self, task: &Task) -> Result<Vec<Area>> {
        if task.mm == 0 {
            return Ok(Vec::new());
        }
        let root = self.get(task.mm, "mm_struct", "mm_mt.ma_root")?;
        let mut found = Vec::new();
        if root & 3 == 2 && root > 4096 {
            self.maple(root & !2, u64::MAX, &mut HashSet::new(), &mut found)?;
        } else if root != 0 {
            found.push(root);
        }
        let fs_root = self.root_of(task).ok();
        let mut seen = std::collections::HashMap::new();
        found
            .into_iter()
            .map(|at| {
                let number = |path: &str| self.get(at, "vm_area_struct", path);
                let file = number("vm_file")?;
                let (start, end) = (number("vm_start")?, number("vm_end")?);
                ensure!(start < end && end <= 1 << 57 && (start | end) % PAGE == 0, "a broken memory area, from {start:#x} to {end:#x}");
                Ok(Area {
                    start,
                    end,
                    flags: number("vm_flags")?,
                    offset: number("vm_pgoff")? * PAGE,
                    file,
                    path: (file != 0).then(|| seen.entry(file).or_insert_with(|| self.path(file, fs_root).unwrap_or_else(|_| "?".into())).clone()),
                })
            })
            .collect()
    }

    /// lib/maple_tree.c: a node is 256 bytes at an address whose low byte holds its type; the pivots are the last
    /// index of each slot.
    fn maple(&self, encoded: u64, most: u64, seen: &mut HashSet<u64>, out: &mut Vec<u64>) -> Result<()> {
        let (node, kind) = (encoded & !0xff, encoded >> 3 & 0xf);
        let (shape, leaf) = match kind {
            1 => ("maple_range_64", true),
            2 => ("maple_range_64", false),
            3 => ("maple_arange_64", false),
            other => anyhow::bail!("a maple node of kind {other} at {node:#x}"),
        };
        ensure!(seen.insert(node) && out.len() < 1 << 20, "a broken maple tree at {node:#x}");
        let ((pivots, pivots_size), (slots, slots_size)) = (self.at(shape, "pivot")?, self.at(shape, "slot")?);
        for slot in 0..slots_size / 8 {
            let end = if slot < pivots_size / 8 { self.u64(node + pivots + slot * 8)? } else { most };
            let end = if end == 0 && slot > 0 { most } else { end };
            let entry = self.u64(node + slots + slot * 8)?;
            if entry != 0 {
                if leaf { out.push(entry) } else { self.maple(entry, end, seen, out)? }
            }
            if end >= most {
                break;
            }
        }
        Ok(())
    }

    /// The pages of an area that are in the machine's memory, in order: the address of each, and where it is. A page
    /// of a file that the process has not touched yet is taken from the page cache.
    pub fn pages_of(&self, tables: u64, area: &Area) -> Result<Vec<(u64, u64)>> {
        let mut pages = self.mapped(tables, area.start, area.end)?;
        if area.file != 0 {
            let (first, last) = (area.offset / PAGE, (area.offset + area.end - area.start) / PAGE);
            let mapped = pages.len();
            for (index, at, count) in self.cached(self.get(area.file, "file", "f_mapping")?)? {
                pages.extend((0..count).filter(|i| (first..last).contains(&(index + i))).map(|i| (area.start + (index + i - first) * PAGE, at + i * PAGE)));
            }
            if pages.len() > mapped {
                // of two for one address the first stays, which is the process's own
                pages.sort_by_key(|(address, _)| *address);
                pages.dedup_by_key(|(address, _)| *address);
            }
        }
        pages.retain(|(_, at)| *at != AWAY && self.memory.has(*at));
        Ok(pages)
    }

    /// What is in memory of a file, from the page cache: (the index of a page in the file, where it is, how many
    /// pages from there on).
    pub fn cached(&self, mapping: u64) -> Result<Vec<(u64, u64, u64)>> {
        let (pages, _) = self.at("address_space", "i_pages")?;
        let mut out = Vec::new();
        for (index, folio) in self.array(mapping + pages)? {
            // a number in place of a folio: the page was put away, or is on a device and never in memory
            if folio & 3 != 0 {
                continue;
            }
            ensure!(self.get(folio, "folio", "index")? == index, "a page of a file out of its place, at {folio:#x}");
            out.push((index, self.frame(folio)?.wrapping_mul(PAGE), self.folio_pages(folio)?));
        }
        Ok(out)
    }

    /// How many pages a folio has, as folio_large_order() of the kernel says it.
    pub fn folio_pages(&self, folio: u64) -> Result<u64> {
        let large = self.said("NUMBER", "PG_head_mask").unwrap_or(1 << 6) as u64;
        if self.get(folio, "folio", "flags")? & large == 0 {
            return Ok(1);
        }
        let order = self.get(folio, "folio", "_flags_1")? & 0xff;
        ensure!(order <= 18, "a folio of 2^{order} pages at {folio:#x}");
        Ok(1 << order)
    }

    /// Where the array of every `struct page` is.
    pub fn page_array(&self) -> Result<u64> {
        match self.arch {
            Arch::Arm64 => self.info.lines().find_map(|l| l.strip_prefix("SYMBOL(vmemmap)=")).and_then(|v| u64::from_str_radix(v, 16).ok()).context("no vmemmap"),
            Arch::X86_64 => self.u64(self.symbol("vmemmap_base")?),
        }
    }

    /// The frame a `struct page` stands for.
    fn frame(&self, page: u64) -> Result<u64> {
        Ok(page.wrapping_sub(self.page_array()?) / self.types.size("page")?)
    }

    // ---- files ----

    pub fn root_of(&self, task: &Task) -> Result<(u64, u64)> {
        let fs = self.get(task.at, "task_struct", "fs")?;
        Ok((self.get(fs, "fs_struct", "root.dentry")?, self.get(fs, "fs_struct", "root.mnt")?))
    }

    /// The path a file was opened by. A program on overlayfs maps the file of a layer below, and the kernel keeps the
    /// one it asked for right behind that (`struct backing_file`, fs/file_table.c), which is what /proc says too.
    fn opened(&self, file: u64) -> Result<(u64, u64)> {
        let mut parts = self.release.split(['.', '-']).map(|n| n.parse::<u32>().unwrap_or(0));
        let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        let backing = if version >= (6, 14) { 1 << 24 } else if version >= (6, 8) { 1 << 25 } else { 0 };
        if self.get(file, "file", "f_mode")? & backing != 0 {
            let behind = file + self.types.size("file")?;
            return Ok((self.get(behind, "path", "dentry")?, self.get(behind, "path", "mnt")?));
        }
        Ok((self.get(file, "file", "f_path.dentry")?, self.get(file, "file", "f_path.mnt")?))
    }

    /// The path of an open file, up to `root` or to where nothing is mounted under it.
    pub fn path(&self, file: u64, root: Option<(u64, u64)>) -> Result<String> {
        let (dentry, mnt) = self.opened(file)?;
        self.path_from(dentry, mnt, root)
    }

    pub fn path_from(&self, mut dentry: u64, mut mnt: u64, root: Option<(u64, u64)>) -> Result<String> {
        let (within, _) = self.at("mount", "mnt")?;
        let mut parts = Vec::new();
        for _ in 0..512 {
            if root == Some((dentry, mnt)) {
                break;
            }
            let parent = self.get(dentry, "dentry", "d_parent")?;
            if dentry == self.get(mnt, "vfsmount", "mnt_root")? || parent == dentry {
                let mount = mnt - within;
                let above = self.get(mount, "mount", "mnt_parent")?;
                if above == mount {
                    if parts.is_empty() {
                        parts.push(self.name(dentry)?);
                    }
                    break;
                }
                dentry = self.get(mount, "mount", "mnt_mountpoint")?;
                mnt = above + within;
                continue;
            }
            parts.push(self.name(dentry)?);
            dentry = parent;
        }
        parts.reverse();
        Ok(format!("/{}", parts.join("/").trim_start_matches('/')))
    }

    /// The program a process runs: its file, and its path, with a word when the file is no longer in its directory.
    pub fn program(&self, task: &Task) -> Result<(u64, String)> {
        let file = self.get(task.mm, "mm_struct", "exe_file")?;
        ensure!(file != 0, "no program");
        let path = self.path(file, self.root_of(task).ok())?;
        let opened = self.opened(file)?;
        let gone = self.get(opened.0, "dentry", "d_hash.pprev")? == 0;
        // on overlayfs the pages are those of the file below, which the process has mapped
        let below = self.areas(task)?.into_iter().map(|area| area.file).find(|f| *f != 0 && *f != file && self.opened(*f).is_ok_and(|o| o == opened));
        Ok((below.unwrap_or(file), if gone { format!("{path} (deleted)") } else { path }))
    }

    /// Hands over the pages of an open file that are in memory, with where each belongs in it. The file's size, and
    /// how much of it is not in memory.
    pub fn contents(&self, file: u64, mut take: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<(u64, u64)> {
        let size = self.get(self.get(file, "file", "f_inode")?, "inode", "i_size")?;
        let mut here = 0;
        for (index, at, count) in self.cached(self.get(file, "file", "f_mapping")?)? {
            for (offset, at) in (0..count).map(|i| ((index + i) * PAGE, at + i * PAGE)).filter(|(offset, at)| *offset < size && self.memory.has(*at)) {
                let mut page = [0; PAGE as usize];
                self.memory.read(at, &mut page)?;
                let part = (size - offset).min(PAGE);
                take(offset, &page[..part as usize])?;
                here += part;
            }
        }
        Ok((size, size.saturating_sub(here)))
    }

    pub fn name(&self, dentry: u64) -> Result<String> {
        self.text(self.get(dentry, "dentry", "d_name.name")?, 256)
    }

    /// The open files of a process: the number of each, and the kernel's `struct file` of it.
    pub fn descriptors(&self, task: &Task) -> Result<Vec<(u32, u64)>> {
        let files = self.get(task.at, "task_struct", "files")?;
        if files == 0 {
            return Ok(Vec::new());
        }
        let table = self.get(files, "files_struct", "fdt")?;
        let (most, list) = (self.get(table, "fdtable", "max_fds")?, self.get(table, "fdtable", "fd")?);
        ensure!(most <= 1 << 20, "{most} open files cannot be right");
        let mut out = Vec::new();
        for number in 0..most {
            let file = self.u64(list + number * 8)?;
            if file != 0 {
                out.push((number as u32, file));
            }
        }
        Ok(out)
    }

    pub fn files(&self, task: &Task) -> Result<Vec<Open>> {
        let root = self.root_of(task).ok();
        let what = |file| self.open_file(file, root).unwrap_or_else(|e| format!("? ({e:#})"));
        Ok(self.descriptors(task)?.into_iter().map(|(number, file)| Open { number, what: what(file) }).collect())
    }

    fn open_file(&self, file: u64, root: Option<(u64, u64)>) -> Result<String> {
        let inode = self.get(file, "file", "f_inode")?;
        match self.get(inode, "inode", "i_mode")? & 0xf000 {
            0xc000 => self.socket(self.get(file, "file", "private_data")?),
            0x1000 => {
                let pipe = self.get(inode, "inode", "i_pipe")?;
                let waiting = self.get(pipe, "pipe_inode_info", "head")?.wrapping_sub(self.get(pipe, "pipe_inode_info", "tail")?) as u32;
                Ok(format!("pipe:[{}], {waiting} buffers waiting", self.get(inode, "inode", "i_ino")?))
            }
            0x8000 | 0x4000 | 0x2000 | 0x6000 => {
                let path = self.path(file, root)?;
                Ok(format!("{path} at {}", self.get(file, "file", "f_pos")?))
            }
            // no kind: one of the kernel's own (epoll, eventfd, timerfd, pidfd)
            _ => {
                let operations = self.get(file, "file", "f_op")?;
                Ok(self.name_of(operations).map_or("?".into(), |(name, _)| name.trim_end_matches("_fops").trim_end_matches("_operations").to_owned()))
            }
        }
    }

    fn socket(&self, socket: u64) -> Result<String> {
        let sk = self.get(socket, "socket", "sk")?;
        if sk == 0 {
            return Ok("socket, closed".into());
        }
        let common = |path: &str| self.get(sk, "sock", &format!("__sk_common.{path}"));
        let family = common("skc_family")?;
        let kind = self.get(sk, "sock", "sk_type")?;
        if family == 1 {
            let address = self.get(sk, "unix_sock", "addr")?;
            let path = if address == 0 { String::new() } else { self.text(address + self.at("unix_address", "name")?.0 + 2, 108)? };
            return Ok(format!("unix {path}").trim().to_owned());
        }
        if family != 2 && family != 10 {
            return Ok(format!("socket of family {family}"));
        }
        let (port, to) = (common("skc_num")?, u16::from_be(common("skc_dport")? as u16));
        let address = |four: &str, six: &str| -> Result<String> {
            if family == 2 {
                return Ok(std::net::Ipv4Addr::from((common(four)? as u32).to_ne_bytes()).to_string());
            }
            let (offset, _) = self.at("sock", &format!("__sk_common.{six}"))?;
            let mut bytes = [0; 16];
            self.read(sk + offset, &mut bytes)?;
            Ok(format!("[{}]", std::net::Ipv6Addr::from(bytes)))
        };
        let (here, there) = (address("skc_rcv_saddr", "skc_v6_rcv_saddr")?, address("skc_daddr", "skc_v6_daddr")?);
        let queued = self.get(sk, "sock", "sk_receive_queue.qlen")?;
        // include/net/tcp_states.h
        const STATES: [&str; 13] = ["", "established", "syn-sent", "syn-received", "fin-wait-1", "fin-wait-2", "time-wait", "closed", "close-wait", "last-ack", "listening", "closing", "new"];
        let state = common("skc_state")? as usize;
        Ok(match kind {
            1 if state == 10 => format!("tcp {here}:{port} listening, {} waiting to be accepted", self.get(sk, "sock", "sk_ack_backlog")?),
            1 => format!("tcp {here}:{port} to {there}:{to} {}, {queued} packets unread", STATES.get(state).unwrap_or(&"?")),
            2 => format!("udp {here}:{port}, {queued} packets unread"),
            _ => format!("socket of type {kind}"),
        })
    }

    // ---- what a process was started with ----

    pub fn tables_of(&self, mm: u64) -> Result<u64> {
        let tables = self.get(mm, "mm_struct", "pgd")?;
        self.translate(self.tables, tables).context("a process's page tables are not mapped")
    }

    /// The words of its command line. What a process shows of itself, read from its own memory.
    pub fn command(&self, task: &Task) -> Result<Vec<String>> {
        if task.mm == 0 {
            return Ok(Vec::new());
        }
        let (from, to) = (self.get(task.mm, "mm_struct", "arg_start")?, self.get(task.mm, "mm_struct", "arg_end")?);
        let mut bytes = vec![0; to.saturating_sub(from).min(1 << 16) as usize];
        self.read_in(self.tables_of(task.mm)?, from, &mut bytes)?;
        Ok(bytes.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| clean(&String::from_utf8_lossy(w))).collect())
    }

    /// Processes the kernel finds by number that its list of processes leaves out, and the other way round.
    pub fn hidden(&self) -> Result<Vec<Task>> {
        let (listed, numbered) = (self.processes()?, self.by_number()?);
        let known: HashSet<u32> = listed.iter().map(|task| task.tgid).collect();
        Ok(numbered.into_iter().filter(|task| !known.contains(&task.tgid)).collect())
    }
}
