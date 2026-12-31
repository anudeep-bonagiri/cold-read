mod btf;
mod check;
mod core;
mod diff;
mod kernel;
mod log;
mod memory;
mod point;
mod process;
mod processor;
mod stack;
mod stuck;
mod wire;

use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use btf::Btf;
use kernel::{Arch, Kernel};
use memory::{Memory, PAGE, create};

const TYPES: &[(&str, Arch, &[u8])] = &[
    ("6.18.66", Arch::Arm64, include_bytes!("../profiles/6.18.66-arm64.btf")),
    ("6.18.66", Arch::X86_64, include_bytes!("../profiles/6.18.66-x86-64.btf")),
];

/// Reads a virtax point from the outside. No machine is started and nothing is written to the point.
#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    of: Of,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Of {
    /// A point, by its id
    #[arg(long, global = true)]
    point: Option<String>,
    /// A machine: its newest point
    #[arg(long, global = true)]
    machine: Option<String>,
    /// A copy of a machine's memory in a file
    #[arg(long, global = true)]
    file: Option<PathBuf>,
    /// Read the point's memory from the pool, even while the worker has it in its own
    #[arg(long, global = true)]
    pool: bool,
    /// BTF of the guest's kernel, for one that carries none and is not virtax's own
    #[arg(long, global = true)]
    types: Option<PathBuf>,
    /// Whether to keep account of the pages that are read, for a small copy
    #[arg(skip)]
    note: bool,
}

