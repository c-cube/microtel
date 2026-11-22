use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamilyDescriptor, DB, DBCompressionType, Direction,
    IteratorMode, MergeOperands, Options, WriteBatch,
};
use time::Date;

use crate::keys;

/// `spans_by_trace` key: `date | trace_id | span_id` -> `SpanEnvelope`.
pub const CF_SPAN_TRACE: &str = "spans_by_trace";
/// `spans_by_time` key: `date | start_ns | trace_id` -> packed span ids (merged).
pub const CF_SPAN_TIME: &str = "spans_by_time";
/// `resources` key: `blake3(resource proto)[..16]` -> raw `Resource` proto.
pub const CF_RESOURCES: &str = "resources";
/// `scopes` key: `blake3(scope proto)[..16]` -> raw `InstrumentationScope` proto.
const CF_SCOPES: &str = "scopes";
/// `series` key: `varint name_len | name | attr_hash(16)` -> `AttrSet` proto.
pub const CF_SERIES: &str = "series";
/// `points` key: `series prefix | date | time_ns` -> raw `NumberDataPoint` proto.
pub const CF_POINTS: &str = "points";
/// `histograms` key: same layout as `points`; value is a raw `HistogramDataPoint`
/// or `ExponentialHistogramDataPoint` proto, disambiguated by the series kind.
pub const CF_HISTOGRAMS: &str = "histograms";

const ALL_CFS: [&str; 8] = [
    "default",
    CF_SPAN_TRACE,
    CF_SPAN_TIME,
    CF_RESOURCES,
    CF_SCOPES,
    CF_SERIES,
    CF_POINTS,
    CF_HISTOGRAMS,
];

/// Column families that hold the bulk rows; the rest are small metadata maps.
const DATA_CFS: [&str; 4] = [CF_SPAN_TRACE, CF_SPAN_TIME, CF_POINTS, CF_HISTOGRAMS];

/// Memory budget, sized so the server fits a 50 MiB container: RocksDB ignores
/// cgroup limits, so these constants are the ceiling. Block cache is shared by
/// every column family and also holds the indexes and filters.
const BLOCK_CACHE_BYTES: usize = 8 * 1024 * 1024;
const DATA_WRITE_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const META_WRITE_BUFFER_BYTES: usize = 1024 * 1024;
/// Ceiling on all memtables together, so the per-CF buffers above cannot add up.
const DB_WRITE_BUFFER_BYTES: usize = 12 * 1024 * 1024;
const MAX_TOTAL_WAL_BYTES: u64 = 64 * 1024 * 1024;
/// Flushes, compactions and the purge's range deletes run on separate threads.
const MAX_BACKGROUND_JOBS: i32 = 2;

/// rocksdb 0.23 does not re-export a Result alias.
pub type DbResult<T> = std::result::Result<T, rocksdb::Error>;

/// Row inserted into both span column families.
pub struct SpanRow {
    /// YYYYMMDD date prefix shared by both indexes.
    pub ymd: u32,
    pub trace_id: Vec<u8>,
    pub span_id: Vec<u8>,
    pub start_ns: u64,
    pub envelope: Vec<u8>,
}

pub struct SpanBatch {
    /// Content-addressed `resources` rows: hash -> encoded `Resource`.
    pub resources: Vec<([u8; keys::HASH_LEN], Vec<u8>)>,
    /// Content-addressed `scopes` rows: hash -> encoded `InstrumentationScope`.
    pub scopes: Vec<([u8; keys::HASH_LEN], Vec<u8>)>,
    pub spans: Vec<SpanRow>,
}

/// Row inserted into `points`.
pub struct PointRow {
    /// Shared with every other point of the series.
    pub name: Arc<str>,
    pub attr_hash: [u8; keys::HASH_LEN],
    /// YYYYMMDD date prefix for purge.
    pub ymd: u32,
    pub time_ns: u64,
    /// Encoded `NumberDataPoint`.
    pub value: Vec<u8>,
}

/// Row inserted into `series`: metric identity -> encoded `AttrSet`.
pub struct SeriesRow {
    pub name: String,
    pub attr_hash: [u8; keys::HASH_LEN],
    pub value: Vec<u8>,
}

/// Row inserted into `histograms`; same key layout as [`PointRow`].
pub struct HistRow {
    /// Shared with every other point of the series.
    pub name: Arc<str>,
    pub attr_hash: [u8; keys::HASH_LEN],
    /// YYYYMMDD date prefix for purge.
    pub ymd: u32,
    pub time_ns: u64,
    /// Encoded `HistogramDataPoint` or `ExponentialHistogramDataPoint`.
    pub value: Vec<u8>,
}

pub struct MetricBatch {
    /// Content-addressed `resources` rows: hash -> encoded `Resource`.
    pub resources: Vec<([u8; keys::HASH_LEN], Vec<u8>)>,
    pub series: Vec<SeriesRow>,
    pub points: Vec<PointRow>,
    pub histograms: Vec<HistRow>,
}

