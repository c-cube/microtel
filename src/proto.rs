pub use opentelemetry_proto::tonic::common::v1::{InstrumentationScope, KeyValue};
pub use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::{
    collector::{metrics::v1 as mcol, trace::v1 as tcol},
    metrics::v1 as metrics,
    trace::v1 as trace,
};
use prost::Message;

pub use mcol::ExportMetricsServiceRequest;
pub use metrics::metric::Data;
pub use metrics::{
    AggregationTemporality, ExponentialHistogramDataPoint, HistogramDataPoint, NumberDataPoint,
};
pub use tcol::ExportTraceServiceRequest;
pub use trace::Span;

/// BLAKE3 truncated to 16 bytes over the prost encoding of `msg`.
pub fn hash16(msg: &impl Message) -> [u8; crate::keys::HASH_LEN] {
    hash_bytes(&msg.encode_to_vec())
}

/// BLAKE3 truncated to 16 bytes.
pub fn hash_bytes(bytes: &[u8]) -> [u8; crate::keys::HASH_LEN] {
    let digest = blake3::hash(bytes);
    let mut out = [0u8; crate::keys::HASH_LEN];
    out.copy_from_slice(&digest.as_bytes()[..crate::keys::HASH_LEN]);
    out
}

/// Prost bytes of a `MetricIdentity`: repeated tag-1 `KeyValue`, then the tag-2
/// `Resource` when present. Written field by field so ingest can hash a datapoint
/// against a resource encoded once per request instead of per point.
pub fn identity_fields(attributes: &[KeyValue], resource_field: &[u8], out: &mut Vec<u8>) {
    out.clear();
    for kv in attributes {
        prost::encoding::encode_key(1, prost::encoding::WireType::LengthDelimited, out);
        prost::encoding::encode_varint(kv.encoded_len() as u64, out);
        kv.encode(out).expect("writing to a Vec cannot fail");
    }
    out.extend_from_slice(resource_field);
}

/// The tag-2 `Resource` field bytes, i.e. key, length and encoded message.
pub fn resource_field(resource: &Resource) -> Vec<u8> {
    let mut out = Vec::with_capacity(resource.encoded_len() + 5);
    prost::encoding::encode_key(2, prost::encoding::WireType::LengthDelimited, &mut out);
    prost::encoding::encode_varint(resource.encoded_len() as u64, &mut out);
    resource
        .encode(&mut out)
        .expect("writing to a Vec cannot fail");
    out
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SpanEnvelope {
    #[prost(bytes = "vec", tag = "1")]
    pub resource_hash: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub scope_hash: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    pub span: Option<Span>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AttrSet {
    #[prost(message, repeated, tag = "1")]
    pub attributes: Vec<KeyValue>,
    /// Metric aggregation type, rides in the value so the attrs-only hash stays stable.
    #[prost(enumeration = "MetricKind", tag = "2")]
    pub kind: i32,
    /// Hash of the exporting resource; resolves service.name at read time.
    #[prost(bytes = "vec", tag = "3")]
    pub resource_hash: Vec<u8>,
    #[prost(enumeration = "Temporality", tag = "4")]
    pub temporality: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
pub enum MetricKind {
    Unspecified = 0,
    Gauge = 1,
    Sum = 2,
    Histogram = 3,
    ExponentialHistogram = 4,
}

/// Mirrors the OTLP `AggregationTemporality` numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
pub enum Temporality {
    Unspecified = 0,
    Delta = 1,
    Cumulative = 2,
}
