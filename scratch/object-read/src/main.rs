//! Scratch prototype: the reader pieces for Observation events stored as Parquet in object storage.
//!
//! Subcommands (store config from the environment, never printed):
//!   manifest <container> <prefix> <out.json>
//!       List the writer's 10 s files once and record them as the file list (dataset preparation:
//!       the writer itself knows every file it uploads, so readers never need to list).
//!   compact <container> <manifest.json> <hour_start_unix_s> <out_prefix>
//!       Merge one hour of 10 s files into hour files sorted by service, with page statistics,
//!       plus a trace-ID index for the hour. Adds them to the file list.
//!   query <container> <manifest.json> <jobs.jsonl>
//!       Run jobs. Each job names its layout ("10s" or "hour") and kind: "sql" (DataFusion over
//!       the files the list says overlap the window), "trace" (index lookup) or "monitor"
//!       (incremental per-file partial results).
//!
//! Store: AZ_EMULATOR=1 (Azurite at AZURITE_BLOB_STORAGE_URL) or AZ_ACCOUNT plus AZ_SAS or AZ_KEY.
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use datafusion::arrow::array::{
    Array, ArrayRef, AsArray, FixedSizeBinaryArray, RecordBatch, StringArray, UInt32Array,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit, UInt32Type};
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::datasource::file_format::parquet::ParquetFormat;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::*;
use futures::stream::{BoxStream, StreamExt, TryStreamExt};
use object_store::azure::MicrosoftAzureBuilder;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result as OsResult,
};
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions, RowSelection, RowSelector};
use parquet::arrow::async_reader::{ParquetObjectReader, ParquetRecordBatchStreamBuilder};
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::SortingColumn;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::file::statistics::Statistics;
use parquet::schema::types::ColumnPath;
use serde::{Deserialize, Serialize};

const S: i64 = 1_000_000_000;

// ---------------------------------------------------------------- object store with counters

#[derive(Default)]
struct Counts {
    get: AtomicU64,
    head: AtomicU64,
    list_calls: AtomicU64,
    put: AtomicU64,
    bytes: AtomicU64,
}

impl Counts {
    fn snap(&self) -> [u64; 5] {
        [
            self.get.load(Relaxed),
            self.head.load(Relaxed),
            self.list_calls.load(Relaxed),
            self.put.load(Relaxed),
            self.bytes.load(Relaxed),
        ]
    }
}

/// Counts requests. When a file list is selected, listing answers from it with no request,
/// so DataFusion opens exactly the files the list chose.
struct Counting {
    inner: Arc<dyn ObjectStore>,
    c: Arc<Counts>,
    selected: Mutex<Option<Vec<ObjectMeta>>>,
}

impl fmt::Display for Counting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Counting({})", self.inner)
    }
}
impl fmt::Debug for Counting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Counting")
    }
}

