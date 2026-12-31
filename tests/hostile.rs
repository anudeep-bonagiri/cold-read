//! The memory cold-read reads belongs to whoever runs the machine. Whatever is in it, cold-read has to end, by itself,
//! in a time a person waits, with an answer or with an error: never with a crash, and never led to another kernel.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PAGE: usize = 4096;

/// A copy as `cold-read copy` writes it, taken apart.
#[derive(Clone)]
struct Copy {
    size: u64,
    runs: Vec<(u64, u64)>,
    left_out: Vec<(u64, u64)>,
    state: Vec<u8>,
    pages: Vec<u8>,
}

impl Copy {
    fn sample() -> Self {
        let mut raw = Vec::new();
        let file = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shop-arm64.mem")).expect("the sample");
        flate2::read::GzDecoder::new(file).read_to_end(&mut raw).expect("whole");
        let word = |i: usize| u64::from_le_bytes(raw[8 + i * 8..16 + i * 8].try_into().expect("8 bytes"));
        let (runs, left_out, state) = (word(1) as usize, word(2) as usize, word(3) as usize);
        let pair = |i: usize| (word(4 + i * 2), word(5 + i * 2));
        let at = 40 + 16 * (runs + left_out);
        Self {
            size: word(0),
            runs: (0..runs).map(pair).collect(),
            left_out: (runs..runs + left_out).map(pair).collect(),
            state: raw[at..at + state].to_vec(),
            pages: raw[at + state..].to_vec(),
        }
    }

    fn write(&self, name: &str) -> PathBuf {
        let to = std::env::temp_dir().join(format!("cold-read-hostile-{}-{name}", std::process::id()));
        let mut out = flate2::write::GzEncoder::new(std::fs::File::create(&to).expect("a file"), flate2::Compression::fast());
        out.write_all(b"COLDREA2").expect("written");
        let counts = [self.size, self.runs.len() as u64, self.left_out.len() as u64, self.state.len() as u64];
        for word in counts.into_iter().chain(self.runs.iter().chain(&self.left_out).flat_map(|(a, b)| [*a, *b])) {
            out.write_all(&word.to_le_bytes()).expect("written");
        }
        out.write_all(&self.state).expect("written");
        out.write_all(&self.pages).expect("written");
        out.finish().expect("written");
        to
    }

    /// Puts a page of a program's where the machine had none, below all others, where it is met first.
    fn with_page(&self, page: &[u8]) -> Self {
        let mut full = page.to_vec();
        full.resize(PAGE, 0);
        let taken = |at: u64| self.runs.iter().chain(&self.left_out).any(|(from, size)| (*from..from + size).contains(&at));
        let free = (0..self.size).step_by(PAGE).find(|at| !taken(*at)).expect("a page that was never written");
        let next = self.runs.partition_point(|(from, _)| *from < free);
        let before: u64 = self.runs[..next].iter().map(|(_, size)| size).sum();
        let mut with = self.clone();
        with.runs.insert(next, (free, PAGE as u64));
        with.pages.splice(before as usize..before as usize, full);
        with
    }

    /// The kernel's page about itself.
    fn info(&self) -> String {
        let page = self.pages.chunks(PAGE).find(|page| page.starts_with(b"OSRELEASE=6")).expect("the kernel's page");
        String::from_utf8_lossy(page.split(|b| *b == 0).next().expect("text")).into_owned()
    }
}

/// Runs cold-read on a copy: what it said, or that it did not end as it should.
fn run(copy: &Path, words: &[&str]) -> Result<(bool, String, String), String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cold-read")).arg("--file").arg(copy).args(words).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("started");
    let (mut out, mut err) = (child.stdout.take().expect("out"), child.stderr.take().expect("err"));
    let out = std::thread::spawn(move || (|| -> std::io::Result<Vec<u8>> { let mut all = Vec::new(); out.read_to_end(&mut all)?; Ok(all) })().expect("read"));
    let err = std::thread::spawn(move || (|| -> std::io::Result<Vec<u8>> { let mut all = Vec::new(); err.read_to_end(&mut all)?; Ok(all) })().expect("read"));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("waited") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(20) {
            child.kill().expect("killed");
            child.wait().expect("waited");
            return Err(format!("{words:?} did not end"));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let text = |raw: std::thread::JoinHandle<Vec<u8>>| String::from_utf8_lossy(&raw.join().expect("joined")).into_owned();
    let (out, err) = (text(out), text(err));
    // 0 is an answer and 1 is an error that was said; 101 is a panic, and none at all is a signal
    match status.code() {
        Some(code @ (0 | 1)) => Ok((code == 0, out, err)),
        other => Err(format!("{words:?} ended with {other:?}: {}", err.chars().take(400).collect::<String>())),
    }
}

