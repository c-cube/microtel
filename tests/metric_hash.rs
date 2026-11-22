//! The per-datapoint `attr_hash` path must stay byte-identical to the
//! `MetricIdentity` protobuf encoding it replaced, or stored series keys stop
//! resolving for existing databases.

use microtel::proto::{hash_bytes, hash16, identity_fields, resource_field};
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::resource::v1::Resource;

/// The series identity as ingest encoded it before the field-by-field fast path.
#[derive(Clone, PartialEq, prost::Message)]
struct MetricIdentity {
    #[prost(message, repeated, tag = "1")]
    attributes: Vec<KeyValue>,
    #[prost(message, optional, tag = "2")]
    resource: Option<Resource>,
}

fn kv(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    }
}

fn resource(attributes: Vec<KeyValue>) -> Resource {
    Resource {
        attributes,
        ..Default::default()
    }
}

fn fast_hash(attributes: &[KeyValue], resource: &Resource) -> [u8; 16] {
    let mut buf = Vec::new();
    identity_fields(attributes, &resource_field(resource), &mut buf);
    hash_bytes(&buf)
}

fn assert_same(attributes: Vec<KeyValue>, res: Resource) {
    let expected = hash16(&MetricIdentity {
        attributes: attributes.clone(),
        resource: Some(res.clone()),
    });
    assert_eq!(fast_hash(&attributes, &res), expected);
}

#[test]
fn fast_series_hash_matches_the_metric_identity_encoding() {
    assert_same(Vec::new(), resource(Vec::new()));

    assert_same(
        vec![kv(
            "http.method",
            any_value::Value::StringValue("GET".into()),
        )],
        resource(Vec::new()),
    );

    assert_same(
        Vec::new(),
        resource(vec![kv(
            "service.name",
            any_value::Value::StringValue("checkout".into()),
        )]),
    );

    assert_same(
        vec![
            kv("http.status_code", any_value::Value::IntValue(500)),
            kv("ok", any_value::Value::BoolValue(true)),
            kv("ratio", any_value::Value::DoubleValue(0.5)),
            kv("", any_value::Value::StringValue(String::new())),
        ],
        resource(vec![
            kv(
                "service.name",
                any_value::Value::StringValue("browse".into()),
            ),
            kv(
                "host.name",
                any_value::Value::StringValue("localhost".into()),
            ),
            kv(
                "process.command_args",
                any_value::Value::ArrayValue(Default::default()),
            ),
        ]),
    );

    // an attribute without a value still has to hash like the old encoding
    assert_same(
        vec![KeyValue {
            key: "empty".into(),
            ..Default::default()
        }],
        resource(vec![KeyValue {
            key: "empty".into(),
            ..Default::default()
        }]),
    );
}
