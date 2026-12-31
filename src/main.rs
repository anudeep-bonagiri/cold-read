mod btf;
mod check;
mod core;
mod kernel;
mod log;
mod memory;
mod point;
mod process;
mod processor;
mod stack;
mod wire;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use btf::Btf;
use kernel::{Arch, Kernel};
use memory::Memory;

const TYPES: &[(&str, Arch, &[u8])] = &[
    ("6.18.66", Arch::Arm64, include_bytes!("../profiles/6.18.66-arm64.btf")),
    ("6.18.66", Arch::X86_64, include_bytes!("../profiles/6.18.66-x86-64.btf")),
];
const HELD: &str = "/var/lib/virtax/worker/held.json";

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
    /// A machine on this worker: its newest point
    #[arg(long, global = true)]
    machine: Option<String>,
    /// A copy of a machine's memory in a file
    #[arg(long, global = true)]
    file: Option<PathBuf>,
    /// BTF of the guest's kernel, for one that carries none and is not virtax's own
    #[arg(long, global = true)]
    types: Option<PathBuf>,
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
    /// What each thread of a process waits for, and who waits for whom
    Why {
        pid: u32,
        /// And where it is in the kernel
        #[arg(long)]
        stack: bool,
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
    /// Writes a core file of a process, for gdb and any other tool that reads one
    Core {
        pid: u32,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

fn layers(machine: &str) -> Result<Vec<String>> {
    let held: serde_json::Value = serde_json::from_slice(&std::fs::read(HELD).with_context(|| format!("cannot read {HELD}: run this as root on a virtax worker"))?)?;
    let regions = held[machine]["regions"].as_array().with_context(|| format!("this worker holds no machine {machine}"))?;
    let region = regions.first().context("the machine has no memory here")?;
    Ok(region["under"].as_array().into_iter().flatten().filter_map(|name| name.as_str().map(str::to_owned)).collect())
}

fn open(of: &Of) -> Result<Kernel> {
    let mut state = None;
    let memory = match (&of.file, &of.point, &of.machine) {
        (Some(file), ..) => Memory::of_file(file)?,
        (_, Some(point), _) => {
            let point = point::Record::open()?.point(point)?;
            state = point.state;
            Memory::of_layers(&point.layers)?
        }
        (.., Some(machine)) => Memory::of_layers(&layers(machine)?)?,
        _ => anyhow::bail!("say what to read: --point ID, --machine ID or --file PATH"),
    };
    let mut kernel = Kernel::find(memory, |release, arch| match &of.types {
        Some(path) => Btf::parse(&std::fs::read(path)?),
        None => {
            let known = TYPES.iter().find(|(known, of, _)| *of == arch && release == *known);
            Btf::parse(known.with_context(|| format!("no type layouts for kernel {release}: give them with --types FILE"))?.2)
        }
    })?;
    kernel.state = state;
    Ok(kernel)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let started = std::time::Instant::now();
    if let Command::Points = cli.command {
        for point in point::Record::open()?.points()? {
            println!("{}  of {}, {} layers of memory", point.id, point.machine, point.layers.len());
        }
        return Ok(());
    }
    let kernel = open(&cli.of)?;
    let one = |pid: u32| -> Result<process::Task> { kernel.processes()?.into_iter().find(|t| t.pid == pid).with_context(|| format!("no process {pid}")) };
    match cli.command {
        Command::Points => unreachable!(),
        Command::Kernel => {
            println!("Linux {} on {:?}, {} symbols, {} levels of page tables", kernel.release, kernel.arch, kernel.symbols(), kernel.levels);
            println!("read {} KiB of {} MiB in {:?}", kernel.memory.read_from_layers.get() >> 10, kernel.memory.size() >> 20, started.elapsed());
        }
        Command::Ps { threads } => {
            println!("{:>6} {:>6} {:>6} {:>5} S {:<16} COMMAND", "PID", "INSIDE", "PARENT", "UID", "NAME");
            for task in kernel.processes()? {
                let command = kernel.command(&task).unwrap_or_default().join(" ").replace('\n', "\\n");
                let command = if command.is_empty() { format!("[{}]", task.name) } else { command.chars().take(100).collect() };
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
            let process = one(pid)?;
            let waiting = kernel.why(&process)?;
            let name = |pid: u32| waiting.iter().find(|w| w.thread.pid == pid).map_or(String::new(), |w| w.thread.name.clone());
            for one in &waiting {
                let what = match (&one.processor, &one.call) {
                    (Some(cpu), _) => format!("was running, on processor {cpu}"),
                    (None, Some(call)) => format!("waits in {call}"),
                    (None, None) => "waits, interrupted while it ran".into(),
                };
                let lock = match one.lock {
                    Some((at, Some(owner))) => format!(" for the lock at {at:#x}, held by {} ({owner})", name(owner)),
                    Some((at, None)) => format!(" on the word at {at:#x}"),
                    None => String::new(),
                };
                println!("{:>6} {:<16} {what}{lock}", one.thread.pid, one.thread.name);
                for at in one.stack.iter().filter(|_| stack) {
                    let (name, into) = kernel.name_of(*at).unwrap_or(("?", 0));
                    println!("{:>24} {name}+{into:#x}", "");
                }
            }
            if let Some(ring) = stack::ring(&waiting) {
                let names: Vec<String> = ring.iter().map(|w| format!("{} ({})", w.thread.name, w.thread.pid)).collect();
                println!("deadlock: {} and back", names.join(" waits for "));
            }
        }
        Command::Check => {
            let found = kernel.check()?;
            found.iter().for_each(|sign| println!("{sign}"));
            println!("{} signs", found.len());
        }
        Command::Dmesg => {
            for (at, line) in kernel.log()? {
                println!("[{:>5}.{:06}] {line}", at / 1_000_000_000, at / 1000 % 1_000_000);
            }
        }
        Command::Recover { pid, output } => {
            let (file, path) = kernel.program(&one(pid)?)?;
            let (bytes, missing) = kernel.contents(file)?;
            std::fs::write(&output, &bytes)?;
            println!("{path}: {} bytes to {}, {missing} of them not in memory and written as zeros", bytes.len(), output.display());
        }
        Command::Calls { pid } => {
            for thread in kernel.threads(&one(pid)?)? {
                let registers = kernel.registers(&thread)?;
                println!("{:>6} {:>4} {}", thread.pid, registers.call, thread.name);
            }
        }
        Command::Core { pid, output } => {
            let process = one(pid)?;
            let to = output.unwrap_or_else(|| format!("{}.{pid}.core", process.name.replace('/', "_")).into());
            let written = kernel.write_core(&process, &to)?;
            println!("{}: {} threads, {} MiB of memory in {:?}; {} MiB is in no page of the machine and is left out", to.display(), written.threads, written.bytes >> 20, started.elapsed(), written.missing >> 20);
        }
    }
    Ok(())
}
