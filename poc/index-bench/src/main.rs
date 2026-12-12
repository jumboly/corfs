// Disposable PoC: compare fst vs front-coding (restart points) for CORFS index blocks.
// Usage:
//   index-bench bench <tiles|shp|vt> <N>          materialized keys; sizes, build, lookups
//   index-bench stream <dataset> <N> <fc|fst|giant> <target>   streaming build only (for RSS / 100M)
//   index-bench fuzz <start_seed> <count>         fst corruption robustness
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

// ---------- counting allocator (used by fuzz watchdog to detect runaway allocation) ----------
struct CountingAlloc;
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static HUGE_REQ: AtomicUsize = AtomicUsize::new(0);
unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        // Why: a corrupt FST could request absurd buffers; record it instead of letting the OS thrash.
        if l.size() > (1usize << 31) {
            HUGE_REQ.fetch_add(1, Ordering::Relaxed);
        }
        ALLOCATED.fetch_add(l.size(), Ordering::Relaxed);
        unsafe { std::alloc::System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        ALLOCATED.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { std::alloc::System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
        if n > (1usize << 31) {
            HUGE_REQ.fetch_add(1, Ordering::Relaxed);
        }
        ALLOCATED.fetch_add(n, Ordering::Relaxed);
        ALLOCATED.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { std::alloc::System.realloc(p, l, n) }
    }
}
#[global_allocator]
static GA: CountingAlloc = CountingAlloc;

// ---------- RNG ----------
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64: deterministic, dependency-free
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
fn hash(mut x: u64) -> u64 {
    Rng(x ^ 0x1234_5678).next().wrapping_add({
        x = x.wrapping_mul(31);
        x
    })
}

// Sort components so that "comp + '/'" is bytewise ordered; this makes the concatenated paths sorted
// (plain string sort breaks when a name contains bytes < '/' such as '-' or '.').
fn sort_dir_components(v: &mut Vec<String>) {
    v.sort_by(|a, b| {
        let mut a2 = a.as_bytes().to_vec();
        a2.push(b'/');
        let mut b2 = b.as_bytes().to_vec();
        b2.push(b'/');
        a2.cmp(&b2)
    });
}

// ---------- generators ----------
fn lon2x(lon: f64, z: u32) -> i64 {
    (((lon + 180.0) / 360.0) * (1u64 << z) as f64).floor() as i64
}
fn lat2y(lat: f64, z: u32) -> i64 {
    let r = lat.to_radians();
    (((1.0 - (r.tan() + 1.0 / r.cos()).ln() / std::f64::consts::PI) / 2.0) * (1u64 << z) as f64).floor()
        as i64
}

// Japan-ish bbox; all zooms (masked) up to zmax-1, then a centered sub-rect at zmax, truncated so total == N.
// masked=true: coarse "land" mask (65% of z8 cells, inherited by descendants) + 5% per-tile dropout at z>=10
// (blank/ocean tiles omitted). masked=false: perfect rectangles (best case for FST suffix sharing).
fn tile_present(masked: bool, z: u32, x: i64, y: i64) -> bool {
    if !masked || z < 6 {
        return true;
    }
    let zz = z.min(8);
    let (ax, ay) = (x >> (z - zz), y >> (z - zz));
    if hash(((zz as u64) << 56) ^ ((ax as u64) << 28) ^ ay as u64) % 100 >= 65 {
        return false;
    }
    z < 10 || hash(((z as u64) << 56) ^ ((x as u64) << 28) ^ y as u64 ^ 0x5555) % 100 >= 5
}
fn gen_tiles(prefix: &str, ext: &str, masked: bool, n: u64, f: &mut dyn FnMut(&[u8])) {
    let (w, s, e, nn) = (122.9, 24.0, 146.0, 45.6);
    let rect = |z: u32| (lon2x(w, z), lon2x(e, z), lat2y(nn, z), lat2y(s, z));
    let count = |z: u32, x0: i64, x1: i64, y0: i64, y1: i64| {
        let mut c = 0u64;
        for x in x0..=x1 { for y in y0..=y1 { c += tile_present(masked, z, x, y) as u64; } }
        c
    };
    let mut total = 0u64;
    let mut zmax = 0;
    let mut rects = vec![];
    loop {
        let (x0, x1, y0, y1) = rect(zmax);
        let c = count(zmax, x0, x1, y0, y1);
        if total + c >= n {
            // partial last zoom: grow a centered sub-rect until it holds enough tiles; emission truncates at N
            let need = n - total;
            let mut frac = (need as f64 / c as f64).sqrt();
            loop {
                let wx = (((x1 - x0 + 1) as f64 * frac).ceil() as i64).clamp(1, x1 - x0 + 1);
                let hy = (((y1 - y0 + 1) as f64 * frac).ceil() as i64).clamp(1, y1 - y0 + 1);
                let cx = (x0 + x1) / 2 - wx / 2;
                let cy = (y0 + y1) / 2 - hy / 2;
                if count(zmax, cx, cx + wx - 1, cy, cy + hy - 1) >= need || frac >= 1.0 {
                    rects.push((zmax, cx, cx + wx - 1, cy, cy + hy - 1));
                    break;
                }
                frac = (frac * 1.05).min(1.0);
            }
            break;
        }
        total += c;
        rects.push((zmax, x0, x1, y0, y1));
        zmax += 1;
    }
    let mut zs: Vec<String> = rects.iter().map(|r| r.0.to_string()).collect();
    sort_dir_components(&mut zs);
    let mut emitted = 0u64;
    let mut buf = Vec::with_capacity(64);
    for zs_ in &zs {
        let z: u32 = zs_.parse().unwrap();
        let &(_, x0, x1, y0, y1) = rects.iter().find(|r| r.0 == z).unwrap();
        let mut xs: Vec<i64> = (x0..=x1).collect();
        xs.sort_by_key(|x| { let mut v = x.to_string().into_bytes(); v.push(b'/'); v });
        let mut ys: Vec<i64> = (y0..=y1).collect();
        ys.sort_by_key(|y| format!("{y}.{ext}"));
        let zcount = if z == zmax { n - total } else { u64::MAX };
        let mut zc = 0u64;
        'x: for &x in &xs {
            let xstr = x.to_string();
            for &y in &ys {
                if zc >= zcount { break 'x; }
                if !tile_present(masked, z, x, y) { continue; }
                buf.clear();
                buf.extend_from_slice(prefix.as_bytes());
                buf.push(b'/');
                buf.extend_from_slice(zs_.as_bytes());
                buf.push(b'/');
                buf.extend_from_slice(xstr.as_bytes());
                buf.push(b'/');
                buf.extend_from_slice(format!("{y}.{ext}").as_bytes());
                f(&buf);
                zc += 1;
                emitted += 1;
            }
        }
    }
    assert_eq!(emitted, n);
}