/// Union of packed span-id lists, the `spans_by_time` merge operator.
///
/// Unresolved merge operands stay on disk until a read or compaction, so any
/// reader that opens the DB without `Store::open` must register this operator.
pub fn union_span_ids(
    _key: &[u8],
    existing: Option<&[u8]>,
    operands: &MergeOperands,
) -> Option<Vec<u8>> {
    let mut ids: Vec<&[u8]> = Vec::new();
    let mut seen: HashSet<&[u8]> = HashSet::new();
    for value in existing.into_iter().chain(operands.iter()) {
        let parsed = keys::parse_span_ids(value)?;
        for id in parsed {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    Some(keys::span_time_value(ids))
}

pub struct Store {
    db: DB,
}

impl Store {
    pub fn open(dir: &Path) -> DbResult<Store> {
        let cache = Cache::new_lru_cache(BLOCK_CACHE_BYTES);
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);
        opts.set_compression_type(DBCompressionType::Zstd);
        opts.set_bottommost_compression_type(DBCompressionType::Zstd);
        // reads are almost all hits (resources, scopes, series, envelopes)
        opts.set_optimize_filters_for_hits(true);
        // the purge range-deletes whole date prefixes; keep levels proportional
        opts.set_level_compaction_dynamic_level_bytes(true);
        opts.set_max_background_jobs(MAX_BACKGROUND_JOBS);
        opts.set_db_write_buffer_size(DB_WRITE_BUFFER_BYTES);
        opts.set_max_total_wal_size(MAX_TOTAL_WAL_BYTES);
        let mut table = BlockBasedOptions::default();
        table.set_bloom_filter(10.0, false);
        table.set_block_cache(&cache);
        table.set_cache_index_and_filter_blocks(true);
        table.set_pin_l0_filter_and_index_blocks_in_cache(true);
        opts.set_block_based_table_factory(&table);
        let cfs: Vec<_> = ALL_CFS
            .iter()
            .map(|name| {
                let mut cf_opts = opts.clone();
                cf_opts.set_write_buffer_size(if DATA_CFS.contains(name) {
                    DATA_WRITE_BUFFER_BYTES
                } else {
                    META_WRITE_BUFFER_BYTES
                });
                if *name == CF_SPAN_TIME {
                    cf_opts.set_merge_operator_associative("span_id_union", union_span_ids);
                }
                ColumnFamilyDescriptor::new(*name, cf_opts)
            })
            .collect();
        let db = DB::open_cf_descriptors(&opts, dir, cfs)?;
        Ok(Store { db })
    }

    fn cf(&self, name: &str) -> &rocksdb::ColumnFamily {
        self.db.cf_handle(name).expect("column family exists")
    }

    pub fn count(&self, cf: &str) -> DbResult<usize> {
        let cf = self.cf(cf);
        Ok(self
            .db
            .iterator_cf(cf, IteratorMode::Start)
            .filter_map(Result::ok)
            .count())
    }

    /// `rocksdb.estimate-num-keys` per data CF, surfaced on `/stats`.
    pub fn estimate_rows(&self) -> Vec<(&'static str, u64)> {
        [
            CF_SPAN_TRACE,
            CF_SPAN_TIME,
            CF_RESOURCES,
            CF_SCOPES,
            CF_SERIES,
            CF_POINTS,
            CF_HISTOGRAMS,
        ]
        .iter()
        .filter_map(|cf| {
            self.db
                .property_int_value_cf(self.cf(cf), "rocksdb.estimate-num-keys")
                .ok()
                .flatten()
                .map(|rows| (*cf, rows))
        })
        .collect()
    }

    pub fn get(&self, cf: &str, key: &[u8]) -> DbResult<Option<Vec<u8>>> {
        self.db.get_cf(self.cf(cf), key)
    }

    /// Batched point lookups in one column family, in key order; errors read as misses.
    pub fn multi_get(&self, cf: &str, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        let cf = self.cf(cf);
        self.db
            .multi_get_cf(keys.iter().map(|key| (cf, key)))
            .into_iter()
            .map(|value| value.ok().flatten())
            .collect()
    }

    /// Forward iterator starting at `start`; callers stop by dropping it once
    /// their range ends. Corrupt rows end the stream (same as `count`).
    pub fn scan_from(
        &self,
        cf: &str,
        start: &[u8],
    ) -> impl Iterator<Item = (Box<[u8]>, Box<[u8]>)> + '_ {
        self.db
            .iterator_cf(self.cf(cf), IteratorMode::From(start, Direction::Forward))
            .map_while(Result::ok)
    }

    pub fn apply_traces(&self, batch: &SpanBatch) -> DbResult<()> {
        let cf_res = self.cf(CF_RESOURCES);
        let cf_scope = self.cf(CF_SCOPES);
        let cf_trace = self.cf(CF_SPAN_TRACE);
        let cf_time = self.cf(CF_SPAN_TIME);
        let mut wb = WriteBatch::default();
        // content-addressed shared rows: insert only when absent
        for (hash, bytes) in &batch.resources {
            if self.db.get_cf(cf_res, hash.as_slice())?.is_none() {
                wb.put_cf(cf_res, hash.as_slice(), bytes.as_slice());
            }
        }
        for (hash, bytes) in &batch.scopes {
            if self.db.get_cf(cf_scope, hash.as_slice())?.is_none() {
                wb.put_cf(cf_scope, hash.as_slice(), bytes.as_slice());
            }
        }
        for s in &batch.spans {
            wb.put_cf(
                cf_trace,
                keys::span_trace_key(s.ymd, &s.trace_id, &s.span_id),
                s.envelope.as_slice(),
            );
        }
        // one merge per row: the operator unions ids, so colliding spans accumulate and
        // re-exports stay idempotent without a read-modify-write
        let mut time_rows: BTreeMap<Vec<u8>, Vec<&[u8]>> = BTreeMap::new();
        for s in &batch.spans {
            let ids = time_rows
                .entry(keys::span_time_key(s.ymd, s.start_ns, &s.trace_id))
                .or_default();
            if !ids.contains(&s.span_id.as_slice()) {
                ids.push(&s.span_id);
            }
        }
        for (key, ids) in &time_rows {
            wb.merge_cf(
                cf_time,
                key.as_slice(),
                keys::span_time_value(ids.iter().copied()),
            );
        }
        self.db.write(wb)
    }

    pub fn apply_metrics(&self, batch: &MetricBatch) -> DbResult<()> {
        let cf_res = self.cf(CF_RESOURCES);
        let cf_series = self.cf(CF_SERIES);
        let cf_points = self.cf(CF_POINTS);
        let cf_hists = self.cf(CF_HISTOGRAMS);
        let mut wb = WriteBatch::default();
        // content-addressed shared rows: insert only when absent
        for (hash, bytes) in &batch.resources {
            if self.db.get_cf(cf_res, hash.as_slice())?.is_none() {
                wb.put_cf(cf_res, hash.as_slice(), bytes.as_slice());
            }
        }
        for s in &batch.series {
            let key = keys::series_prefix(&s.name, &s.attr_hash);
            if self.db.get_cf(cf_series, key.as_slice())?.is_none() {
                wb.put_cf(cf_series, key.as_slice(), s.value.as_slice());
            }
        }
        for p in &batch.points {
            wb.put_cf(
                cf_points,
                keys::point_key(&p.name, &p.attr_hash, p.ymd, p.time_ns),
                p.value.as_slice(),
            );
        }
        for h in &batch.histograms {
            wb.put_cf(
                cf_hists,
                keys::point_key(&h.name, &h.attr_hash, h.ymd, h.time_ns),
                h.value.as_slice(),
            );
        }
        self.db.write(wb)
    }

    /// Delete rows dated strictly before `cutoff`; drop series left with no
    /// rows in either `points` or `histograms`.
    pub fn purge_before(&self, cutoff: Date) -> DbResult<()> {
        let to = keys::ymd_of(cutoff).to_be_bytes();
        self.db
            .delete_range_cf(&self.cf(CF_SPAN_TRACE), &[] as &[u8], &to)?;
        self.db
            .delete_range_cf(&self.cf(CF_SPAN_TIME), &[] as &[u8], &to)?;
        // points and histograms are nested under series prefixes; range-delete
        // each prefix below the cutoff date
        let mut seen = HashSet::new();
        let mut prefixes: Vec<Vec<u8>> = Vec::new();
        for cf in [CF_POINTS, CF_HISTOGRAMS] {
            let iter = self.db.iterator_cf(self.cf(cf), IteratorMode::Start);
            for kv in iter {
                let (k, _) = kv?;
                if let Some(end) = keys::series_prefix_len(&k)
                    && seen.insert(k[..end].to_vec())
                {
                    prefixes.push(k[..end].to_vec());
                }
            }
        }
        for pfx in &prefixes {
            let mut from = pfx.clone();
            from.extend_from_slice(&[0u8; 4]);
            let mut to_p = pfx.clone();
            to_p.extend_from_slice(&to);
            self.db.delete_range_cf(&self.cf(CF_POINTS), &from, &to_p)?;
            self.db
                .delete_range_cf(&self.cf(CF_HISTOGRAMS), &from, &to_p)?;
        }
        let cf_series = self.cf(CF_SERIES);
        let cf_points = self.cf(CF_POINTS);
        let cf_hists = self.cf(CF_HISTOGRAMS);
        let mut wb = WriteBatch::default();
        for pfx in &prefixes {
            if self.prefix_empty(cf_points, pfx)? && self.prefix_empty(cf_hists, pfx)? {
                wb.delete_cf(cf_series, pfx.as_slice());
            }
        }
        self.db.write(wb)
    }

    /// True when no key with this prefix remains in the column family.
    fn prefix_empty(&self, cf: &rocksdb::ColumnFamily, pfx: &[u8]) -> DbResult<bool> {
        Ok(
            match self
                .db
                .iterator_cf(cf, IteratorMode::From(pfx, Direction::Forward))
                .next()
            {
                Some(Ok((key, _))) => !key.starts_with(pfx),
                _ => true,
            },
        )
    }
}
