//! Scratch: time the object writer's Parquet encoding on synthetic event rows.
use std::time::Instant;

use struct_observations::object::{encode, Chunk};
use struct_observations::typed::EVENT_COLUMNS;

fn row(out: &mut Vec<u8>, i: u64, rng: &mut u64) {
    row_at(out, i, 1_797_578_000_000_000_000i64 + i as i64 * 1000, rng)
}

fn row_at(out: &mut Vec<u8>, i: u64, ts: i64, rng: &mut u64) {
    let mut next = || {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        *rng
    };
    for (name, ty) in EVENT_COLUMNS.iter() {
        match (*name, *ty) {
            ("ServiceName", _) => {
                let s = format!("svc-{}", i % 7);
                out.push(s.len() as u8);
                out.extend_from_slice(s.as_bytes());
            }
            ("EncodingId", _) => out.extend_from_slice(&(1000 + i % 3).to_le_bytes()),
            ("BindingId", _) | ("ResourceId", _) => out.extend_from_slice(&(77u64).to_le_bytes()),
            ("Timestamp", _) => out.extend_from_slice(&ts.to_le_bytes()),
            ("TraceId", _) | ("BatchSeed", _) => {
                out.extend_from_slice(&next().to_le_bytes());
                out.extend_from_slice(&next().to_le_bytes());
            }
            ("SpanId", _) => out.extend_from_slice(&next().to_le_bytes()),
            ("EnclosingSpanId", _) => out.extend_from_slice(&[0u8; 8]),
            ("TraceFlags", _) | ("Bools", _) => out.push((next() & 1) as u8),
            ("Position", _) => out.extend_from_slice(&((i % 512) as u16).to_le_bytes()),
            ("StatePack", _) => out.extend_from_slice(&0u32.to_le_bytes()),
            ("Int1", _) => out.extend_from_slice(&((next() % 100_000) as i64).to_le_bytes()),
            ("Int2", _) => out.extend_from_slice(&((next() % 2000) as i64).to_le_bytes()),
            ("Str1", _) => {
                let s = format!("acct-{:06}", next() % 2000);
                out.push(s.len() as u8);
                out.extend_from_slice(s.as_bytes());
            }
            ("Str2", _) => {
                let s = ["card", "bank", "wallet"][(next() % 3) as usize];
                out.push(s.len() as u8);
                out.extend_from_slice(s.as_bytes());
            }
            ("Str3", _) => {
                let s = ["eu", "us", "apac", "latam"][(next() % 4) as usize];
                out.push(s.len() as u8);
                out.extend_from_slice(s.as_bytes());
            }
            (_, "Int64") | (_, "Float64") => out.extend_from_slice(&[0u8; 8]),
            (_, "String") => out.push(0),
            other => panic!("{other:?}"),
        }
    }
}

/// `dataset <dir> <files> <rows per file> <start ns> <file span ns>`: files as the writer names
/// them, covering consecutive spans, for read probes.
fn dataset(args: &[String]) {
    let dir = std::path::PathBuf::from(&args[2]);
    let files: usize = args[3].parse().unwrap();
    let per_file: usize = args[4].parse().unwrap();
    let start: i64 = args[5].parse().unwrap();
    let span: i64 = args[6].parse().unwrap();
    let from: usize = std::env::var("FILES_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let to: usize = std::env::var("FILES_TO").ok().and_then(|v| v.parse().ok()).unwrap_or(files);
    let mut i = (from * per_file) as u64;
    for f in from..to.min(files) {
        let mut rng = 0x2545f4914f6cdd1du64 ^ ((f as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15));
        if rng == 0 { rng = 1; }
        let base = start + f as i64 * span;
        let mut chunks = Vec::new();
        let mut left = per_file;
        while left > 0 {
            let n = left.min(512);
            let mut out = Vec::new();
            for r in 0..n {
                let ts = base + ((per_file - left + r) as i64 * span) / per_file as i64;
                row_at(&mut out, i, ts, &mut rng);
                i += 1;
            }
            chunks.push(Chunk::parse(&EVENT_COLUMNS, &out, n).expect("parse"));
            left -= n;
        }
        let refs: Vec<&Chunk> = chunks.iter().collect();
        let bloom = std::env::var("BLOOM").as_deref() == Ok("1");
        let (body, _, min_ts, _) = encode(&refs, 1, bloom, 1 << 20).expect("encode");
        let secs = (min_ts / 1_000_000_000) as u64;
        let (y, m, d, hour) = civil(secs);
        let path = dir.join(format!(
            "dt={y:04}-{m:02}-{d:02}/hour={hour:02}/{min_ts:020}-dataset-{f:08}.parquet"
        ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &body).unwrap();
    }
    println!("rows {i}");
}

fn civil(secs: u64) -> (i64, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let hour = ((secs % 86_400) / 3600) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d, hour)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("dataset") {
        return dataset(&args);
    }
    let rows: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000_000);
    let per = 512;
    let mut rng = 0x9e3779b97f4a7c15u64;
    let start = Instant::now();
    let mut chunks = Vec::new();
    let mut raw = 0;
    for b in 0..rows / per {
        let mut out = Vec::new();
        for r in 0..per {
            row(&mut out, (b * per + r) as u64, &mut rng);
        }
        raw += out.len();
        chunks.push(out);
    }
    let gen = start.elapsed();
    let start = Instant::now();
    let parsed: Vec<Chunk> = chunks
        .iter()
        .map(|c| Chunk::parse(&EVENT_COLUMNS, c, per).expect("parse"))
        .collect();
    let parse = start.elapsed();
    let refs: Vec<&Chunk> = parsed.iter().collect();
    let level = std::env::var("ZSTD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let bloom = std::env::var("BLOOM").as_deref() == Ok("1");
    for _ in 0..3 {
        let start = Instant::now();
        let (body, n, _, _) = encode(&refs, level, bloom, 1 << 20).expect("encode");
        let took = start.elapsed();
        println!(
            "rows {n} raw {raw} B ({:.1} B/row) gen {:?} parse {:?} ({:.3} us/row) encode {:?} ({:.3} us/row) file {} B ({:.1} B/row)",
            raw as f64 / n as f64,
            gen,
            parse,
            parse.as_secs_f64() * 1e6 / n as f64,
            took,
            took.as_secs_f64() * 1e6 / n as f64,
            body.len(),
            body.len() as f64 / n as f64
        );
    }
}