const PREFS: [&str; 47] = [
    "北海道", "青森県", "岩手県", "宮城県", "秋田県", "山形県", "福島県", "茨城県", "栃木県", "群馬県",
    "埼玉県", "千葉県", "東京都", "神奈川県", "新潟県", "富山県", "石川県", "福井県", "山梨県", "長野県",
    "岐阜県", "静岡県", "愛知県", "三重県", "滋賀県", "京都府", "大阪府", "兵庫県", "奈良県", "和歌山県",
    "鳥取県", "島根県", "岡山県", "広島県", "山口県", "徳島県", "香川県", "愛媛県", "高知県", "福岡県",
    "佐賀県", "長崎県", "熊本県", "大分県", "宮崎県", "鹿児島県", "沖縄県",
];
const KANJI: [&str; 24] = [
    "山", "川", "田", "中", "大", "小", "北", "南", "東", "西", "野", "原", "島", "本", "松", "井", "木",
    "村", "高", "沢", "宮", "浜", "岡", "津",
];
const SUFFIX: [&str; 4] = ["市", "町", "村", "区"];
const LAYERS: [&str; 48] = [
    "building", "building_footprint", "road", "road_centerline", "road_edge", "railway",
    "railway_station", "river", "water_area", "coastline", "contour_10m", "contour_5m",
    "admin_boundary", "admin_area", "landuse", "landuse_detail_2021", "park", "poi", "address_point",
    "elevation_point", "vegetation", "bridge", "tunnel", "school", "hospital", "zoning",
    "urban_planning_area", "flood_hazard_l2", "landslide_hazard", "tsunami_inundation", "建物",
    "道路中心線", "鉄道", "河川", "行政区域", "土地利用", "等高線", "公園", "避難所", "用途地域",
    "都市計画区域", "洪水浸水想定区域", "土砂災害警戒区域", "bldg_lod1", "tran_lod1", "luse", "urf",
    "fld_l1",
];
const EXTS: [&str; 5] = ["shp", "shx", "dbf", "prj", "cpg"];

