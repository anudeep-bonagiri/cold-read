//! The memory of a machine that is not running: a point's frozen layers, one on the other, read only.
//!
//! A worker's kernel module keeps machines' memory in layers. A capture freezes the layers of a machine, and a point
//! is a stack of frozen ones. `/dev/virtax-storage` opens one finished layer to be read (it is how a layer goes to
//! the pool), and that is all this file uses: it makes no region, starts nothing, and has no call that writes.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

pub const PAGE: u64 = 4096;
const DEVICE: &str = "/dev/virtax-storage";
/// What the module says of its interface, and the ones this file is written to.
const SPEAKS: &str = "/sys/module/virtax_host/parameters/abi";
const KNOWN: [&str; 2] = ["1", "2"];
/// How many pages of the machine are kept at once: 64 MiB of them.
const KEPT: usize = 1 << 14;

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
    pub name: String,
}

/// The sum virtax writes beside everything it keeps.
fn sum(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

/// The mark of a name, in every block that belongs to it: FNV-1a.
fn tag(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

fn word(block: &[u8], at: usize) -> u64 {
    block.get(at..at + 8).and_then(|b| b.try_into().ok()).map_or(0, u64::from_le_bytes)
}

fn half(block: &[u8], at: usize) -> u32 {
    block.get(at..at + 4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_le_bytes)
}

/// Whether a block is one of virtax's, whole, of the kind `magic` says and of the form this file knows.
pub fn whole(block: &[u8; PAGE as usize], magic: &[u8; 4]) -> bool {
    &block[..4] == magic && block[4..6] == [1, 0] && sum(&block[..PAGE as usize - 4]) == half(block, PAGE as usize - 4)
}

/// What the head of a segment says: which part of its layer it is, when it is one of `name`'s, of the kind `kind`
/// and in its own place. A place that was given to another layer since says so here.
pub fn part_of(head: &[u8; PAGE as usize], kind: u8, name: &str, at: u64) -> Option<u32> {
    let length = usize::from(u16::from_le_bytes([head[40], head[41]]));
    let named = head.get(48..48 + length)? == name.as_bytes() && word(head, 32) == tag(name);
    (whole(head, b"VXSG") && head[6] == kind && named && word(head, 24) == at).then(|| half(head, 8))
}

impl Stream {
    const ROOM: u64 = (64 << 20) - PAGE;

    pub fn read(&self, mut at: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let within = at % Self::ROOM;
            let length = into.len().min((Self::ROOM - within) as usize);
            let segment = self.segments.get((at / Self::ROOM) as usize).with_context(|| format!("the pool does not hold all of {}", self.name))?;
            self.pool.read_exact_at(&mut into[..length], segment + PAGE + within).context("cannot read the pool")?;
            at += length as u64;
            into = &mut into[length..];
        }
        Ok(())
    }

    /// The block a layer or a state begins with, when it is whole and `name`'s own.
    pub fn head(&self, magic: &[u8; 4]) -> Result<[u8; PAGE as usize]> {
        let mut head = [0; PAGE as usize];
        self.read(0, &mut head)?;
        ensure!(whole(&head, magic) && word(&head, 8) == tag(&self.name), "what the pool has in place of {} is not it, or is damaged", self.name);
        Ok(head)
    }

    /// The state of a point's processors and devices.
    pub fn state(&self) -> Result<Vec<u8>> {
        let head = self.head(b"VXSV")?;
        let length = word(&head, 16);
        ensure!(length <= 1 << 28, "a state of {length} bytes cannot be right");
        let mut state = vec![0; length as usize];
        self.read(PAGE, &mut state)?;
        ensure!(sum(&state) == half(&head, 24), "the state of {} in the pool is damaged", self.name);
        Ok(state)
    }
}

/// The pages of a layer in the pool, which has a sum for each MiB of them.
struct Pool {
    stream: Stream,
    at: u64,
    length: u64,
    sums: Vec<u32>,
    /// The last MiB that was read, and found whole.
    piece: RefCell<Option<(u64, Vec<u8>)>>,
}

impl Pool {
    const PIECE: u64 = 1 << 20;

    fn read(&self, mut at: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let (number, within) = (at / Self::PIECE, (at % Self::PIECE) as usize);
            let mut held = self.piece.borrow_mut();
            if held.as_ref().is_none_or(|(n, _)| *n != number) {
                let from = number * Self::PIECE;
                let mut piece = vec![0; self.length.checked_sub(from).context("past the end of a layer in the pool")?.min(Self::PIECE) as usize];
                self.stream.read(self.at + from, &mut piece)?;
                ensure!(self.sums.get(number as usize) == Some(&sum(&piece)), "MiB {number} of {} in the pool is damaged", self.stream.name);
                *held = Some((number, piece));
            }
            let (_, piece) = held.as_ref().context("no piece")?;
            let length = into.len().min(piece.len().saturating_sub(within));
            ensure!(length > 0, "past the end of a layer in the pool");
            into[..length].copy_from_slice(&piece[within..within + length]);
            at += length as u64;
            into = &mut into[length..];
        }
        Ok(())
    }
}

