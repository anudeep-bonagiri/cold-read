//! Who waits for whom, over the whole machine.
//!
//! A thread that sleeps says in its registers which call it made and with what. What it named there leads to what it
//! waits for (a mutex, a pipe, a child, a file), and the kernel knows who has the other end of that. A ring of these
//! never ends, and neither does a wait for somebody who is gone.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::core::Registers;
use crate::kernel::{Arch, Kernel};
use crate::process::Task;

#[derive(Debug, Clone, PartialEq)]
pub enum For {
    Thread(u32),
    /// Any thread of a process, by the number of the process.
    Process(u32),
    Itself,
    /// Nobody can ever do it.
    Nobody,
    /// More than one could, or it is not known who.
    Open,
}

#[derive(Debug, Clone)]
pub struct Wait {
    /// As it is said after "waits": "for the lock at 0x1000, held by audit (75)".
    pub what: String,
    pub on: For,
}

pub struct Thread {
    pub task: Task,
    /// The processor it was on.
    pub processor: Option<usize>,
    pub call: Option<String>,
    pub wait: Option<Wait>,
}

struct Holder {
    process: u32,
    reads: bool,
    writes: bool,
}

/// Every process with its threads, and who has which pipe and socket open.
pub struct Everybody {
    all: Vec<(Task, Vec<Task>)>,
    pipes: HashMap<u64, Vec<Holder>>,
    sockets: HashMap<u64, Vec<u32>>,
    /// TCP connections by their two ends: address and port here, address and port there.
    connections: HashMap<[u64; 4], u64>,
}

fn list(of: &[String]) -> String {
    match of {
        [] => String::new(),
        [one] => one.clone(),
        [all @ .., last] => format!("{} and {last}", all.join(", ")),
    }
}

impl Everybody {
    fn process(&self, pid: u32) -> Option<&(Task, Vec<Task>)> {
        self.all.iter().find(|(task, _)| task.pid == pid)
    }

    fn name(&self, pid: u32) -> String {
        self.process(pid).map_or(format!("({pid})"), |(task, _)| format!("{} ({pid})", task.name))
    }

    /// What it is to wait for one of `holders`, of a thing called `what`.
    fn one_of(&self, me: &Task, holders: &[u32], what: String, does: &str) -> Wait {
        let mut others: Vec<u32> = holders.to_vec();
        others.sort_unstable();
        others.dedup();
        let names: Vec<String> = others.iter().map(|pid| if *pid == me.tgid { "itself".into() } else { self.name(*pid) }).collect();
        match others[..] {
            [] => Wait { what: format!("{what}, and nobody has the other end"), on: For::Nobody },
            [only] if only == me.tgid => Wait { what: format!("{what}, which only it can {does} itself"), on: For::Process(only) },
            [only] => Wait { what: format!("{what}, which only {} can {does}", names[0]), on: For::Process(only) },
            _ => Wait { what: format!("{what}, which {} can {does}", list(&names)), on: For::Open },
        }
    }
}

impl Kernel {
    pub fn everybody(&self) -> Result<Everybody> {
        let mut every = Everybody { all: Vec::new(), pipes: HashMap::new(), sockets: HashMap::new(), connections: HashMap::new() };
        for process in self.processes()? {
            for (_, file) in self.descriptors(&process).unwrap_or_default() {
                // one broken file is not a reason to know nothing of the rest
                let _ = self.note_file(&process, file, &mut every);
            }
            let threads = self.threads(&process)?;
            every.all.push((process, threads));
        }
        Ok(every)
    }