// data/{year}/{NN_pref}/{city}/{layer}.{ext}; ~1741 municipalities, each with a hashed subset of layers.
// Years are added (from 2000 upward, then past 2099 if needed) until N is reached; last year truncated.
fn gen_shp(n: u64, f: &mut dyn FnMut(&[u8])) {
    // Precompute per-prefecture city dirs (deterministic).
    let mut pref_dirs: Vec<(String, Vec<(String, Vec<String>)>)> = vec![];
    let mut rng = Rng(42);
    for (i, p) in PREFS.iter().enumerate() {
        let pcode = i + 1;
        let ncity = 10 + rng.below(64) as usize; // ~1730 total
        let mut cities = vec![];
        for c in 0..ncity {
            let code = format!("{:02}{:03}", pcode, 100 + c * 3 + (rng.below(3) as usize));
            // mix: code-only dirs, and code_JapaneseName dirs
            let name = if pcode % 3 == 0 {
                code.clone()
            } else {
                let mut s = code.clone();
                s.push('_');
                for _ in 0..(1 + rng.below(3)) {
                    s.push_str(KANJI[rng.below(KANJI.len() as u64) as usize]);
                }
                s.push_str(SUFFIX[rng.below(4) as usize]);
                s
            };
            // per-city layer subset; some with version suffix
            let mut files = vec![];
            for (li, l) in LAYERS.iter().enumerate() {
                let h = hash((pcode * 1000 + c) as u64 * 131 + li as u64);
                if h % 100 < 55 {
                    let lname = if h % 7 == 0 { format!("{l}_v2") } else { l.to_string() };
                    for e in EXTS {
                        files.push(format!("{lname}.{e}"));
                    }
                }
            }
            files.sort();
            cities.push((name, files));
        }
        cities.sort_by(|a, b| {
            let mut a2 = a.0.as_bytes().to_vec();
            a2.push(b'/');
            let mut b2 = b.0.as_bytes().to_vec();
            b2.push(b'/');
            a2.cmp(&b2)
        });
        pref_dirs.push((format!("{:02}_{}", pcode, p), cities));
    }
    pref_dirs.sort_by(|a, b| a.0.cmp(&b.0)); // already sorted by NN_ prefix
    let mut emitted = 0u64;
    let mut buf = Vec::with_capacity(128);
    let mut year = 2000u32;
    while emitted < n {
        for (pd, cities) in &pref_dirs {
            for (cd, files) in cities {
                for fl in files {
                    if emitted >= n {
                        return;
                    }
                    // ~10% of layers missing per (year, city) so years are not identical copies
                    // (identical subtrees would flatter FST suffix sharing unrealistically).
                    let lname = &fl[..fl.rfind('.').unwrap()];
                    let mut h: u64 = 0xcbf29ce484222325 ^ year as u64;
                    for b in cd.bytes().chain(lname.bytes()) {
                        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
                    }
                    if hash(h) % 10 == 0 {
                        continue;
                    }
                    buf.clear();
                    buf.extend_from_slice(b"data/");
                    buf.extend_from_slice(year.to_string().as_bytes());
                    buf.push(b'/');
                    buf.extend_from_slice(pd.as_bytes());
                    buf.push(b'/');
                    buf.extend_from_slice(cd.as_bytes());
                    buf.push(b'/');
                    buf.extend_from_slice(fl.as_bytes());
                    f(&buf);
                    emitted += 1;
                }
            }
        }
        year += 1; // 4-digit years stay sorted bytewise up to 9999
    }
}

fn generate(ds: &str, n: u64, f: &mut dyn FnMut(&[u8])) {
    // also assert strict sortedness: cheap and catches generator bugs
    let mut prev: Vec<u8> = vec![];
    let mut first = true;
    let mut g = |k: &[u8]| {
        if !first {
            assert!(prev.as_slice() < k, "not sorted: {:?} >= {:?}", String::from_utf8_lossy(&prev), String::from_utf8_lossy(k));
        }
        first = false;
        prev.clear();
        prev.extend_from_slice(k);
        f(k)
    };
    match ds {
        "tiles" => gen_tiles("tiles", "png", true, n, &mut g),
        "rect" => gen_tiles("tiles", "png", false, n, &mut g),
        "vt" => gen_tiles("vt", "pbf", true, n, &mut g),
        "shp" => gen_shp(n, &mut g),
        _ => panic!("unknown dataset"),
    }
}

// ---------- B: front coding with restarts ----------
static RESTART_CELL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
#[allow(non_snake_case)]
fn RESTART() -> usize { *RESTART_CELL.get_or_init(|| std::env::var("RESTART").ok().map(|v| v.parse().unwrap()).unwrap_or(16)) }
fn put_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}
#[inline]
fn get_varint(b: &[u8], p: &mut usize) -> u32 {
    let mut r = 0u32;
    let mut s = 0;
    loop {
        let c = b[*p];
        *p += 1;
        r |= ((c & 0x7f) as u32) << s;
        if c < 0x80 {
            return r;
        }
        s += 7;
    }
}

struct FcBuilder {
    data: Vec<u8>,
    restarts: Vec<u32>,
    last: Vec<u8>,
    count: usize,
    hdr_varint_bytes: u64, // to compute fixed u16+u16 alternative
}
impl FcBuilder {
    fn new() -> Self {
        FcBuilder { data: vec![], restarts: vec![], last: vec![], count: 0, hdr_varint_bytes: 0 }
    }
    fn add(&mut self, k: &[u8]) {
        let shared = if self.count % RESTART() == 0 {
            self.restarts.push(self.data.len() as u32);
            0
        } else {
            self.last.iter().zip(k).take_while(|(a, b)| a == b).count()
        };
        let l0 = self.data.len();
        put_varint(&mut self.data, shared as u32);
        put_varint(&mut self.data, (k.len() - shared) as u32);
        self.hdr_varint_bytes += (self.data.len() - l0) as u64;
        self.data.extend_from_slice(&k[shared..]);
        self.last.clear();
        self.last.extend_from_slice(k);
        self.count += 1;
    }
    fn size(&self) -> usize {
        self.data.len() + 4 * self.restarts.len() + 4
    }
    // layout: entries | restart u32 LE * R | R u32 LE
    fn finish(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.data);
        for r in &self.restarts {
            out.extend_from_slice(&r.to_le_bytes());
        }
        out.extend_from_slice(&(self.restarts.len() as u32).to_le_bytes());
        self.data.clear();
        self.restarts.clear();
        self.last.clear();
        self.count = 0;
    }
}

