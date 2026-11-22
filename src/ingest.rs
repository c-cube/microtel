use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use prost::Message;
use tokio::sync::mpsc;

use crate::keys;
use crate::pipeline::Pipeline;
use crate::proto::{
    AggregationTemporality as TemporalityKind, AttrSet, Data, ExportMetricsServiceRequest,
    ExportTraceServiceRequest, MetricKind, NumberDataPoint, SpanEnvelope, Temporality, hash_bytes,
    hash16, identity_fields, resource_field,
};
use crate::stats::{Endpoint, Stats};
use crate::store::{HistRow, MetricBatch, PointRow, SeriesRow, SpanBatch, SpanRow};

pub struct App {
    pub traces: Pipeline<SpanBatch>,
    pub metrics: Pipeline<MetricBatch>,
    pub stats: Arc<Stats>,
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/traces", post(traces))
        .route("/v1/metrics", post(metrics))
        .route("/v1/logs", any(logs))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(app)
}

async fn traces(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let resp = traces_inner(&app, &headers, body).await;
    app.stats.request(Endpoint::Traces, resp.status().as_u16());
    resp
}

async fn traces_inner(app: &App, headers: &HeaderMap, body: Bytes) -> Response {
    if let Some(resp) = check_content_type(headers) {
        return resp;
    }
    let raw = match decompress(headers, &body) {
        Ok(raw) => raw,
        Err(_) => return bad_request("invalid gzip body"),
    };
    let req = match ExportTraceServiceRequest::decode(raw.as_ref()) {
        Ok(req) => req,
        Err(_) => return bad_request("unparseable protobuf"),
    };
    let mut batch = SpanBatch {
        resources: Vec::new(),
        scopes: Vec::new(),
        spans: Vec::new(),
    };
    let mut res_rows: HashMap<[u8; keys::HASH_LEN], Vec<u8>> = HashMap::new();
    let mut scope_rows: HashMap<[u8; keys::HASH_LEN], Vec<u8>> = HashMap::new();
    let mut seen = 0u64;
    let mut invalid = 0u64;
    for rs in req.resource_spans {
        let resource = rs.resource.unwrap_or_default();
        let rh = hash16(&resource);
        res_rows
            .entry(rh)
            .or_insert_with(|| resource.encode_to_vec());
        for ss in rs.scope_spans {
            let scope = ss.scope.unwrap_or_default();
            let sh = hash16(&scope);
            scope_rows
                .entry(sh)
                .or_insert_with(|| scope.encode_to_vec());
            for span in ss.spans {
                seen += 1;
                // OTLP: ids of any other length or all zeroes are invalid
                let zero = |b: &Vec<u8>| b.iter().all(|&x| x == 0);
                if span.trace_id.len() != keys::TRACE_ID_LEN
                    || span.span_id.len() != keys::SPAN_ID_LEN
                    || zero(&span.trace_id)
                    || zero(&span.span_id)
                {
                    log::warn!("dropping span with invalid ids");
                    invalid += 1;
                    continue;
                }
                let trace_id = span.trace_id.clone();
                let span_id = span.span_id.clone();
                let start_ns = span.start_time_unix_nano;
                let ymd = keys::ymd(start_ns);
                let envelope = SpanEnvelope {
                    resource_hash: rh.to_vec(),
                    scope_hash: sh.to_vec(),
                    span: Some(span),
                }
                .encode_to_vec();
                batch.spans.push(SpanRow {
                    ymd,
                    trace_id,
                    span_id,
                    start_ns,
                    envelope,
                });
            }
        }
    }
    batch.resources = res_rows.into_iter().collect();
    batch.scopes = scope_rows.into_iter().collect();
    match app.traces.send(batch) {
        Ok(()) => {
            app.stats.spans_received(seen);
            app.stats.spans_dropped(invalid);
            ok_protobuf()
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            (StatusCode::TOO_MANY_REQUESTS, "queue full").into_response()
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response()
        }
    }
}

async fn metrics(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let resp = metrics_inner(&app, &headers, body).await;
    app.stats.request(Endpoint::Metrics, resp.status().as_u16());
    resp
}