enum Bytes {
    /// The host module reads a layer by the machine's own offsets.
    Module(File),
    /// Everywhere else the runs are one after the other.
    Pool(Pool),
    Here(Vec<u8>),
}

struct Layer {
    /// What the cluster calls it, for one that is the cluster's.
    name: Option<String>,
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
        Self { name: None, bytes, runs, starts, size }
    }

    /// A layer as the pool holds it: a block that says how many runs, the runs, a sum for each MiB, the pages.
    fn of_pool(stream: Stream, size: u64) -> Result<Self> {
        let head = stream.head(b"VXMM")?;
        let (count, length, piece, at) = (word(&head, 16), word(&head, 24), word(&head, 32), word(&head, 40));
        let sums = length.div_ceil(Pool::PIECE);
        ensure!(piece == Pool::PIECE && count <= 1 << 26 && length <= 1 << 46 && PAGE + count * 16 + sums * 4 <= at, "a layer of memory in the pool does not add up");
        let mut index = vec![0; (count * 16 + sums * 4) as usize];
        stream.read(PAGE, &mut index)?;
        ensure!(sum(&index) == half(&head, 48), "the list of pages of {} in the pool is damaged", stream.name);
        let (runs, sums) = index.split_at(count as usize * 16);
        let runs: Vec<Run> = runs.chunks_exact(16).map(|run| Run { from: word(run, 0), size: word(run, 8) }).collect();
        ensure!(runs.iter().map(|run| run.size).sum::<u64>() == length, "a layer of memory in the pool does not add up");
        let sums = sums.chunks_exact(4).map(|s| half(s, 0)).collect();
        Ok(Self::new(Bytes::Pool(Pool { stream, at, length, sums, piece: RefCell::default() }), runs, size))
    }

    fn open(name: &str) -> Result<Self> {
        let file = File::open(DEVICE).with_context(|| format!("cannot open {DEVICE}: run this as root on the worker that holds the point"))?;
        // a module from before it said this is the first
        let speaks = std::fs::read_to_string(SPEAKS).unwrap_or("1".into());
        ensure!(KNOWN.contains(&speaks.trim()), "the host module speaks ABI {}, and this knows {KNOWN:?}", speaks.trim());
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
            Bytes::Pool(pool) => pool.read(among, into)?,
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

const MAGIC: &[u8; 8] = b"COLDREA2";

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
    /// The offsets of the pages read, where somebody asked for them to be noted.
    pub noted: RefCell<Option<BTreeSet<u64>>>,
    /// Pages the machine had and this copy does not: they are not zeros, they are not known.
    left_out: Vec<(u64, u64)>,
}

/// A stretch of memory, and the layer it is read from: None where no layer has it.
type Part<'a> = (u64, u64, Option<&'a str>);

impl Memory {
    /// `names` from the lowest layer to the highest, as the worker lists them. A layer that is no longer in the
    /// worker's memory, because no machine there uses it, is read from the pool: `kept` says where it is.
    pub fn of_layers(names: &[String], size: u64, only_pool: bool, kept: impl Fn(&str) -> Result<Stream>) -> Result<Self> {
        let open = |name: &str| if only_pool { bail!("asked to read the pool") } else { Layer::open(name) };
        ensure!(!names.is_empty(), "a point without a layer of memory");
        let layers = names
            .iter()
            .rev()
            .map(|name| {
                let layer = open(name).or_else(|not_here| Layer::of_pool(kept(name).with_context(|| format!("{not_here:#}, and"))?, size))?;
                Ok(Layer { name: Some(name.clone()), ..layer })
            })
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
        let (size, count, left_out, state) = (word(0)?, word(1)? as usize, word(2)? as usize, word(3)? as usize);
        let pairs = |from: usize, count: usize| (0..count).map(|i| Ok((word(4 + (from + i) * 2)?, word(5 + (from + i) * 2)?))).collect::<Result<Vec<_>>>();
        let (runs, left_out) = (pairs(0, count)?, pairs(count, left_out)?);
        let runs: Vec<Run> = runs.into_iter().map(|(from, size)| Run { from, size }).collect();
        let at = 8 + (4 + (count + left_out.len()) * 2) * 8;
        let held = raw.get(at..at + state).context("the copy is cut short")?.to_vec();
        let bytes = raw.split_off(at + state);
        ensure!(bytes.len() as u64 == runs.iter().map(|r| r.size).sum::<u64>(), "the copy is cut short");
        let memory = Self::new(Source::Layers(vec![Layer::new(Bytes::Here(bytes), runs, size)]), size);
        Ok((Self { left_out, ..memory }, (state > 0).then_some(held)))
    }