// Returns ordinal within block.
fn fc_get(block: &[u8], key: &[u8], buf: &mut Vec<u8>) -> Option<u32> {
    let n = block.len();
    let nr = u32::from_le_bytes(block[n - 4..].try_into().unwrap()) as usize;
    let rbase = n - 4 - 4 * nr;
    let roff = |i: usize| u32::from_le_bytes(block[rbase + 4 * i..rbase + 4 * i + 4].try_into().unwrap()) as usize;
    let rkey = |i: usize| {
        let mut p = roff(i);
        let _s = get_varint(block, &mut p);
        let u = get_varint(block, &mut p) as usize;
        &block[p..p + u]
    };
    // last restart with key <= target
    let (mut lo, mut hi) = (0usize, nr);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if rkey(mid) <= key { lo = mid + 1 } else { hi = mid }
    }
    if lo == 0 {
        return None;
    }
    let r = lo - 1;
    let mut p = roff(r);
    let end = if r + 1 < nr { roff(r + 1) } else { rbase };
    buf.clear();
    let mut i = 0;
    while p < end {
        let s = get_varint(block, &mut p) as usize;
        let u = get_varint(block, &mut p) as usize;
        buf.truncate(s);
        buf.extend_from_slice(&block[p..p + u]);
        p += u;
        match buf.as_slice().cmp(key) {
            std::cmp::Ordering::Equal => return Some((r * RESTART() + i) as u32),
            std::cmp::Ordering::Greater => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

// ---------- index container ----------
struct Index {
    bytes: Vec<u8>,
    offs: Vec<usize>, // block i = bytes[offs[i]..offs[i+1]]
    first_keys: Vec<Vec<u8>>,
    base_ord: Vec<u64>,
    extra_fixed: u64, // B: size delta if u16+u16 headers
}
impl Index {
    fn block(&self, i: usize) -> &[u8] {
        &self.bytes[self.offs[i]..self.offs[i + 1]]
    }
    fn nblocks(&self) -> usize {
        self.first_keys.len()
    }
    fn locate(&self, key: &[u8]) -> Option<usize> {
        let i = self.first_keys.partition_point(|fk| fk.as_slice() <= key);
        if i == 0 { None } else { Some(i - 1) }
    }
}

fn build_fc(keys: &mut dyn FnMut(&mut dyn FnMut(&[u8])), target: usize) -> Index {
    let mut idx = Index { bytes: vec![], offs: vec![0], first_keys: vec![], base_ord: vec![], extra_fixed: 0 };
    let mut b = FcBuilder::new();
    let mut ord = 0u64;
    let mut fixed_delta: i64 = 0;
    keys(&mut |k: &[u8]| {
        if b.count == 0 {
            idx.first_keys.push(k.to_vec());
            idx.base_ord.push(ord);
        }
        b.add(k);
        ord += 1;
        if b.size() >= target {
            fixed_delta += 4 * b.count as i64 - b.hdr_varint_bytes as i64;
            b.hdr_varint_bytes = 0;
            b.finish(&mut idx.bytes);
            idx.offs.push(idx.bytes.len());
        }
    });
    if b.count > 0 {
        fixed_delta += 4 * b.count as i64 - b.hdr_varint_bytes as i64;
        b.finish(&mut idx.bytes);
        idx.offs.push(idx.bytes.len());
    }
    idx.extra_fixed = fixed_delta as u64;
    idx
}

fn build_fst(keys: &mut dyn FnMut(&mut dyn FnMut(&[u8])), target: usize) -> Index {
    let mut idx = Index { bytes: vec![], offs: vec![0], first_keys: vec![], base_ord: vec![], extra_fixed: 0 };
    let mut mb: Option<fst::MapBuilder<Vec<u8>>> = None;
    let mut ord = 0u64;
    let mut inblock = 0u64;
    keys(&mut |k: &[u8]| {
        if mb.is_none() {
            mb = Some(fst::MapBuilder::memory());
            idx.first_keys.push(k.to_vec());
            idx.base_ord.push(ord);
            inblock = 0;
        }
        let m = mb.as_mut().unwrap();
        m.insert(k, inblock).unwrap();
        inblock += 1;
        ord += 1;
        // bytes_written lags by the not-yet-frozen suffix nodes (bounded by one key path)
        if m.bytes_written() as usize + 36 >= target {
            let v = mb.take().unwrap().into_inner().unwrap();
            idx.bytes.extend_from_slice(&v);
            idx.offs.push(idx.bytes.len());
        }
    });
    if let Some(m) = mb.take() {
        let v = m.into_inner().unwrap();
        idx.bytes.extend_from_slice(&v);
        idx.offs.push(idx.bytes.len());
    }
    idx
}

// ---------- key storage for bench ----------
struct Keys {
    buf: Vec<u8>,
    offs: Vec<u64>,
}
impl Keys {
    fn get(&self, i: usize) -> &[u8] {
        &self.buf[self.offs[i] as usize..self.offs[i + 1] as usize]
    }
    fn len(&self) -> usize {
        self.offs.len() - 1
    }
    fn each(&self, f: &mut dyn FnMut(&[u8])) {
        for i in 0..self.len() {
            f(self.get(i));
        }
    }
}

fn ns_per(t: Instant, n: usize) -> f64 {
    t.elapsed().as_nanos() as f64 / n as f64
}
fn timeit(n: usize, mut f: impl FnMut()) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..2 {
        let t = Instant::now();
        f();
        best = best.min(ns_per(t, n));
    }
    best
}

static SINK: AtomicU64 = AtomicU64::new(0);

fn bench(ds: &str, n: u64) {
    let t = Instant::now();
    let mut keys = Keys { buf: vec![], offs: vec![0] };
    generate(ds, n, &mut |k| {
        keys.buf.extend_from_slice(k);
        keys.offs.push(keys.buf.len() as u64);
    });
    let gen_s = t.elapsed().as_secs_f64();
    let raw_bytes = keys.buf.len();
    eprintln!("# {ds} N={n} generated in {gen_s:.2}s, raw key bytes {raw_bytes} ({:.2} B/path avg len)", raw_bytes as f64 / n as f64);
    eprintln!("# samples: {:?} | {:?} | {:?}", String::from_utf8_lossy(keys.get(0)), String::from_utf8_lossy(keys.get(keys.len() / 2)), String::from_utf8_lossy(keys.get(keys.len() - 1)));

    // lookup samples: Q random existing (with expected global ordinal), Q missing (last byte +1)
    const Q: usize = 1_000_000;
    let mut rng = Rng(7);
    let hits: Vec<(Vec<u8>, u64)> = (0..Q)
        .map(|_| {
            let i = rng.below(n) as usize;
            (keys.get(i).to_vec(), i as u64)
        })
        .collect();
    let misses: Vec<Vec<u8>> = (0..Q)
        .map(|_| {
            let mut k = keys.get(rng.below(n) as usize).to_vec();
            *k.last_mut().unwrap() += 1; // e.g. ".png" -> ".pnh": shares a long prefix with real keys
            k
        })
        .collect();

    let out = std::io::stdout();
    let mut out = out.lock();
    let mut buf = Vec::new();
    writeln!(out, "dataset\tN\tenc\ttarget_KiB\tkey_bytes\tB/path\tblocks\tpaths/block\tbuild_paths/s\thit_ns(new)\thit_ns(pre)\tmiss_ns(new)\tmiss_ns(pre)\textra").unwrap();
    for &target in &[16usize << 10, 64 << 10, 256 << 10, 1 << 20] {
        // --- B ---
        let t = Instant::now();
        let fc = build_fc(&mut |f| keys.each(f), target);
        let bsec = t.elapsed().as_secs_f64();
        // root-only cost, to separate block-search cost from root binary search
        let root_ns = timeit(Q, || {
            let mut s = 0;
            for (k, _) in &hits { s += fc.locate(k).unwrap(); }
            SINK.fetch_add(s as u64, Ordering::Relaxed);
        });
        let fc_hit = timeit(Q, || {
            for (k, want) in &hits {
                let bi = fc.locate(k).unwrap();
                let o = fc_get(fc.block(bi), k, &mut buf).unwrap();
                if fc.base_ord[bi] + o as u64 != *want { panic!("fc wrong") }
            }
        });
        let fc_miss = timeit(Q, || {
            for k in &misses {
                if let Some(bi) = fc.locate(k) {
                    if fc_get(fc.block(bi), k, &mut buf).is_some() { panic!("fc false hit") }
                }
            }
        });
        let hot_fc = {
            let bi = fc.nblocks() / 2;
            let (lo, hi) = (fc.base_ord[bi] as usize, fc.base_ord[bi + 1] as usize);
            let mut r = Rng(99);
            let hk: Vec<(Vec<u8>, u32)> = (0..100_000).map(|_| { let i = lo + r.below((hi - lo) as u64) as usize; (keys.get(i).to_vec(), (i - lo) as u32) }).collect();
            let blk = fc.block(bi);
            timeit(hk.len(), || for (k, w) in &hk { if fc_get(blk, k, &mut buf) != Some(*w) { panic!() } })
        };
        let root_bytes: usize = fc.first_keys.iter().map(|k| k.len()).sum();
        writeln!(out, "{ds}\t{n}\tB-fc{}\t{}\t{}\t{:.3}\t{}\t{:.0}\t{:.0}\t{:.0}\t-\t{:.0}\t-\tu16u16_B/path={:.3} root_only_ns={:.0} root_firstkey_bytes={} hotblock_hit_ns={:.0}",
            RESTART(), target >> 10, fc.bytes.len(), fc.bytes.len() as f64 / n as f64, fc.nblocks(), n as f64 / fc.nblocks() as f64,
            n as f64 / bsec, fc_hit, fc_miss,
            (fc.bytes.len() as u64 + fc.extra_fixed) as f64 / n as f64, root_ns, root_bytes, hot_fc).unwrap();
        out.flush().unwrap();
        drop(fc);
        if std::env::var("SKIP_FST").is_ok() { continue; }

        // --- A ---
        let t = Instant::now();
        let fx = build_fst(&mut |f| keys.each(f), target);
        let bsec = t.elapsed().as_secs_f64();
        // Map::new per lookup (reader cannot keep millions of Map objects alive)
        let fx_hit_new = timeit(Q, || {
            for (k, want) in &hits {
                let bi = fx.locate(k).unwrap();
                let m = fst::Map::new(fx.block(bi)).unwrap();
                let o = m.get(k).unwrap();
                if fx.base_ord[bi] + o != *want { panic!("fst wrong") }
            }
        });
        let fx_miss_new = timeit(Q, || {
            for k in &misses {
                if let Some(bi) = fx.locate(k) {
                    let m = fst::Map::new(fx.block(bi)).unwrap();
                    if m.get(k).is_some() { panic!("fst false hit") }
                }
            }
        });
        let (hot_new, hot_pre) = {
            let bi = fx.nblocks() / 2;
            let lo = fx.base_ord[bi] as usize;
            let hi = if bi + 1 < fx.nblocks() { fx.base_ord[bi + 1] as usize } else { keys.len() };
            let mut r = Rng(99);
            let hk: Vec<(Vec<u8>, u64)> = (0..100_000).map(|_| { let i = lo + r.below((hi - lo) as u64) as usize; (keys.get(i).to_vec(), (i - lo) as u64) }).collect();
            let blk = fx.block(bi);
            let a = timeit(hk.len(), || for (k, w) in &hk { if fst::Map::new(blk).unwrap().get(k) != Some(*w) { panic!() } });
            let m = fst::Map::new(blk).unwrap();
            let b = timeit(hk.len(), || for (k, w) in &hk { if m.get(k) != Some(*w) { panic!() } });
            (a, b)
        };
        let maps: Vec<fst::Map<&[u8]>> = (0..fx.nblocks()).map(|i| fst::Map::new(fx.block(i)).unwrap()).collect();
        let fx_hit_pre = timeit(Q, || {
            for (k, want) in &hits {
                let bi = fx.locate(k).unwrap();
                if fx.base_ord[bi] + maps[bi].get(k).unwrap() != *want { panic!("fst wrong") }
            }
        });
        let fx_miss_pre = timeit(Q, || {
            for k in &misses {
                if let Some(bi) = fx.locate(k) {
                    if maps[bi].get(k).is_some() { panic!("fst false hit") }
                }
            }
        });
        writeln!(out, "{ds}\t{n}\tA-fst\t{}\t{}\t{:.3}\t{}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\tavg_block_bytes={:.0} hotblock_hit_ns(new)={:.0} hotblock_hit_ns(pre)={:.0}",
            target >> 10, fx.bytes.len(), fx.bytes.len() as f64 / n as f64, fx.nblocks(), n as f64 / fx.nblocks() as f64,
            n as f64 / bsec, fx_hit_new, fx_hit_pre, fx_miss_new, fx_miss_pre, fx.bytes.len() as f64 / fx.nblocks() as f64, hot_new, hot_pre).unwrap();
        out.flush().unwrap();
    }
    if std::env::var("SKIP_FST").is_ok() { return; }
    // --- giant FST reference ---
    let t = Instant::now();
    let mut mb = fst::MapBuilder::memory();
    for i in 0..keys.len() {
        mb.insert(keys.get(i), i as u64).unwrap();
    }
    let g = mb.into_inner().unwrap();
    let bsec = t.elapsed().as_secs_f64();
    let m = fst::Map::new(&g[..]).unwrap();
    let gh = timeit(Q, || {
        for (k, want) in &hits { if m.get(k) != Some(*want) { panic!("giant wrong") } }
    });
    let gm = timeit(Q, || {
        for k in &misses { if m.get(k).is_some() { panic!("giant false hit") } }
    });
    writeln!(out, "{ds}\t{n}\tgiant-fst\t-\t{}\t{:.3}\t1\t{n}\t{:.0}\t-\t{:.0}\t-\t{:.0}\t", g.len(), g.len() as f64 / n as f64, n as f64 / bsec, gh, gm).unwrap();
}


fn stream(ds: &str, n: u64, enc: &str, target: usize) {
    let t = Instant::now();
    let (bytes, nb) = match enc {
        "gen" => {
            let mut c = 0u64;
            generate(ds, n, &mut |k| c += k.len() as u64);
            (c as usize, 0)
        }
        "fc" => {
            let i = build_fc(&mut |f| generate(ds, n, f), target);
            (i.bytes.len(), i.nblocks())
        }
        "fst" => {
            let i = build_fst(&mut |f| generate(ds, n, f), target);
            (i.bytes.len(), i.nblocks())
        }
        "giant" => {
            let mut mb = fst::MapBuilder::memory();
            let mut o = 0u64;
            generate(ds, n, &mut |k| {
                mb.insert(k, o).unwrap();
                o += 1;
            });
            (mb.into_inner().unwrap().len(), 1)
        }
        _ => panic!(),
    };
    let s = t.elapsed().as_secs_f64();
    println!("{ds}\t{n}\t{enc}\t{}\tbytes={bytes}\tB/path={:.3}\tblocks={nb}\tsecs={s:.2}\tpaths/s={:.0}", target >> 10, bytes as f64 / n as f64, n as f64 / s);
}

// ---------- fuzz ----------
fn fuzz(start: u64, count: u64) {
    // valid per-block FSTs (64KiB target) from both datasets: one mid-dataset block each
    let mut srcs = vec![];
    for ds in ["tiles", "shp"] {
        let mut ks: Vec<Vec<u8>> = vec![];
        generate(ds, 200_000, &mut |k| ks.push(k.to_vec()));
        let idx = build_fst(&mut |f| ks.iter().for_each(|k| f(k)), 64 << 10);
        let bi = idx.nblocks() / 2;
        let blk = idx.block(bi).to_vec();
        let lo = idx.base_ord[bi] as usize;
        let hi = if bi + 1 < idx.nblocks() { idx.base_ord[bi + 1] as usize } else { ks.len() };
        let bkeys: Vec<Vec<u8>> = ks[lo..hi].to_vec();
        eprintln!("# fuzz source {ds}: block {} bytes, {} keys", blk.len(), bkeys.len());
        srcs.push((blk, bkeys));
    }
    std::panic::set_hook(Box::new(|_| {})); // silence; messages captured via catch_unwind payload

    // watchdog: if one instance runs > 5s or live heap > 1.5GB, report seed and exit
    static CUR: AtomicU64 = AtomicU64::new(u64::MAX);
    static STARTED: AtomicU64 = AtomicU64::new(0);
    let t0 = Instant::now();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let st = STARTED.load(Ordering::Relaxed);
        let now = t0.elapsed().as_millis() as u64;
        if CUR.load(Ordering::Relaxed) != u64::MAX && now.saturating_sub(st) > 5000 {
            println!("HANG seed={}", CUR.load(Ordering::Relaxed));
            std::process::exit(3);
        }
        if ALLOCATED.load(Ordering::Relaxed) > 1_500_000_000 {
            println!("HUGEMEM seed={}", CUR.load(Ordering::Relaxed));
            std::process::exit(4);
        }
    });

    let (mut err_new, mut ok_correct, mut ok_wrong, mut panics, mut verify_rejects_of_accepted) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut ok_wrong_verify_pass = 0u64;
    let mut capped = 0u64;
    let mut panic_verify_pass = 0u64;
    static STAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    static VERIFY_OK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
    let mut kinds = [[0u64; 4]; 5]; // per mutation kind: err, correct, wrong, panic
    let mut panic_msgs: std::collections::BTreeMap<String, u64> = Default::default();
    for seed in start..start + count {
        let mut rng = Rng(seed.wrapping_mul(0x9E37) ^ 0xABCDEF);
        let (blk, bkeys) = &srcs[(seed % 2) as usize];
        let mut d = blk.clone();
        let kind = rng.below(5) as usize;
        match kind {
            0 => {
                // 1..8 bit flips anywhere
                for _ in 0..1 + rng.below(8) {
                    let p = rng.below(d.len() as u64) as usize;
                    d[p] ^= 1 << rng.below(8);
                }
            }
            1 => {
                // truncation (keep prefix)
                let l = rng.below(d.len() as u64) as usize;
                d.truncate(l);
            }
            2 => {
                // overwrite a random run with random bytes
                let p = rng.below(d.len() as u64) as usize;
                let l = (1 + rng.below(64) as usize).min(d.len() - p);
                for b in &mut d[p..p + l] { *b = rng.next() as u8; }
            }
            3 => {
                // bit flips in body only, keep header/footer intact (passes Map::new length check)
                for _ in 0..1 + rng.below(4) {
                    let p = 24 + rng.below((d.len() - 24 - 20) as u64) as usize;
                    d[p] ^= 1 << rng.below(8);
                }
            }
            _ => {
                // fully random body with valid header+footer copied from original
                let n = d.len();
                for b in &mut d[24..n - 20] { *b = rng.next() as u8; }
            }
        }
        let probes: Vec<usize> = (0..8).map(|_| rng.below(bkeys.len() as u64) as usize).collect();
        STARTED.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        CUR.store(seed, Ordering::Relaxed);
        STAGE.store(0, Ordering::Relaxed);
        VERIFY_OK.store(2, Ordering::Relaxed);
        let r = std::panic::catch_unwind(|| -> (u8, bool, bool) {
            use fst::{IntoStreamer, Streamer};
            let m = match fst::Map::new(&d[..]) {
                Err(_) => return (0, false, false),
                Ok(m) => m,
            };
            let verify_ok = m.as_fst().verify().is_ok();
            VERIFY_OK.store(verify_ok as u8, Ordering::Relaxed);
            STAGE.store(1, Ordering::Relaxed);
            let mut wrong = false;
            for &i in &probes {
                if m.get(&bkeys[i]) != Some(i as u64) { wrong = true; }
                let mut miss = bkeys[i].clone();
                *miss.last_mut().unwrap() += 1;
                if m.get(&miss).is_some() { wrong = true; }
            }
            STAGE.store(2, Ordering::Relaxed);
            // short range iteration from a probe key, capped at 50 items
            let i = probes[0];
            let mut st = m.range().ge(&bkeys[i]).into_stream();
            let mut j = i;
            let mut c = 0;
            let mut cap = false;
            while let Some((k, v)) = st.next() {
                if j >= bkeys.len() || k != bkeys[j].as_slice() || v != j as u64 { wrong = true; }
                j += 1;
                c += 1;
                if c >= 50 { cap = true; break; }
            }
            if !cap && j != bkeys.len() && j - i < 50 { wrong = true; }
            STAGE.store(3, Ordering::Relaxed);
            // full stream with cap (len()*2) to detect cycles
            let mut st = m.stream();
            let mut c = 0usize;
            let mut capped = false;
            while let Some(_) = st.next() {
                c += 1;
                if c > bkeys.len() * 2 { capped = true; break; }
            }
            if c != bkeys.len() { wrong = true; }
            (if wrong { 2 } else { 1 }, verify_ok, capped)
        });
        CUR.store(u64::MAX, Ordering::Relaxed);
        match r {
            Ok((0, _, _)) => { err_new += 1; kinds[kind][0] += 1 }
            Ok((1, v, _)) => { ok_correct += 1; kinds[kind][1] += 1; if !v { verify_rejects_of_accepted += 1 } }
            Ok((_, v, c)) => {
                ok_wrong += 1; kinds[kind][2] += 1;
                if !v { verify_rejects_of_accepted += 1 } else { ok_wrong_verify_pass += 1 }
                if c { capped += 1 }
            }
            Err(e) => {
                panics += 1; kinds[kind][3] += 1;
                let msg = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                // normalize numbers so messages group
                let mut norm = String::new();
                for c in msg.chars() {
                    if c.is_ascii_digit() { if !norm.ends_with('#') { norm.push('#') } } else { norm.push(c) }
                }
                let st = ["Map::new", "get", "range", "stream"][STAGE.load(Ordering::Relaxed) as usize];
                let norm = format!("[{st}] {norm}");
                if VERIFY_OK.load(Ordering::Relaxed) == 1 { panic_verify_pass += 1 }
                *panic_msgs.entry(norm).or_default() += 1;
            }
        }
    }
    println!("seeds {start}..{} total={count}", start + count);
    println!("Map::new Err (rejected) = {err_new}");
    println!("accepted & all results correct = {ok_correct}");
    println!("accepted & silently wrong (no panic) = {ok_wrong}  (of which stream hit 2x cap = {capped}; of which crc verify() would PASS = {ok_wrong_verify_pass})");
    println!("panicked = {panics}  (of which crc verify() would have PASSED = {panic_verify_pass})");
    println!("accepted by Map::new but verify() rejects = {verify_rejects_of_accepted}");
    println!("huge alloc requests (>2GiB) = {}", HUGE_REQ.load(Ordering::Relaxed));
    let names = ["bitflip-any", "truncate", "random-run", "bitflip-body", "random-body"];
    for (i, k) in kinds.iter().enumerate() {
        println!("  kind {:<13} err={} correct={} wrong={} panic={}", names[i], k[0], k[1], k[2], k[3]);
    }
    println!("panic messages (digits normalized):");
    for (m, c) in &panic_msgs {
        println!("  {c:>7}  {m}");
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a[1].as_str() {
        "bench" => bench(&a[2], a[3].parse().unwrap()),
        "stream" => stream(&a[2], a[3].parse().unwrap(), &a[4], a.get(5).map(|s| s.parse::<usize>().unwrap() << 10).unwrap_or(65536)),
        "fuzz" => fuzz(a[2].parse().unwrap(), a[3].parse().unwrap()),
        _ => panic!("mode"),
    }
}