#[async_trait]
impl ObjectStore for Counting {
    async fn put_opts(&self, l: &Path, p: PutPayload, o: PutOptions) -> OsResult<PutResult> {
        self.c.put.fetch_add(1, Relaxed);
        self.inner.put_opts(l, p, o).await
    }
    async fn put_multipart_opts(
        &self,
        l: &Path,
        o: PutMultipartOptions,
    ) -> OsResult<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(l, o).await
    }
    async fn get_opts(&self, l: &Path, o: GetOptions) -> OsResult<GetResult> {
        if o.head {
            self.c.head.fetch_add(1, Relaxed);
            return self.inner.get_opts(l, o).await;
        }
        self.c.get.fetch_add(1, Relaxed);
        let r = self.inner.get_opts(l, o).await?;
        self.c.bytes.fetch_add(r.range.end - r.range.start, Relaxed);
        Ok(r)
    }
    async fn get_ranges(&self, l: &Path, ranges: &[Range<u64>]) -> OsResult<Vec<bytes::Bytes>> {
        object_store::coalesce_ranges(
            ranges,
            |r| async move {
                let o = GetOptions { range: Some(r.into()), ..Default::default() };
                self.get_opts(l, o).await?.bytes().await
            },
            object_store::OBJECT_STORE_COALESCE_DEFAULT,
        )
        .await
    }
    fn delete_stream(
        &self,
        s: BoxStream<'static, OsResult<Path>>,
    ) -> BoxStream<'static, OsResult<Path>> {
        self.inner.delete_stream(s)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, OsResult<ObjectMeta>> {
        if let Some(sel) = self.selected.lock().unwrap().as_ref() {
            let pre = prefix.map(|p| p.to_string()).unwrap_or_default();
            let v: Vec<OsResult<ObjectMeta>> = sel
                .iter()
                .filter(|m| m.location.as_ref().starts_with(&pre))
                .cloned()
                .map(Ok)
                .collect();
            return futures::stream::iter(v).boxed();
        }
        self.c.list_calls.fetch_add(1, Relaxed);
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> OsResult<ListResult> {
        self.c.list_calls.fetch_add(1, Relaxed);
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(&self, f: &Path, t: &Path, o: CopyOptions) -> OsResult<()> {
        self.inner.copy_opts(f, t, o).await
    }
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn build_store(container: &str) -> Result<Arc<dyn ObjectStore>, Box<dyn std::error::Error>> {
    let mut b = MicrosoftAzureBuilder::new().with_container_name(container);
    if env("AZ_EMULATOR").as_deref() == Some("1") {
        b = b.with_use_emulator(true).with_allow_http(true);
    } else {
        b = b.with_account(env("AZ_ACCOUNT").expect("AZ_ACCOUNT"));
        if let Some(sas) = env("AZ_SAS") {
            b = b.with_config(
                object_store::azure::AzureConfigKey::SasKey,
                sas.trim_start_matches('?'),
            );
        } else if let Some(k) = env("AZ_KEY") {
            b = b.with_access_key(k);
        }
    }
    Ok(Arc::new(b.build()?))
}

fn rusage() -> (f64, i64) {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
    (t(u.ru_utime) + t(u.ru_stime), u.ru_maxrss)
}

// ---------------------------------------------------------------- the file list

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    path: String,
    size: u64,
    /// Rows in [start, end), nanoseconds.
    start: i64,
    end: i64,
    /// "10s", "hour" or "trace-index".
    kind: String,
    rows: u64,
    #[serde(default)]
    min_service: Option<String>,
    #[serde(default)]
    max_service: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Manifest {
    files: Vec<Entry>,
}

impl Manifest {
    fn load(p: &str) -> Manifest {
        serde_json::from_str(&std::fs::read_to_string(p).expect("manifest")).expect("manifest json")
    }
    fn save(&self, p: &str) {
        std::fs::write(p, serde_json::to_vec(self).unwrap()).unwrap();
    }
    /// Data files a query over [a, b) reads. "hour": hour files where an hour is compacted, and
    /// 10 s files for hours that are not. "10s": only 10 s files.
    fn pick(&self, layout: &str, a: i64, b: i64, service: Option<&str>) -> Vec<&Entry> {
        let compacted: std::collections::HashSet<i64> = self
            .files
            .iter()
            .filter(|e| e.kind == "hour")
            .map(|e| e.start)
            .collect();
        self.files
            .iter()
            .filter(|e| e.start < b && e.end > a)
            .filter(|e| match (layout, e.kind.as_str()) {
                ("10s", "10s") => true,
                ("hour", "hour") => true,
                ("hour", "10s") => !compacted.contains(&(e.start.div_euclid(3600 * S) * 3600 * S)),
                _ => false,
            })
            .filter(|e| match (service, &e.min_service, &e.max_service) {
                (Some(s), Some(lo), Some(hi)) => lo.as_str() <= s && s <= hi.as_str(),
                _ => true,
            })
            .collect()
    }
}

fn meta(e: &Entry) -> ObjectMeta {
    ObjectMeta {
        location: Path::from(e.path.as_str()),
        last_modified: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        size: e.size,
        e_tag: None,
        version: None,
    }
}

fn name_ts(p: &str) -> Option<i64> {
    p.rsplit('/').next()?.split('-').next()?.parse().ok()
}

async fn cmd_manifest(store: Arc<dyn ObjectStore>, prefix: &str, out: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut m = Manifest::default();
    let mut s = store.list(Some(&Path::from(prefix)));
    while let Some(o) = s.next().await {
        let o = o?;
        let Some(t) = name_ts(o.location.as_ref()) else { continue };
        // The writer names a file by its first timestamp; its window is the 10 s span holding it.
        let start = t.div_euclid(10 * S) * 10 * S;
        m.files.push(Entry {
            path: o.location.to_string(),
            size: o.size,
            start,
            end: start + 10 * S,
            kind: "10s".into(),
            rows: 0,
            min_service: None,
            max_service: None,
        });
    }
    m.files.sort_by_key(|e| e.start);
    println!("{}", serde_json::json!({"files": m.files.len()}));
    m.save(out);
    Ok(())
}

// ---------------------------------------------------------------- table schema

fn schema() -> Schema {
    let ts = DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
    let mut f = vec![
        Field::new("ServiceName", DataType::Utf8, true),
        Field::new("EncodingId", DataType::UInt64, true),
        Field::new("BindingId", DataType::UInt64, true),
        Field::new("ResourceId", DataType::UInt64, true),
        Field::new("Timestamp", ts, true),
        Field::new("TraceId", DataType::FixedSizeBinary(16), true),
        Field::new("SpanId", DataType::FixedSizeBinary(8), true),
        Field::new("TraceFlags", DataType::UInt8, true),
        Field::new("EnclosingSpanId", DataType::FixedSizeBinary(8), true),
        Field::new("BatchSeed", DataType::FixedSizeBinary(16), true),
        Field::new("Position", DataType::UInt16, true),
        Field::new("StatePack", DataType::UInt32, true),
    ];
    for i in 1..=8 {
        f.push(Field::new(format!("Int{i}"), DataType::Int64, true));
    }
    for i in 1..=8 {
        f.push(Field::new(format!("Float{i}"), DataType::Float64, true));
    }
    f.push(Field::new("Bools", DataType::UInt8, true));
    for i in 1..=8 {
        f.push(Field::new(format!("Str{i}"), DataType::Utf8, true));
    }
    // DataFusion skips Parquet bloom-filter pruning when the table field is nullable but the
    // file column is required, so columns the 10 s files carry as required are declared non-null.
    let req = [
        "ServiceName", "EncodingId", "BindingId", "ResourceId", "Timestamp", "TraceId", "SpanId",
        "TraceFlags", "BatchSeed", "Position", "Int1", "Int2", "Bools", "Str1", "Str2", "Str3",
    ];
    Schema::new(
        f.into_iter()
            .map(|x| {
                let n = req.contains(&x.name().as_str());
                x.with_nullable(!n)
            })
            .collect::<Vec<_>>(),
    )
}

fn session(store: Arc<Counting>, container: &str) -> Result<SessionContext, Box<dyn std::error::Error>> {
    let target = env("DF_PARTITIONS").and_then(|v| v.parse().ok()).unwrap_or(6);
    let mut cfg = SessionConfig::new().with_target_partitions(target);
    {
        let o = cfg.options_mut();
        o.execution.parquet.pruning = true;
        o.execution.parquet.enable_page_index = true;
        o.execution.parquet.bloom_filter_on_read = true;
        o.execution.parquet.pushdown_filters = env("DF_PUSHDOWN").as_deref() != Some("0");
        o.execution.parquet.reorder_filters = true;
        o.execution.collect_statistics = false;
        o.execution.listing_table_ignore_subdirectory = false;
        if env("DF_NO_SPLIT").as_deref() == Some("1") {
            o.optimizer.repartition_file_scans = false;
        }
        o.execution.parquet.metadata_size_hint =
            Some(env("DF_META_HINT").and_then(|v| v.parse().ok()).unwrap_or(65536));
    }
    let mb: usize = env("DF_META_CACHE_MB").and_then(|v| v.parse().ok()).unwrap_or(1024);
    // DataFusion's listing cache would keep the first query's file list for the table path, so
    // it is off: the file list decides the files of every query.
    let caches = datafusion::execution::cache::cache_manager::CacheManagerConfig::default()
        .with_list_files_cache_limit(0)
        .with_metadata_cache_limit(mb * 1024 * 1024);
    let rt = RuntimeEnvBuilder::new().with_cache_manager(caches).build_arc()?;
    let ctx = SessionContext::new_with_config_rt(cfg, rt);
    let url = url::Url::parse(&format!("az://{container}"))?;
    ctx.register_object_store(&url, store);
    Ok(ctx)
}

/// Registers "events" over exactly the given files.
fn register(ctx: &SessionContext, store: &Counting, container: &str, files: &[&Entry]) -> Result<(), Box<dyn std::error::Error>> {
    register_sorted(ctx, store, container, files, false)
}

/// With sorted = true, DataFusion is told each file is sorted by (ServiceName, EncodingId,
/// Timestamp), so with one partition per file it merges the files instead of sorting rows.
fn register_sorted(ctx: &SessionContext, store: &Counting, container: &str, files: &[&Entry], sorted: bool) -> Result<(), Box<dyn std::error::Error>> {
    *store.selected.lock().unwrap() = Some(files.iter().map(|e| meta(e)).collect());
    let pq = ctx.state().default_table_options().parquet.clone();
    let opts = ListingOptions::new(Arc::new(ParquetFormat::default().with_options(pq)))
        .with_file_extension(".parquet");
    let opts = if sorted {
        opts.with_file_sort_order(vec![vec![
            col("ServiceName").sort(true, false),
            col("EncodingId").sort(true, false),
            col("Timestamp").sort(true, false),
        ]])
    } else {
        opts
    };
    let table_url = ListingTableUrl::parse(format!("az://{container}/"))?;
    let conf = ListingTableConfig::new(table_url)
        .with_listing_options(opts)
        .with_schema(Arc::new(schema()));
    let _ = ctx.deregister_table("events");
    ctx.register_table("events", Arc::new(ListingTable::try_new(conf)?))?;
    Ok(())
}

// ---------------------------------------------------------------- compaction

/// K-way merge of batches that are each sorted by (ServiceName, EncodingId, Timestamp).
fn merge_sorted(runs: Vec<RecordBatch>) -> Result<Vec<RecordBatch>, Box<dyn std::error::Error>> {
    use datafusion::arrow::compute::interleave_record_batch;
    use datafusion::arrow::row::{RowConverter, Rows, SortField};
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let runs: Vec<RecordBatch> = runs.into_iter().filter(|b| b.num_rows() > 0).collect();
    if runs.is_empty() {
        return Ok(vec![]);
    }
    let sch = runs[0].schema();
    let keys = ["ServiceName", "EncodingId", "Timestamp"].map(|k| sch.index_of(k).unwrap());
    let conv = RowConverter::new(keys.iter().map(|&k| SortField::new(sch.field(k).data_type().clone())).collect())?;
    let rows: Vec<Rows> = runs
        .iter()
        .map(|b| conv.convert_columns(&keys.iter().map(|&k| b.column(k).clone()).collect::<Vec<_>>()))
        .collect::<Result<_, _>>()?;
    let mut heap = BinaryHeap::with_capacity(runs.len());
    for (i, r) in rows.iter().enumerate() {
        heap.push(Reverse((r.row(0), i)));
    }
    let mut pos = vec![0usize; runs.len()];
    let refs: Vec<&RecordBatch> = runs.iter().collect();
    let mut out = Vec::new();
    let mut idx: Vec<(usize, usize)> = Vec::with_capacity(65536);
    while let Some(Reverse((_, i))) = heap.pop() {
        idx.push((i, pos[i]));
        pos[i] += 1;
        if pos[i] < runs[i].num_rows() {
            heap.push(Reverse((rows[i].row(pos[i]), i)));
        }
        if idx.len() == 65536 {
            out.push(interleave_record_batch(&refs, &idx)?);
            idx.clear();
        }
    }
    if !idx.is_empty() {
        out.push(interleave_record_batch(&refs, &idx)?);
    }
    Ok(out)
}

fn hour_props(rg_rows: usize, page_rows: usize, schema: &Schema) -> WriterProperties {
    let mut p = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(1).unwrap()))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_max_row_group_row_count(Some(rg_rows))
        .set_data_page_row_count_limit(page_rows)
        .set_write_batch_size(page_rows.min(8192))
        .set_statistics_truncate_length(Some(64))
        .set_sorting_columns(Some(vec![
            SortingColumn { column_idx: 0, descending: false, nulls_first: false },
            SortingColumn { column_idx: 1, descending: false, nulls_first: false },
            SortingColumn { column_idx: 4, descending: false, nulls_first: false },
        ]))
        .set_created_by("struct scratch compactor".into());
    for f in schema.fields() {
        let c = ColumnPath::from(f.name().as_str());
        let random = matches!(f.data_type(), DataType::FixedSizeBinary(_) | DataType::Float64 | DataType::Timestamp(..));
        if random {
            p = p.set_column_dictionary_enabled(c.clone(), false);
        }
        if matches!(f.data_type(), DataType::FixedSizeBinary(_)) {
            p = p.set_column_statistics_enabled(c, EnabledStatistics::None);
        }
    }
    p.build()
}

