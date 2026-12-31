//! Who waits for whom, over the whole machine.
//!
//! A thread that sleeps says in its registers which call it made and with what. What it named there leads to what it
//! waits for (a mutex, a pipe, a child, a file), and the kernel knows who has the other end of that. A thread is stuck
//! for good if everybody who could end its wait is stuck for good as well, and no time runs out.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::core::Registers;
use crate::kernel::{Arch, Kernel};
use crate::process::Task;

#[derive(Debug, Clone, PartialEq)]
pub enum For {
    Thread(u32),
    /// Any thread of any of these processes.
    Processes(Vec<u32>),
    Itself,
    /// Nobody can ever do it.
    Nobody,
    /// It is not known who.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Wait {
    /// As it is said after "waits": "for the lock at 0x1000, held by audit (75)".
    pub what: String,
    pub on: For,
    /// Whether it gives up by itself after a time.
    pub ends: bool,
    /// Whether all that is known is where it sleeps, and not what for.
    pub vague: bool,
}

impl Wait {
    fn new(what: String, on: For) -> Self {
        Self { what, on, ends: false, vague: false }
    }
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
    /// Those that serve a file system to the kernel (FUSE).
    servers: Vec<u32>,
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
        let what = match others[..] {
            [] => return Wait::new(format!("{what}, and nobody has the other end"), For::Nobody),
            [only] if only == me.tgid => format!("{what}, which only it can {does} itself"),
            [_] => format!("{what}, which only {} can {does}", names[0]),
            _ => format!("{what}, which {} can {does}", list(&names)),
        };
        Wait::new(what, For::Processes(others))
    }
}

impl Kernel {
    pub fn everybody(&self) -> Result<Everybody> {
        let mut every = Everybody { all: Vec::new(), pipes: HashMap::new(), sockets: HashMap::new(), connections: HashMap::new(), servers: Vec::new() };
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
            // a device
            0x2000 => {
                if self.name_of(self.get(file, "file", "f_op")?).is_some_and(|(name, into)| name == "fuse_dev_operations" && into == 0) && every.servers.last() != Some(&process.pid) {
                    every.servers.push(process.pid);
                }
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
            Arch::Arm64 => [registers.first, registers.general[1], registers.general[2], registers.general[3]],
            Arch::X86_64 => [registers.general[14], registers.general[13], registers.general[12], registers.general[7]],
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
                    [_] => Some(Wait::new(format!("for its child {} to end", names[0]), For::Processes(children))),
                    _ => Some(Wait::new(format!("for one of its children {} to end", list(&names)), For::Processes(children))),
                }
            }
            "read" | "readv" | "recvfrom" | "recvmsg" => self.other_end(every, process, words[0], true)?,
            "write" | "writev" | "sendto" | "sendmsg" => self.other_end(every, process, words[0], false)?,
            // fcntl(F_SETLKW), and with a lock of the open file (F_OFD_SETLKW)
            "flock" => self.file_lock(every, process, words[0], "flc_flock")?,
            "fcntl" if words[1] == 7 || words[1] == 38 => self.file_lock(every, process, words[0], "flc_posix")?,
            _ => None,
        }
        .or_else(|| self.served(every, process, thread)))
    }

    /// Any call that has to do with a file can end up waiting for the program that serves its file system.
    fn served(&self, every: &Everybody, process: &Task, thread: &Task) -> Option<Wait> {
        let stack = self.kernel_stack(thread).ok()?;
        let asks = stack.iter().any(|at| self.name_of(*at).is_some_and(|(name, _)| name == "request_wait_answer"));
        (asks && !every.servers.is_empty()).then(|| every.one_of(process, &every.servers, "for a file system that a program serves".into(), "answer for"))
    }

    fn futex(&self, every: &Everybody, process: &Task, threads: &[Task], thread: &Task, [word, how, _, until]: [u64; 4]) -> Result<Wait> {
        let wait = self.futex_word(every, process, threads, thread, word, how)?;
        Ok(if until == 0 { wait } else { Wait { what: format!("{}, for a time", wait.what), ends: true, ..wait } })
    }

    fn futex_word(&self, every: &Everybody, process: &Task, threads: &[Task], thread: &Task, word: u64, how: u64) -> Result<Wait> {
        let tables = self.tables_of(process.mm)?;
        let mut mutex = [0; 20];
        let whole = self.read_in(tables, word, &mut mutex).is_ok();
        if let Some(owner) = whole.then(|| owner_of(&mutex, how)).flatten() {
            let held = format!("for the lock at {word:#x}");
            return Ok(match threads.iter().find(|t| t.inside == owner) {
                Some(held_by) if held_by.pid == thread.pid => Wait::new(format!("{held}, which it holds itself"), For::Itself),
                Some(held_by) => Wait::new(format!("{held}, held by {} ({})", held_by.name, held_by.pid), For::Thread(held_by.pid)),
                None => {
                    // a fork takes along one thread and every lock, also those that other threads held
                    let forked = every.process(process.parent).filter(|(_, threads)| threads.iter().any(|t| t.inside == owner));
                    let from = forked.map_or("a thread that is gone".into(), |(parent, _)| format!("a thread of {} ({}), which it was forked from while that thread held it", parent.name, parent.pid));
                    Wait::new(format!("{held}, held by {from}"), For::Nobody)
                }
            });
        }
        // pthread_join sleeps on a word glibc keeps of the other thread, just below or above its thread pointer. The
        // kernel itself clears it when that thread ends, so it is waited for as shared, which nothing else there is
        const PRIVATE: u64 = 128;
        let near = |t: &&Task| t.pid != thread.pid && self.registers(t).is_ok_and(|r| r.thread_pointer.abs_diff(word) < 4096);
        if let Some(ends) = threads.iter().filter(|_| how & PRIVATE == 0).find(near) {
            return Ok(Wait::new(format!("for {} ({}) to end", ends.name, ends.pid), For::Thread(ends.pid)));
        }
        // after a fork the child has one thread, however many its parent has, and waits for the others for ever: for a
        // lock one of them held, or for the work they were to do
        let alone = threads.iter().filter(|t| !matches!(t.state, 'Z' | 'X')).count() == 1;
        if let Some((parent, others)) = every.process(process.parent).filter(|(parent, others)| how & PRIVATE != 0 && alone && others.len() > 1 && parent.name == process.name) {
            let what = format!("on the word at {word:#x} for another thread, and it has no other: {} ({}), which it was forked from, has {}", parent.name, parent.pid, others.len());
            return Ok(Wait::new(what, For::Nobody));
        }
        // one that is not shared with other processes is for the threads of this one to change
        let on = if how & PRIVATE != 0 { For::Processes(vec![process.pid]) } else { For::Unknown };
        Ok(Wait { vague: true, ..Wait::new(format!("on the word at {word:#x}"), on) })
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
                let (time, _) = self.at("sock", if reading { "sk_rcvtimeo" } else { "sk_sndtimeo" })?;
                let ends = self.u64(sock + time)? < i64::MAX as u64;
                every.sockets.get(&peer).map(|holders| Wait { ends, ..every.one_of(process, holders, what, if reading { "write to" } else { "read from" }) })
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
            [only] => Some(Wait::new(format!("for the lock of {path}, held by {}", names[0]), For::Processes(vec![only]))),
            // all of them would have to let go
            _ => Some(Wait::new(format!("for the lock of {path}, held by {}", list(&names)), For::Unknown)),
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
}

