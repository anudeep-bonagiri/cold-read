//! Reads small copies of two points (tests/shop.c, frozen on an arm64 worker and on an x86-64 one), on any computer: no
//! virtax, and no root.

use std::process::Command;

const BOTH: [&str; 2] = ["arm64", "x86-64"];

fn cold_read(of: &str, words: &[&str]) -> String {
    let copy = format!("{}/tests/shop-{of}.mem", env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_cold-read")).args(["--file", &copy]).args(words).output().expect("cold-read runs");
    assert!(out.status.success(), "{words:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("text")
}

fn pid(of: &str, name: &str) -> String {
    let all = cold_read(of, &["ps"]);
    let line = all.lines().find(|line| line.contains(name)).unwrap_or_else(|| panic!("no {name} in\n{all}"));
    line.split_whitespace().next().expect("a pid").to_owned()
}

#[test]
fn the_kernel_is_found_in_the_memory_alone() {
    for of in BOTH {
        let kernel = cold_read(of, &["kernel"]);
        let first = if of == "arm64" { "Linux 6.18.66 on Arm64, 99810 symbols" } else { "Linux 6.18.66 on X86_64, 213369 symbols" };
        assert!(kernel.starts_with(first) && kernel.contains("by the page tables its 2 processors were using"), "{kernel}");
    }
}

#[test]
fn a_deadlock_is_named_with_the_locks_and_who_holds_them() {
    for of in BOTH {
        let why = cold_read(of, &["why", &pid(of, "/tmp/shop"), "--stack"]);
        assert!(why.contains("stuck for good: pay (") && why.contains("held by audit (") && why.contains("and the last for the first"), "{why}");
        let main = why.lines().find(|line| line.contains(" shop ")).expect("the main thread");
        assert!(main.contains("waits in futex for pay (") && main.ends_with(" to end"), "{main}");
        assert_eq!(why.matches("stuck for good").count(), 1, "one ring is one piece of news, and who waits behind it is not of it");
        let whole = cold_read(of, &["why"]);
        assert!(why.contains(whole.trim_end()) && whole.lines().count() == 1, "without a process it is found in the whole machine: {whole}");
        assert!(why.contains("was running, on processor") && why.contains("futex_do_wait+"), "{why}");
    }
}

#[test]
fn a_process_that_calls_itself_a_thread_of_the_kernel_is_told_from_one() {
    for of in BOTH {
        let check = cold_read(of, &["check"]);
        assert!(check.contains("calls itself kworker/u9:3") && check.contains("/tmp/helper (deleted)") && check.ends_with("2 signs\n"), "{check}");
    }
}

#[test]
fn a_program_deleted_from_the_disk_comes_out_of_memory_whole() {
    for of in BOTH {
        let to = std::env::temp_dir().join(format!("cold-read-helper-{of}-{}", std::process::id()));
        let said = cold_read(of, &["recover", &pid(of, "/tmp/helper hide"), "-o", to.to_str().expect("a path")]);
        let program = std::fs::read(&to).expect("the program");
        std::fs::remove_file(&to).expect("removed");
        assert!(said.contains(" 0 of them not in memory") && program.starts_with(b"\x7fELF"), "{said}");
        assert!(program.windows(18).any(|w| w == b"/tmp/secret.txt\0th" || w.starts_with(b"/tmp/secret.txt\0")));
    }
}

#[test]
fn a_core_file_has_every_thread() {
    for of in BOTH {
        let to = std::env::temp_dir().join(format!("cold-read-core-{of}-{}", std::process::id()));
        let said = cold_read(of, &["core", &pid(of, "/tmp/shop"), "-o", to.to_str().expect("a path")]);
        let core = std::fs::read(&to).expect("the core file");
        std::fs::remove_file(&to).expect("removed");
        assert!(said.contains("4 threads"), "{said}");
        assert_eq!((&core[..4], core[16], core[18]), (&b"\x7fELF"[..], 4, if of == "arm64" { 183 } else { 62 }), "an ELF core file of {of}");
    }
}

#[test]
fn the_log_is_read_from_its_ring() {
    for of in BOTH {
        assert!(cold_read(of, &["dmesg"]).lines().any(|line| line.contains("virtax_guest: ready")));
    }
}
