//! OTLP/HTTP acceptance responses. Acceptance is at the selected sink, not
//! confirmation that ClickHouse has every record or that delivery is exactly once.

use axum::{
    http::{header::CONTENT_TYPE, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use opentelemetry_proto::tonic::collector::{
    logs::v1::ExportLogsServiceResponse, metrics::v1::ExportMetricsServiceResponse,
    trace::v1::ExportTraceServiceResponse,
};
use prost::Message;
use serde::Serialize;

use crate::otlp_check::{Encoding, Signal};

pub fn full_success(path: &str, content_type: &HeaderValue) -> Response {
    let signal = Signal::from_path(path).expect("OTLP route");
    let encoding =
        Encoding::from_content_type(content_type.to_str().expect("validated content type"))
            .expect("validated OTLP encoding");
    let body = match signal {
        Signal::Traces => encode_empty(ExportTraceServiceResponse::default(), encoding),
        Signal::Metrics => encode_empty(ExportMetricsServiceResponse::default(), encoding),
        Signal::Logs => encode_empty(ExportLogsServiceResponse::default(), encoding),
    };
    (StatusCode::OK, [(CONTENT_TYPE, content_type.clone())], body).into_response()
}

fn encode_empty(message: impl Message + Serialize, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Protobuf => message.encode_to_vec(),
        Encoding::Json => {
            // The generated serde implementation emits absent optional messages as
            // null. ProtoJSON serializers should omit them (partial_success is unset
            // on full success). Keep the generated field names and message shape.
            let mut value = serde_json::to_value(message).expect("OTLP response is serializable");
            value
                .as_object_mut()
                .expect("OTLP response is an object")
                .retain(|_, value| !value.is_null());
            serde_json::to_vec(&value).expect("OTLP response is serializable")
        }
    }
}