/// Columns that hold only nulls in the hour are left out of the hour file, as the writer does.
fn non_empty(batches: &[RecordBatch]) -> Vec<usize> {
    let s = batches[0].schema();
    (0..s.fields().len())
        .filter(|&i| batches.iter().any(|b| b.column(i).null_count() < b.num_rows()))
        .collect()
}

async fn cmd_compact(
    store: Arc<Counting>,
    container: &str,
    mpath: &str,
    hour_s: i64,
    out_prefix: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut m = Manifest::load(mpath);
    if hour_s % 3600 != 0 {
        return Err("hour start must be a multiple of 3600".into());
    }
    let (a, b) = (hour_s * S, (hour_s + 3600) * S);
    let inputs: Vec<Entry> = m.files.iter().filter(|e| e.kind == "10s" && e.start >= a && e.start < b).cloned().collect();
    if inputs.is_empty() {
        return Err("no 10 s files in that hour".into());
    }
    let rg_rows: usize = env("RG_ROWS").and_then(|v| v.parse().ok()).unwrap_or(128 * 1024);
    let page_rows: usize = env("PAGE_ROWS").and_then(|v| v.parse().ok()).unwrap_or(8192);
    let file_rows: usize = env("FILE_ROWS").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let idx_rg_rows: usize = env("INDEX_RG_ROWS").and_then(|v| v.parse().ok()).unwrap_or(16 * 1024);

    let c0 = store.c.snap();
    let (cpu0, _) = rusage();
    let t0 = Instant::now();
    let full_sort = env("COMPACT_SORT").as_deref() == Some("full");
    let ctx = session(store.clone(), container)?;
    let refs: Vec<&Entry> = inputs.iter().collect();
    register(&ctx, &store, container, &refs)?;
    let batches = if full_sort {
        ctx.sql("SELECT * FROM events ORDER BY \"ServiceName\", \"EncodingId\", \"Timestamp\"")
            .await?
            .collect()
            .await?
    } else {
        // Every batch the scan returns comes from one file and so is already sorted: merge them.
        let runs = ctx.sql("SELECT * FROM events").await?.collect().await?;
        merge_sorted(runs)?
    };
    let (cpu_read, _) = rusage();
    let t_read = t0.elapsed().as_secs_f64();

    let keep = non_empty(&batches);
    let full = batches[0].schema();
    let schema: SchemaRef = Arc::new(full.project(&keep)?);
    let tidx = full.index_of("TraceId")?;
    let sidx = full.index_of("ServiceName")?;
    let props = hour_props(rg_rows, page_rows, &schema);

    // Write hour files of up to file_rows rows; collect (TraceId, file, row) for the index.
    let mut index: Vec<([u8; 16], u32, u32)> = Vec::new();
    let mut outputs: Vec<Entry> = Vec::new();
    let mut file_no = 0u32;
    let mut writer: Option<(ArrowWriter<Vec<u8>>, u32, Option<String>, Option<String>, u64)> = None;
    let mut written_bytes = 0u64;
    let mut encode_cpu = 0.0;
    let mut upload_s = 0.0;
    let close = |w: (ArrowWriter<Vec<u8>>, u32, Option<String>, Option<String>, u64)| -> (Vec<u8>, u32, Option<String>, Option<String>, u64) {
        let (w, n, lo, hi, rows) = w;
        (w.into_inner().unwrap(), n, lo, hi, rows)
    };
    let mut finished: Vec<(Vec<u8>, u32, Option<String>, Option<String>, u64)> = Vec::new();
    for batch in &batches {
        let tid = batch.column(tidx).as_any().downcast_ref::<FixedSizeBinaryArray>().unwrap();
        let svc = batch.column(sidx).as_string::<i32>();
        let mut off = 0;
        while off < batch.num_rows() {
            if writer.as_ref().map(|w| w.4 as usize >= file_rows).unwrap_or(false) {
                finished.push(close(writer.take().unwrap()));
            }
            if writer.is_none() {
                let w = ArrowWriter::try_new(Vec::with_capacity(256 << 20), schema.clone(), Some(props.clone()))?;
                writer = Some((w, file_no, None, None, 0));
                file_no += 1;
            }
            let w = writer.as_mut().unwrap();
            let take = (batch.num_rows() - off).min(file_rows - w.4 as usize);
            let part = batch.slice(off, take).project(&keep)?;
            let (c1, _) = rusage();
            w.0.write(&part)?;
            encode_cpu += rusage().0 - c1;
            for r in off..off + take {
                let mut k = [0u8; 16];
                k.copy_from_slice(tid.value(r));
                index.push((k, w.1, (w.4 + (r - off) as u64) as u32));
            }
            let first = svc.value(off).to_string();
            let last = svc.value(off + take - 1).to_string();
            if w.2.is_none() {
                w.2 = Some(first);
            }
            w.3 = Some(last);
            w.4 += take as u64;
            off += take;
        }
    }
    if let Some(w) = writer.take() {
        let (c1, _) = rusage();
        let done = close(w);
        encode_cpu += rusage().0 - c1;
        finished.push(done);
    }
    let (cpu_write, _) = rusage();
    let dt = chrono::DateTime::from_timestamp(hour_s, 0).unwrap();
    let dir = format!("{}/dt={}/hour={}", out_prefix.trim_matches('/'), dt.format("%Y-%m-%d"), dt.format("%H"));
    let hour_files: Vec<String> = finished.iter().map(|f| format!("{dir}/{:020}-hour-{:04}.parquet", a, f.1)).collect();
    let t_up = Instant::now();
    for (f, name) in finished.iter().zip(&hour_files) {
        upload(&store, name, f.0.clone()).await?;
        written_bytes += f.0.len() as u64;
        outputs.push(Entry {
            path: name.clone(),
            size: f.0.len() as u64,
            start: a,
            end: b,
            kind: "hour".into(),
            rows: f.4,
            min_service: f.2.clone(),
            max_service: f.3.clone(),
        });
    }
    upload_s += t_up.elapsed().as_secs_f64();
    let (cpu_up, _) = rusage();

    // Trace index: (TraceId, file, row) sorted by TraceId, small row groups so the footer's
    // per-row-group min/max says which one to read.
    index.sort_unstable();
    let ischema = Arc::new(Schema::new(vec![
        Field::new("TraceId", DataType::FixedSizeBinary(16), false),
        Field::new("File", DataType::UInt32, false),
        Field::new("Row", DataType::UInt32, false),
    ]));
    let iprops = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(1).unwrap()))
        .set_max_row_group_row_count(Some(idx_rg_rows))
        .set_statistics_enabled(EnabledStatistics::Chunk)
        .set_column_dictionary_enabled(ColumnPath::from("TraceId"), false)
        .set_created_by("struct scratch trace index".into())
        .build();
    let mut iw = ArrowWriter::try_new(Vec::with_capacity(index.len() * 24), ischema.clone(), Some(iprops))?;
    for ch in index.chunks(64 * 1024) {
        let ids = FixedSizeBinaryArray::try_from_iter(ch.iter().map(|x| x.0))?;
        let files = UInt32Array::from_iter_values(ch.iter().map(|x| x.1));
        let rows = UInt32Array::from_iter_values(ch.iter().map(|x| x.2));
        iw.write(&RecordBatch::try_new(ischema.clone(), vec![Arc::new(ids) as ArrayRef, Arc::new(files), Arc::new(rows)])?)?;
    }
    let ibody = iw.into_inner()?;
    let (cpu_index, _) = rusage();
    let iname = format!("{dir}/{:020}-trace-index.parquet", a);
    let t_up = Instant::now();
    upload(&store, &iname, ibody.clone()).await?;
    upload_s += t_up.elapsed().as_secs_f64();
    let (cpu_end, _) = rusage();
    let rows: u64 = outputs.iter().map(|e| e.rows).sum();
    outputs.push(Entry {
        path: iname,
        size: ibody.len() as u64,
        start: a,
        end: b,
        kind: "trace-index".into(),
        rows: index.len() as u64,
        min_service: None,
        max_service: None,
    });
    let c1 = store.c.snap();
    let input_bytes: u64 = inputs.iter().map(|e| e.size).sum();
    println!(
        "{}",
        serde_json::json!({
            "hour": hour_s, "inputs": inputs.len(), "input_bytes": input_bytes, "rows": rows,
            "hour_files": hour_files.len(), "hour_bytes": written_bytes, "index_bytes": ibody.len(),
            "cpu_read_sort_s": cpu_read - cpu0, "cpu_encode_s": encode_cpu,
            "cpu_write_total_s": cpu_write - cpu_read, "cpu_upload_s": (cpu_up - cpu_write) + (cpu_end - cpu_index),
            "cpu_index_s": cpu_index - cpu_up, "cpu_total_s": cpu_end - cpu0,
            "wall_s": t0.elapsed().as_secs_f64(), "read_wall_s": t_read, "upload_wall_s": upload_s,
            "get": c1[0] - c0[0], "head": c1[1] - c0[1], "list": c1[2] - c0[2], "put": c1[3] - c0[3],
            "get_bytes": c1[4] - c0[4],
            "us_per_event": (cpu_end - cpu0) * 1e6 / rows as f64,
        })
    );
    m.files.extend(outputs);
    m.save(mpath);
    Ok(())
}

