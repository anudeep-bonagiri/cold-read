//! What a point is made of, from the record every node of a cluster keeps: the layers of its memory, and the places
//! in the pool of the state its processors and devices were in.
//!
//! The record is read from a copy of the worker's own files, taken for the moment: the worker goes on writing its own.

use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use fjall::{Database, KeyspaceCreateOptions};

use crate::wire;

const RECORD: &str = "/var/lib/virtax/worker/state.rows";
const BLOCK: u64 = 4096;
const SEGMENT: u64 = 64 << 20;

pub struct Point {
    pub id: String,
    pub machine: String,
    /// From the lowest to the highest.
    pub layers: Vec<String>,
    /// `virtax.vmm.saved.State`, where the pool is a file or a disk of this worker.
    pub state: Option<Vec<u8>>,
}

struct Copy(PathBuf);

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copied(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let (entry, to) = (entry?, to);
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

pub struct Record {
    database: Database,
    _copy: Copy,
}

impl Record {
    pub fn open() -> Result<Self> {
        let mut last = None;
        // the worker may write while its files are copied: a copy that does not open is taken again
        for attempt in 0..5 {
            let to = std::env::temp_dir().join(format!("cold-read-{}-{attempt}", std::process::id()));
            let copy = Copy(to.clone());
            copied(Path::new(RECORD), &to).with_context(|| format!("cannot read {RECORD}: run this as root on a virtax worker"))?;
            match Database::builder(&to).open() {
                Ok(database) => return Ok(Self { database, _copy: copy }),
                Err(error) => last = Some(error),
            }
        }
        bail!("the worker's record cannot be read: {last:?}")
    }

    fn rows(&self, kind: &str) -> Result<Vec<Vec<u8>>> {
        ensure!(self.database.keyspace_exists(kind), "the worker's record has no {kind}");
        let rows = self.database.keyspace(kind, KeyspaceCreateOptions::default)?;
        rows.iter().map(|row| Ok(row.value()?.to_vec())).collect()
    }

    /// Every point of the cluster with memory: its id and its machine's.
    pub fn points(&self) -> Result<Vec<Point>> {
        // cluster.proto: TakenHere { point = 1, of = 2: Taken { memory = 2: MemoryRegion { layers = 3 } }, machine = 3 }
        // and model.proto: Point { id = 1, of = 2 }
        let of: std::collections::HashMap<String, String> = self.rows("points")?.iter().map(|row| (wire::text(row, 1), wire::text(row, 2))).collect();
        Ok(self
            .rows("taken")?
            .iter()
            .map(|row| Point {
                id: wire::text(row, 1),
                machine: of.get(&wire::text(row, 1)).cloned().unwrap_or_default(),
                layers: wire::all(wire::bytes(row, 2), 2).flat_map(|region| wire::all(region, 3)).map(|name| String::from_utf8_lossy(name).into_owned()).collect(),
                state: None,
            })
            .collect())
    }

    pub fn point(&self, id: &str) -> Result<Point> {
        let mut point = self.points()?.into_iter().find(|p| p.id == id).with_context(|| format!("the cluster has no point {id}"))?;
        point.state = self.state(id).unwrap_or_else(|error| {
            eprintln!("cold-read: {error:#}: a thread that was on a processor at the capture is shown as it last entered the kernel");
            None
        });
        Ok(point)
    }

    /// storage.proto: Segment { on = 1, at = 2, sealed = 5 { layer = 1: StoredLayerName { state = 3 } } }
    fn state(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let named = |held: &[u8], layer: u32| wire::text(wire::bytes(held, layer), 3) == id;
        let places: Vec<(String, u64)> = self
            .rows("segments")?
            .iter()
            .filter(|row| named(wire::bytes(row, 5), 1) || named(wire::bytes(row, 4), 2))
            .map(|row| (wire::text(row, 1), wire::number(row, 2)))
            .collect();
        let pools = pools()?;
        for (on, at) in &places {
            let path = pools.get(on).with_context(|| format!("the pool {on} is not a file or a disk of this worker"))?;
            let pool = fs::File::open(path).with_context(|| format!("cannot open the pool {path}"))?;
            // worker/storage/src/engine/format.rs: a segment's own header, then the state's, then the state
            for block in 1..4 {
                let mut header = vec![0; BLOCK as usize];
                pool.read_exact_at(&mut header, at + block * BLOCK)?;
                if &header[..4] != b"VXSV" {
                    continue;
                }
                let length = u64::from_le_bytes(header[16..24].try_into()?);
                ensure!((block + 1) * BLOCK + length <= SEGMENT, "the state is {length} bytes, more than this reads");
                let mut state = vec![0; length as usize];
                pool.read_exact_at(&mut state, at + (block + 1) * BLOCK)?;
                return Ok(Some(state));
            }
        }
        bail!("the state of {id} is not found in the pool ({} places)", places.len())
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
