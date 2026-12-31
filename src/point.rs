//! What a point is made of, from the record every node of a cluster keeps: the layers of its memory, and the places
//! in the pool of the state its processors and devices were in.
//!
//! The record is read from a copy of the worker's own files, taken for the moment: the worker goes on writing its own.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use fjall::{Database, KeyspaceCreateOptions};

use crate::memory::{PAGE, Stream, part_of};
use crate::wire;

const RECORD: &str = "/var/lib/virtax/worker/state.rows";
const SEGMENT: u64 = 64 << 20;

pub struct Point {
    pub id: String,
    pub machine: String,
    /// From the lowest to the highest.
    pub layers: Vec<String>,
    pub size: u64,
    /// When it was taken: seconds since 1970, and nanoseconds.
    pub made: (u64, u64),
    /// `virtax.vmm.saved.State`, where the pool is a file or a disk of this worker.
    pub state: Option<Vec<u8>>,
}

struct Copy(PathBuf);

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Not in /tmp, which on many systems is memory.
const COPIES: &str = "/var/tmp";

fn copied(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (path, to) = (entry.path(), to.join(entry.file_name()));
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => copied(&path, &to)?,
            // a table the worker has just merged away may be gone by now
            _ => match fs::copy(&path, &to) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                other => drop(other?),
            },
        }
    }
    Ok(())
}

/// The names of all files under a directory.
fn names(of: &Path, all: &mut BTreeSet<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(of)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            names(&entry.path(), all)?;
        }
        all.insert(entry.path());
    }
    Ok(())
}

