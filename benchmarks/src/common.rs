//! Helpers shared by `corfs-benchmarks` and the comparison crate in `compare/`
//! (included there with `#[path]`), so both draw the same random sequences, sum bytes
//! the same way and print rates in the same format.

// Each binary uses only some of these.
#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::time::Duration;

/// splitmix64: deterministic and dependency-free, which is all a synthetic dataset needs.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn normal(&mut self) -> f64 {
        let u1 = self.unit().max(1e-300);
        let u2 = self.unit();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
    pub fn fill(&mut self, buf: &mut [u8]) {
        for c in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
    pub fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i as u64 + 1) as usize);
        }
    }
}

pub fn hash(x: u64) -> u64 {
    Rng(x ^ 0x1234_5678_9abc_def0).next()
}

/// `struct rusage` as 18 words, declared by hand so the crate needs no `libc`.
/// On 64-bit macOS/Linux the two timevals take words 0..4, then `ru_maxrss` (4),
/// `ixrss`, `idrss`, `isrss`, `ru_minflt` (8), `ru_majflt` (9), ...
#[cfg(unix)]
pub fn rusage() -> [i64; 18] {
    #[repr(C)]
    struct RUsage([i64; 18]);
    unsafe extern "C" {
        fn getrusage(who: i32, r: *mut RUsage) -> i32;
    }
    let mut r = RUsage([0; 18]);
    // SAFETY: `RUsage` is at least as large as `struct rusage` on 64-bit macOS/Linux.
    unsafe { getrusage(0, &mut r) };
    r.0
}

/// The benchmarks are run on macOS/Linux; elsewhere the tool only has to build,
/// so resource figures read as zero rather than pulling in a platform API.
#[cfg(not(unix))]
pub fn rusage() -> [i64; 18] {
    [0; 18]
}

/// Peak RSS in bytes (macOS reports bytes, Linux KiB).
pub fn maxrss() -> u64 {
    let v = rusage()[4] as u64;
    if cfg!(target_os = "macos") {
        v
    } else {
        v * 1024
    }
}

/// (minor, major) page faults so far; explains where scan time goes with mmap vs read().
pub fn faults() -> (i64, i64) {
    let r = rusage();
    (r[8], r[9])
}

/// Prints the fault delta since `f0` next to a timing line.
pub fn report_faults(label: &str, f0: (i64, i64)) {
    let f = faults();
    println!("  {label}: minflt={} majflt={}", f.0 - f0.0, f.1 - f0.1);
}

/// Bytes summed so the optimiser cannot skip the read.
pub fn checksum(b: &[u8]) -> u64 {
    b.iter().map(|&x| x as u64).sum()
}

pub fn secs(d: Duration) -> String {
    format!("{:.3}", d.as_secs_f64())
}

pub fn report_rate(label: &str, n: usize, bytes: u64, d: Duration) {
    let s = d.as_secs_f64();
    println!(
        "{label}: n={n} time_s={s:.3} ns_per_op={:.0} ops_per_s={:.0} MB_per_s={:.1}",
        s * 1e9 / n as f64,
        n as f64 / s,
        bytes as f64 / s / 1e6
    );
}

/// Visits regular files under `root` in the order `pack_dir` uses (a directory's files
/// by name, then its subdirectories by `name/`), so ZIP and CORFS hold entries in the
/// same order.
pub fn walk_sorted(root: &Path, prefix: &mut String, f: &mut dyn FnMut(&str, &Path)) {
    let mut v: Vec<(bool, String, String)> = fs::read_dir(root)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            let dir = e.file_type().unwrap().is_dir();
            let key = if dir {
                format!("{name}/")
            } else {
                name.clone()
            };
            (dir, key, name)
        })
        .collect();
    // Files (`false`) before directories.
    v.sort_unstable();
    for (dir, _, name) in v {
        let len = prefix.len();
        prefix.push_str(&name);
        let p = root.join(&name);
        if dir {
            prefix.push('/');
            walk_sorted(&p, prefix, f);
        } else {
            f(prefix, &p);
        }
        prefix.truncate(len);
    }
}

/// The path with its extension replaced by `.webp`: absent, and in the same directory.
pub fn missing_path(p: &str) -> String {
    let dot = p.rfind('.').unwrap();
    format!("{}.webp", &p[..dot])
}

pub fn plain_scan(root: &Path) -> (usize, u64, u64) {
    // Unsorted recursive walk: the cheapest honest way to visit a plain tree.
    let (mut n, mut bytes, mut sum) = (0, 0, 0);
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                let b = fs::read(e.path()).unwrap();
                n += 1;
                bytes += b.len() as u64;
                sum += checksum(&b);
            }
        }
    }
    (n, bytes, sum)
}
