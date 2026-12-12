//! Disposable benchmark driver for CORFS. See `docs/benchmark.md` for the commands and results.
//!
//! Every number is printed as `key=value` lines so the shell transcript is the record.

use corfs::remote::{RangeSource, RemoteArchive, RemoteOptions};
use corfs::{Archive, ArchiveWriter, Dedup, Entry, Metadata, WriteOptions};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ---------- small helpers ----------

/// splitmix64: deterministic and dependency-free, which is all a synthetic dataset needs.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        let u1 = self.unit().max(1e-300);
        let u2 = self.unit();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for c in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i as u64 + 1) as usize);
        }
    }
}

fn hash(x: u64) -> u64 {
    Rng(x ^ 0x1234_5678_9abc_def0).next()
}

/// `struct rusage` as 18 words, declared by hand so the crate needs no `libc`.
/// On 64-bit macOS/Linux the two timevals take words 0..4, then `ru_maxrss` (4),
/// `ixrss`, `idrss`, `isrss`, `ru_minflt` (8), `ru_majflt` (9), ...
#[cfg(unix)]
fn rusage() -> [i64; 18] {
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
fn rusage() -> [i64; 18] {
    [0; 18]
}

/// Peak RSS in bytes (macOS reports bytes, Linux KiB).
fn maxrss() -> u64 {
    let v = rusage()[4] as u64;
    if cfg!(target_os = "macos") {
        v
    } else {
        v * 1024
    }
}

/// (minor, major) page faults so far; explains where scan time goes with mmap vs read().
fn faults() -> (i64, i64) {
    let r = rusage();
    (r[8], r[9])
}

/// Prints the fault delta since `f0` next to a timing line.
fn report_faults(label: &str, f0: (i64, i64)) {
    let f = faults();
    println!("  {label}: minflt={} majflt={}", f.0 - f0.0, f.1 - f0.1);
}

/// Bytes summed so the optimiser cannot skip the read.
fn checksum(b: &[u8]) -> u64 {
    b.iter().map(|&x| x as u64).sum()
}

fn secs(d: Duration) -> String {
    format!("{:.3}", d.as_secs_f64())
}

fn report_rate(label: &str, n: usize, bytes: u64, d: Duration) {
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
fn walk_sorted(root: &Path, prefix: &mut String, f: &mut dyn FnMut(&str, &Path)) {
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

// ---------- Part A: dataset ----------

/// Deepest zoom level. Default 8 (87,381 files, ~0.3 GB): this 8 GB Mac caches at most
/// `kern.maxvnodes` = 121,041 vnodes, so a larger plain tree can never be warm.
fn zmax() -> u32 {
    std::env::var("ZMAX").map_or(8, |v| v.parse().unwrap())
}

/// Sea/transparent tiles are decided per zoom-4 ancestor, so blanks come in spatial clusters.
fn blank_variant(z: u32, x: u64, y: u64) -> Option<usize> {
    if z < 4 {
        return None;
    }
    let (ax, ay) = (x >> (z - 4), y >> (z - 4));
    let h = hash((ax << 32) ^ ay);
    (h % 100 < 25).then_some(((h >> 32) % 3) as usize)
}

/// MIXED=1 spells every name with upper case (`Tiles/Z{z}/X{x}/{y}.PNG`, same contents):
/// the default tree is all lower case, so in a case-insensitive archive no spelling is
/// stored and its cost would stay invisible.
fn mixed() -> bool {
    std::env::var("MIXED").is_ok_and(|v| v == "1")
}

/// CI=1 builds case-insensitive archives (spec §6.4).
fn case_insensitive() -> bool {
    std::env::var("CI").is_ok_and(|v| v == "1")
}

fn generate(out: &Path) {
    let blanks: Vec<Vec<u8>> = [(1, 120usize), (2, 340), (3, 910)]
        .iter()
        .map(|&(seed, len)| {
            let mut b = vec![0; len];
            Rng(seed).fill(&mut b);
            b
        })
        .collect();
    let t = Instant::now();
    let mut gen_time = Duration::ZERO;
    let (mut files, mut bytes, mut nblank) = (0u64, 0u64, 0u64);
    let mut buf = Vec::new();
    for z in 0..=zmax() {
        let n = 1u64 << z;
        for x in 0..n {
            let dir = out.join(if mixed() {
                format!("Tiles/Z{z}/X{x}")
            } else {
                format!("tiles/{z}/{x}")
            });
            fs::create_dir_all(&dir).unwrap();
            for y in 0..n {
                let g = Instant::now();
                let data: &[u8] = match blank_variant(z, x, y) {
                    Some(v) => {
                        nblank += 1;
                        &blanks[v]
                    }
                    None => {
                        let mut r = Rng(hash((z as u64) << 56 ^ x << 28 ^ y));
                        // Log-normal, median 3 KB, sigma 0.8: mostly a few KB with a long tail.
                        let len = (3000.0 * (0.8 * r.normal()).exp()).clamp(100.0, 512e3) as usize;
                        buf.resize(len, 0);
                        r.fill(&mut buf);
                        &buf
                    }
                };
                gen_time += g.elapsed();
                let ext = if mixed() { "PNG" } else { "png" };
                fs::write(dir.join(format!("{y}.{ext}")), data).unwrap();
                files += 1;
                bytes += data.len() as u64;
            }
        }
    }
    let total = t.elapsed();
    println!(
        "gen: files={files} bytes={bytes} blank_files={nblank} total_s={} content_gen_s={} write_s={}",
        secs(total),
        secs(gen_time),
        secs(total - gen_time)
    );
}

fn pack(src: &Path, dst: &Path, dedup: &str) {
    let dedup = match dedup {
        "none" => Dedup::None,
        "directory" => Dedup::Directory,
        "archive" => Dedup::Archive,
        _ => panic!("dedup: none|directory|archive"),
    };
    let t = Instant::now();
    let s = corfs::pack_dir(
        src,
        dst,
        WriteOptions {
            dedup,
            case_insensitive: case_insensitive(),
            ..Default::default()
        },
    )
    .unwrap();
    let d = t.elapsed();
    println!(
        "pack {dedup:?} ci={}: time_s={} files={} dirs={} data_bytes={} deduped_files={} deduped_bytes={} index_bytes={} archive_bytes={} index_bytes_per_file={:.2} maxrss_MB={:.1}",
        case_insensitive(),
        secs(d),
        s.files,
        s.dirs,
        s.data_bytes,
        s.deduped_files,
        s.deduped_bytes,
        s.index_bytes,
        s.archive_bytes,
        s.index_bytes as f64 / s.files as f64,
        maxrss() as f64 / 1e6
    );
}

fn make_zip(src: &Path, dst: &Path) {
    use zip::write::SimpleFileOptions;
    let t = Instant::now();
    let f = fs::File::create_new(dst).unwrap();
    let mut w = zip::ZipWriter::new(std::io::BufWriter::with_capacity(256 << 10, f));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut n = 0u64;
    let mut buf = Vec::new();
    walk_sorted(src, &mut String::new(), &mut |name, p| {
        buf.clear();
        fs::File::open(p).unwrap().read_to_end(&mut buf).unwrap();
        w.start_file(name, opts).unwrap();
        w.write_all(&buf).unwrap();
        n += 1;
    });
    let out = w.finish().unwrap().into_inner().unwrap();
    out.sync_all().unwrap();
    let d = t.elapsed();
    println!(
        "zip: time_s={} files={n} bytes={} (includes fsync, like pack_dir)",
        secs(d),
        out.metadata().unwrap().len()
    );
}

trait ReadSeek: Read + std::io::Seek {}
impl<T: Read + std::io::Seek> ReadSeek for T {}

fn open_bench(kind: &str, path: &Path) {
    let before = maxrss();
    let t = Instant::now();
    match kind {
        "corfs" => {
            let a = Archive::open(path).unwrap();
            let d = t.elapsed();
            println!(
                "open corfs first: time_us={:.1} maxrss_delta_KB={} files={}",
                d.as_secs_f64() * 1e6,
                (maxrss() - before) / 1024,
                a.file_count()
            );
            let mut v: Vec<f64> = (0..50)
                .map(|_| {
                    let t = Instant::now();
                    std::hint::black_box(Archive::open(path).unwrap());
                    t.elapsed().as_secs_f64() * 1e6
                })
                .collect();
            v.sort_by(f64::total_cmp);
            println!(
                "open corfs repeat(50): min_us={:.1} median_us={:.1}",
                v[0], v[25]
            );
        }
        // `zip-buf` checks whether syscall count, not parsing, dominates the ZIP open.
        "zip" | "zip-buf" => {
            let open = || -> zip::ZipArchive<Box<dyn ReadSeek>> {
                let f = fs::File::open(path).unwrap();
                let r: Box<dyn ReadSeek> = if kind == "zip" {
                    Box::new(f)
                } else {
                    Box::new(std::io::BufReader::with_capacity(1 << 20, f))
                };
                zip::ZipArchive::new(r).unwrap()
            };
            let z = open();
            let d = t.elapsed();
            println!(
                "open {kind} first: time_ms={:.2} maxrss_delta_MB={:.1} files={}",
                d.as_secs_f64() * 1e3,
                (maxrss() - before) as f64 / 1e6,
                z.len()
            );
            drop(z);
            let mut v: Vec<f64> = (0..5)
                .map(|_| {
                    let t = Instant::now();
                    std::hint::black_box(open());
                    t.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            v.sort_by(f64::total_cmp);
            println!(
                "open {kind} repeat(5): min_ms={:.2} median_ms={:.2}",
                v[0], v[2]
            );
        }
        _ => panic!("kind: corfs|zip"),
    }
}

fn plain_scan(root: &Path) -> (usize, u64, u64) {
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

/// Runs the read benchmarks for one method only. The three copies of the dataset
/// (~3.2 GB) do not fit in this machine's free page cache together, so measuring them
/// in one process would mostly measure evictions; one method per process, each after
/// its own warm-up scan, keeps "warm" meaningful.
fn read_bench(tree: &Path, corfs_path: &Path, zip_path: &Path, reads: usize, only: &str) {
    // Paths come from the CORFS index only (no file data is touched), so every method
    // reads the same random sequence.
    let a = Archive::open(corfs_path).unwrap();
    let mut paths = Vec::new();
    let mut e = a.entries();
    while let Some(entry) = e.next().unwrap() {
        if let Entry::File { path, .. } = entry {
            paths.push(path.to_owned());
        }
    }
    let mut rng = Rng(42);
    // HOT=k draws the reads from k random files only: a working set small enough to stay
    // in this machine's page cache, so the numbers show per-operation cost, not disk I/O.
    let hot: Option<u64> = std::env::var("HOT").ok().map(|v| v.parse().unwrap());
    let pool: Vec<usize> = match hot {
        Some(k) => (0..k)
            .map(|_| rng.below(paths.len() as u64) as usize)
            .collect(),
        None => (0..paths.len()).collect(),
    };
    let seq: Vec<usize> = (0..reads)
        .map(|_| pool[rng.below(pool.len() as u64) as usize])
        .collect();
    if let Some(k) = hot {
        let bytes: u64 = pool
            .iter()
            .map(|&i| a.get(&paths[i]).unwrap().unwrap().len() as u64)
            .sum();
        println!("hot set: files={k} bytes={bytes} (scans skipped)");
    }
    let scan_rounds = if hot.is_some() { 0 } else { 3 };
    let full: Vec<PathBuf> = paths.iter().map(|p| tree.join(p)).collect();
    let missing: Vec<String> = seq.iter().map(|&i| missing_path(&paths[i])).collect();
    // Every ASCII letter's case flipped: a hit only in a case-insensitive archive.
    let swapped: Vec<String> = seq.iter().map(|&i| swap_case(&paths[i])).collect();
    let dirs: Vec<String> = seq
        .iter()
        .map(|&i| paths[i].rsplit_once('/').unwrap().0.to_owned())
        .collect();

    // Cost of the checksum alone on memory that is already resident, to separate it
    // from I/O and page-fault cost in the scans.
    {
        let v = vec![1u8; 256 << 20];
        let t = Instant::now();
        std::hint::black_box(checksum(&v));
        let d = t.elapsed();
        println!(
            "checksum only: MB_per_s={:.0}",
            v.len() as f64 / d.as_secs_f64() / 1e6
        );
    }
    if only == "corfs" && hot.is_none() {
        // Index walk alone: entries() without touching any file byte.
        let t = Instant::now();
        let mut it = a.entries();
        let mut n = 0usize;
        while let Some(entry) = it.next().unwrap() {
            if let Entry::File { data, .. } = entry {
                n += data.len();
            }
        }
        println!(
            "scan corfs entries index-only: time_s={} (len sum {n})",
            secs(t.elapsed())
        );
    }
    match only {
        "plain" => {
            // 6. Sequential scan; round 1 is the warm-up.
            for round in 1..=scan_rounds {
                let f0 = faults();
                let t = Instant::now();
                let (n, bytes, sum) = plain_scan(tree);
                report_rate(
                    &format!("scan plain walk+read round{round} sum={sum}"),
                    n,
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
            // 3. Random reads.
            for round in 1..=2 {
                let f0 = faults();
                let t = Instant::now();
                let (mut bytes, mut sum) = (0u64, 0u64);
                for &i in &seq {
                    let b = fs::read(&full[i]).unwrap();
                    bytes += b.len() as u64;
                    sum += checksum(&b);
                }
                report_rate(
                    &format!("random plain fs::read round{round} sum={sum}"),
                    reads,
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
            // 4. Thread scaling; every thread count does the same total number of reads.
            // MT=0 skips it when the plain tree is only a same-session reference.
            let mt: &[usize] = if std::env::var("MT").is_ok_and(|v| v == "0") {
                &[]
            } else {
                &[1, 2, 4, 6]
            };
            for &threads in mt {
                let t = Instant::now();
                let bytes: u64 = std::thread::scope(|s| {
                    let hs: Vec<_> = seq
                        .chunks(reads.div_ceil(threads))
                        .map(|c| {
                            let full = &full;
                            s.spawn(move || {
                                let mut bytes = 0u64;
                                for &i in c {
                                    let b = fs::read(&full[i]).unwrap();
                                    bytes += b.len() as u64;
                                    std::hint::black_box(checksum(&b));
                                }
                                bytes
                            })
                        })
                        .collect();
                    hs.into_iter().map(|h| h.join().unwrap()).sum()
                });
                report_rate(
                    &format!("mt plain threads={threads}"),
                    reads,
                    bytes,
                    t.elapsed(),
                );
            }
            // 5. Metadata-only counterparts of the CORFS lookups.
            let full_missing: Vec<PathBuf> = missing.iter().map(|p| tree.join(p)).collect();
            let full_dirs: Vec<PathBuf> = dirs.iter().map(|p| tree.join(p)).collect();
            for round in 1..=2 {
                let t = Instant::now();
                for &i in &seq {
                    std::hint::black_box(fs::metadata(&full[i]).unwrap().len());
                }
                report_rate(
                    &format!("lookup plain fs::metadata hit round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                for p in &full_missing {
                    assert!(fs::metadata(p).is_err());
                }
                report_rate(
                    &format!("lookup plain fs::metadata miss round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                for p in &full_dirs {
                    assert!(fs::metadata(p).unwrap().is_dir());
                }
                report_rate(
                    &format!("lookup plain fs::metadata dir round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
            }
        }
        "corfs" => {
            for round in 1..=scan_rounds {
                let f0 = faults();
                let t = Instant::now();
                let (mut n, mut bytes, mut sum) = (0, 0u64, 0u64);
                let mut it = a.entries();
                while let Some(entry) = it.next().unwrap() {
                    let Entry::File { data: d, .. } = entry else {
                        continue;
                    };
                    n += 1;
                    bytes += d.len() as u64;
                    sum += checksum(d);
                }
                report_rate(
                    &format!("scan corfs entries round{round} sum={sum}"),
                    n,
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
            for round in 1..=2 {
                let f0 = faults();
                let t = Instant::now();
                let (mut bytes, mut sum) = (0u64, 0u64);
                for &i in &seq {
                    let b = a.get(&paths[i]).unwrap().unwrap();
                    bytes += b.len() as u64;
                    sum += checksum(b);
                }
                report_rate(
                    &format!("random corfs get round{round} sum={sum}"),
                    reads,
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
            for threads in [1usize, 2, 4, 6] {
                let t = Instant::now();
                let bytes: u64 = std::thread::scope(|s| {
                    let hs: Vec<_> = seq
                        .chunks(reads.div_ceil(threads))
                        .map(|c| {
                            let a = a.clone();
                            let paths = &paths;
                            s.spawn(move || {
                                let mut bytes = 0u64;
                                for &i in c {
                                    let b = a.get(&paths[i]).unwrap().unwrap();
                                    bytes += b.len() as u64;
                                    std::hint::black_box(checksum(b));
                                }
                                bytes
                            })
                        })
                        .collect();
                    hs.into_iter().map(|h| h.join().unwrap()).sum()
                });
                report_rate(
                    &format!("mt corfs threads={threads}"),
                    reads,
                    bytes,
                    t.elapsed(),
                );
            }
            // 5. Lookup only: the slice is returned but its bytes are never touched.
            for round in 1..=2 {
                let t = Instant::now();
                let mut n = 0usize;
                for &i in &seq {
                    n += a.get(&paths[i]).unwrap().unwrap().len();
                }
                report_rate(
                    &format!("lookup corfs get hit (len={n}) round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                for p in &missing {
                    assert!(a.get(p).unwrap().is_none());
                }
                report_rate(
                    &format!("lookup corfs get miss round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                let mut hits = 0usize;
                for p in &swapped {
                    hits += a.get(p).unwrap().is_some() as usize;
                }
                report_rate(
                    &format!("lookup corfs get swapped-case (hits={hits}) round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                for &i in &seq {
                    assert!(matches!(
                        a.metadata(&paths[i]).unwrap(),
                        Some(Metadata::File { .. })
                    ));
                }
                report_rate(
                    &format!("lookup corfs metadata file round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
                let t = Instant::now();
                for p in &dirs {
                    assert_eq!(a.metadata(p).unwrap(), Some(Metadata::Dir));
                }
                report_rate(
                    &format!("lookup corfs metadata dir round{round}"),
                    reads,
                    0,
                    t.elapsed(),
                );
            }
        }
        "zip" => {
            let t = Instant::now();
            let mut z = zip::ZipArchive::new(fs::File::open(zip_path).unwrap()).unwrap();
            println!("zip open (in read run): time_s={}", secs(t.elapsed()));
            for round in 1..=scan_rounds {
                let f0 = faults();
                let t = Instant::now();
                let (mut bytes, mut sum, mut buf) = (0u64, 0u64, Vec::new());
                for i in 0..z.len() {
                    buf.clear();
                    z.by_index(i).unwrap().read_to_end(&mut buf).unwrap();
                    bytes += buf.len() as u64;
                    sum += checksum(&buf);
                }
                report_rate(
                    &format!("scan zip by_index round{round} sum={sum}"),
                    z.len(),
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
            // ZIP stays single-threaded: one `ZipArchive<File>` holds one file position,
            // so threads would each need their own handle and archive.
            for round in 1..=2 {
                let f0 = faults();
                let t = Instant::now();
                let (mut bytes, mut sum, mut buf) = (0u64, 0u64, Vec::new());
                for &i in &seq {
                    buf.clear();
                    z.by_name(&paths[i]).unwrap().read_to_end(&mut buf).unwrap();
                    bytes += buf.len() as u64;
                    sum += checksum(&buf);
                }
                report_rate(
                    &format!("random zip by_name round{round} sum={sum}"),
                    reads,
                    bytes,
                    t.elapsed(),
                );
                report_faults("faults", f0);
            }
        }
        "dirs" => {
            // 7. Listings touch only the CORFS index and the plain tree's directories.
            // Names come from the archive so the mixed-case tree works too.
            let zm = zmax();
            let top = a.read_dir("").unwrap()[0].name.clone();
            let pick = |dir: &str, want: u64| {
                let name = a
                    .read_dir(dir)
                    .unwrap()
                    .into_iter()
                    .map(|e| e.name)
                    .find(|n| {
                        n.trim_start_matches(|c: char| !c.is_ascii_digit()) == want.to_string()
                    })
                    .unwrap();
                format!("{dir}/{name}")
            };
            let zdir = pick(&top, zm as u64);
            let xdir = pick(&zdir, 1u64 << (zm - 1));
            for (dir, reps) in [(top.clone(), 20), (zdir, 200), (xdir, 200)] {
                let full = tree.join(&dir);
                for round in 1..=2 {
                    let t = Instant::now();
                    let mut n = 0;
                    for _ in 0..reps {
                        n = a.read_dir(&dir).unwrap().len();
                    }
                    let c = t.elapsed() / reps;
                    let t = Instant::now();
                    let mut m = 0;
                    for _ in 0..reps {
                        m = fs::read_dir(&full)
                            .unwrap()
                            .map(|e| {
                                let e = e.unwrap();
                                std::hint::black_box((e.file_name(), e.file_type().unwrap()));
                            })
                            .count();
                    }
                    let p = t.elapsed() / reps;
                    let t = Instant::now();
                    for _ in 0..reps {
                        for e in fs::read_dir(&full).unwrap() {
                            let e = e.unwrap();
                            std::hint::black_box((e.file_name(), e.metadata().unwrap().len()));
                        }
                    }
                    let pm = t.elapsed() / reps;
                    assert_eq!(n, m);
                    println!(
                        "read_dir {dir} round{round}: entries={n} corfs_us={:.1} std_name+type_us={:.1} std_name+metadata_us={:.1}",
                        c.as_secs_f64() * 1e6,
                        p.as_secs_f64() * 1e6,
                        pm.as_secs_f64() * 1e6
                    );
                }
            }
        }
        _ => panic!("only: plain|corfs|zip|dirs"),
    }
    println!("read_bench {only} maxrss_MB={:.1}", maxrss() as f64 / 1e6);
}

/// The path with its extension replaced by `.webp`: absent, and in the same directory.
fn missing_path(p: &str) -> String {
    let dot = p.rfind('.').unwrap();
    format!("{}.webp", &p[..dot])
}

fn swap_case(p: &str) -> String {
    p.chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

/// `verify` twice in one process: the first pass also pulls the archive into the page
/// cache, the second is the warm number.
fn verify_bench(path: &Path) {
    let a = Archive::open(path).unwrap();
    for round in 1..=2 {
        let f0 = faults();
        let t = Instant::now();
        a.verify().unwrap();
        println!("verify round{round}: time_s={}", secs(t.elapsed()));
        report_faults("faults", f0);
    }
    println!("verify maxrss_MB={:.1}", maxrss() as f64 / 1e6);
}

fn extract_bench(path: &Path, out: &Path) {
    let a = Archive::open(path).unwrap();
    let t = Instant::now();
    let n = corfs::extract(&a, out).unwrap();
    println!(
        "extract: files={n} time_s={} maxrss_MB={:.1}",
        secs(t.elapsed()),
        maxrss() as f64 / 1e6
    );
}

// ---------- Part B: index at scale ----------

fn lon2x(lon: f64, z: u32) -> i64 {
    (((lon + 180.0) / 360.0) * (1u64 << z) as f64).floor() as i64
}
fn lat2y(lat: f64, z: u32) -> i64 {
    let r = lat.to_radians();
    (((1.0 - (r.tan() + 1.0 / r.cos()).ln() / std::f64::consts::PI) / 2.0) * (1u64 << z) as f64)
        .floor() as i64
}

/// Coarse "land" mask (65% of zoom-8 cells, inherited) plus 5% per-tile dropout from z10,
/// so the key set is not a perfect rectangle. Same idea as `poc/index-bench`.
fn tile_present(z: u32, x: i64, y: i64) -> bool {
    if z < 6 {
        return true;
    }
    let zz = z.min(8);
    let (ax, ay) = (x >> (z - zz), y >> (z - zz));
    if hash(((zz as u64) << 56) ^ ((ax as u64) << 28) ^ ay as u64) % 100 >= 65 {
        return false;
    }
    z < 10 || hash(((z as u64) << 56) ^ ((x as u64) << 28) ^ y as u64 ^ 0x5555) % 100 >= 5
}

/// Emits exactly `n` paths `tiles/{z}/{x}/{y}.png` over a Japan-sized bbox in bytewise
/// order: all zooms up to the last, then a centred part of the last zoom.
fn gen_paths(n: u64, f: &mut dyn FnMut(&str)) {
    let (w, s, e, nn) = (122.9, 24.0, 146.0, 45.6);
    let rect = |z: u32| (lon2x(w, z), lon2x(e, z), lat2y(nn, z), lat2y(s, z));
    let count = |z, x0, x1, y0, y1| {
        let mut c = 0u64;
        for x in x0..=x1 {
            for y in y0..=y1 {
                c += tile_present(z, x, y) as u64;
            }
        }
        c
    };
    let mut total = 0u64;
    let mut rects = vec![];
    let mut z = 0;
    loop {
        let (x0, x1, y0, y1) = rect(z);
        let c = count(z, x0, x1, y0, y1);
        if total + c >= n {
            let need = n - total;
            let mut frac = (need as f64 / c as f64).sqrt();
            loop {
                let wx = (((x1 - x0 + 1) as f64 * frac).ceil() as i64).clamp(1, x1 - x0 + 1);
                let hy = (((y1 - y0 + 1) as f64 * frac).ceil() as i64).clamp(1, y1 - y0 + 1);
                let cx = (x0 + x1) / 2 - wx / 2;
                let cy = (y0 + y1) / 2 - hy / 2;
                if count(z, cx, cx + wx - 1, cy, cy + hy - 1) >= need || frac >= 1.0 {
                    rects.push((z, cx, cx + wx - 1, cy, cy + hy - 1, need));
                    break;
                }
                frac = (frac * 1.05).min(1.0);
            }
            break;
        }
        total += c;
        rects.push((z, x0, x1, y0, y1, u64::MAX));
        z += 1;
    }
    // A directory name sorts as `name/`, so order components by that.
    let key = |s: String| {
        let mut v = s.into_bytes();
        v.push(b'/');
        v
    };
    rects.sort_by_key(|r| key(r.0.to_string()));
    let mut emitted = 0u64;
    let mut buf = String::with_capacity(64);
    for &(z, x0, x1, y0, y1, limit) in &rects {
        let mut xs: Vec<i64> = (x0..=x1).collect();
        xs.sort_by_key(|x| key(x.to_string()));
        let mut ys: Vec<i64> = (y0..=y1).collect();
        ys.sort_by_key(|y| format!("{y}.png"));
        let mut c = 0u64;
        'x: for &x in &xs {
            for &y in &ys {
                if c >= limit {
                    break 'x;
                }
                if !tile_present(z, x, y) {
                    continue;
                }
                buf.clear();
                use std::fmt::Write;
                write!(buf, "tiles/{z}/{x}/{y}.png").unwrap();
                f(&buf);
                c += 1;
                emitted += 1;
            }
        }
    }
    assert_eq!(emitted, n);
}

fn b_gen(n: u64) {
    let t = Instant::now();
    let mut bytes = 0u64;
    gen_paths(n, &mut |p| bytes += p.len() as u64);
    println!(
        "b-gen: n={n} path_bytes={bytes} gen_only_s={}",
        secs(t.elapsed())
    );
}

fn b_build(n: u64, dst: &Path) {
    let t = Instant::now();
    let opts = WriteOptions {
        case_insensitive: case_insensitive(),
        ..Default::default()
    };
    let mut w = ArchiveWriter::create(dst, opts).unwrap();
    // FLAT=1 puts all n files in one directory: the writer keeps the names of the open
    // directories' files, so this isolates how builder memory grows with one listing.
    let flat = std::env::var("FLAT").is_ok_and(|v| v == "1");
    if flat {
        let mut buf = String::with_capacity(32);
        for i in 0..n {
            use std::fmt::Write;
            buf.clear();
            write!(buf, "flat/{i:010}.png").unwrap();
            w.add(&buf, &mut std::io::empty()).unwrap();
        }
    } else {
        gen_paths(n, &mut |p| w.add(p, &mut std::io::empty()).unwrap());
    }
    let s = w.finish().unwrap();
    let d = t.elapsed();
    println!(
        "b-build: n={n} flat={flat} ci={} time_s={} paths_per_s={:.0} archive_bytes={} index_bytes={} index_bytes_per_file={:.2} dirs={} maxrss_MB={:.1}",
        case_insensitive(),
        secs(d),
        n as f64 / d.as_secs_f64(),
        s.archive_bytes,
        s.index_bytes,
        s.index_bytes as f64 / n as f64,
        s.dirs,
        maxrss() as f64 / 1e6
    );
}

fn b_query(path: &Path, lookups: usize) {
    let before = maxrss();
    let t = Instant::now();
    let a = Archive::open(path).unwrap();
    println!(
        "b-open first: time_us={:.1} maxrss_delta_KB={}",
        t.elapsed().as_secs_f64() * 1e6,
        (maxrss() - before) / 1024
    );
    let mut v: Vec<f64> = (0..20)
        .map(|_| {
            let t = Instant::now();
            std::hint::black_box(Archive::open(path).unwrap());
            t.elapsed().as_secs_f64() * 1e6
        })
        .collect();
    v.sort_by(f64::total_cmp);
    let n = a.file_count();
    println!(
        "b-open repeat(20): min_us={:.1} median_us={:.1} files={n} blocks={} root_table_bytes={} archive_bytes={}",
        v[0],
        v[10],
        a.block_count(),
        a.header().root.length,
        a.header().archive_length
    );

    // Warm-up scan: the archive was usually just written, or evicted by another process,
    // so the timed scan below would otherwise mostly measure page faults.
    let mut it = a.entries();
    while it.next().unwrap().is_some() {}
    // Full scan; every stride-th path is kept as a lookup key (the branch is negligible).
    let stride = (n / lookups as u64).max(1);
    let mut keys = Vec::with_capacity(lookups + 1);
    let t = Instant::now();
    let (mut i, mut kb, mut ndirs) = (0u64, 0u64, 0u64);
    let mut it = a.entries();
    while let Some(entry) = it.next().unwrap() {
        let Entry::File { path, .. } = entry else {
            ndirs += 1;
            continue;
        };
        kb += path.len() as u64;
        if i % stride == 0 {
            keys.push(path.to_owned());
        }
        i += 1;
    }
    let d = t.elapsed();
    println!(
        "b-scan entries: files={i} dirs={ndirs} key_bytes={kb} time_s={} ns_per_entry={:.1}",
        secs(d),
        d.as_secs_f64() * 1e9 / (i + ndirs) as f64
    );
    let mut rng = Rng(7);
    rng.shuffle(&mut keys);
    keys.truncate(lookups);
    // HOTKEYS=k repeats k distinct keys: their index blocks stay cached even when the
    // whole index does not fit in the page cache, isolating the CPU cost of a lookup.
    if let Some(k) = std::env::var("HOTKEYS")
        .ok()
        .map(|v| v.parse::<usize>().unwrap())
    {
        let hot: Vec<String> = keys[..k].to_vec();
        keys = (0..lookups)
            .map(|_| hot[rng.below(k as u64) as usize].clone())
            .collect();
        println!("hot keys: distinct={k} (scan above already ran)");
    }
    let missing: Vec<String> = keys.iter().map(|k| missing_path(k)).collect();
    let upper: Vec<String> = keys.iter().map(|k| k.to_ascii_uppercase()).collect();
    let parents: Vec<&str> = keys.iter().map(|k| k.rsplit_once('/').unwrap().0).collect();
    let m = keys.len();

    for round in 1..=2 {
        let t = Instant::now();
        for k in &keys {
            assert_eq!(a.get(k).unwrap().map(<[u8]>::len), Some(0));
        }
        report_rate(
            &format!("b-get hit threads=1 round{round}"),
            m,
            0,
            t.elapsed(),
        );
        let t = Instant::now();
        for k in &missing {
            assert!(a.get(k).unwrap().is_none());
        }
        report_rate(
            &format!("b-get miss threads=1 round{round}"),
            m,
            0,
            t.elapsed(),
        );
        let t = Instant::now();
        let mut hits = 0usize;
        for k in &upper {
            hits += a.get(k).unwrap().is_some() as usize;
        }
        report_rate(
            &format!("b-get upper-case (hits={hits}) threads=1 round{round}"),
            m,
            0,
            t.elapsed(),
        );
        let t = Instant::now();
        for p in &parents {
            assert_eq!(a.metadata(p).unwrap(), Some(Metadata::Dir));
        }
        report_rate(
            &format!("b-metadata dir threads=1 round{round}"),
            m,
            0,
            t.elapsed(),
        );
    }
    for (label, set, hit) in [("hit", &keys, true), ("miss", &missing, false)] {
        let t = Instant::now();
        std::thread::scope(|s| {
            for c in set.chunks(m.div_ceil(6)) {
                let a = a.clone();
                s.spawn(move || {
                    for k in c {
                        assert_eq!(a.get(k).unwrap().is_some(), hit);
                    }
                });
            }
        });
        report_rate(&format!("b-get {label} threads=6"), m, 0, t.elapsed());
    }

    // Listings: root, the single top directory, the largest zoom and one of its columns.
    let deep = &keys[0];
    let mut parts = deep.split('/');
    let (_, z, x) = (parts.next(), parts.next().unwrap(), parts.next().unwrap());
    let zdir = a
        .read_dir("tiles")
        .unwrap()
        .into_iter()
        .map(|e| e.name.parse::<u32>().unwrap())
        .max()
        .unwrap();
    for dir in [
        String::new(),
        "tiles".into(),
        format!("tiles/{zdir}"),
        format!("tiles/{z}"),
        format!("tiles/{z}/{x}"),
    ] {
        let t = Instant::now();
        let e = a.read_dir(&dir).unwrap().len();
        let d1 = t.elapsed();
        let mut v: Vec<f64> = (0..5)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(a.read_dir(&dir).unwrap());
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        let second = v[0];
        v.sort_by(f64::total_cmp);
        println!(
            "b-read_dir {dir:?}: entries={e} first_ms={:.3} second_ms={second:.3} repeat5_min_ms={:.3} repeat5_median_ms={:.3}",
            d1.as_secs_f64() * 1e3,
            v[0],
            v[2]
        );
    }
    let t = Instant::now();
    a.verify().unwrap();
    println!("b-verify: time_s={}", secs(t.elapsed()));
    println!("b-query maxrss_MB={:.1}", maxrss() as f64 / 1e6);
}

/// A local file as a [`RangeSource`] that counts requests and bytes, so the requests a
/// remote reader would send are measured rather than estimated.
struct CountingFile {
    file: fs::File,
    len: u64,
    reqs: std::sync::Arc<std::sync::atomic::AtomicU64>,
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl RangeSource for CountingFile {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        use std::sync::atomic::Ordering::Relaxed;
        self.reqs.fetch_add(1, Relaxed);
        self.bytes.fetch_add(len, Relaxed);
        let mut buf = vec![0; len as usize];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(&mut buf, offset)?;
        }
        #[cfg(windows)]
        {
            // `seek_read` may return short; it has no `read_exact` counterpart.
            use std::os::windows::fs::FileExt;
            let mut done = 0;
            while done < buf.len() {
                let n = self
                    .file
                    .seek_read(&mut buf[done..], offset + done as u64)?;
                if n == 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                }
                done += n;
            }
        }
        Ok(buf)
    }

    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        self.read_range(0, max_len.min(self.len))
    }

    fn total_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// Requests and bytes for `open`, then for each operation on a freshly opened (cold
/// cache, default options) `RemoteArchive`. Ops: `get:<path>`, `read_dir:<dir>`,
/// `metadata:<path>`.
fn b_remote(path: &Path, ops: &[&str]) {
    use std::sync::atomic::Ordering::Relaxed;
    let reqs = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let open = || {
        let file = fs::File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        RemoteArchive::open(
            CountingFile {
                file,
                len,
                reqs: reqs.clone(),
                bytes: bytes.clone(),
            },
            RemoteOptions::default(),
        )
        .unwrap()
    };
    let take = || (reqs.swap(0, Relaxed), bytes.swap(0, Relaxed));
    let t = Instant::now();
    let r = open();
    let d = t.elapsed();
    let (n, b) = take();
    println!(
        "b-remote open: requests={n} bytes={b} time_ms={:.3} blocks={}",
        d.as_secs_f64() * 1e3,
        r.block_count()
    );
    for op in ops {
        let r = open();
        take();
        let (kind, arg) = op.split_once(':').unwrap();
        let t = Instant::now();
        let what = match kind {
            "get" => format!("len={:?}", r.get(arg).unwrap().map(|v| v.len())),
            "metadata" => format!("{:?}", r.metadata(arg).unwrap()),
            "read_dir" => {
                let v = r.read_dir(arg).unwrap();
                format!("entries={} first={:?}", v.len(), v.first().map(|e| &e.name))
            }
            _ => panic!("op: get|metadata|read_dir"),
        };
        let d = t.elapsed();
        let (n, b) = take();
        // The same call again on the now warm cache.
        let t = Instant::now();
        match kind {
            "get" => drop(r.get(arg).unwrap()),
            "metadata" => drop(r.metadata(arg).unwrap()),
            _ => drop(r.read_dir(arg).unwrap()),
        }
        let d2 = t.elapsed();
        let (n2, b2) = take();
        println!(
            "b-remote {kind} {arg:?}: {what} cold_requests={n} cold_bytes={b} cold_ms={:.3} warm_requests={n2} warm_bytes={b2} warm_ms={:.3}",
            d.as_secs_f64() * 1e3,
            d2.as_secs_f64() * 1e3
        );
    }
}

/// Splits one local file lookup into its pieces on the same random paths as `read`:
/// building the search key, the root search, and the block search done two ways
/// (`find_in_block`, as `Archive::get` does, and `floor` + `Table::get`, the steps
/// before the entry-key revision; both are now one `Table::seek` per table).
fn lookup_anatomy(path: &Path, reads: usize) {
    use corfs_core::{Kind, Table, find_block, find_in_block, query_key};
    let a = Archive::open(path).unwrap();
    let mut paths = Vec::new();
    let mut it = a.entries();
    while let Some(entry) = it.next().unwrap() {
        if let Entry::File { path, .. } = entry {
            paths.push(path.to_owned());
        }
    }
    let mut rng = Rng(42);
    let seq: Vec<&str> = (0..reads)
        .map(|_| paths[rng.below(paths.len() as u64) as usize].as_str())
        .collect();
    let ci = a.header().case_insensitive;
    // The index alone (blocks + root) read into memory: it is all a lookup touches.
    let bytes = fs::read(path).unwrap();
    let root = Table::parse(&bytes[a.header().root.offset as usize..]).unwrap();
    let block = |i: usize| {
        let e = root.extent(i).unwrap();
        Table::parse(&bytes[e.offset as usize..(e.offset + e.length) as usize]).unwrap()
    };
    let keys: Vec<Vec<u8>> = seq
        .iter()
        .map(|p| query_key(Kind::File, p.as_bytes(), ci))
        .collect();
    for round in 1..=2 {
        let t = Instant::now();
        for p in &seq {
            std::hint::black_box(query_key(Kind::File, p.as_bytes(), ci));
        }
        report_rate(
            &format!("anatomy query_key round{round}"),
            reads,
            0,
            t.elapsed(),
        );
        let t = Instant::now();
        for q in &keys {
            std::hint::black_box(find_block(&root, q, ci).unwrap());
        }
        report_rate(
            &format!("anatomy find_block round{round}"),
            reads,
            0,
            t.elapsed(),
        );
        let t = Instant::now();
        let mut hits = 0;
        for q in &keys {
            let b = find_block(&root, q, ci).unwrap().unwrap();
            hits += find_in_block(&block(b), q, ci).unwrap().is_some() as usize;
        }
        report_rate(
            &format!("anatomy find_block+find_in_block (hits={hits}) round{round}"),
            reads,
            0,
            t.elapsed(),
        );
        if !ci {
            let t = Instant::now();
            let mut hits = 0;
            for q in &keys {
                let b = root.floor(q).unwrap().unwrap();
                hits += block(b).get(q).unwrap().is_some() as usize;
            }
            report_rate(
                &format!("anatomy floor+Table::get (hits={hits}) round{round}"),
                reads,
                0,
                t.elapsed(),
            );
        }
        let t = Instant::now();
        for p in &seq {
            std::hint::black_box(a.get(p).unwrap().unwrap().len());
        }
        report_rate(
            &format!("anatomy Archive::get round{round}"),
            reads,
            0,
            t.elapsed(),
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let p = |i: usize| Path::new(a[i]);
    match a.get(1).copied() {
        Some("gen") => generate(p(2)),
        Some("pack") => pack(p(2), p(3), a[4]),
        Some("zip") => make_zip(p(2), p(3)),
        Some("open") => open_bench(a[2], p(3)),
        Some("read") => read_bench(p(2), p(3), p(4), a[5].parse().unwrap(), a[6]),
        Some("b-gen") => b_gen(a[2].parse().unwrap()),
        Some("b-build") => b_build(a[2].parse().unwrap(), p(3)),
        Some("b-query") => b_query(p(2), a[3].parse().unwrap()),
        Some("b-remote") => b_remote(p(2), &a[3..]),
        Some("verify") => verify_bench(p(2)),
        Some("lookup-anatomy") => lookup_anatomy(p(2), a[3].parse().unwrap()),
        Some("extract") => extract_bench(p(2), p(3)),
        _ => {
            eprintln!(
                "usage: corfs-benchmarks gen <dir> | pack <src> <dst> <none|directory|archive> | zip <src> <dst>\n\
                 | open <corfs|zip|zip-buf> <file> | read <tree> <corfs> <zip> <reads> <plain|corfs|zip|dirs>\n\
                 | verify <corfs> | extract <corfs> <out> | lookup-anatomy <corfs> <reads>\n\
                 | b-gen <n> | b-build <n> <dst> | b-query <file> <lookups> | b-remote <file> <op>...\n\
                 env: ZMAX MIXED=1 CI=1 HOT=k MT=0 HOTKEYS=k FLAT=1"
            );
            std::process::exit(2);
        }
    }
}
