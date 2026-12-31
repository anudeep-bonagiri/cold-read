//! The memory of a machine that is not running: a point's frozen layers, one on the other, read only.
//!
//! A worker's kernel module keeps machines' memory in layers. A capture freezes the layers of a machine, and a point
//! is a stack of frozen ones. `/dev/virtax-storage` opens one finished layer to be read (it is how a layer goes to
//! the pool), and that is all this file uses: it makes no region, starts nothing, and has no call that writes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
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

/// Something virtax keeps in a pool that is a file or a disk of this worker: one stream of bytes over segments of
/// 64 MiB, each with a block of its own before its part (worker/storage/src/engine/place.rs, format.rs).
pub struct Stream {
    pub pool: File,
    /// Where its segments are in the pool, in the stream's order.
    pub segments: Vec<u64>,
}

impl Stream {
    const ROOM: u64 = (64 << 20) - PAGE;

    pub fn read(&self, mut at: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let within = at % Self::ROOM;
            let length = into.len().min((Self::ROOM - within) as usize);
            let segment = self.segments.get((at / Self::ROOM) as usize).context("the pool does not hold all of it")?;
            self.pool.read_exact_at(&mut into[..length], segment + PAGE + within).context("cannot read the pool")?;
            at += length as u64;
            into = &mut into[length..];
        }
        Ok(())
    }
}

enum Bytes {
    /// The host module reads a layer by the machine's own offsets.
    Module(File),
    /// Everywhere else the runs are one after the other, from `at` on.
    Pool { stream: Stream, at: u64 },
    Here(Vec<u8>),
}

struct Layer {
    bytes: Bytes,
    runs: Vec<Run>,
    /// Where each run begins among the bytes of them all.
    starts: Vec<u64>,
    size: u64,
}

impl Layer {
    /// `runs` in the order their bytes are in, which need not be the order of their addresses.
    fn new(bytes: Bytes, runs: Vec<Run>, size: u64) -> Self {
        let mut start = 0;
        let mut placed: Vec<(Run, u64)> = runs
            .into_iter()
            .map(|run| {
                start += run.size;
                (run, start - run.size)
            })
            .collect();
        placed.sort_by_key(|(run, _)| run.from);
        let (runs, starts) = placed.into_iter().unzip();
        Self { bytes, runs, starts, size }
    }

    /// A layer as the pool holds it: a block that says how many runs, the runs, a sum for each MiB, the pages.
    fn of_pool(stream: Stream, size: u64) -> Result<Self> {
        let mut header = [0; PAGE as usize];
        stream.read(0, &mut header)?;
        ensure!(&header[..4] == b"VXMM", "the pool has something else in place of a layer of memory");
        let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap_or_default());
        let (count, at) = (word(16), word(40));
        ensure!(count * 16 <= at, "a layer of memory in the pool does not add up");
        let mut index = vec![0; count as usize * 16];
        stream.read(PAGE, &mut index)?;
        let words: Vec<u64> = index.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or_default())).collect();
        let runs = words.chunks_exact(2).map(|run| Run { from: run[0], size: run[1] }).collect();
        Ok(Self::new(Bytes::Pool { stream, at }, runs, size))
    }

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
        Ok(Self::new(Bytes::Module(file), runs, open.size))
    }

    /// The run that has the byte at `at`, by its place among them, or where the next one starts.
    fn run_at(&self, at: u64) -> Result<usize, u64> {
        let next = self.runs.partition_point(|run| run.from <= at);
        match next.checked_sub(1) {
            Some(i) if at < self.runs[i].from + self.runs[i].size => Ok(i),
            _ => Err(self.runs.get(next).map_or(self.size, |run| run.from)),
        }
    }

    /// Reads within one run.
    fn read(&self, run: usize, at: u64, into: &mut [u8]) -> Result<()> {
        let among = self.starts[run] + at - self.runs[run].from;
        match &self.bytes {
            Bytes::Module(file) => file.read_exact_at(into, at).context("the host module does not give a page it said it holds")?,
            Bytes::Pool { stream, at } => stream.read(at + among, into)?,
            Bytes::Here(bytes) => into.copy_from_slice(&bytes[among as usize..among as usize + into.len()]),
        }
        Ok(())
    }
}

enum Source {
    /// Top layer first.
    Layers(Vec<Layer>),
    /// The bytes of a machine's memory from its first to its last, in a file.
    Raw(File),
}

const MAGIC: &[u8; 8] = b"COLDREAD";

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
    /// The page the kernel was found by.
    pub found: Cell<Option<u64>>,
}

impl Memory {
    /// `names` from the lowest layer to the highest, as the worker lists them. A layer that is no longer in the
    /// worker's memory, because no machine there uses it, is read from the pool: `kept` says where it is.
    pub fn of_layers(names: &[String], size: u64, only_pool: bool, kept: impl Fn(&str) -> Result<Stream>) -> Result<Self> {
        let open = |name: &str| if only_pool { bail!("asked to read the pool") } else { Layer::open(name) };
        ensure!(!names.is_empty(), "a point without a layer of memory");
        let layers = names
            .iter()
            .rev()
            .map(|name| open(name).or_else(|not_here| Layer::of_pool(kept(name).with_context(|| format!("{not_here:#}, and"))?, size)))
            .collect::<Result<Vec<_>>>()?;
        let size = layers.iter().map(|layer| layer.size).max().unwrap_or(0);
        Ok(Self::new(Source::Layers(layers), size))
    }