    /// Writes a copy that `--file` reads anywhere: every page some layer has, or only those that were noted.
    pub fn copy(&self, to: &Path, state: Option<&[u8]>) -> Result<u64> {
        let held = self.held();
        let runs = match &*self.noted.borrow() {
            Some(noted) => joined(noted.iter().map(|page| (*page, PAGE))),
            None => held.clone(),
        };
        let left_out = without(&held, &runs);
        let mut out = flate2::write::GzEncoder::new(create(to)?, flate2::Compression::best());
        out.write_all(MAGIC)?;
        let state = state.unwrap_or(&[]);
        let counts = [self.size, runs.len() as u64, left_out.len() as u64, state.len() as u64];
        for word in counts.into_iter().chain(runs.iter().chain(&left_out).flat_map(|(from, size)| [*from, *size])) {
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
        Self { source, size, stretches: Vec::new(), cache: RefCell::default(), read_from_layers: Cell::new(0), noted: RefCell::default(), left_out: Vec::new() }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads at an offset of the memory. A page no layer has was never written: it is zeros.
    pub fn read_offset(&self, mut at: u64, mut into: &mut [u8]) -> Result<()> {
        let end = at + into.len() as u64;
        ensure!(end <= self.size, "{at:#x} is past the machine's memory");
        let next = self.left_out.partition_point(|(from, size)| from + size <= at);
        ensure!(self.left_out.get(next).is_none_or(|(from, _)| *from >= end), "this small copy was made without the page at {at:#x}");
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

    pub fn physical_of(&self, offset: u64) -> Option<u64> {
        self.stretches.iter().find(|s| offset >= s.offset && offset - s.offset < s.size).map(|s| offset - s.offset + s.at)
    }

    /// Reads at a physical address, a page at a time, keeping what it read.
    pub fn read(&self, mut physical: u64, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let page = physical / PAGE * PAGE;
            let within = (physical - page) as usize;
            let length = into.len().min(PAGE as usize - within);
            let Some(offset) = self.offset_of(page) else { bail!("{physical:#x} is not an address of the machine's memory") };
            if let Some(noted) = &mut *self.noted.borrow_mut() {
                noted.insert(offset);
            }
            let mut cache = self.cache.borrow_mut();
            if cache.len() >= KEPT {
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

    /// Whether a physical page is of the machine's memory, and here to be read.
    pub fn has(&self, physical: u64) -> bool {
        self.offset_of(physical).is_some_and(|at| {
            let next = self.left_out.partition_point(|(from, size)| from + size <= at);
            self.left_out.get(next).is_none_or(|(from, _)| *from > at)
        })
    }

    /// The parts of the memory some layer has, as (offset, length).
    pub fn held(&self) -> Vec<(u64, u64)> {
        let Source::Layers(layers) = &self.source else { return vec![(0, self.size)] };
        let mut all: Vec<(u64, u64)> = layers.iter().flat_map(|layer| layer.runs.iter().map(|run| (run.from, run.size))).collect();
        all.sort_unstable();
        joined(all.into_iter())
    }

    /// The whole memory in order, each stretch with the layer it is read from.
    fn parts(&self) -> Vec<Part<'_>> {
        let Source::Layers(layers) = &self.source else { return vec![(0, self.size, Some(""))] };
        let mut out: Vec<Part> = Vec::new();
        let mut at = 0;
        while at < self.size {
            let (mut end, mut from) = (self.size, None);
            for layer in layers {
                match layer.run_at(at) {
                    Ok(run) => {
                        end = end.min(layer.runs[run].from + layer.runs[run].size);
                        from = Some(layer.name.as_deref().unwrap_or_default());
                        break;
                    }
                    Err(next) => end = end.min(next.max(at + 1)),
                }
            }
            match out.last_mut() {
                Some((_, last, of)) if *of == from => *last = end,
                _ => out.push((at, end, from)),
            }
            at = end;
        }
        out
    }

    /// The pages that this memory has from another layer than `before` has them from, as (offset, length). Two points
    /// of one machine share every layer that was frozen before the first of them, so all that was written between them
    /// is in these, and nothing of the rest has to be looked at.
    pub fn written_since(&self, before: &Self) -> Vec<(u64, u64)> {
        let (old, new) = (before.parts(), self.parts());
        let (mut i, mut at, mut out) = (0, 0, Vec::new());
        for (_, end, from) in new {
            while at < end {
                while old.get(i).is_some_and(|(_, last, _)| *last <= at) {
                    i += 1;
                }
                let (until, was) = old.get(i).map_or((end, None), |(_, last, of)| (end.min(*last), *of));
                // a layer without a name is a file's: nothing says it is the same as another
                if from != was || from == Some("") {
                    out.push((at, until - at));
                }
                at = until;
            }
        }
        joined(out.into_iter())
    }
}

/// Stretches in order, with those that touch made one.
fn joined(parts: impl Iterator<Item = (u64, u64)>) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (from, size) in parts {
        match out.last_mut() {
            Some((at, length)) if from <= *at + *length => *length = (*length).max(from + size - *at),
            _ => out.push((from, size)),
        }
    }
    out
}

/// What of `all` is not in `some`; both in order.
fn without(all: &[(u64, u64)], some: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let (mut out, mut i) = (Vec::new(), 0);
    for (from, size) in all {
        let (mut at, end) = (*from, from + size);
        while at < end {
            while some.get(i).is_some_and(|(f, s)| f + s <= at) {
                i += 1;
            }
            let (next, after) = some.get(i).map_or((end, end), |(f, s)| ((*f).clamp(at, end), (f + s).min(end)));
            if next > at {
                out.push((at, next - at));
            }
            at = after.max(next);
        }
    }
    out
}

/// A file only its owner reads: what is written there is a machine's memory. Never through a link somebody else laid.
pub fn create(path: &Path) -> Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path);
    let file = file.with_context(|| format!("cannot write {}", path.display()))?;
    if file.metadata()?.is_file() {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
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

    fn named(name: &str, runs: &[(u64, u64, u8)]) -> Layer {
        Layer { name: Some(name.into()), ..layer(runs, 8) }
    }

    #[test]
    fn what_was_written_between_two_points_is_what_comes_from_other_layers() {
        let base = || named("base", &[(0, 6, 1)]);
        let before = Memory::new(Source::Layers(vec![named("a", &[(1, 1, 2)]), base()]), 8 * PAGE);
        let after = Memory::new(Source::Layers(vec![named("b", &[(1, 2, 3), (7, 1, 3)]), named("a", &[(1, 1, 2)]), base()]), 8 * PAGE);
        assert_eq!(after.written_since(&before), [(PAGE, 2 * PAGE), (7 * PAGE, PAGE)]);
        assert_eq!(after.written_since(&after), []);
        // layers made one since: all they had is to be looked at, and what they did not have is still the same
        let merged = Memory::new(Source::Layers(vec![named("ab", &[(1, 2, 3), (7, 1, 3)]), base()]), 8 * PAGE);
        assert_eq!(merged.written_since(&after), [(PAGE, 2 * PAGE), (7 * PAGE, PAGE)]);
    }

    #[test]
    fn a_small_copy_knows_what_it_was_made_without() {
        let memory = Memory::new(Source::Layers(vec![layer(&[(0, 3, 7), (5, 1, 9)], 8)]), 8 * PAGE);
        *memory.noted.borrow_mut() = Some(BTreeSet::from([PAGE]));
        let to = std::env::temp_dir().join(format!("cold-read-small-{}", std::process::id()));
        memory.copy(&to, None).expect("copied");
        let (small, _) = Memory::of_file(&to).expect("read");
        std::fs::remove_file(&to).expect("removed");
        let mut page = [0; PAGE as usize];
        small.read_offset(PAGE, &mut page).expect("the page that was noted");
        assert_eq!(page[0], 7);
        small.read_offset(3 * PAGE, &mut page).expect("a page the machine never wrote");
        assert_eq!(page[0], 0);
        for left_out in [0, 2, 5] {
            assert!(small.read_offset(left_out * PAGE, &mut page).is_err(), "page {left_out}");
        }
    }

    #[test]
    fn a_segment_given_to_another_layer_is_not_taken_for_this_one() {
        let mut head = [0; PAGE as usize];
        head[..7].copy_from_slice(b"VXSG\x01\0\x03");
        head[8] = 4;
        head[24..32].copy_from_slice(&(64u64 << 20).to_le_bytes());
        head[32..40].copy_from_slice(&tag("one").to_le_bytes());
        head[40] = 3;
        head[48..51].copy_from_slice(b"one");
        let seal = sum(&head[..PAGE as usize - 4]);
        head[PAGE as usize - 4..].copy_from_slice(&seal.to_le_bytes());
        assert_eq!(part_of(&head, 3, "one", 64 << 20), Some(4));
        assert_eq!((part_of(&head, 3, "two", 64 << 20), part_of(&head, 4, "one", 64 << 20), part_of(&head, 3, "one", 0)), (None, None, None));
        head[8] = 5;
        assert_eq!(part_of(&head, 3, "one", 64 << 20), None, "a block that is not whole");
    }
}