#[derive(Subcommand)]
enum Command {
    /// The cluster's points
    Points,
    /// What kernel it is, and how it was found
    Kernel,
    /// Its processes
    Ps {
        /// And their threads
        #[arg(long)]
        threads: bool,
    },
    /// A process's memory areas
    Maps { pid: u32 },
    /// A process's open files and sockets
    Files { pid: u32 },
    /// What each thread of a process waits for, and who waits for whom. Without a process: all that is stuck for good
    Why {
        pid: Option<u32>,
        /// And where each thread is in the kernel
        #[arg(long)]
        stack: bool,
    },
    /// Who wrote what between two points: of one machine, or of two forks of one point
    Diff {
        /// The first point, or a copy in a file
        before: String,
        /// The second
        after: String,
        /// What changed in the memory of this process, by its own addresses
        #[arg(long)]
        pid: Option<u32>,
        /// How many lines, the largest first
        #[arg(long, default_value_t = 24)]
        lines: usize,
    },
    /// Signs that the machine is not what it says it is
    Check,
    /// The kernel's log
    Dmesg,
    /// Writes the program a process runs, out of memory, whether or not it is still on the disk
    Recover {
        pid: u32,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// The call into the kernel each of a process's threads is in
    Calls { pid: u32 },
    /// Writes a copy of the point's memory that --file reads on any computer
    Copy {
        #[arg(short, long)]
        output: PathBuf,
        /// Only the pages the other commands read of it: enough for them, and small
        #[arg(long)]
        small: bool,
    },
    /// Writes the whole memory as a crash dump of the kernel's, for drgn and crash
    Dump {
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Writes a core file of a process, for gdb and any other tool that reads one
    Core {
        pid: u32,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

/// What reading a point may cost the worker. The memory that is read belongs to whoever runs the machine, and may be
/// made to be read wrong. So this stops before it takes what the worker's machines need, and is the first to go when
/// the worker has none left: virtax runs its machines at 500.
fn be_small(already: u64) {
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    let most = already + (4 << 30);
    let limit = libc::rlimit { rlim_cur: most as _, rlim_max: most as _ };
    // SAFETY: setrlimit reads the struct it is given, which lives through the call.
    unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) };
}

fn found(memory: Memory, state: Option<Vec<u8>>, of: &Of) -> Result<Kernel> {
    *memory.noted.borrow_mut() = of.note.then(Default::default);
    Kernel::find(memory, state, |release, arch| match &of.types {
        Some(path) => Btf::parse(&std::fs::read(path)?),
        None => {
            let known = TYPES.iter().find(|(known, of, _)| *of == arch && release == *known);
            Btf::parse(known.with_context(|| format!("no type layouts for kernel {release}: give them with --types FILE"))?.2)
        }
    })
}

fn of_file(file: &Path, of: &Of) -> Result<Kernel> {
    let (memory, state) = Memory::of_file(file)?;
    be_small(memory.size());
    found(memory, state, of)
}

fn of_point(record: &point::Record, id: &str, of: &Of) -> Result<Kernel> {
    let point = record.point(id)?;
    let memory = Memory::of_layers(&point.layers, point.size, of.pool, |name| record.layer(name))?;
    found(memory, point.state, of).with_context(|| format!("point {id}"))
}

fn open(of: &Of) -> Result<Kernel> {
    match (&of.file, &of.point, &of.machine) {
        (Some(file), ..) => of_file(file, of),
        (_, Some(point), _) => of_point(&point::Record::open()?, point, of),
        (.., Some(machine)) => {
            let record = point::Record::open()?;
            let newest = record.points()?.into_iter().filter(|p| p.machine == *machine).max_by_key(|p| p.made);
            let newest = newest.with_context(|| format!("machine {machine} has no point: capture one with vx machine capture {machine}"))?;
            of_point(&record, &newest.id, of)
        }
        _ => anyhow::bail!("say what to read: --point ID, --machine ID or --file PATH"),
    }
}

/// Two points, or two files, and how many seconds are between them where that is known.
fn open_two(of: &Of, before: &str, after: &str) -> Result<(Kernel, Kernel, Option<f64>)> {
    if Path::new(before).is_file() && Path::new(after).is_file() {
        return Ok((of_file(before.as_ref(), of)?, of_file(after.as_ref(), of)?, None));
    }
    let record = point::Record::open()?;
    let points = record.points()?;
    let made = |id: &str| points.iter().find(|p| p.id == id).map(|p| p.made.0 as f64 + p.made.1 as f64 / 1e9);
    let apart = made(before).zip(made(after)).map(|(a, b)| b - a);
    Ok((of_point(&record, before, of)?, of_point(&record, after, of)?, apart))
}

fn show_diff(before: &Kernel, after: &Kernel, apart: Option<f64>, lines: usize) -> Result<()> {
    let diff = diff::between(before, after)?;
    let (pages, changed) = diff.shares.iter().fold((0, 0), |(p, c), share| (p + share.pages, c + share.changed));
    let apart = apart.map_or(String::new(), |s| format!("{s:.1} s apart: "));
    println!("{apart}{} KiB written, {} KiB of it not as it was", pages * PAGE >> 10, changed * PAGE >> 10);
    for (what, tasks) in [("started", &diff.started), ("ended", &diff.ended)] {
        for task in tasks {
            println!("{what:<8} {} ({})", task.name, task.pid);
        }
    }
    println!("{:>12} {:>12}  {:<24} WHAT", "KiB WRITTEN", "CHANGED", "WHO");
    for share in diff.shares.iter().take(lines) {
        println!("{:>12} {:>12}  {:<24} {}", share.pages * PAGE >> 10, share.changed * PAGE >> 10, share.who, share.what);
    }
    if let Some(rest) = diff.shares.get(lines..).filter(|rest| !rest.is_empty()) {
        println!("{:>12} {:>12}  and {} more", rest.iter().map(|s| s.pages * PAGE >> 10).sum::<u64>(), rest.iter().map(|s| s.changed * PAGE >> 10).sum::<u64>(), rest.len());
    }
    Ok(())
}

fn show_changes(before: &Kernel, after: &Kernel, pid: u32, lines: usize) -> Result<()> {
    let process = after.processes()?.into_iter().find(|t| t.pid == pid).with_context(|| format!("no process {pid} in the second point"))?;
    for part in diff::inside(before, after, &process)? {
        let bytes: usize = part.changes.iter().map(|c| c.is.len()).sum();
        println!("{:012x}-{:012x} {}: {bytes} bytes in {} places changed, {} KiB new", part.area.start, part.area.end, part.what, part.changes.len(), part.new * PAGE >> 10);
        for change in part.changes.iter().take(lines) {
            println!("  {:012x}  {}  ->  {}", change.at, diff::shown(&change.was, 48), diff::shown(&change.is, 48));
        }
        if part.changes.len() > lines {
            println!("  and {} more places", part.changes.len() - lines);
        }
    }
    Ok(())
}

/// What a thread was doing, in words.
fn state_of(thread: &stuck::Thread) -> String {
    match (thread.processor, &thread.call, &thread.wait) {
        (Some(cpu), ..) => format!("was running, on processor {cpu}"),
        // on its way back to its program, or stopped in the middle of it
        _ if thread.task.state == 'R' => "is ready to run, and has no processor".into(),
        (_, Some(call), Some(wait)) => format!("waits in {call} {}", wait.what),
        (_, Some(call), None) => format!("waits in {call}"),
        _ => "waits, and made no call".into(),
    }
}

/// Reads all that the commands read of a point, for a small copy to have it.
fn touch(kernel: &Kernel) -> Result<()> {
    kernel.log()?;
    kernel.check()?;
    let every = kernel.everybody()?;
    for process in kernel.processes()? {
        let _ = kernel.threads_of(&every, process.pid);
        let _ = (kernel.command(&process), kernel.files(&process), kernel.threads(&process), kernel.threads(&process).map(|all| all.iter().map(|t| kernel.kernel_stack(t).is_ok()).collect::<Vec<_>>()));
        let areas = kernel.areas(&process)?;
        if process.mm != 0 && process.parent != 0 && process.uid == 0 && areas.iter().map(|a| a.end - a.start).sum::<u64>() < 256 << 20 {
            let _ = kernel.write_core(&process, &mut std::io::empty());
            let _ = kernel.program(&process).and_then(|(file, _)| kernel.contents(file, |_, _| Ok(())));
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    // when what reads the answer has read enough, stop as any other tool does
    // SAFETY: SIG_DFL is an action any signal can have, and no other thread runs yet.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut cli = Cli::parse();
    cli.of.note = matches!(cli.command, Command::Copy { small: true, .. });
    let started = std::time::Instant::now();
    if let Command::Points = cli.command {
        for point in point::Record::open()?.points()? {
            println!("{}  of {}, {} layers of memory", point.id, point.machine, point.layers.len());
        }
        return Ok(());
    }
    if cli.of.file.is_none() {
        be_small(0);
    }
    if let Command::Diff { before, after, pid, lines } = &cli.command {
        let (before, after, apart) = open_two(&cli.of, before, after)?;
        return match pid {
            Some(pid) => show_changes(&before, &after, *pid, *lines),
            None => show_diff(&before, &after, apart, *lines),
        };
    }
    let kernel = open(&cli.of)?;
    let one = |pid: u32| -> Result<process::Task> { kernel.processes()?.into_iter().find(|t| t.pid == pid).with_context(|| format!("no process {pid}")) };
    match cli.command {
        Command::Points | Command::Diff { .. } => unreachable!(),
        Command::Kernel => {
            println!("Linux {} on {:?}, {} symbols, {} levels of page tables", kernel.release, kernel.arch, kernel.symbols(), kernel.levels);
            match &kernel.state {
                Some(state) => println!("found by the page tables its {} processors were using, which virtax saved and nothing in the machine can reach", processor::processors(state)),
                None => println!("found by what the memory says of itself: there is no state of its processors to hold it against"),
            }
            println!("read {} KiB of {} MiB in {:?}", kernel.memory.read_from_layers.get() >> 10, kernel.memory.size() >> 20, started.elapsed());
        }
        Command::Ps { threads } => {
            println!("{:>6} {:>6} {:>6} {:>5} S {:<16} COMMAND", "PID", "INSIDE", "PARENT", "UID", "NAME");
            for task in kernel.processes()? {
                // a thread of the kernel has none, and a program may have none left
                let command = match kernel.command(&task) {
                    Ok(words) if words.is_empty() => format!("[{}]", task.name),
                    Ok(words) => words.join(" ").chars().take(100).collect(),
                    Err(error) => format!("[{}], and its command line cannot be read: {error:#}", task.name),
                };
                println!("{:>6} {:>6} {:>6} {:>5} {} {:<16} {}", task.pid, task.inside, task.parent, task.uid, task.state, task.name, command);
                if threads {
                    for thread in kernel.threads(&task)?.iter().filter(|t| t.pid != task.pid) {
                        println!("{:>6} {:>6} {:>6} {:>5} {}   {}", thread.pid, thread.inside, "", "", thread.state, thread.name);
                    }
                }
            }
        }
        Command::Maps { pid } => {
            for area in kernel.areas(&one(pid)?)? {
                let flag = |bit, letter| if area.flags & bit != 0 { letter } else { '-' };
                let kind = if area.flags & process::SHARED != 0 { 's' } else { 'p' };
                println!("{:012x}-{:012x} {}{}{}{kind} {:08x} {}", area.start, area.end, flag(process::READ, 'r'), flag(process::WRITE, 'w'), flag(process::EXEC, 'x'), if area.path.is_some() { area.offset } else { 0 }, area.path.unwrap_or_default());
            }
        }
        Command::Files { pid } => {
            for open in kernel.files(&one(pid)?)? {
                println!("{:>4}  {}", open.number, open.what);
            }
        }
        Command::Why { pid, stack } => {
            let every = kernel.everybody()?;
            let pids = match pid {
                Some(pid) => vec![one(pid)?.pid],
                None => kernel.processes()?.iter().map(|t| t.pid).collect(),
            };
            let all = kernel.processes()?.iter().map(|t| Ok((t.pid, kernel.threads_of(&every, t.pid)?))).collect::<Result<std::collections::HashMap<_, _>>>()?;
            for thread in pids.iter().filter(|_| pid.is_some()).flat_map(|pid| &all[pid]) {
                let task = &thread.task;
                println!("{:>6} {:<16} {}", task.pid, task.name, state_of(thread));
                let calls = if stack && thread.processor.is_none() { kernel.kernel_stack(task)? } else { Vec::new() };
                for at in calls {
                    let (name, into) = kernel.name_of(at).unwrap_or(("?", 0));
                    println!("{:>24} {name}+{into:#x}", "");
                }
            }
            let mut found = stuck::stuck(&all);
            found.retain(|stuck| stuck.ring.iter().any(|t| pids.contains(&t.task.tgid)));
            for stuck in &found {
                let steps: Vec<String> = stuck.ring.iter().map(|t| format!("{} ({}) waits {}", t.task.name, t.task.pid, t.wait.as_ref().map_or("", |w| &w.what))).collect();
                let ring = if steps.len() > 1 { ". Each waits for the next, and the last for the first" } else { "" };
                let behind = match stuck.behind {
                    0 => String::new(),
                    1 => ". One more thread waits behind".into(),
                    n => format!(". {n} more threads wait behind"),
                };
                println!("stuck for good: {}{ring}{behind}", steps.join("; "));
            }
            if pid.is_none() && found.is_empty() {
                println!("nothing is stuck for good, as far as the kernel and glibc's locks say who waits for whom");
            }
        }
        Command::Check => {
            let found = kernel.check()?;
            found.iter().for_each(|sign| println!("{sign}"));
            println!("{} signs", found.len());
        }
        Command::Dmesg => {
            for (at, line) in kernel.log()? {
                // a line of the guest's own that holds more than one cannot pass for others of the kernel's
                println!("[{:>5}.{:06}] {}", at / 1_000_000_000, at / 1000 % 1_000_000, line.replace('\n', "\n               "));
            }
        }
        Command::Recover { pid, output } => {
            let (file, path) = kernel.program(&one(pid)?)?;
            let out = create(&output)?;
            let (size, missing) = kernel.contents(file, |at, page| Ok(out.write_all_at(page, at)?))?;
            out.set_len(size)?;
            println!("{path}: {size} bytes to {}, {missing} of them not in memory and written as zeros", output.display());
        }
        Command::Copy { output, small } => {
            if small {
                touch(&kernel)?;
            }
            let bytes = kernel.memory.copy(&output, kernel.state.as_deref())?;
            println!("{}: {} KiB of memory in {} KiB", output.display(), bytes >> 10, std::fs::metadata(&output)?.len() >> 10);
        }
        Command::Calls { pid } => {
            let process = one(pid)?;
            anyhow::ensure!(process.mm != 0, "{} ({pid}) is a thread of the kernel: it makes no calls into it", process.name);
            for thread in kernel.threads(&process)? {
                let registers = kernel.registers(&thread)?;
                println!("{:>6} {:>4} {}", thread.pid, registers.call, thread.name);
            }
        }
        Command::Dump { output } => {
            let mut out = BufWriter::with_capacity(1 << 20, create(&output)?);
            let length = kernel.write_dump(&mut out)?;
            out.flush()?;
            out.get_ref().set_len(length)?;
            println!("{}: {} MiB, of which the machine had written {}", output.display(), length >> 20, kernel.memory.held().iter().map(|(_, size)| size).sum::<u64>() >> 20);
        }
        Command::Core { pid, output } => {
            let process = one(pid)?;
            let safe = |c: char| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' };
            let to = output.unwrap_or_else(|| format!("{}.{pid}.core", process.name.chars().map(safe).collect::<String>()).into());
            let mut out = BufWriter::with_capacity(1 << 20, create(&to)?);
            let written = kernel.write_core(&process, &mut out)?;
            out.flush()?;
            out.get_ref().set_len(written.length)?;
            println!("{}: {} threads, {} MiB of memory in {:?}; {} MiB is in no page of the machine and is left out", to.display(), written.threads, written.bytes >> 20, started.elapsed(), written.missing >> 20);
        }
    }
    Ok(())
}
