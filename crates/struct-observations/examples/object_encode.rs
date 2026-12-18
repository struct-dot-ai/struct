//! Scratch: time the object writer's Parquet encoding on synthetic event rows.
use std::time::Instant;

use struct_observations::object::{encode, Chunk};
use struct_observations::typed::EVENT_COLUMNS;

fn row(out: &mut Vec<u8>, i: u64, rng: &mut u64) {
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
            ("Timestamp", _) => out
                .extend_from_slice(&(1_797_578_000_000_000_000i64 + i as i64 * 1000).to_le_bytes()),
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

fn main() {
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