/// Copies that were left by a cold-read that was stopped: root's own, and of a process that is no more.
fn clear_old() {
    for entry in fs::read_dir(COPIES).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("cold-read-").and_then(|rest| rest.split('-').next()?.parse::<u32>().ok()) else { continue };
        let own = fs::symlink_metadata(entry.path()).is_ok_and(|about| about.is_dir() && about.uid() == 0);
        // SAFETY: geteuid has no arguments and cannot fail.
        if own && unsafe { libc::geteuid() } == 0 && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub struct Record {
    database: Database,
    _copy: Copy,
}

impl Record {
    pub fn open() -> Result<Self> {
        clear_old();
        let listed = || {
            let mut all = BTreeSet::new();
            names(Path::new(RECORD), &mut all).with_context(|| format!("cannot read {RECORD}: run this as root on a virtax worker")).map(|()| all)
        };
        let mut last = None;
        // the worker may write while its files are copied: a copy during which files came or went, or one that does
        // not open, is taken again
        for attempt in 0..8 {
            let to = Path::new(COPIES).join(format!("cold-read-{}-{attempt}", std::process::id()));
            let before = listed()?;
            let copy = Copy(to.clone());
            copied(Path::new(RECORD), &to).with_context(|| format!("cannot copy {RECORD}"))?;
            if listed()? != before {
                continue;
            }
            match Database::builder(&to).open() {
                Ok(database) => return Ok(Self { database, _copy: copy }),
                Err(error) => last = Some(error),
            }
        }
        bail!("the worker's record cannot be read, it changes all the time: {last:?}")
    }

    fn rows(&self, kind: &str) -> Result<Vec<Vec<u8>>> {
        ensure!(self.database.keyspace_exists(kind), "the worker's record has no {kind}");
        let rows = self.database.keyspace(kind, KeyspaceCreateOptions::default)?;
        rows.iter().map(|row| Ok(row.value()?.to_vec())).collect()
    }

    /// Every point of the cluster with memory: its id and its machine's.
    pub fn points(&self) -> Result<Vec<Point>> {
        // cluster.proto: TakenHere { point = 1, of = 2: Taken { memory = 2: MemoryRegion { size = 2, layers = 3 } }, machine = 3 }
        // and model.proto: Point { id = 1, of = 2, made = 9 }
        let shown: HashMap<String, Vec<u8>> = self.rows("points")?.into_iter().map(|row| (wire::text(&row, 1), row)).collect();
        Ok(self
            .rows("taken")?
            .iter()
            .map(|row| (row, shown.get(&wire::text(row, 1)).map_or(&[][..], Vec::as_slice)))
            .map(|(row, point)| Point {
                id: wire::text(row, 1),
                machine: wire::text(point, 2),
                made: (wire::number(wire::bytes(point, 9), 1), wire::number(wire::bytes(point, 9), 2)),
                layers: wire::all(wire::bytes(row, 2), 2).flat_map(|region| wire::all(region, 3)).map(|name| String::from_utf8_lossy(name).into_owned()).collect(),
                size: wire::all(wire::bytes(row, 2), 2).map(|region| wire::number(region, 2)).sum(),
                state: None,
            })
            .collect())
    }

    pub fn point(&self, id: &str) -> Result<Point> {
        let mut point = self.points()?.into_iter().find(|p| p.id == id).with_context(|| format!("the cluster has no point {id}"))?;
        point.state = self.state(id).unwrap_or_else(|error| {
            eprintln!("cold-read: {error:#}: without the state of its processors, a thread that was running is shown as it last entered the kernel, and memory the machine was given while it ran is not told from the rest");
            None
        });
        Ok(point)
    }

    /// Where the pool holds the layer of memory `name` (2) or the state of the point `name` (3).
    /// storage.proto: Segment { on = 1, at = 2, held = 4 { layer = 2 }, sealed = 5 { layer = 1 } }, and a layer is a
    /// StoredLayerName { disk = 1, memory = 2, state = 3 }
    fn stream(&self, kind: u32, name: &str) -> Result<Stream> {
        let is = |layer: &[u8]| wire::text(layer, kind) == name;
        let (mut pool, mut segments) = (None, Vec::new());
        // the kinds of worker/storage/src/engine/format.rs: Memory and State
        let written = if kind == 2 { 3 } else { 4 };
        let rows = self.rows("segments")?;
        // a row is a run of segments that lie side by side: the form it is written in, how many they are in eight
        // bytes with the larger end first, and the record of the first (cluster/src/state/keeper/places.rs)
        ensure!(rows.iter().all(|row| row.first() == Some(&1)), "the worker's record keeps the pool's places in a form this does not know");
        let runs = rows.iter().filter_map(|row| Some((u64::from_be_bytes(row.get(1..9)?.try_into().ok()?), row.get(9..)?)));
        let runs = runs.filter(|(_, row)| is(wire::bytes(wire::bytes(row, 5), 1)) || is(wire::bytes(wire::bytes(row, 4), 2)));
        for (on, at) in runs.flat_map(|(count, row)| (0..count.min(1 << 24)).map(move |i| (wire::text(row, 1), wire::number(row, 2) + i * SEGMENT))) {
            if pool.is_none() {
                let path = pools()?.remove(&on).with_context(|| format!("it is in the pool {on}, which is not a file or a disk of this worker"))?;
                pool = Some(fs::File::open(&path).with_context(|| format!("cannot open the pool {path}"))?);
            }
            let mut head = [0; PAGE as usize];
            pool.as_ref().context("no pool")?.read_exact_at(&mut head, at)?;
            // a place that is held and not yet written has no head, and one that was given away since has another's
            segments.extend(part_of(&head, written, name, at).map(|part| (part, at)));
        }
        segments.sort_unstable();
        ensure!(segments.iter().enumerate().all(|(i, (ordinal, _))| *ordinal as usize == i), "the pool does not hold all of {name}");
        Ok(Stream { pool: pool.with_context(|| format!("the pool holds nothing of {name}"))?, segments: segments.into_iter().map(|(_, at)| at).collect(), name: name.to_owned() })
    }

    pub fn layer(&self, name: &str) -> Result<Stream> {
        self.stream(2, name)
    }

    fn state(&self, id: &str) -> Result<Option<Vec<u8>>> {
        Ok(Some(crate::processor::opened(&self.stream(3, id)?.state()?)?))
    }
}

/// The pools that are a file or a disk of this worker: name to path, from the storage server's own configuration.
fn pools() -> Result<std::collections::HashMap<String, String>> {
    let mut found = std::collections::HashMap::new();
    for entry in fs::read_dir("/etc/virtax").context("cannot read /etc/virtax")? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let mut name = String::new();
        for line in fs::read_to_string(&path)?.lines().map(str::trim) {
            if let Some(section) = line.strip_prefix('[') {
                name = section.trim_matches(['[', ']']).rsplit("pools.").next().unwrap_or_default().trim_matches('"').to_owned();
            } else if let Some(file) = line.strip_prefix("file = ") {
                found.insert(name.clone(), file.trim_matches('"').to_owned());
            }
        }
    }
    Ok(found)
}