/// Uploads in 32 MiB blocks (one request each, plus the commit), or one request when smaller.
async fn upload(store: &Arc<Counting>, name: &str, body: Vec<u8>) -> Result<(), Box<dyn std::error::Error>> {
    const BLOCK: usize = 32 << 20;
    let p = Path::from(name);
    if body.len() <= BLOCK {
        store.put(&p, PutPayload::from(body)).await?;
        return Ok(());
    }
    let mut up = store.put_multipart(&p).await?;
    for ch in body.chunks(BLOCK) {
        store.c.put.fetch_add(1, Relaxed);
        up.put_part(PutPayload::from(bytes::Bytes::copy_from_slice(ch))).await?;
    }
    store.c.put.fetch_add(1, Relaxed);
    up.complete().await?;
    Ok(())
}

// ---------------------------------------------------------------- trace lookup through the index

struct TraceIndex {
    /// Per hour index file: its entry, footer and per-row-group TraceId (min, max).
    hours: HashMap<String, (ArrowReaderMetadata, Vec<(Vec<u8>, Vec<u8>)>)>,
    data_meta: HashMap<String, ArrowReaderMetadata>,
}

fn reader(store: &Arc<Counting>, e: &Entry) -> ParquetObjectReader {
    ParquetObjectReader::new(store.clone() as Arc<dyn ObjectStore>, Path::from(e.path.as_str()))
        .with_file_size(e.size)
        .with_footer_size_hint(64 * 1024)
}

