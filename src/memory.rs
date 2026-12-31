//! The memory of a machine that is not running: a point's frozen layers, one on the other, read only.
//!
//! A worker's kernel module keeps machines' memory in layers. A capture freezes the layers of a machine, and a point
//! is a stack of frozen ones. `/dev/virtax-storage` opens one finished layer to be read (it is how a layer goes to
//! the pool), and that is all this file uses: it makes no region, starts nothing, and has no call that writes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

pub const PAGE: u64 = 4096;
const DEVICE: &str = "/dev/virtax-storage";

// worker/kernel/c/abi.h of virtax (GPL-2.0-only OR MIT)
#[repr(C)]
struct Open {
    layer: [u8; 64],
    size: u64,
    failure: u32,
    reserved: u32,
}
#[repr(C)]
struct Runs {
    runs: u64,
    capacity: u64,
    count: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Run {
    from: u64,
    size: u64,
}
const fn iowr(number: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | ((b'x' as u64) << 8) | number
}
const OUTGOING: u64 = iowr(1, size_of::<Open>());
const PAGES: u64 = iowr(3, size_of::<Runs>());

struct Layer {
    file: File,
    runs: Vec<Run>,
    size: u64,
}

impl Layer {
    fn open(name: &str) -> Result<Self> {
        let file = File::open(DEVICE).with_context(|| format!("cannot open {DEVICE}: run this as root on the worker that holds the point"))?;
        let mut open = Open { layer: [0; 64], size: 0, failure: 0, reserved: 0 };
        ensure!(!name.is_empty() && name.len() < 64, "not a name of a layer: {name}");
        open.layer[..name.len()].copy_from_slice(name.as_bytes());
        // SAFETY: OUTGOING takes the struct virtax_open this points at, which lives through the call.
        if unsafe { libc::ioctl(file.as_raw_fd(), OUTGOING as _, &mut open) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("the host module does not open layer {name}"));
        }
        ensure!(open.failure == 0, "the host module of this worker holds no finished layer {name}");
        let mut runs = vec![Run::default(); 4096];
        loop {
            let mut asked = Runs { runs: runs.as_mut_ptr() as u64, capacity: runs.len() as u64, count: 0 };
            // SAFETY: PAGES takes the struct virtax_runs this points at, and writes at most `capacity` runs to `runs`.
            let answer = unsafe { libc::ioctl(file.as_raw_fd(), PAGES as _, &mut asked) };
            if answer == 0 {
                runs.truncate(asked.count as usize);
                break;
            }
            let error = std::io::Error::last_os_error();
            ensure!(error.raw_os_error() == Some(libc::ENOSPC), "cannot list the pages of layer {name}: {error}");
            runs = vec![Run::default(); runs.len() * 4];
        }
        runs.sort_by_key(|run| run.from);
        Ok(Self { file, runs, size: open.size })
    }

    /// The run that has the byte at `at`, or where the next one starts.
    fn run_at(&self, at: u64) -> Result<Run, u64> {
        let next = self.runs.partition_point(|run| run.from <= at);
        match next.checked_sub(1).map(|i| self.runs[i]) {
            Some(run) if at < run.from + run.size => Ok(run),
            _ => Err(self.runs.get(next).map_or(self.size, |run| run.from)),
        }
    }
}

enum Source {
    /// Top layer first.
    Layers(Vec<Layer>),
    /// A copy in a file, as `cold-read dump` writes: holes are pages no layer has.
    File(File),
}

/// One stretch of the machine's physical addresses and where it is in the memory.
#[derive(Clone, Copy, Debug)]
pub struct Stretch {
    pub at: u64,
    pub size: u64,
    pub offset: u64,
}

pub struct Memory {
    source: Source,
    size: u64,
    pub stretches: Vec<Stretch>,
    cache: RefCell<HashMap<u64, Box<[u8; PAGE as usize]>>>,
    pub read_from_layers: Cell<u64>,
}

impl Memory {
    /// `names` from the lowest layer to the highest, as the worker lists them.
    pub fn of_layers(names: &[String]) -> Result<Self> {
        ensure!(!names.is_empty(), "a point without a layer of memory");
        let layers = names.iter().rev().map(|name| Layer::open(name)).collect::<Result<Vec<_>>>()?;
        let size = layers.iter().map(|layer| layer.size).max().unwrap_or(0);
        Ok(Self::new(Source::Layers(layers), size))
    }

    pub fn of_file(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let size = file.metadata()?.len();
        Ok(Self::new(Source::File(file), size))
    }

    fn new(source: Source, size: u64) -> Self {
        Self { source, size, stretches: Vec::new(), cache: RefCell::default(), read_from_layers: Cell::new(0) }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads at an offset of the memory. A page no layer has was never written: it is zeros.
    pub fn read_offset(&self, mut at: u64, mut into: &mut [u8]) -> Result<()> {
        ensure!(at + into.len() as u64 <= self.size, "{at:#x} is past the machine's memory");
        while !into.is_empty() {
            let mut length = into.len() as u64;
            match &self.source {
                Source::File(file) => file.read_exact_at(into, at)?,
                Source::Layers(layers) => {
                    let mut found = None;
                    for layer in layers {
                        match layer.run_at(at) {
                            Ok(run) => {
                                length = length.min(run.from + run.size - at);
                                found = Some(layer);
                                break;
                            }
                            // a lower layer may be read only up to where this one begins again
                            Err(next) => length = length.min(next.max(at + 1) - at),
                        }
                    }
                    let part = &mut into[..length as usize];
                    match found {
                        Some(layer) => layer.file.read_exact_at(part, at)?,
                        None => part.fill(0),
                    }
                }
            }
            self.read_from_layers.set(self.read_from_layers.get() + length);
            at += length;
            into = &mut into[length as usize..];
        }
        Ok(())
    }

    pub fn offset_of(&self, physical: u64) -> Option<u64> {
        self.stretches.iter().find(|s| physical >= s.at && physical - s.at < s.size).map(|s| physical - s.at + s.offset)
    }

    /// Reads at a physical address, a page at a time, keeping what it read.
    pub fn read(&self, mut physical: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let page = physical / PAGE * PAGE;
            let within = (physical - page) as usize;
            let length = into.len().min(PAGE as usize - within);
            let Some(offset) = self.offset_of(page) else { bail!("{physical:#x} is not an address of the machine's memory") };
            let mut cache = self.cache.borrow_mut();
            if cache.len() > 65536 {
                cache.clear();
            }
            if !cache.contains_key(&page) {
                let mut bytes = Box::new([0; PAGE as usize]);
                self.read_offset(offset, &mut bytes[..])?;
                cache.insert(page, bytes);
            }
            into[..length].copy_from_slice(&cache[&page][within..within + length]);
            physical += length as u64;
            into = &mut into[length..];
        }
        Ok(())
    }

    /// The parts of the memory some layer has, as (offset, length).
    pub fn held(&self) -> Vec<(u64, u64)> {
        let Source::Layers(layers) = &self.source else { return vec![(0, self.size)] };
        let mut all: Vec<Run> = layers.iter().flat_map(|layer| layer.runs.iter().copied()).collect();
        all.sort_by_key(|run| run.from);
        let mut out: Vec<(u64, u64)> = Vec::new();
        for run in all {
            match out.last_mut() {
                Some((at, length)) if run.from <= *at + *length => *length = (*length).max(run.from + run.size - *at),
                _ => out.push((run.from, run.size)),
            }
        }
        out
    }
}