/// Something in the machine that will never go on by itself.
pub struct Stuck<'a> {
    /// The threads that wait for each other, in order, or the one that waits for nobody or itself.
    pub ring: Vec<&'a Thread>,
    /// How many more wait for one of these, or for one that does.
    pub behind: usize,
}

/// Every thread that is stuck for good. At first all are that wait for somebody known, with no time to run out. Then
/// each that could still be helped by one that is not among them is taken out, until none is.
fn never(all: &HashMap<u32, Vec<Thread>>) -> HashSet<u32> {
    fn waits(thread: &Thread) -> Option<&Wait> {
        thread.wait.as_ref().filter(|wait| !wait.ends && wait.on != For::Unknown)
    }
    let mut never: HashSet<u32> = all.values().flatten().filter(|t| waits(t).is_some()).map(|t| t.task.pid).collect();
    loop {
        let helped: Vec<u32> = all
            .values()
            .flatten()
            .filter(|thread| never.contains(&thread.task.pid))
            .filter(|thread| match waits(thread).map(|wait| &wait.on) {
                Some(For::Thread(pid)) => !never.contains(pid),
                // a thread that has ended does nothing any more
                Some(For::Processes(pids)) => pids.iter().filter_map(|pid| all.get(pid)).flatten().any(|t| !matches!(t.task.state, 'Z' | 'X') && !never.contains(&t.task.pid)),
                _ => false,
            })
            .map(|thread| thread.task.pid)
            .collect();
        if helped.is_empty() {
            return never;
        }
        never.retain(|pid| !helped.contains(pid));
    }
}