async fn load_meta(store: &Arc<Counting>, e: &Entry, page_index: bool) -> Result<ArrowReaderMetadata, Box<dyn std::error::Error>> {
    let mut r = reader(store, e);
    Ok(ArrowReaderMetadata::load_async(&mut r, ArrowReaderOptions::new().with_page_index_policy(page_index.into())).await?)
}

/// Finds the rows of one trace in compacted hours via the hour indexes. Returns batches and the
/// number of hours searched.
async fn trace_lookup(
    store: &Arc<Counting>,
    m: &Manifest,
    cache: &mut TraceIndex,
    id: &[u8],
) -> Result<(Vec<RecordBatch>, usize), Box<dyn std::error::Error>> {
    let idx: Vec<&Entry> = m.files.iter().filter(|e| e.kind == "trace-index").collect();
    // Footers of all hours, in parallel (cached after the first lookup).
    let missing: Vec<&Entry> = idx.iter().copied().filter(|e| !cache.hours.contains_key(&e.path)).collect();
    let loaded = futures::stream::iter(missing.into_iter().map(|e| async move {
        let md = load_meta(store, e, false).await?;
        let ranges: Vec<(Vec<u8>, Vec<u8>)> = md
            .metadata()
            .row_groups()
            .iter()
            .map(|rg| match rg.column(0).statistics() {
                Some(Statistics::FixedLenByteArray(s)) => (
                    s.min_bytes_opt().unwrap_or(&[]).to_vec(),
                    s.max_bytes_opt().unwrap_or(&[]).to_vec(),
                ),
                _ => (vec![], vec![0xff; 16]),
            })
            .collect();
        Ok::<_, Box<dyn std::error::Error>>((e.path.clone(), (md, ranges)))
    }))
    .buffer_unordered(32)
    .try_collect::<Vec<_>>()
    .await?;
    cache.hours.extend(loaded);

    // Round 1: in every hour, read the one index row group whose range holds the id.
    let mut probes = Vec::new();
    for e in &idx {
        let (md, ranges) = &cache.hours[&e.path];
        for (g, (lo, hi)) in ranges.iter().enumerate() {
            if lo.as_slice() <= id && id <= hi.as_slice() {
                probes.push(((*e).clone(), md.clone(), g));
            }
        }
    }
    let hits: Vec<(Entry, u32, u32)> = futures::stream::iter(probes.into_iter().map(|(e, md, g)| async move {
        let b = ParquetRecordBatchStreamBuilder::new_with_metadata(reader(store, &e), md)
            .with_row_groups(vec![g])
            .with_batch_size(64 * 1024)
            .build()?;
        let batches: Vec<RecordBatch> = b.try_collect().await?;
        let mut out = Vec::new();
        for bt in batches {
            let ids = bt.column(0).as_any().downcast_ref::<FixedSizeBinaryArray>().unwrap();
            let f = bt.column(1).as_primitive::<UInt32Type>();
            let r = bt.column(2).as_primitive::<UInt32Type>();
            for i in 0..bt.num_rows() {
                if ids.value(i) == id {
                    out.push((e.clone(), f.value(i), r.value(i)));
                }
            }
        }
        Ok::<_, Box<dyn std::error::Error>>(out)
    }))
    .buffer_unordered(32)
    .try_collect::<Vec<_>>()
    .await?
    .into_iter()
    .flatten()
    .collect();

    // Round 2: read just those rows from the hour files (one page per column).
    let mut by_file: BTreeMap<String, (Entry, Vec<u32>)> = BTreeMap::new();
    for (ie, f, r) in hits {
        let name = format!("{}-hour-{:04}.parquet", ie.path.trim_end_matches("-trace-index.parquet"), f);
        let de = m.files.iter().find(|e| e.path == name).ok_or("hour file missing from list")?.clone();
        by_file.entry(name).or_insert((de, vec![])).1.push(r);
    }
    for (name, (de, _)) in &by_file {
        if !cache.data_meta.contains_key(name) {
            let md = load_meta(store, de, true).await?;
            cache.data_meta.insert(name.clone(), md);
        }
    }
    let out: Vec<Vec<RecordBatch>> = futures::stream::iter(by_file.into_iter().map(|(name, (de, mut rows))| {
        let md = cache.data_meta[&name].clone();
        async move {
            rows.sort_unstable();
            let rgs = md.metadata().row_groups();
            let mut starts = Vec::with_capacity(rgs.len());
            let mut acc = 0u64;
            for g in rgs {
                starts.push(acc);
                acc += g.num_rows() as u64;
            }
            let mut want: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
            for r in rows {
                let g = starts.partition_point(|s| *s <= r as u64) - 1;
                want.entry(g).or_default().push(r as u64 - starts[g]);
            }
            let groups: Vec<usize> = want.keys().copied().collect();
            let mut sel = Vec::new();
            for g in &groups {
                let mut pos = 0u64;
                for &r in &want[g] {
                    if r > pos {
                        sel.push(RowSelector::skip((r - pos) as usize));
                    }
                    sel.push(RowSelector::select(1));
                    pos = r + 1;
                }
                let n = rgs[*g].num_rows() as u64;
                if n > pos {
                    sel.push(RowSelector::skip((n - pos) as usize));
                }
            }
            let b = ParquetRecordBatchStreamBuilder::new_with_metadata(reader(store, &de), md.clone())
                .with_row_groups(groups)
                .with_row_selection(RowSelection::from(sel))
                .with_projection(ProjectionMask::all())
                .build()?;
            let batches: Vec<RecordBatch> = b.try_collect().await?;
            Ok::<_, Box<dyn std::error::Error>>(batches)
        }
    }))
    .buffer_unordered(32)
    .try_collect()
    .await?;
    // Present rows with the table's columns, as DataFusion does for the other layouts.
    let table = Arc::new(schema());
    let mut fixed = Vec::new();
    for b in out.into_iter().flatten() {
        let cols: Vec<ArrayRef> = table
            .fields()
            .iter()
            .map(|f| match b.schema().index_of(f.name()) {
                Ok(i) => datafusion::arrow::compute::cast(b.column(i), f.data_type()).unwrap(),
                Err(_) => datafusion::arrow::array::new_null_array(f.data_type(), b.num_rows()),
            })
            .collect();
        let loose = Arc::new(Schema::new(table.fields().iter().map(|f| f.as_ref().clone().with_nullable(true)).collect::<Vec<_>>()));
        fixed.push(RecordBatch::try_new(loose, cols)?);
    }
    Ok((fixed, idx.len()))
}

