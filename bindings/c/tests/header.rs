//! Compiles tests/c/smoke.c against include/corfs.h as C99 and as C++17 with the
//! system compiler, links it to the shared library cargo built for this run, and runs
//! it on a real archive. This is what catches a header that disagrees with the
//! library (a missing or misspelled function fails to link; a wrong type or constant
//! fails the program's checks), and a header that is not valid C or C++.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

const LIB: &str = "corfs_c";

#[test]
fn c99_program() {
    run_smoke(false);
}

#[test]
fn cpp17_program() {
    run_smoke(true);
}

fn run_smoke(cpp: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    common::build(dir, "test.corfs");
    let lib = copy_library(dir);
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("tests/c/smoke.c");
    let include = manifest.join("include");
    let exe = dir.join(if cfg!(windows) { "smoke.exe" } else { "smoke" });

    let target = env!("CORFS_C_TARGET");
    let tool = cc::Build::new()
        .target(target)
        .host(target)
        .opt_level(0)
        .debug(false)
        .cargo_metadata(false)
        .cpp(cpp)
        .try_get_compiler()
        .expect("no C/C++ compiler found");
    let mut cmd = tool.to_command();
    // MSVC writes its object file to the current directory.
    cmd.current_dir(dir);
    if tool.is_like_msvc() {
        cmd.args(["/nologo", "/W4"]);
        cmd.arg(format!("/I{}", include.display()));
        if cpp {
            cmd.args(["/TP", "/std:c++17", "/EHsc"]);
        } else {
            cmd.args(["/TC", "/std:c11"]);
        }
        cmd.arg(&src);
        cmd.arg(format!("/Fe{}", exe.display()));
        // The import library of corfs_c.dll; the DLL itself sits next to the program.
        cmd.arg("/link").arg(&lib.import);
    } else {
        cmd.args(["-Wall", "-Wextra", "-pedantic", "-Werror"]);
        cmd.arg(if cpp { "-std=c++17" } else { "-std=c99" });
        cmd.arg("-I").arg(&include);
        cmd.args(["-x", if cpp { "c++" } else { "c" }]).arg(&src);
        cmd.arg("-L").arg(dir).arg(format!("-l{LIB}"));
        cmd.arg(format!("-Wl,-rpath,{}", dir.display()));
        cmd.arg("-o").arg(&exe);
    }
    let out = cmd.output().expect("cannot run the compiler");
    assert!(
        out.status.success(),
        // Not `{cmd:?}`: that would print the whole environment `cc` passes on.
        "compiling {} failed: {:?} {:?}\n{}{}",
        if cpp { "C++" } else { "C" },
        cmd.get_program(),
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // A relative archive path: argv is not UTF-8 on Windows (the ANSI code page), and
    // the temporary directory's name could be anything.
    let out = Command::new(&exe)
        .arg("test.corfs")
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
         ok\n"
    );
    assert_eq!(stdout, expected);
}

struct Library {
    /// What `/link` takes on Windows (`corfs_c.dll.lib`); unused elsewhere.
    import: PathBuf,
}

/// Copies the shared library cargo built for this run (and on Windows its import
/// library) into `dir`, where the program is linked and run.
fn copy_library(dir: &Path) -> Library {
    let shared = format!(
        "{}{LIB}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    std::fs::copy(built(&shared), dir.join(&shared)).unwrap();
    let import = dir.join(format!("{LIB}.dll.lib"));
    if cfg!(windows) {
        std::fs::copy(built(&format!("{LIB}.dll.lib")), &import).unwrap();
    }
    Library { import }
}

/// The newest file `name` that cargo produced for this run. `cargo test` builds the
/// library as a dependency of the tests into its build directory (target/<profile>/deps,
/// or target/<profile>/build/corfs-c/<hash>/out with newer cargo) without copying it
/// up, so every candidate is looked at; one older than the sources is refused.
fn built(name: &str) -> PathBuf {
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let exe = std::env::current_exe().unwrap();
    let mut found = Vec::new();
    for d in exe.ancestors() {
        found.push(d.join(name));
        found.push(d.join("deps").join(name));
        if let Ok(rd) = std::fs::read_dir(d.join("build").join("corfs-c")) {
            found.extend(rd.flatten().map(|e| e.path().join("out").join(name)));
        }
    }
    let newest = found
        .into_iter()
        .filter_map(|p| Some((mtime(&p)?, p)))
        .max()
        .unwrap_or_else(|| panic!("{name} not found above {}", exe.display()));
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    assert!(
        mtime(&src).is_some_and(|t| t <= newest.0),
        "{} is older than {}",
        newest.1.display(),
        src.display()
    );
    newest.1
}