    /// A file: a copy made with `cold-read copy`, with the state of the processors, or raw memory.
    pub fn of_file(path: &Path) -> Result<(Self, Option<Vec<u8>>)> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let mut head = [0; 2];
        if file.read_exact_at(&mut head, 0).is_err() || head != [0x1f, 0x8b] {
            let size = file.metadata()?.len();
            return Ok((Self::new(Source::Raw(file), size), None));
        }
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(file).read_to_end(&mut raw).with_context(|| format!("{} is cut short", path.display()))?;
        ensure!(raw.starts_with(MAGIC), "{} is not a copy cold-read made", path.display());
        let word = |i: usize| -> Result<u64> { Ok(u64::from_le_bytes(raw.get(8 + i * 8..16 + i * 8).context("the copy is cut short")?.try_into()?)) };
        let (size, count, state) = (word(0)?, word(1)? as usize, word(2)? as usize);
        let runs = (0..count).map(|i| Ok(Run { from: word(3 + i * 2)?, size: word(4 + i * 2)? })).collect::<Result<Vec<_>>>()?;
        let at = 8 + (3 + count * 2) * 8;
        let held = raw.get(at..at + state).context("the copy is cut short")?.to_vec();
        let bytes = raw.split_off(at + state);
        ensure!(bytes.len() as u64 == runs.iter().map(|r| r.size).sum::<u64>(), "the copy is cut short");
        Ok((Self::new(Source::Layers(vec![Layer::new(Bytes::Here(bytes), runs, size)]), size), (state > 0).then_some(held)))
    }

    /// Writes a copy that `--file` reads anywhere: every page some layer has, or only those that were read.
    pub fn copy(&self, to: &Path, state: Option<&[u8]>, only_read: bool) -> Result<u64> {
        let mut runs: Vec<(u64, u64)> = self.held();
        if only_read {
            let read = self.cache.borrow();
            let mut pages: Vec<u64> = read.keys().filter_map(|physical| self.offset_of(*physical)).chain(self.found.get()).collect();
            pages.sort_unstable();
            pages.dedup();
            runs.clear();
            for page in pages {
                match runs.last_mut() {
                    Some((from, size)) if *from + *size == page => *size += PAGE,
                    _ => runs.push((page, PAGE)),
                }
            }
        }
        let mut out = flate2::write::GzEncoder::new(File::create(to).with_context(|| format!("cannot write {}", to.display()))?, flate2::Compression::best());
        out.write_all(MAGIC)?;
        let state = state.unwrap_or(&[]);
        for word in [self.size, runs.len() as u64, state.len() as u64].into_iter().chain(runs.iter().flat_map(|(from, size)| [*from, *size])) {
            out.write_all(&word.to_le_bytes())?;
        }
        out.write_all(state)?;
        let mut bytes = vec![0; 1 << 20];
        for (from, size) in &runs {
            for at in (*from..from + size).step_by(bytes.len()) {
                let part = &mut bytes[..(from + size - at).min(1 << 20) as usize];
                self.read_offset(at, part)?;
                out.write_all(part)?;
            }
        }
        out.finish()?;
        Ok(runs.iter().map(|(_, size)| size).sum())
    }

    fn new(source: Source, size: u64) -> Self {
        Self { source, size, stretches: Vec::new(), cache: RefCell::default(), read_from_layers: Cell::new(0), found: Cell::new(None) }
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
                Source::Raw(file) => file.read_exact_at(into, at)?,
                Source::Layers(layers) => {
                    let mut found = None;
                    for layer in layers {
                        match layer.run_at(at) {
                            Ok(run) => {
                                length = length.min(layer.runs[run].from + layer.runs[run].size - at);
                                found = Some((layer, run));
                                break;
                            }
                            // a lower layer may be read only up to where this one begins again
                            Err(next) => length = length.min(next.max(at + 1) - at),
                        }
                    }
                    let part = &mut into[..length as usize];
                    match found {
                        Some((layer, run)) => layer.read(run, at, part)?,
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
            if cache.len() > 1 << 18 {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(runs: &[(u64, u64, u8)], size: u64) -> Layer {
        let bytes = runs.iter().flat_map(|(_, pages, value)| vec![*value; (pages * PAGE) as usize]).collect();
        Layer::new(Bytes::Here(bytes), runs.iter().map(|(from, pages, _)| Run { from: from * PAGE, size: pages * PAGE }).collect(), size * PAGE)
    }

    fn first_bytes(memory: &Memory) -> Vec<u8> {
        let mut all = vec![0; memory.size() as usize];
        memory.read_offset(0, &mut all).expect("read");
        all.chunks(PAGE as usize).map(|page| page[0]).collect()
    }

    #[test]
    fn runs_that_are_kept_out_of_order_are_read_in_place() {
        let memory = Memory::new(Source::Layers(vec![layer(&[(4, 1, 4), (0, 2, 1), (3, 1, 3)], 6)]), 6 * PAGE);
        assert_eq!(first_bytes(&memory), [1, 1, 0, 3, 4, 0]);
    }

    #[test]
    fn the_highest_layer_that_has_a_page_is_the_one_read() {
        let (top, middle, bottom) = (layer(&[(1, 1, 9)], 5), layer(&[(0, 3, 5)], 5), layer(&[(0, 5, 1)], 5));
        let memory = Memory::new(Source::Layers(vec![top, middle, bottom]), 5 * PAGE);
        assert_eq!(first_bytes(&memory), [5, 9, 5, 1, 1]);
        assert_eq!(memory.held(), [(0, 5 * PAGE)]);
    }
}