#[test]
fn a_program_that_says_it_is_the_kernel_is_not_believed() {
    let sample = Copy::sample();
    let plain = sample.write("plain");
    let truth = run(&plain, &["ps"]).expect("ended");
    assert!(truth.0, "{}", truth.2);
    let info = sample.info();
    let elsewhere = |name: &str, to: &str| -> String {
        info.lines().map(|line| if line.starts_with(&format!("{name}=")) { format!("{name}={to}\n") } else { format!("{line}\n") }).collect()
    };
    let fakes = [
        ("short", "OSRELEASE=6.18.66\n".to_owned()),
        ("the same words", info.clone()),
        ("other tables", elsewhere("SYMBOL(swapper_pg_dir)", "ffff800081234000")),
        ("names in memory a program can reach", elsewhere("SYMBOL(kallsyms_names)", "ffff000001234000")),
        ("another shift", elsewhere("NUMBER(kimage_voffset)", "0xffff800000000000")),
    ];
    for (i, (what, fake)) in fakes.iter().enumerate() {
        let copy = sample.with_page(fake.as_bytes()).write(&format!("fake-{i}"));
        let said = run(&copy, &["ps"]).expect(what);
        std::fs::remove_file(&copy).expect("removed");
        assert_eq!((said.0, &said.1), (true, &truth.1), "{what}: {}", said.2);
        assert!(said.2.contains("2 pages of this memory say they are the kernel's, and all but one are not"), "{what}: {}", said.2);
    }
    // without what virtax saved, two that agree with themselves cannot be told apart, and neither is taken
    let blind = Copy { state: Vec::new(), ..sample.with_page(b"OSRELEASE=6.18.66\n") }.write("blind");
    assert_eq!(run(&blind, &["ps"]).expect("ended").1, truth.1, "one that does not even agree with itself is no matter");
    std::fs::remove_file(&blind).expect("removed");
    std::fs::remove_file(&plain).expect("removed");
}

/// xorshift64*: the same memories every time.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, most: usize) -> usize {
        (self.next() % most as u64) as usize
    }
}

#[test]
fn a_memory_with_anything_in_it_is_read_to_an_end() {
    let cases: u64 = std::env::var("HOSTILE_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(240);
    let sample = Copy::sample();
    let pid = |name: &str| {
        let plain = sample.write(&format!("pids-{}", name.len()));
        let all = run(&plain, &["ps"]).expect("ended").1;
        std::fs::remove_file(&plain).expect("removed");
        all.lines().find(|line| line.contains(name)).and_then(|line| line.split_whitespace().next()).expect("a pid").to_owned()
    };
    let (shop, helper) = (pid("/tmp/shop"), pid("/tmp/helper hide"));
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(6) as u64;
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..workers)
            .map(|worker| {
                let (sample, shop, helper) = (&sample, shop.as_str(), helper.as_str());
                scope.spawn(move || {
                    let mut wrong = Vec::new();
                    for case in (worker..cases).step_by(workers as usize) {
                        let mut dice = Dice(0x9e37_79b9_7f4a_7c15 ^ (case + 1).wrapping_mul(0x1234_5678_9abc_def1));
                        let mut copy = sample.clone();
                        let words = copy.pages.len() / 8;
                        // a few words, or many; numbers from nowhere, or pointers from elsewhere in the same memory
                        for _ in 0..1 << dice.below(15) {
                            let at = dice.below(words) * 8;
                            let value = match dice.below(6) {
                                0 => dice.next(),
                                1 => 0,
                                2 => u64::MAX >> dice.below(64),
                                3 => u64::from_le_bytes(copy.pages[at..at + 8].try_into().expect("8 bytes")) ^ 1 << dice.below(64),
                                _ => {
                                    let from = dice.below(words) * 8;
                                    u64::from_le_bytes(copy.pages[from..from + 8].try_into().expect("8 bytes"))
                                }
                            };
                            copy.pages[at..at + 8].copy_from_slice(&value.to_le_bytes());
                        }
                        let file = copy.write(&format!("case-{case}"));
                        let out = file.with_extension("out");
                        let to = out.to_str().expect("a path");
                        let words: [&[&str]; 8] = [
                            &["ps", "--threads"], &["check"], &["dmesg"], &["why", shop, "--stack"], &["files", helper], &["maps", shop], &["core", shop, "-o", to], &["recover", helper, "-o", to],
                        ];
                        wrong.extend(run(&file, words[case as usize % words.len()]).err().map(|error| format!("case {case}: {error}")));
                        std::fs::remove_file(&file).expect("removed");
                        let _ = std::fs::remove_file(&out);
                    }
                    wrong
                })
            })
            .collect();
        all.into_iter().flat_map(|worker| worker.join().expect("joined")).collect()
    });
    assert!(wrong.is_empty(), "{} of {cases}:\n{}", wrong.len(), wrong.join("\n"));
}
