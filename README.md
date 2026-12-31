# Cold Read

Cold Read opens a virtax point without starting it, and tells you what was going on inside the machine when it was taken: its processes, what each thread was waiting for, its kernel's log, and a core file of any program for gdb.

Nothing is installed in the machine, no code of the machine runs, and the point is only read. It takes about 50 ms.

```
$ cold-read --point pnt_07556be08b0d280d6a73 why 72
    72 shop             waits in futex on the word at 0xffff9bd36948
    74 pay              waits in futex for the lock at 0x4b1940, held by audit (75)
    75 audit            waits in futex for the lock at 0x4b1970, held by pay (74)
    76 spin             was running, on processor 0
deadlock: pay (74) waits for audit (75) and back
```

## Try it now, with no cluster

`tests/shop-arm64.mem` is a small copy (2.5 MB) of a real point. It reads on any Linux or macOS computer with Rust:

```
cargo build --release
alias cold-read="target/release/cold-read --file tests/shop-arm64.mem"
cold-read ps              # every process, from the kernel's own list
cold-read why 72          # the deadlock above
cold-read check           # a process that hides
cold-read recover 73 -o helper     # its program, which it had deleted from the disk
cold-read core 72 -o shop.core     # for gdb
```

## Why not start a fork of the point, and look there?

Often that is the right thing to do, and virtax makes it easy. Cold Read is for the times when it does not work:

- **The machine is dead.** After a kernel panic virtax says `Phase: running`, and `vx machine exec` says that nothing answers. A fork of it is just as dead. `cold-read dmesg` prints the panic and who caused it.
- **The machine lies.** In the test, a program deletes its own file, takes the name of a kernel thread and keeps itself out of `ps`. A fork has the same lying `ps`. Cold Read follows the kernel's own structures, finds it, says what is wrong with it and writes its program back out of memory.
- **There is no way in.** Virtax runs nothing inside an `efi` machine, so there is no `exec` there. An image without a shell or a debugger is the same.
- **It must not run.** A fork goes on where the machine was: it sends what it was about to send. A point that is only read does nothing.

## Use it on a cluster

On a worker, as root:

```
cold-read points                      # every point of the cluster, and its machine
cold-read --point pnt_... ps --threads
cold-read --machine mch_... why 72 --stack     # the machine's newest point, and where each thread is in the kernel
```

| Command | What it says |
|---|---|
| `ps`, `maps`, `files`, `calls` | what `/proc` would: processes, memory areas, open files, sockets and their state, the call each thread is in |
| `why` | what each thread waits for, who holds the lock, and any ring of threads that wait for each other. `--stack` adds the kernel stack |
| `core` | an ELF core file with every thread, its registers and the memory that is there. gdb, lldb and [pystack](https://github.com/bloomberg/pystack) open it |
| `dmesg` | the kernel's log |
| `check` | processes missing from the kernel's list, programs deleted from the disk, false kernel threads, memory both written to and run, system calls that lead outside the kernel |
| `recover` | the program a process runs, out of the page cache |
| `copy` | the point's memory in one file, to read on another computer with `--file`. `--small` keeps only what the other commands read |

To keep a machine that panics, so that it can be read, run `echo 0 > /proc/sys/kernel/panic` in it. Virtax starts its guests again at once otherwise.

## How it works

**The memory.** A capture freezes the layers of a machine's memory in virtax's host module, and a point is a stack of frozen layers. Cold Read finds their names in the worker's record of the cluster (a copy of it, so the worker's files are never opened twice), and opens each with `VIRTAX_STORAGE_OUTGOING` on `/dev/virtax-storage`. That is the call virtax's own storage server uses to send a layer to the pool: it opens a finished layer to be read and has no way to write. Once no machine on the worker uses a layer the module lets it go, and Cold Read reads it from the pool: 64 MiB segments, an index of runs, then the pages. Either way a page is looked for from the top layer down, and only the pages that are asked for are read.

**The kernel.** Nothing tells Cold Read where the kernel is. It looks for the page of `VMCOREINFO` a Linux kernel keeps for its own crash dumps, which says where the page tables and the compressed symbol table are. From there it walks page tables itself (arm64 with 4 or 5 levels, x86-64 with 4 or 5) and unpacks 100,000 to 200,000 symbols. The symbol table is checked against what the kernel says of itself, so a table read wrong stops it.

**The types.** To follow a `task_struct` you have to know where its fields are. A distribution's kernel carries that in its own memory (BTF), and Cold Read uses it. Virtax's guest kernel is built without it. `profiles/make.sh` makes it from the kernel version and configuration virtax publishes, by compiling one small object, in about 30 seconds.

**Processes** are followed from `init_task`, and a second time through the table of pids. Memory areas come out of the maple tree, open files out of the file table, file contents out of the page cache's xarray.

**Registers.** A thread that sleeps left its registers on its kernel stack. A thread that was running did not: they were in the processor. Virtax keeps the processors' state beside the memory, so Cold Read takes them from there and finds which thread was on which processor from the kernel's per-processor data. In the test, gdb shows the exact line a busy loop was at.

**Kernel stacks** are unwound from frame records on arm64, and on x86-64 with the ORC tables in the kernel's memory, as the kernel does it.

## What is tested

`tests/live.sh` makes machines on a real cluster, freezes them, and holds what Cold Read says against what the machine's own `/proc` said before the capture. The same 24 checks pass on x86-64 and on arm64: 116 to 141 memory areas, every open file and every thread's system call are the same, gdb shows the deadlock and the busy loop at their source lines, a deleted program comes back byte for byte, a panicked machine is read, and a point is read after its machine is gone.

`tests/full-vm.sh` does it with a whole VM: Debian 13's own cloud image and kernel (6.12), where virtax runs nothing.

`cargo test` reads the small copy, on any computer.

## What it does not do

- It reads Linux guests, x86-64 and arm64, with 4 KiB pages.
- It knows virtax's guest kernel 6.18.66 and any kernel that carries BTF. Another kernel needs `--types`.
- A layer that is only in the pool is read when the pool is a file or a disk of the worker. From an NVMe over TCP target or a bucket it is not: read the point on a worker that has it, or `copy` it there.
- Pages that were swapped out, or never read from their file, are not in the memory. A core file leaves them out and says how much that is.
- `why` names the holder of a glibc mutex. Other locks are shown as the word they wait on.

## What is new

All of this was written for the virtax holiday hackathon, from December 31, 2026 on. It builds on the crates `clap`, `anyhow`, `libc`, `flate2` and `fjall`, and on the interface header of virtax's host module (GPL-2.0 or MIT). It contains no code of virtax.

MIT licence.
