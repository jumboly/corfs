//! Compiles tests/c/smoke.c against include/corfs.h as C99 and as C++17 with the
//! system compiler, links it to the shared library cargo built for this run, and runs
//! it on a real archive. This is what catches a header that disagrees with the
//! library (a missing or misspelled function fails to link; a wrong type or constant
//! fails the program's checks), and a header that is not valid C or C++.

mod common;

use common::Std;
use std::path::Path;
use std::process::Command;

#[test]
fn c99_program() {
    run_smoke(Std::C99);
}

#[test]
fn cpp17_program() {
    run_smoke(Std::Cpp17);
}

fn run_smoke(std: Std) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    common::build(dir, "test.corfs");
    common::build_collection(dir, "test.corfs");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/c/smoke.c");
    let exe = common::compile(dir, &src, std, &[]);

    // A relative archive path: argv is not UTF-8 on Windows (the ANSI code page), and
    // the temporary directory's name could be anything.
    let out = Command::new(&exe)
        .args(["test.corfs", "c.corfs.json"])
        .current_dir(dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(
        out.status.success(),
        "smoke failed:\n{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let files = common::BIG + 5;
    let expected = format!(
        "files {files} ci 0\n\
         F a.txt 5\n\
         F empty.bin 0\n\
         D big 0\n\
         D dir 0\n\
         D emptydir 0\n\
         D 日本語 0\n\
         F b.txt 3\n\
         D sub 0\n\
         after a.txt: empty.bin\n\
         D big 0\n\
         D dir 0\n\
         D emptydir 0\n\
         D extra 0\n\
         D 日本語 0\n\
         collection ok\n\
         ok\n"
    );
    assert_eq!(stdout, expected);
}
