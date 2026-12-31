# Cold Read

Cold Read opens a virtax point without starting it, and says what was going on in the machine: what is stuck and on whom, who wrote what since the last point, and what a dead kernel said last.

Nothing is installed in the machine, none of its code runs, and the point is only read.

```
$ cold-read --point pnt_9c0e... why
stuck for good: memcached (81) waits for the lock at 0x55b9f5d71b80, which it holds itself. 4 more threads wait behind
```

That is memcached 1.5.19 as Docker Hub has it, with [a bug its authors fixed in 1.5.20](https://github.com/memcached/memcached/commit/d711d1379a). The image has no `ps`, no `strace` and no `gdb`. Cold Read took 115 ms.

```
$ cold-read diff pnt_3b50... pnt_c128...
4.4 s apart: 32288 KiB written, 30732 KiB of it not as it was
 KiB WRITTEN      CHANGED  WHO                      WHAT
       20480        20480  ledger (73)              mapped memory
        5120         5120  file                     /tmp/ledger.log
         864          400  nobody                   free again
         ...
$ cold-read diff pnt_3b50... pnt_c128... --pid 73
0000004a0000-0000004a2000 its own copy of /tmp/ledger: 32 bytes in 1 places changed, 0 KiB new
  0000004a0040  "account 7: balance 1250.00"  ->  "account 7: balance 0.00"
```

## Try it now, with no cluster

`tests/` has small copies (3 to 4 MB) of two real points, one from an arm64 worker and one from an x86-64 one. They read on any Linux or macOS computer with Rust:

```
cargo build --release
alias cold-read="target/release/cold-read --file tests/shop-x86-64.mem"
cold-read why                      # a deadlock, found in the whole machine
cold-read check                    # a process that hides
cold-read ps                       # every process, from the kernel's own list
cold-read core PID -o shop.core    # for gdb, with a pid from ps
```

BUGS_TABLE

## Why not a fork, or drgn?

**A fork of the point** is often the right thing, and virtax makes it easy. It does not help when:

- **The machine is dead.** After a kernel panic virtax says `Phase: running`, and `vx machine exec` says that nothing answers. A fork of it is just as dead. `cold-read dmesg` prints the panic and who caused it.
- **The machine lies.** In the test, a program deletes its own file, takes the name of a kernel thread and keeps itself out of `ps`. A fork has the same lying `ps`. Cold Read follows the kernel's own structures, finds it, and writes its program back out of memory.
- **There is no way in.** Virtax runs nothing inside an `efi` machine, so there is no `exec` there. An image without a shell or a debugger is the same.
- **It must not run.** A fork goes on where the machine was: it sends what it was about to send.

**drgn, crash and Volatility** read a kernel's memory too, once they have it as a crash dump. Nothing gave them a point until now: `cold-read dump` does, and drgn opens it. What they cannot do is what a point knows and a crash dump does not. Two points share the layers that were frozen before the first of them, so the layers they do not share are, page for page, what was written in between. `diff` starts from that list, looks at nothing else, and asks the kernel's page descriptors whose each page is.

**[whodunit](https://github.com/itssaharsh/whodunit)**, another entry, names the line of code that wrote a wrong value, by running copies of a server that was started under it. Cold Read needs nothing beforehand and runs nothing. It says which process and which file, and not which line.

## Use it on a cluster

On a worker, as root:

```
cold-read points                               # every point of the cluster, and its machine
cold-read --machine mch_... why                # the machine's newest point: all that is stuck in it
cold-read --point pnt_... why 72 --stack       # one process, and where each thread is in the kernel
cold-read diff pnt_... pnt_...                 # two points of one machine, or of two forks of one point
```

| Command | What it says |
|---|---|
| `why` | what each thread waits for and who could end it: glibc's mutexes, threads and children that are to end, pipes, sockets, file locks. What is stuck for good is said so |
| `diff` | who wrote what between two points: process and area, file, kernel cache. With `--pid`, each place in a process's memory that changed, before and after |
| `ps`, `maps`, `files`, `calls` | what `/proc` would |
| `dmesg` | the kernel's log |
| `core` | a core file of a process with every thread, its registers and the memory that is there. gdb, lldb and [pystack](https://github.com/bloomberg/pystack) open it |
| `dump` | the whole memory as a crash dump of the kernel, for drgn and crash |
| `check` | processes missing from the kernel's list, programs deleted from the disk, false kernel threads, memory both written to and run, calls into the kernel that were diverted |
| `recover` | the program a process runs, out of the page cache |
| `copy` | the point's memory in one file, to read on another computer with `--file`. `--small` keeps only what the other commands read |

To keep a machine that panics, so that it can be read, run `echo 0 > /proc/sys/kernel/panic` in it. Virtax starts its guests again at once otherwise.

## How it works

**The memory.** A capture freezes the layers of a machine's memory in virtax's host module, and a point is a stack of frozen layers. Cold Read takes their names from a copy of the worker's record of the cluster, and opens each with `VIRTAX_STORAGE_OUTGOING` on `/dev/virtax-storage`. That is the call virtax's own storage server uses to send a layer to the pool: it opens a finished layer to be read, and has no way to write. Once no machine on the worker uses a layer the module lets it go, and Cold Read reads it from the pool, with every checksum and name checked, because a place in the pool can have been given to another machine since. A page is looked for from the top layer down, and only the pages that are asked for are read.

**The kernel.** Nothing in a point says where the kernel is. A Linux kernel keeps a page about itself for crash dumps (`VMCOREINFO`), and Cold Read looks for that. But any program in the machine can fill a page with the same words, and lead a reader to a kernel of its own making. So the page counts only if the page tables the processors were using lead to what it says. Virtax saves the processors' registers beside the memory (`CR3`, `TTBR1_EL1`), where nothing in the machine reaches them. From there Cold Read walks page tables itself and unpacks the kernel's own symbol table.

**The types.** To follow a `task_struct` you have to know where its fields are. A distribution's kernel carries that in its own memory (BTF), and Cold Read uses it. Virtax's guest kernel is built without it, so `profiles/make.sh` makes it from the version and configuration virtax publishes, by compiling one small object.

**Who wrote what.** For each page that comes from another layer than before, the kernel's descriptor of the page (`struct page`) says what it is: a slab of kernel objects, a page table, a page of a file, or a program's own memory. For the last, Cold Read walks the page tables of every process to find whose. Then it compares the two versions.

**What is stuck.** A sleeping thread left its registers on its kernel stack, with the call it made and what for. The lock, the pipe, the child or the file it named there leads to who can end the wait. A thread is stuck for good if everybody who could end its wait is stuck as well, and no time runs out. A thread that was running has its registers in no memory at all: they are taken from what virtax saved of the processor.

**A memory that means harm.** What is read belongs to whoever runs the machine. Every list, tree and table is walked with a bound, text is stripped of what steers a terminal, files are written for root alone, and Cold Read is the first process the kernel ends if the worker runs out of memory, before any machine.

## What is tested

- `tests/live.sh` makes machines on a real cluster, freezes them, and holds what Cold Read says against what was known before: the machine's own `/proc`, gdb, and programs that write a known amount. LIVE_COUNT on x86-64.
- `tests/full-vm.sh` does it with a whole VM: Debian 13's own image and kernel (6.12), where virtax runs nothing. drgn, with the debug symbols Debian publishes, lists the same 85 processes from `cold-read dump` as `cold-read ps`.
- `tests/hostile.rs` damages a point at random and gives it false kernels. In 3,600 damaged memories Cold Read never crashed and never hung.
- `cargo test` runs on any computer, without virtax and without root.

## What it does not do

- It reads Linux guests, x86-64 and arm64, with 4 KiB pages. Registers of 32-bit programs are not read.
- It knows virtax's guest kernel 6.18.66 and any kernel that carries BTF. Another needs `--types`.
- A layer that is only in the pool is read when the pool is a file or a disk of the worker, not from an NVMe over TCP target or a bucket.
- `why` names the holder of a glibc mutex. Locks that do not say who holds them (semaphores, Go's and CPython 3.13's own) are shown as the word a thread waits on. The core file has the rest.
- Pages that were swapped out, or never read from their file, are not in the memory. A core file leaves them out and says how much that is.

## What is new

All of this was written for the virtax holiday hackathon, from December 31, 2026 on. It uses the crates `clap`, `anyhow`, `libc`, `flate2`, `crc32c` and `fjall`, and the interface header of virtax's host module (GPL-2.0 or MIT). It contains no other code of virtax.

MIT licence.