async fn metrics_inner(app: &App, headers: &HeaderMap, body: Bytes) -> Response {
    if let Some(resp) = check_content_type(headers) {
        return resp;
    }
    let raw = match decompress(headers, &body) {
        Ok(raw) => raw,
        Err(_) => return bad_request("invalid gzip body"),
    };
    let req = match ExportMetricsServiceRequest::decode(raw.as_ref()) {
        Ok(req) => req,
        Err(_) => return bad_request("unparseable protobuf"),
    };
    let mut batch = MetricBatch {
        resources: Vec::new(),
        series: Vec::new(),
        points: Vec::new(),
        histograms: Vec::new(),
    };
    let mut res_rows: HashMap<[u8; keys::HASH_LEN], Vec<u8>> = HashMap::new();
    let mut series_rows: HashMap<String, HashMap<[u8; keys::HASH_LEN], SeriesRow>> = HashMap::new();
    let mut seen = 0u64;
    let mut hists_seen = 0u64;
    for rm in req.resource_metrics {
        let resource = rm.resource.unwrap_or_default();
        let rh = hash16(&resource);
        res_rows
            .entry(rh)
            .or_insert_with(|| resource.encode_to_vec());
        let resource_field = resource_field(&resource);
        for sm in rm.scope_metrics {
            for m in sm.metrics {
                let name: Arc<str> = m.name.into();
                match m.data {
                    Some(Data::Gauge(g)) => {
                        let mut sink = MetricSink::new(
                            &mut batch,
                            &mut series_rows,
                            name.clone(),
                            &resource_field,
                            rh,
                            MetricKind::Gauge,
                            Temporality::Unspecified,
                        );
                        seen += sink.numbers(g.data_points);
                    }
                    Some(Data::Sum(s)) => {
                        let mut sink = MetricSink::new(
                            &mut batch,
                            &mut series_rows,
                            name.clone(),
                            &resource_field,
                            rh,
                            MetricKind::Sum,
                            temporality_of(s.aggregation_temporality),
                        );
                        seen += sink.numbers(s.data_points);
                    }
                    Some(Data::Histogram(h)) => {
                        let mut sink = MetricSink::new(
                            &mut batch,
                            &mut series_rows,
                            name.clone(),
                            &resource_field,
                            rh,
                            MetricKind::Histogram,
                            temporality_of(h.aggregation_temporality),
                        );
                        for dp in h.data_points {
                            hists_seen += 1;
                            sink.hist(&dp.attributes, dp.time_unix_nano, dp.encode_to_vec());
                        }
                    }
                    Some(Data::ExponentialHistogram(h)) => {
                        let mut sink = MetricSink::new(
                            &mut batch,
                            &mut series_rows,
                            name.clone(),
                            &resource_field,
                            rh,
                            MetricKind::ExponentialHistogram,
                            temporality_of(h.aggregation_temporality),
                        );
                        for dp in h.data_points {
                            hists_seen += 1;
                            sink.hist(&dp.attributes, dp.time_unix_nano, dp.encode_to_vec());
                        }
                    }
                    _ => {
                        log::debug!("metric type not stored (name={name})");
                        continue;
                    }
                }
            }
        }
    }
    batch.series = series_rows
        .into_values()
        .flat_map(HashMap::into_values)
        .collect();
    batch.resources = res_rows.into_iter().collect();
    match app.metrics.send(batch) {
        Ok(()) => {
            app.stats.points_received(seen);
            app.stats.histograms_received(hists_seen);
            ok_protobuf()
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            (StatusCode::TOO_MANY_REQUESTS, "queue full").into_response()
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response()
        }
    }
}

async fn logs(State(app): State<Arc<App>>) -> Response {
    let resp = (StatusCode::NOT_IMPLEMENTED, "logs signal not supported").into_response();
    app.stats.request(Endpoint::Logs, resp.status().as_u16());
    resp
}

/// 415 on an explicitly wrong content type; absent header defers to body parsing.
fn check_content_type(headers: &HeaderMap) -> Option<Response> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let base = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base == "application/x-protobuf" || base == "application/protobuf" {
        None
    } else {
        Some((StatusCode::UNSUPPORTED_MEDIA_TYPE, "want protobuf").into_response())
    }
}

