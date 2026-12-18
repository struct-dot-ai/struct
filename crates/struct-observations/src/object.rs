//! Scratch: the combined writer's event rows written as sorted Parquet files to Azure Blob storage
//! instead of ClickHouse inserts. An experiment to measure cost per event, not a supported mode.
//!
//! Each batch's RowBinary rows are parsed into columns by the task that wrote them. A single task
//! collects those chunks for up to the window or byte limit, then one blocking task sorts the
//! file's rows by (ServiceName, EncodingId, Timestamp), encodes Parquet and uploads it with one
//! Put Blob request. With the "buffer" acknowledgement a batch is acknowledged once its rows are
//! held in the file buffer, as the in-process queue already answers senders once a batch is in
//! memory. With "upload" it is acknowledged after its file's upload succeeds.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parquet::basic::{Compression, ZstdLevel};
use parquet::data_type::{
    ByteArray, ByteArrayType, DoubleType, FixedLenByteArray, FixedLenByteArrayType, Int32Type,
    Int64Type,
};
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use parquet::schema::types::ColumnPath;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

/// Where and how files are written, from the environment.
#[derive(Clone, Debug)]
pub struct ObjectSettings {
    /// The container's URL, such as http://127.0.0.1:10000/devstoreaccount1/events.
    pub container: String,
    /// A SAS query string allowing create and write in the container, without the leading '?'.
    pub sas: String,
    pub prefix: String,
    pub window: Duration,
    pub max_bytes: usize,
    pub buffer_bytes: usize,
    pub ack_after_upload: bool,
    pub bloom: bool,
    pub zstd_level: i32,
    pub row_group_rows: usize,
    pub uploads: usize,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    env(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl ObjectSettings {
    pub fn from_env() -> Option<Self> {
        let container = env("STRUCT_SCRATCH_OBJECT_URL")?;
        let sas = env("STRUCT_SCRATCH_OBJECT_SAS")
            .or_else(|| {
                env("STRUCT_SCRATCH_OBJECT_SAS_FILE")
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .map(|text| text.trim().to_string())
            })
            .unwrap_or_default();
        Some(Self {
            container: container.trim_end_matches('/').to_string(),
            sas: sas.trim_start_matches('?').to_string(),
            prefix: env("STRUCT_SCRATCH_OBJECT_PREFIX").unwrap_or_else(|| "events".into()),
            window: Duration::from_millis(env_num("STRUCT_SCRATCH_OBJECT_WINDOW_MS", 10_000)),
            max_bytes: env_num::<usize>("STRUCT_SCRATCH_OBJECT_MAX_MIB", 1024) << 20,
            buffer_bytes: env_num::<usize>("STRUCT_SCRATCH_OBJECT_BUFFER_MIB", 3072) << 20,
            ack_after_upload: env("STRUCT_SCRATCH_OBJECT_ACK").as_deref() == Some("upload"),
            bloom: env("STRUCT_SCRATCH_OBJECT_BLOOM").as_deref() == Some("1"),
            zstd_level: env_num("STRUCT_SCRATCH_OBJECT_ZSTD", 1),
            row_group_rows: env_num("STRUCT_SCRATCH_OBJECT_ROW_GROUP", 1 << 20),
            uploads: env_num("STRUCT_SCRATCH_OBJECT_UPLOADS", 4),
        })
    }
}

/// One column of a chunk, in the rows' order.
enum Col {
    /// Int64, UInt64 (as its bits), DateTime64(9).
    I64(Vec<i64>),
    /// UInt8, UInt16, UInt32 widened.
    I32(Vec<i32>),
    F64(Vec<f64>),
    Fixed(usize, Vec<u8>),
    /// Strings: the end of each value in data.
    Str(Vec<u32>, Vec<u8>),
}

impl Col {
    fn for_type(ty: &str) -> Option<Col> {
        Some(match ty {
            "UInt8" | "UInt16" | "UInt32" => Col::I32(Vec::new()),
            "UInt64" | "Int64" | "DateTime64(9)" => Col::I64(Vec::new()),
            "Float64" => Col::F64(Vec::new()),
            "String" | "LowCardinality(String)" => Col::Str(Vec::new(), Vec::new()),
            other => {
                let n = other.strip_prefix("FixedString(")?.strip_suffix(')')?;
                Col::Fixed(n.parse().ok()?, Vec::new())
            }
        })
    }

    fn is_default(&self) -> bool {
        match self {
            Col::I64(v) => v.iter().all(|x| *x == 0),
            Col::I32(v) => v.iter().all(|x| *x == 0),
            Col::F64(v) => v.iter().all(|x| x.to_bits() == 0),
            Col::Fixed(_, v) => v.iter().all(|x| *x == 0),
            Col::Str(_, d) => d.is_empty(),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Col::I64(v) => v.len() * 8,
            Col::I32(v) => v.len() * 4,
            Col::F64(v) => v.len() * 8,
            Col::Fixed(_, v) => v.len(),
            Col::Str(e, d) => e.len() * 4 + d.len(),
        }
    }
}

/// One batch's rows as columns.
pub struct Chunk {
    names: Vec<&'static str>,
    types: Vec<&'static str>,
    cols: Vec<Col>,
    rows: usize,
}

fn read_leb(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let b = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
    let s = bytes.get(*at..*at + n)?;
    *at += n;
    Some(s)
}

impl Chunk {
    /// Parse RowBinary rows (no header) of these columns.
    pub fn parse(
        columns: &[(&'static str, &'static str)],
        rows: &[u8],
        count: usize,
    ) -> Option<Chunk> {
        let mut cols: Vec<Col> = columns
            .iter()
            .map(|(_, t)| Col::for_type(t))
            .collect::<Option<_>>()?;
        for col in &mut cols {
            match col {
                Col::I64(v) => v.reserve(count),
                Col::I32(v) => v.reserve(count),
                Col::F64(v) => v.reserve(count),
                Col::Fixed(n, v) => v.reserve(count * *n),
                Col::Str(e, d) => {
                    e.reserve(count);
                    d.reserve(count * 8);
                }
            }
        }
        let mut at = 0;
        let mut n = 0;
        while at < rows.len() {
            for (col, (_, ty)) in cols.iter_mut().zip(columns) {
                match col {
                    Col::I64(v) => {
                        let s = take(rows, &mut at, 8)?;
                        v.push(i64::from_le_bytes(s.try_into().ok()?));
                    }
                    Col::I32(v) => {
                        let w = match *ty {
                            "UInt8" => 1,
                            "UInt16" => 2,
                            _ => 4,
                        };
                        let s = take(rows, &mut at, w)?;
                        let mut b = [0u8; 4];
                        b[..w].copy_from_slice(s);
                        v.push(u32::from_le_bytes(b) as i32);
                    }
                    Col::F64(v) => {
                        let s = take(rows, &mut at, 8)?;
                        v.push(f64::from_le_bytes(s.try_into().ok()?));
                    }
                    Col::Fixed(w, v) => v.extend_from_slice(take(rows, &mut at, *w)?),
                    Col::Str(e, d) => {
                        let len = read_leb(rows, &mut at)? as usize;
                        d.extend_from_slice(take(rows, &mut at, len)?);
                        e.push(d.len() as u32);
                    }
                }
            }
            n += 1;
        }
        Some(Chunk {
            names: columns.iter().map(|(n, _)| *n).collect(),
            types: columns.iter().map(|(_, t)| *t).collect(),
            cols,
            rows: n,
        })
    }

    pub fn bytes(&self) -> usize {
        self.cols.iter().map(Col::bytes).sum()
    }

    fn str_at(&self, col: usize, row: usize) -> &[u8] {
        match &self.cols[col] {
            Col::Str(e, d) => {
                let start = if row == 0 { 0 } else { e[row - 1] as usize };
                &d[start..e[row] as usize]
            }
            _ => &[],
        }
    }

    fn i64_at(&self, col: usize, row: usize) -> i64 {
        match &self.cols[col] {
            Col::I64(v) => v[row],
            _ => 0,
        }
    }
}

/// What the writer has done, for the bench's logs.
#[derive(Default)]
pub struct Stats {
    pub files: AtomicU64,
    pub puts: AtomicU64,
    pub failed_puts: AtomicU64,
    pub rows: AtomicU64,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
    pub upload_us: AtomicU64,
}

struct Piece {
    id: u64,
    chunk: Arc<Chunk>,
    _permit: OwnedSemaphorePermit,
    done: Option<oneshot::Sender<()>>,
}

/// The object writer's handle: hand it chunks.
/// Rows held and not yet stored, by piece, for the recent-rows endpoint.
#[derive(Default)]
pub struct Recent {
    held: std::sync::Mutex<std::collections::HashMap<u64, Arc<Chunk>>>,
    next: AtomicU64,
}

pub struct ObjectWriter {
    pieces: mpsc::UnboundedSender<Piece>,
    recent: Arc<Recent>,
    room: Arc<Semaphore>,
    kib_total: u32,
    ack_after_upload: bool,
    pub stats: Arc<Stats>,
}

impl ObjectWriter {
    pub fn start(settings: ObjectSettings) -> Self {
        let (pieces, receiver) = mpsc::unbounded_channel();
        let kib_total = (settings.buffer_bytes / 1024).min(u32::MAX as usize) as u32;
        let room = Arc::new(Semaphore::new(kib_total as usize));
        let stats = Arc::new(Stats::default());
        let ack_after_upload = settings.ack_after_upload;
        let recent = Arc::new(Recent::default());
        if let Some(addr) = env("STRUCT_SCRATCH_OBJECT_RECENT_ADDR") {
            tokio::spawn(serve_recent(addr, recent.clone()));
        }
        tokio::spawn(serve(settings, receiver, stats.clone(), recent.clone()));
        Self {
            pieces,
            recent,
            room,
            kib_total,
            ack_after_upload,
            stats,
        }
    }

    /// Hold one batch's rows for a file. Returns once they are held (or uploaded, with "upload").
    pub async fn write(&self, chunk: Chunk) {
        let kib = (chunk.bytes().div_ceil(1024) as u32).clamp(1, self.kib_total);
        let waited = std::time::Instant::now();
        let permit = self
            .room
            .clone()
            .acquire_many_owned(kib)
            .await
            .expect("object buffer open");
        crate::diag::OBJ_WAIT_MAX_US.fetch_max(waited.elapsed().as_micros() as u64, Ordering::Relaxed);
        crate::diag::OBJ_FREE_KIB.store(self.room.available_permits() as u64, Ordering::Relaxed);
        let (done, wait) = if self.ack_after_upload {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let chunk = Arc::new(chunk);
        let id = self.recent.next.fetch_add(1, Ordering::Relaxed);
        self.recent
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, chunk.clone());
        self.pieces
            .send(Piece {
                id,
                chunk,
                _permit: permit,
                done,
            })
            .unwrap_or_else(|_| panic!("the object writer stopped"));
        if let Some(wait) = wait {
            let _ = wait.await;
        }
    }
}

async fn serve(
    settings: ObjectSettings,
    mut pieces: mpsc::UnboundedReceiver<Piece>,
    stats: Arc<Stats>,
    recent: Arc<Recent>,
) {
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(16)
        .build()
        .expect("http client");
    let uploads = Arc::new(Semaphore::new(settings.uploads.max(1)));
    let writer_id = format!("{:016x}", rand::random::<u64>());
    let mut seq = 0u64;
    let started = Instant::now();
    {
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            loop {
                tick.tick().await;
                tracing::info!(
                    files = stats.files.load(Ordering::Relaxed),
                    puts = stats.puts.load(Ordering::Relaxed),
                    failed_puts = stats.failed_puts.load(Ordering::Relaxed),
                    rows = stats.rows.load(Ordering::Relaxed),
                    bytes = stats.bytes.load(Ordering::Relaxed),
                    encode_ms = stats.encode_us.load(Ordering::Relaxed) / 1000,
                    upload_ms = stats.upload_us.load(Ordering::Relaxed) / 1000,
                    "scratch object writer totals"
                );
            }
        });
    }
    let mut carry: Option<Piece> = None;
    loop {
        let first = match carry.take() {
            Some(p) => p,
            None => match pieces.recv().await {
                Some(p) => p,
                None => return,
            },
        };
        let deadline = tokio::time::Instant::now() + settings.window;
        let mut bytes = first.chunk.bytes();
        let mut group = vec![first];
        while bytes < settings.max_bytes {
            match tokio::time::timeout_at(deadline, pieces.recv()).await {
                Ok(Some(p)) if p.chunk.names == group[0].chunk.names => {
                    bytes += p.chunk.bytes();
                    group.push(p);
                }
                Ok(Some(p)) => {
                    carry = Some(p);
                    break;
                }
                _ => break,
            }
        }
        seq += 1;
        let permit = uploads.clone().acquire_owned().await.expect("uploads open");
        let (client, settings, stats) = (client.clone(), settings.clone(), stats.clone());
        let recent = recent.clone();
        let name_seq = seq;
        let writer_id = writer_id.clone();
        let opened_ms = started.elapsed().as_millis() as u64;
        tokio::spawn(async move {
            let _permit = permit;
            let encode_start = Instant::now();
            let level = settings.zstd_level;
            let bloom = settings.bloom;
            let rg = settings.row_group_rows;
            let (group, encoded) = tokio::task::spawn_blocking(move || {
                let chunks: Vec<&Chunk> = group.iter().map(|p| p.chunk.as_ref()).collect();
                let encoded = encode(&chunks, level, bloom, rg);
                (group, encoded)
            })
            .await
            .expect("encoder does not panic");
            let encode_us = encode_start.elapsed().as_micros() as u64;
            let (body, rows, min_ts, max_ts) = match encoded {
                Ok(e) => e,
                Err(error) => {
                    tracing::error!(%error, "scratch object writer: encode failed; rows dropped");
                    return;
                }
            };
            let secs = (min_ts.max(0) / 1_000_000_000) as u64;
            let now_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            let (y, m, d, h) = civil(secs);
            let path = format!(
                "{}/dt={y:04}-{m:02}-{d:02}/hour={h:02}/{min_ts:020}-{writer_id}-{name_seq:08}.parquet",
                settings.prefix
            );
            let url = if settings.sas.is_empty() {
                format!("{}/{}", settings.container, path)
            } else {
                format!("{}/{}?{}", settings.container, path, settings.sas)
            };
            let len = body.len() as u64;
            let upload_start = Instant::now();
            let mut backoff = Duration::from_millis(200);
            loop {
                let attempt = client
                    .put(&url)
                    .header("x-ms-blob-type", "BlockBlob")
                    .header("x-ms-version", "2021-08-06")
                    .header("content-type", "application/vnd.apache.parquet")
                    .header("x-ms-meta-rows", rows.to_string())
                    .header("x-ms-meta-maxts", max_ts.to_string())
                    .header("x-ms-meta-writtenns", now_ns.to_string())
                    .body(body.clone())
                    .send()
                    .await;
                stats.puts.fetch_add(1, Ordering::Relaxed);
                match attempt {
                    Ok(r) if r.status().is_success() => break,
                    Ok(r) => {
                        let status = r.status();
                        let text = r.text().await.unwrap_or_default();
                        tracing::warn!(%status, body = %text.chars().take(300).collect::<String>(), "scratch object writer: put refused");
                    }
                    Err(error) => tracing::warn!(%error, "scratch object writer: put failed"),
                }
                stats.failed_puts.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
            let upload_us = upload_start.elapsed().as_micros() as u64;
            stats.files.fetch_add(1, Ordering::Relaxed);
            stats.rows.fetch_add(rows as u64, Ordering::Relaxed);
            stats.bytes.fetch_add(len, Ordering::Relaxed);
            stats.encode_us.fetch_add(encode_us, Ordering::Relaxed);
            stats.upload_us.fetch_add(upload_us, Ordering::Relaxed);
            tracing::info!(
                path,
                rows,
                bytes = len,
                encode_ms = encode_us / 1000,
                upload_ms = upload_us / 1000,
                opened_ms,
                "scratch object writer: file stored"
            );
            {
                let mut held = recent
                    .held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for piece in &group {
                    held.remove(&piece.id);
                }
            }
            for piece in group {
                if let Some(done) = piece.done {
                    let _ = done.send(());
                }
            }
        });
    }
}

/// Days since 1970 to a civil date (Howard Hinnant's algorithm), with the hour.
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

fn parquet_type(name: &str, ty: &str) -> String {
    match ty {
        "UInt8" => format!("required int32 {name} (INTEGER(8,false));"),
        "UInt16" => format!("required int32 {name} (INTEGER(16,false));"),
        "UInt32" => format!("required int32 {name} (INTEGER(32,false));"),
        "UInt64" => format!("required int64 {name} (INTEGER(64,false));"),
        "Int64" => format!("required int64 {name};"),
        "DateTime64(9)" => format!("required int64 {name} (TIMESTAMP(NANOS,true));"),
        "Float64" => format!("required double {name};"),
        "String" | "LowCardinality(String)" => format!("required binary {name} (STRING);"),
        other => {
            let n = other
                .strip_prefix("FixedString(")
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or("1");
            format!("required fixed_len_byte_array({n}) {name};")
        }
    }
}

pub type Encoded = (Bytes, usize, i64, i64);

/// Sort the group's rows by (ServiceName, EncodingId, Timestamp) and write one Parquet file.
pub fn encode(
    group: &[&Chunk],
    level: i32,
    bloom: bool,
    row_group_rows: usize,
) -> Result<Encoded, String> {
    let first = group[0];
    let col = |name: &str| first.names.iter().position(|n| *n == name);
    let (svc, enc, ts) = (
        col("ServiceName").ok_or("no ServiceName")?,
        col("EncodingId").ok_or("no EncodingId")?,
        col("Timestamp").ok_or("no Timestamp")?,
    );
    // Service names ranked, so the sort compares integers.
    let mut distinct: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
    for p in group {
        let mut last: &[u8] = &[];
        for r in 0..p.rows {
            let s = p.str_at(svc, r);
            if r == 0 || s != last {
                distinct.insert(s);
                last = s;
            }
        }
    }
    let mut names: Vec<&[u8]> = distinct.into_iter().collect();
    names.sort_unstable();
    let rank = |s: &[u8]| names.binary_search(&s).unwrap_or(0) as u32;
    let total: usize = group.iter().map(|p| p.rows).sum();
    let mut keys: Vec<(u32, u64, i64, u32, u32)> = Vec::with_capacity(total);
    let (mut min_ts, mut max_ts) = (i64::MAX, i64::MIN);
    for (ci, p) in group.iter().enumerate() {
        let c = *p;
        let mut last: (&[u8], u32) = (&[], 0);
        for r in 0..c.rows {
            let s = c.str_at(svc, r);
            let rk = if s == last.0 && r > 0 {
                last.1
            } else {
                let rk = rank(s);
                last = (s, rk);
                rk
            };
            let t = c.i64_at(ts, r);
            min_ts = min_ts.min(t);
            max_ts = max_ts.max(t);
            keys.push((rk, c.i64_at(enc, r) as u64, t, ci as u32, r as u32));
        }
    }
    keys.sort_unstable();
    // Columns that hold only zeros or empty strings in every row are left out of the file; a
    // reader fills a missing column with its default.
    let keep_all = std::env::var("STRUCT_SCRATCH_OBJECT_ALL_COLUMNS").as_deref() == Ok("1");
    let kept: Vec<usize> = (0..first.cols.len())
        .filter(|&c| {
            keep_all
                || c == svc
                || c == enc
                || c == ts
                || group.iter().any(|p| !p.cols[c].is_default())
        })
        .collect();
    let schema_text = format!(
        "message observation_events {{ {} }}",
        kept.iter()
            .map(|&c| parquet_type(first.names[c], first.types[c]))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let schema = Arc::new(parse_message_type(&schema_text).map_err(|e| e.to_string())?);
    let mut props = WriterProperties::builder()
        .set_compression(if level == 0 {
            Compression::UNCOMPRESSED
        } else {
            Compression::ZSTD(ZstdLevel::try_new(level).map_err(|e| e.to_string())?)
        })
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_max_row_group_row_count(Some(row_group_rows))
        .set_data_page_row_count_limit(64 * 1024)
        .set_write_batch_size(64 * 1024)
        .set_created_by("struct scratch object writer".into());
    for (name, ty) in first.names.iter().zip(&first.types) {
        let random = ty.starts_with("FixedString") || *ty == "DateTime64(9)" || *ty == "Float64";
        let nodict = std::env::var("STRUCT_SCRATCH_OBJECT_NODICT").unwrap_or_default();
        if nodict
            .split(',')
            .any(|n| n == *name || (n == "strings" && *ty == "String"))
        {
            props = props.set_column_dictionary_enabled(ColumnPath::from(*name), false);
        }
        if random {
            props = props.set_column_dictionary_enabled(ColumnPath::from(*name), false);
        }
        let stats = match std::env::var("STRUCT_SCRATCH_OBJECT_STATS").as_deref() {
            Ok("none") => EnabledStatistics::None,
            Ok("chunk") => EnabledStatistics::Chunk,
            _ if ty.starts_with("FixedString") => EnabledStatistics::None,
            _ if *ty == "String" => EnabledStatistics::None,
            _ if *ty == "LowCardinality(String)" => EnabledStatistics::Chunk,
            _ => EnabledStatistics::Page,
        };
        props = props.set_column_statistics_enabled(ColumnPath::from(*name), stats);
    }
    if bloom {
        props = props
            .set_column_bloom_filter_enabled(ColumnPath::from("TraceId"), true)
            .set_column_bloom_filter_fpp(ColumnPath::from("TraceId"), 0.01);
    }
    let props = Arc::new(props.build());
    let mut out = Vec::with_capacity(total * 48);
    {
        let mut writer =
            SerializedFileWriter::new(&mut out, schema, props).map_err(|e| e.to_string())?;
        // Per column, one Bytes per chunk so string values are slices of it.
        let shared: Vec<Vec<Option<Bytes>>> = group
            .iter()
            .map(|p| {
                p.cols
                    .iter()
                    .map(|c| match c {
                        Col::Str(_, d) | Col::Fixed(_, d) => Some(Bytes::copy_from_slice(d)),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        for rows in keys.chunks(row_group_rows) {
            let mut rg = writer.next_row_group().map_err(|e| e.to_string())?;
            let mut next = 0;
            while let Some(mut column) = rg.next_column().map_err(|e| e.to_string())? {
                let ci = kept[next];
                match &first.cols[ci] {
                    Col::I64(_) => {
                        let values: Vec<i64> = rows
                            .iter()
                            .map(|k| match &group[k.3 as usize].cols[ci] {
                                Col::I64(v) => v[k.4 as usize],
                                _ => 0,
                            })
                            .collect();
                        column
                            .typed::<Int64Type>()
                            .write_batch(&values, None, None)
                            .map_err(|e| e.to_string())?;
                    }
                    Col::I32(_) => {
                        let values: Vec<i32> = rows
                            .iter()
                            .map(|k| match &group[k.3 as usize].cols[ci] {
                                Col::I32(v) => v[k.4 as usize],
                                _ => 0,
                            })
                            .collect();
                        column
                            .typed::<Int32Type>()
                            .write_batch(&values, None, None)
                            .map_err(|e| e.to_string())?;
                    }
                    Col::F64(_) => {
                        let values: Vec<f64> = rows
                            .iter()
                            .map(|k| match &group[k.3 as usize].cols[ci] {
                                Col::F64(v) => v[k.4 as usize],
                                _ => 0.0,
                            })
                            .collect();
                        column
                            .typed::<DoubleType>()
                            .write_batch(&values, None, None)
                            .map_err(|e| e.to_string())?;
                    }
                    Col::Fixed(w, _) => {
                        let w = *w;
                        let values: Vec<FixedLenByteArray> = rows
                            .iter()
                            .map(|k| {
                                let b = shared[k.3 as usize][ci].as_ref().expect("bytes");
                                let at = k.4 as usize * w;
                                FixedLenByteArray::from(ByteArray::from(b.slice(at..at + w)))
                            })
                            .collect();
                        column
                            .typed::<FixedLenByteArrayType>()
                            .write_batch(&values, None, None)
                            .map_err(|e| e.to_string())?;
                    }
                    Col::Str(_, _) => {
                        let values: Vec<ByteArray> = rows
                            .iter()
                            .map(|k| {
                                let c = &group[k.3 as usize];
                                let Col::Str(e, _) = &c.cols[ci] else {
                                    unreachable!()
                                };
                                let r = k.4 as usize;
                                let start = if r == 0 { 0 } else { e[r - 1] as usize };
                                let b = shared[k.3 as usize][ci].as_ref().expect("bytes");
                                ByteArray::from(b.slice(start..e[r] as usize))
                            })
                            .collect();
                        column
                            .typed::<ByteArrayType>()
                            .write_batch(&values, None, None)
                            .map_err(|e| e.to_string())?;
                    }
                }
                column.close().map_err(|e| e.to_string())?;
                next += 1;
            }
            rg.close().map_err(|e| e.to_string())?;
        }
        writer.close().map_err(|e| e.to_string())?;
    }
    Ok((Bytes::from(out), total, min_ts, max_ts))
}

impl Chunk {
    /// The rows at or after `since` (unix ns), or `None` when there are none.
    fn since(&self, since: i64) -> Option<Chunk> {
        let ts = self.names.iter().position(|n| *n == "Timestamp")?;
        let keep: Vec<usize> = (0..self.rows)
            .filter(|&r| self.i64_at(ts, r) >= since)
            .collect();
        if keep.is_empty() {
            return None;
        }
        if keep.len() == self.rows {
            return Some(Chunk {
                names: self.names.clone(),
                types: self.types.clone(),
                cols: self.cols.iter().map(Col::clone_all).collect(),
                rows: self.rows,
            });
        }
        let cols = self
            .cols
            .iter()
            .map(|c| match c {
                Col::I64(v) => Col::I64(keep.iter().map(|&r| v[r]).collect()),
                Col::I32(v) => Col::I32(keep.iter().map(|&r| v[r]).collect()),
                Col::F64(v) => Col::F64(keep.iter().map(|&r| v[r]).collect()),
                Col::Fixed(w, v) => Col::Fixed(
                    *w,
                    keep.iter()
                        .flat_map(|&r| v[r * w..(r + 1) * w].iter().copied())
                        .collect(),
                ),
                Col::Str(e, d) => {
                    let (mut ends, mut data) = (Vec::with_capacity(keep.len()), Vec::new());
                    for &r in &keep {
                        let start = if r == 0 { 0 } else { e[r - 1] as usize };
                        data.extend_from_slice(&d[start..e[r] as usize]);
                        ends.push(data.len() as u32);
                    }
                    Col::Str(ends, data)
                }
            })
            .collect();
        Some(Chunk {
            names: self.names.clone(),
            types: self.types.clone(),
            cols,
            rows: keep.len(),
        })
    }
}

impl Col {
    fn clone_all(&self) -> Col {
        match self {
            Col::I64(v) => Col::I64(v.clone()),
            Col::I32(v) => Col::I32(v.clone()),
            Col::F64(v) => Col::F64(v.clone()),
            Col::Fixed(w, v) => Col::Fixed(*w, v.clone()),
            Col::Str(e, d) => Col::Str(e.clone(), d.clone()),
        }
    }
}

/// Answer the rows held and not yet stored, at or after `since_ns`, as one uncompressed Parquet
/// file (`GET /recent?since_ns=N`), or only their count and newest time as JSON (`&agg=count`).
/// Scratch: plain HTTP/1.1, one request per connection.
async fn serve_recent(addr: String, recent: Arc<Recent>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(error) => {
            tracing::error!(%error, addr, "scratch recent-rows endpoint: bind failed");
            return;
        }
    };
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            continue;
        };
        let recent = recent.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let Ok(n) = socket.read(&mut buf).await else {
                return;
            };
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
            let param = |k: &str| {
                query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{k}=")).map(str::to_string))
            };
            let since: i64 = param("since_ns").and_then(|v| v.parse().ok()).unwrap_or(0);
            let agg = param("agg").unwrap_or_default();
            let count_only = agg == "count";
            let base: i64 = param("base_ns").and_then(|v| v.parse().ok()).unwrap_or(0);
            let width: i64 = param("width_ns")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1)
                .max(1);
            let started = Instant::now();
            let chunks: Vec<Arc<Chunk>> = recent
                .held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            let (status, ctype, body) = tokio::task::spawn_blocking(move || {
                if agg == "buckets" {
                    let mut counts: std::collections::BTreeMap<i64, u64> = Default::default();
                    for c in &chunks {
                        if let Some(ts) = c.names.iter().position(|n| *n == "Timestamp") {
                            for r in 0..c.rows {
                                let t = c.i64_at(ts, r);
                                if t >= since {
                                    *counts.entry((t - base).div_euclid(width)).or_default() += 1;
                                }
                            }
                        }
                    }
                    let body = counts
                        .iter()
                        .map(|(b, n)| format!("{b}\t{n}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return ("200 OK", "text/tab-separated-values", body.into_bytes());
                }
                if count_only {
                    let (mut rows, mut newest) = (0u64, i64::MIN);
                    for c in &chunks {
                        if let Some(ts) = c.names.iter().position(|n| *n == "Timestamp") {
                            for r in 0..c.rows {
                                let t = c.i64_at(ts, r);
                                if t >= since {
                                    rows += 1;
                                    newest = newest.max(t);
                                }
                            }
                        }
                    }
                    let body = format!(
                        "{{\"rows\":{rows},\"newest_ns\":{newest},\"chunks\":{}}}",
                        chunks.len()
                    );
                    return ("200 OK", "application/json", body.into_bytes());
                }
                let kept: Vec<Chunk> = chunks.iter().filter_map(|c| c.since(since)).collect();
                if kept.is_empty() {
                    return (
                        "204 No Content",
                        "application/vnd.apache.parquet",
                        Vec::new(),
                    );
                }
                let refs: Vec<&Chunk> = kept.iter().collect();
                match encode(&refs, 0, false, 1 << 20) {
                    Ok((body, ..)) => ("200 OK", "application/vnd.apache.parquet", body.to_vec()),
                    Err(e) => ("500 Internal Server Error", "text/plain", e.into_bytes()),
                }
            })
            .await
            .unwrap_or(("500 Internal Server Error", "text/plain", Vec::new()));
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nX-Elapsed-Us: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                started.elapsed().as_micros()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        });
    }
}