/// What is stuck, each piece once, and how many wait behind it.
pub fn stuck(all: &HashMap<u32, Vec<Thread>>) -> Vec<Stuck<'_>> {
    let never = never(all);
    let threads: HashMap<u32, &Thread> = all.values().flatten().map(|t| (t.task.pid, t)).collect();
    // from each to one that it waits for: itself where it could be, and else one of which more is known than where it is
    let next = |thread: &Thread| -> Option<u32> {
        match &thread.wait.as_ref()?.on {
            For::Thread(pid) => Some(*pid),
            For::Processes(pids) => {
                let among = pids.iter().filter_map(|pid| all.get(pid)).flatten().filter(|t| never.contains(&t.task.pid));
                among.min_by_key(|t| (t.wait.as_ref().is_none_or(|w| w.vague), t.task.pid != thread.task.pid, t.task.pid)).map(|t| t.task.pid)
            }
            _ => None,
        }
    };
    let mut found: Vec<(Vec<u32>, usize)> = Vec::new();
    let mut ends: HashMap<u32, usize> = HashMap::new();
    let mut order: Vec<u32> = never.iter().copied().collect();
    order.sort_unstable();
    for first in order {
        let (mut path, mut at) = (Vec::new(), first);
        let end = loop {
            if let Some(end) = ends.get(&at) {
                break *end;
            }
            if let Some(from) = path.iter().position(|pid| *pid == at) {
                found.push((path[from..].to_vec(), 0));
                break found.len() - 1;
            }
            path.push(at);
            match next(threads[&at]) {
                Some(to) => at = to,
                None => {
                    found.push((vec![at], 0));
                    break found.len() - 1;
                }
            }
        };
        for pid in path {
            ends.insert(pid, end);
            found[end].1 += usize::from(!found[end].0.contains(&pid));
        }
    }
    found.into_iter().map(|(ring, behind)| Stuck { ring: ring.iter().map(|pid| threads[pid]).collect(), behind }).collect()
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
        Thread { task, processor: None, call: None, wait: on.map(|on| Wait::new(String::new(), on)) }
    }

    fn told(threads: Vec<Thread>) -> Vec<(Vec<u32>, usize)> {
        let mut all: HashMap<u32, Vec<Thread>> = HashMap::new();
        threads.into_iter().for_each(|t| all.entry(t.task.tgid).or_default().push(t));
        stuck(&all).iter().map(|s| (s.ring.iter().map(|t| t.task.pid).collect(), s.behind)).collect()
    }

    #[test]
    fn a_ring_is_told_once_with_who_waits_behind_it() {
        let all = vec![thread(1, 1, Some(For::Thread(2))), thread(2, 1, Some(For::Thread(3))), thread(3, 1, Some(For::Thread(2))), thread(4, 1, Some(For::Thread(1)))];
        assert_eq!(told(all), [(vec![2, 3], 2)]);
    }

    #[test]
    fn who_can_still_be_helped_is_not_stuck() {
        let parent = || thread(10, 10, Some(For::Processes(vec![20])));
        assert_eq!(told(vec![parent(), thread(20, 20, Some(For::Processes(vec![10])))]), [(vec![10, 20], 0)]);
        // another thread of the child is free
        assert_eq!(told(vec![parent(), thread(20, 20, Some(For::Processes(vec![10]))), thread(21, 20, None)]), []);
        // one of two would do, and one of them is free
        assert_eq!(told(vec![thread(1, 1, Some(For::Processes(vec![2, 3]))), thread(2, 2, Some(For::Processes(vec![1]))), thread(3, 3, None)]), []);
        // the time of one of the two runs out
        let mut ends = thread(20, 20, Some(For::Processes(vec![10])));
        ends.wait.as_mut().expect("a wait").ends = true;
        assert_eq!(told(vec![parent(), ends]), []);
        // nobody knows who wakes it
        assert_eq!(told(vec![parent(), thread(20, 20, Some(For::Unknown))]), []);
    }

    #[test]
    fn who_waits_for_nobody_or_itself_is_a_piece_of_its_own() {
        let all = vec![thread(1, 1, Some(For::Nobody)), thread(2, 1, Some(For::Itself)), thread(3, 1, Some(For::Thread(1)))];
        assert_eq!(told(all), [(vec![1], 1), (vec![2], 0)]);
        // a writer to a pipe that only its own process reads, with a thread of it that has ended
        let mut gone = thread(6, 5, None);
        gone.task.state = 'Z';
        assert_eq!(told(vec![thread(5, 5, Some(For::Processes(vec![5]))), gone]), [(vec![5], 0)]);
    }
}