    fn note_file(&self, process: &Task, file: u64, every: &mut Everybody) -> Result<()> {
        let inode = self.get(file, "file", "f_inode")?;
        match self.get(inode, "inode", "i_mode")? & 0xf000 {
            0x1000 => {
                let (pipe, mode) = (self.get(inode, "inode", "i_pipe")?, self.get(file, "file", "f_mode")?);
                every.pipes.entry(pipe).or_default().push(Holder { process: process.pid, reads: mode & 1 != 0, writes: mode & 2 != 0 });
            }
            0xc000 => {
                let sock = self.get(self.get(file, "file", "private_data")?, "socket", "sk")?;
                if sock != 0 {
                    every.sockets.entry(sock).or_default().push(process.pid);
                    if let Some(ends) = self.ends(sock)? {
                        every.connections.insert(ends, sock);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The two ends of a TCP connection over IPv4: here, and there.
    fn ends(&self, sock: u64) -> Result<Option<[u64; 4]>> {
        let common = |path: &str| self.get(sock, "sock", &format!("__sk_common.{path}"));
        if common("skc_family")? != 2 || self.get(sock, "sock", "sk_type")? != 1 || common("skc_dport")? == 0 {
            return Ok(None);
        }
        Ok(Some([common("skc_rcv_saddr")?, common("skc_num")?, common("skc_daddr")?, u64::from(u16::from_be(common("skc_dport")? as u16))]))
    }

    /// What a thread that sleeps in `call` waits for.
    fn wait_of(&self, every: &Everybody, process: &Task, threads: &[Task], thread: &Task, call: &str, registers: &Registers) -> Result<Option<Wait>> {
        let words = match self.arch {
            Arch::Arm64 => [registers.first, registers.general[1], registers.general[2]],
            Arch::X86_64 => [registers.general[14], registers.general[13], registers.general[12]],
        };
        Ok(match call {
            "futex" => Some(self.futex(every, process, threads, thread, words)?),
            "wait4" | "waitid" => {
                // waitid(P_PID, pid), and wait4(pid)
                let one = if call == "wait4" { Some(words[0] as i32) } else { (words[0] == 1).then_some(words[1] as i32) };
                let one = one.filter(|pid| *pid > 0).map(|pid| pid as u32);
                let children = every.all.iter().map(|(task, _)| task).filter(|t| t.parent == process.pid && t.state != 'Z' && one.is_none_or(|pid| t.inside == pid));
                let children: Vec<u32> = children.map(|t| t.pid).collect();
                let names: Vec<String> = children.iter().map(|pid| every.name(*pid)).collect();
                match children[..] {
                    [] => None,
                    [only] => Some(Wait { what: format!("for its child {} to end", names[0]), on: For::Process(only) }),
                    _ => Some(Wait { what: format!("for one of its children {} to end", list(&names)), on: For::Open }),
                }
            }
            "read" | "readv" | "recvfrom" | "recvmsg" => self.other_end(every, process, words[0], true)?,
            "write" | "writev" | "sendto" | "sendmsg" => self.other_end(every, process, words[0], false)?,
            // fcntl(F_SETLKW), and with a lock of the open file (F_OFD_SETLKW)
            "flock" => self.file_lock(every, process, words[0], "flc_flock")?,
            "fcntl" if words[1] == 7 || words[1] == 38 => self.file_lock(every, process, words[0], "flc_posix")?,
            _ => None,
        })
    }

    fn futex(&self, every: &Everybody, process: &Task, threads: &[Task], thread: &Task, [word, how, value]: [u64; 3]) -> Result<Wait> {
        let tables = self.tables_of(process.mm)?;
        let mut mutex = [0; 20];
        let whole = self.read_in(tables, word, &mut mutex).is_ok();
        if let Some(owner) = whole.then(|| owner_of(&mutex, how)).flatten() {
            let held = format!("for the lock at {word:#x}");
            return Ok(match threads.iter().find(|t| t.inside == owner) {
                Some(held_by) if held_by.pid == thread.pid => Wait { what: format!("{held}, which it holds itself"), on: For::Itself },
                Some(held_by) => Wait { what: format!("{held}, held by {} ({})", held_by.name, held_by.pid), on: For::Thread(held_by.pid) },
                None => {
                    // a fork takes along one thread and every lock, also those that other threads held
                    let forked = every.process(process.parent).filter(|(_, threads)| threads.iter().any(|t| t.inside == owner));
                    let from = forked.map_or("a thread that is gone".into(), |(parent, _)| format!("a thread of {} ({}), which it was forked from while that thread held it", parent.name, parent.pid));
                    Wait { what: format!("{held}, held by {from}"), on: For::Nobody }
                }
            });
        }
        let now = u32::from_le_bytes([mutex[0], mutex[1], mutex[2], mutex[3]]);
        if whole && u64::from(now) == value & 0xffff_ffff {
            // pthread_join sleeps on the number of the thread, which the kernel clears when that ends; the number is
            // kept in what glibc has of the thread, beside its thread pointer
            let near = |t: &&Task| t.pid != thread.pid && t.inside == now && self.registers(t).is_ok_and(|r| r.thread_pointer.abs_diff(word) < 4096);
            if let Some(ends) = threads.iter().find(near) {
                return Ok(Wait { what: format!("for {} ({}) to end", ends.name, ends.pid), on: For::Thread(ends.pid) });
            }
        }
        Ok(Wait { what: format!("on the word at {word:#x}"), on: For::Open })
    }

    /// Who can end a wait to read from an open file, or to write to it.
    fn other_end(&self, every: &Everybody, process: &Task, number: u64, reading: bool) -> Result<Option<Wait>> {
        let Some((_, file)) = self.descriptors(process)?.into_iter().find(|(n, _)| u64::from(*n) == number) else { return Ok(None) };
        let inode = self.get(file, "file", "f_inode")?;
        let ino = self.get(inode, "inode", "i_ino")?;
        Ok(match self.get(inode, "inode", "i_mode")? & 0xf000 {
            0x1000 => {
                let pipe = self.get(inode, "inode", "i_pipe")?;
                let holders: Vec<u32> = every.pipes.get(&pipe).into_iter().flatten().filter(|h| if reading { h.writes } else { h.reads }).map(|h| h.process).collect();
                let (what, does) = if reading { (format!("to read from pipe:[{ino}], which is empty"), "write to") } else { (format!("to write to pipe:[{ino}], which is full"), "read from") };
                Some(every.one_of(process, &holders, what, does))
            }
            0xc000 => {
                let sock = self.get(self.get(file, "file", "private_data")?, "socket", "sk")?;
                let family = self.get(sock, "sock", "__sk_common.skc_family")?;
                let peer = if family == 1 {
                    self.get(sock, "unix_sock", "peer")?
                } else {
                    self.ends(sock)?.and_then(|[here, port, there, to]| every.connections.get(&[there, to, here, port])).copied().unwrap_or(0)
                };
                let kind = if family == 1 { "unix socket" } else { "connection" };
                let what = if reading { format!("to read from a {kind}, where nothing came") } else { format!("to write to a {kind}, which is full") };
                // one that leads out of the machine has nobody here
                every.sockets.get(&peer).map(|holders| every.one_of(process, holders, what, if reading { "write to" } else { "read from" }))
            }
            _ => None,
        })
    }

    /// Who holds a lock of a file: flock() has them on the open file, and fcntl() on the process.
    fn file_lock(&self, every: &Everybody, process: &Task, number: u64, kind: &str) -> Result<Option<Wait>> {
        let Some((_, file)) = self.descriptors(process)?.into_iter().find(|(n, _)| u64::from(*n) == number) else { return Ok(None) };
        let locks = self.get(self.get(file, "file", "f_inode")?, "inode", "i_flctx")?;
        if locks == 0 {
            return Ok(None);
        }
        let (head, _) = self.at("file_lock_context", kind)?;
        let holders = self.list(locks + head, "file_lock_core", "flc_list")?.into_iter().map(|lock| Ok(self.get(lock, "file_lock_core", "flc_pid")? as u32)).collect::<Result<Vec<_>>>()?;
        let holders: Vec<u32> = holders.into_iter().filter(|pid| *pid != process.pid).collect();
        let path = self.path(file, self.root_of(process).ok())?;
        let names: Vec<String> = holders.iter().map(|pid| every.name(*pid)).collect();
        Ok(match holders[..] {
            [] => None,
            [only] => Some(Wait { what: format!("for the lock of {path}, held by {}", names[0]), on: For::Process(only) }),
            _ => Some(Wait { what: format!("for the lock of {path}, held by {}", list(&names)), on: For::Open }),
        })
    }

    /// What every thread of a process was at.
    pub fn threads_of(&self, every: &Everybody, pid: u32) -> Result<Vec<Thread>> {
        let Some((process, threads)) = every.process(pid) else { return Ok(Vec::new()) };
        threads
            .iter()
            .map(|thread| {
                let processor = self.on_processor(thread)?;
                // a thread of the kernel has made no call: what is where a program's registers would be is not one's
                let registers = if process.mm == 0 || processor.is_some() { None } else { self.registers(thread).ok() };
                let call = registers.as_ref().filter(|r| r.call >= 0).and_then(|r| self.call_name(r.call));
                let asleep = !matches!(thread.state, 'R' | 'Z' | 'X');
                let wait = registers.as_ref().zip(call.as_deref()).filter(|_| asleep).and_then(|(r, call)| self.wait_of(every, process, threads, thread, call, r).ok().flatten());
                Ok(Thread { task: thread.clone(), processor, call, wait })
            })
            .collect()
    }

    /// Everything in the machine that waits and will never be done waiting: each a chain, in order.
    pub fn stuck<'a>(&self, all: &'a HashMap<u32, Vec<Thread>>) -> Vec<Vec<&'a Thread>> {
        let mut told = HashSet::new();
        let mut found = Vec::new();
        let mut first: Vec<&Thread> = all.values().flatten().collect();
        first.sort_by_key(|thread| thread.task.pid);
        for thread in first {
            let Some(chain) = chain(thread, all) else { continue };
            // the same ring from another of its threads is the same news
            let mut who: Vec<u32> = chain.iter().map(|t| t.task.pid).collect();
            who.sort_unstable();
            if told.insert(who) {
                found.push(chain);
            }
        }
        found
    }
}

/// From a thread on to those it waits for, until it comes back to the first, or to somebody who will never come.
fn chain<'a>(first: &'a Thread, all: &'a HashMap<u32, Vec<Thread>>) -> Option<Vec<&'a Thread>> {
    fn follow<'a>(path: &mut Vec<&'a Thread>, all: &'a HashMap<u32, Vec<Thread>>) -> bool {
        let last = path[path.len() - 1];
        let Some(wait) = &last.wait else { return false };
        let next: Vec<&Thread> = match wait.on {
            For::Itself | For::Nobody => return path.len() == 1,
            For::Open => return false,
            For::Thread(pid) => all.values().flatten().filter(|t| t.task.pid == pid).collect(),
            For::Process(pid) => {
                let threads = all.get(&pid).map_or(&[][..], Vec::as_slice);
                // a process of which one thread can still go on may yet do it
                if threads.iter().any(|t| t.wait.is_none()) {
                    return false;
                }
                threads.iter().collect()
            }
        };
        next.into_iter().any(|thread| {
            if thread.task.pid == path[0].task.pid {
                return true;
            }
            if path.len() > 64 || path.iter().any(|t| t.task.pid == thread.task.pid) {
                return false;
            }
            path.push(thread);
            let ends = follow(path, all);
            if !ends {
                path.pop();
            }
            ends
        })
    }
    let mut path = vec![first];
    follow(&mut path, all).then_some(path)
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

#[cfg(test)]
mod tests {
    use super::*;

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

    fn thread(pid: u32, tgid: u32, on: Option<For>) -> Thread {
        let task = Task { at: 0, pid, tgid, parent: 1, name: format!("t{pid}"), state: 'S', uid: 0, started: 0, mm: 1, inside: pid };
        Thread { task, processor: None, call: None, wait: on.map(|on| Wait { what: String::new(), on }) }
    }

    fn told(all: Vec<Thread>) -> impl Fn(u32) -> Option<Vec<u32>> {
        let mut machine: HashMap<u32, Vec<Thread>> = HashMap::new();
        all.into_iter().for_each(|t| machine.entry(t.task.tgid).or_default().push(t));
        move |pid| chain(machine.values().flatten().find(|t| t.task.pid == pid).expect("a thread"), &machine).map(|c| c.iter().map(|t| t.task.pid).collect())
    }

    #[test]
    fn a_ring_is_told_from_a_queue() {
        let ring = told(vec![thread(1, 1, Some(For::Thread(2))), thread(2, 1, Some(For::Thread(3))), thread(3, 1, Some(For::Thread(2)))]);
        assert_eq!((ring(2), ring(3)), (Some(vec![2, 3]), Some(vec![3, 2])));
        assert_eq!(ring(1), None, "one that waits for the ring is not of it");
    }

    #[test]
    fn a_process_that_can_still_go_on_is_not_stuck() {
        let parent = || thread(10, 10, Some(For::Process(20)));
        let stuck = told(vec![parent(), thread(20, 20, Some(For::Process(10)))]);
        assert_eq!(stuck(10), Some(vec![10, 20]));
        let not = told(vec![parent(), thread(20, 20, Some(For::Process(10))), thread(21, 20, None)]);
        assert_eq!(not(10), None);
    }

    #[test]
    fn a_wait_for_nobody_is_told_once_and_not_by_those_behind_it() {
        let all = told(vec![thread(1, 1, Some(For::Nobody)), thread(2, 1, Some(For::Itself)), thread(3, 1, Some(For::Thread(1)))]);
        assert_eq!((all(1), all(2), all(3)), (Some(vec![1]), Some(vec![2]), None));
    }
}