// ---------------------------------------------------------------- monitor engine

/// Per file, the monitor's partial result for each (service, 10 s bucket): (count, big).
type Partials = BTreeMap<(String, i64), (i64, i64)>;

#[derive(Default)]
struct Monitor {
    per_file: HashMap<String, Partials>,
}

// ---------------------------------------------------------------- query driver

#[derive(Deserialize)]
struct Job {
    name: String,
    rep: i64,
    #[serde(default)]
    sql: Option<String>,
    #[serde(default)]
    window: Option<[i64; 2]>,
    #[serde(default)]
    sleep_ms: Option<u64>,
    #[serde(default)]
    layout: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    trace: Option<String>,
    #[serde(default)]
    service: Option<String>,
}

async fn cmd_query(store: Arc<Counting>, container: &str, mpath: &str, jobs: &str) -> Result<(), Box<dyn std::error::Error>> {
    let m = Manifest::load(mpath);
    let ctx = session(store.clone(), container)?;
    let mut tcache = TraceIndex { hours: HashMap::new(), data_meta: HashMap::new() };
    let mut mon = Monitor::default();
    let text = std::fs::read_to_string(jobs)?;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let j: Job = serde_json::from_str(line)?;
        if let Some(ms) = j.sleep_ms {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        let layout = j.layout.clone().unwrap_or_else(|| "hour".into());
        let kind = j.kind.clone().unwrap_or_else(|| "sql".into());
        let before = store.c.snap();
        let (cpu0, _) = rusage();
        let t = Instant::now();
        let mut extra = serde_json::json!({});
        let res: Result<Vec<RecordBatch>, Box<dyn std::error::Error>> = async {
            match kind.as_str() {
                "sql" => {
                    let (a, b) = j.window.map(|w| (w[0], w[1])).unwrap_or((i64::MIN, i64::MAX));
                    let files = m.pick(&layout, a, b, j.service.as_deref());
                    extra["files"] = files.len().into();
                    register(&ctx, &store, container, &files)?;
                    Ok(ctx.sql(j.sql.as_deref().unwrap()).await?.collect().await?)
                }
                "trace" => {
                    let id = hex_decode(j.trace.as_deref().unwrap());
                    let (mut batches, hours) = trace_lookup(&store, &m, &mut tcache, &id).await?;
                    // Hours not compacted yet (the open hour): DataFusion over their 10 s files,
                    // with the files' TraceId bloom filters if they carry them.
                    let open: Vec<&Entry> = m.pick("hour", i64::MIN, i64::MAX, None).into_iter().filter(|e| e.kind == "10s").collect();
                    extra["indexed_hours"] = hours.into();
                    extra["open_files"] = open.len().into();
                    let mid = store.c.snap();
                    extra["index_get"] = (mid[0] - before[0]).into();
                    if !open.is_empty() && env("TRACE_SKIP_OPEN").as_deref() != Some("1") {
                        register(&ctx, &store, container, &open)?;
                        let sql = format!(
                            "SELECT * FROM events WHERE \"TraceId\" = arrow_cast(X'{}', 'FixedSizeBinary(16)')",
                            j.trace.as_deref().unwrap()
                        );
                        let ob = ctx.sql(&sql).await?.collect().await?;
                        extra["open_rows"] = ob.iter().map(|b| b.num_rows()).sum::<usize>().into();
                        batches.extend(ob);
                    }
                    extra["index_rows"] = batches.iter().map(|b| b.num_rows()).sum::<usize>().into();
                    Ok(batches)
                }
                "monitor" => {
                    let w = j.window.unwrap();
                    let files = m.pick("10s", w[0], w[1], None);
                    let new: Vec<&Entry> = files.iter().copied().filter(|e| !mon.per_file.contains_key(&e.path)).collect();
                    extra["files"] = files.len().into();
                    extra["new_files"] = new.len().into();
                    // Each new file is read once, alone, and its partial result kept.
                    for e in &new {
                        register(&ctx, &store, container, &[*e])?;
                        let sql = "SELECT \"ServiceName\" AS s, CAST(date_bin(INTERVAL '10 seconds', \"Timestamp\") AS BIGINT) AS b, \
                                   count(*) AS c, count(*) FILTER (WHERE \"Int1\" > 90000) AS big FROM events GROUP BY 1, 2";
                        let parts = ctx.sql(sql).await?.collect().await?;
                        let slot = mon.per_file.entry(e.path.clone()).or_default();
                        for bt in &parts {
                            let s = bt.column(0).as_string::<i32>();
                            let b = bt.column(1).as_primitive::<datafusion::arrow::datatypes::Int64Type>();
                            let c = bt.column(2).as_primitive::<datafusion::arrow::datatypes::Int64Type>();
                            let g = bt.column(3).as_primitive::<datafusion::arrow::datatypes::Int64Type>();
                            for i in 0..bt.num_rows() {
                                let v = slot.entry((s.value(i).to_string(), b.value(i))).or_default();
                                v.0 += c.value(i);
                                v.1 += g.value(i);
                            }
                        }
                    }
                    // Forget files that left the window.
                    let keep: std::collections::HashSet<&str> = files.iter().map(|e| e.path.as_str()).collect();
                    mon.per_file.retain(|k, _| keep.contains(k.as_str()));
                    let mut tot: BTreeMap<String, (i64, i64)> = BTreeMap::new();
                    for p in mon.per_file.values() {
                        for ((s, b), (c, g)) in p {
                            if *b >= w[0] && *b < w[1] {
                                let e = tot.entry(s.clone()).or_default();
                                e.0 += c;
                                e.1 += g;
                            }
                        }
                    }
                    let sch = Arc::new(Schema::new(vec![
                        Field::new("ServiceName", DataType::Utf8, false),
                        Field::new("c", DataType::Int64, false),
                        Field::new("big", DataType::Int64, false),
                    ]));
                    let names = StringArray::from_iter_values(tot.keys());
                    let cs = datafusion::arrow::array::Int64Array::from_iter_values(tot.values().map(|v| v.0));
                    let bs = datafusion::arrow::array::Int64Array::from_iter_values(tot.values().map(|v| v.1));
                    Ok(vec![RecordBatch::try_new(sch, vec![Arc::new(names), Arc::new(cs), Arc::new(bs)])?])
                }
                k => Err(format!("kind {k}").into()),
            }
        }
        .await;
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let (cpu1, rss) = rusage();
        let after = store.c.snap();
        let digest = match &res {
            Ok(b) => {
                use std::hash::{Hash, Hasher};
                let mut lines: Vec<String> = pretty_format_batches(b).map(|s| s.to_string()).unwrap_or_default().lines().filter(|l| l.starts_with('|')).skip(1).map(String::from).collect();
                lines.sort();
                let mut h = std::collections::hash_map::DefaultHasher::new();
                lines.hash(&mut h);
                format!("{:016x}", h.finish())
            }
            Err(_) => String::new(),
        };
        let (rows, preview) = match &res {
            Ok(b) => {
                let n: usize = b.iter().map(|x| x.num_rows()).sum();
                let p = if kind == "trace" { String::new() } else { pretty_format_batches(b).map(|s| s.to_string()).unwrap_or_default() };
                (n as i64, p.lines().take(12).collect::<Vec<_>>().join("\n"))
            }
            Err(e) => (-1, format!("ERROR {e}")),
        };
        println!(
            "{}",
            serde_json::json!({
                "name": j.name, "rep": j.rep, "layout": layout, "kind": kind, "ms": ms, "rows": rows,
                "get": after[0] - before[0], "head": after[1] - before[1], "list_calls": after[2] - before[2],
                "bytes": after[4] - before[4], "cpu_s": cpu1 - cpu0, "peak_rss_kb": rss,
                "preview": preview, "extra": extra, "digest": digest,
            })
        );
    }
    Ok(())
}

fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// Rewrites each 10 s file with one row group per service and page statistics, to separate what
/// the sort-aware layout gains from what merging files into hours gains.
async fn cmd_rewrite(store: Arc<Counting>, mpath: &str, out_prefix: &str, out_manifest: &str) -> Result<(), Box<dyn std::error::Error>> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let m = Manifest::load(mpath);
    let inputs: Vec<Entry> = m.files.iter().filter(|e| e.kind == "10s").cloned().collect();
    let (cpu0, _) = rusage();
    let out: Vec<Entry> = futures::stream::iter(inputs.into_iter().map(|e| {
        let store = store.clone();
        let out_prefix = out_prefix.to_string();
        async move {
            let body = store.get(&Path::from(e.path.as_str())).await?.bytes().await?;
            let (bytes, rows) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, u64), String> {
                let rd = ParquetRecordBatchReaderBuilder::try_new(body).map_err(|x| x.to_string())?.with_batch_size(1 << 20).build().map_err(|x| x.to_string())?;
                let batches: Vec<RecordBatch> = rd.collect::<Result<_, _>>().map_err(|x| x.to_string())?;
                let sch = batches[0].schema();
                let props = hour_props(1 << 20, 8192, &sch);
                let mut w = ArrowWriter::try_new(Vec::new(), sch.clone(), Some(props)).map_err(|x| x.to_string())?;
                let si = sch.index_of("ServiceName").map_err(|x| x.to_string())?;
                let mut rows = 0u64;
                for b in &batches {
                    let svc = b.column(si).as_string::<i32>();
                    let mut start = 0;
                    for i in 1..=b.num_rows() {
                        if i == b.num_rows() || svc.value(i) != svc.value(start) {
                            w.write(&b.slice(start, i - start)).map_err(|x| x.to_string())?;
                            w.flush().map_err(|x| x.to_string())?;
                            start = i;
                        }
                    }
                    rows += b.num_rows() as u64;
                }
                Ok((w.into_inner().map_err(|x| x.to_string())?, rows))
            })
            .await??;
            let path = format!("{}/{}", out_prefix.trim_matches('/'), e.path.splitn(2, '/').nth(1).unwrap());
            let size = bytes.len() as u64;
            store.put(&Path::from(path.as_str()), PutPayload::from(bytes)).await?;
            Ok::<_, Box<dyn std::error::Error>>(Entry { path, size, rows, ..e })
        }
    }))
    .buffer_unordered(16)
    .try_collect()
    .await?;
    let mut nm = Manifest { files: out };
    nm.files.sort_by_key(|e| e.start);
    let bytes: u64 = nm.files.iter().map(|e| e.size).sum();
    let rows: u64 = nm.files.iter().map(|e| e.rows).sum();
    println!("{}", serde_json::json!({"files": nm.files.len(), "bytes": bytes, "rows": rows, "cpu_s": rusage().0 - cpu0}));
    nm.save(out_manifest);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let inner = build_store(&a[2])?;
    let c = Arc::new(Counts::default());
    let store = Arc::new(Counting { inner: inner.clone(), c, selected: Mutex::new(None) });
    match a[1].as_str() {
        "manifest" => cmd_manifest(inner, &a[3], &a[4]).await,
        "compact" => cmd_compact(store, &a[2], &a[3], a[4].parse()?, &a[5]).await,
        "query" => cmd_query(store, &a[2], &a[3], &a[4]).await,
        "rewrite" => cmd_rewrite(store, &a[3], &a[4], &a[5]).await,
        x => Err(format!("unknown command {x}").into()),
    }
}