/// `Content-Encoding: gzip` is authoritative; without the header, a gzip body is
/// still decompressed (with a warning) because clients disagree about advertising it.
fn decompress<'a>(headers: &HeaderMap, body: &'a Bytes) -> std::io::Result<Cow<'a, [u8]>> {
    let declared = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|e| e.trim().eq_ignore_ascii_case("gzip")));
    let magic = body.starts_with(&[0x1f, 0x8b]);
    if declared {
        gunzip(body).map(Cow::Owned)
    } else if magic {
        log::warn!("gzip body without content-encoding: gzip");
        gunzip(body).map(Cow::Owned)
    } else {
        Ok(Cow::Borrowed(body))
    }
}

fn gunzip(body: &Bytes) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() * 4);
    flate2::read::MultiGzDecoder::new(&body[..]).read_to_end(&mut out)?;
    Ok(out)
}

fn ok_protobuf() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-protobuf")],
        Vec::<u8>::new(),
    )
        .into_response()
}

fn bad_request(msg: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, msg).into_response()
}

type AttrKeyValues = Vec<opentelemetry_proto::tonic::common::v1::KeyValue>;

fn temporality_of(aggregation: i32) -> Temporality {
    match TemporalityKind::try_from(aggregation) {
        Ok(TemporalityKind::Delta) => Temporality::Delta,
        Ok(TemporalityKind::Cumulative) => Temporality::Cumulative,
        _ => Temporality::Unspecified,
    }
}

/// Per-metric accumulators sharing one resource-derived series identity.
struct MetricSink<'a> {
    batch: &'a mut MetricBatch,
    /// Metric name, shared by every row this sink pushes.
    name: Arc<str>,
    /// Series rows nested by metric name, so the per-datapoint lookup keys on the hash only.
    series: &'a mut HashMap<String, HashMap<[u8; keys::HASH_LEN], SeriesRow>>,
    /// Tag-2 field bytes of the exporting resource, encoded once per request.
    resource_field: &'a [u8],
    resource_hash: [u8; keys::HASH_LEN],
    kind: MetricKind,
    temporality: Temporality,
    /// Reused buffer for the series identity encoding.
    scratch: Vec<u8>,
}

impl<'a> MetricSink<'a> {
    fn new(
        batch: &'a mut MetricBatch,
        series: &'a mut HashMap<String, HashMap<[u8; keys::HASH_LEN], SeriesRow>>,
        name: Arc<str>,
        resource_field: &'a [u8],
        resource_hash: [u8; keys::HASH_LEN],
        kind: MetricKind,
        temporality: Temporality,
    ) -> MetricSink<'a> {
        MetricSink {
            batch,
            name,
            series,
            resource_field,
            resource_hash,
            kind,
            temporality,
            scratch: Vec::new(),
        }
    }

    /// Datapoint attrs plus the exporting resource; inserts the series row on first sight.
    fn series_id(&mut self, attributes: &AttrKeyValues) -> [u8; keys::HASH_LEN] {
        identity_fields(attributes, self.resource_field, &mut self.scratch);
        let attr_hash = hash_bytes(&self.scratch);
        let name = self.name.as_ref();
        let by_hash = match self.series.get_mut(name) {
            Some(by_hash) => by_hash,
            None => self.series.entry(name.to_string()).or_default(),
        };
        if let std::collections::hash_map::Entry::Vacant(e) = by_hash.entry(attr_hash) {
            e.insert(SeriesRow {
                name: name.to_string(),
                attr_hash,
                value: AttrSet {
                    attributes: attributes.clone(),
                    kind: self.kind as i32,
                    resource_hash: self.resource_hash.to_vec(),
                    temporality: self.temporality as i32,
                }
                .encode_to_vec(),
            });
        }
        attr_hash
    }

    fn numbers(&mut self, dps: Vec<NumberDataPoint>) -> u64 {
        let n = dps.len() as u64;
        for dp in dps {
            let attr_hash = self.series_id(&dp.attributes);
            self.batch.points.push(PointRow {
                name: self.name.clone(),
                attr_hash,
                ymd: keys::ymd(dp.time_unix_nano),
                time_ns: dp.time_unix_nano,
                value: dp.encode_to_vec(),
            });
        }
        n
    }

    fn hist(&mut self, attributes: &AttrKeyValues, time_ns: u64, value: Vec<u8>) {
        let attr_hash = self.series_id(attributes);
        self.batch.histograms.push(HistRow {
            name: self.name.clone(),
            attr_hash,
            ymd: keys::ymd(time_ns),
            time_ns,
            value,
        });
    }
}
