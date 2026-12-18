//! Strict validation of the v1 wire schema (port of `tests/unit/test_ipc_codec.py`).

use lai_contracts::base::utc_now;
use lai_contracts::errors::{ErrorCode, ErrorKind, LaiError};
use lai_contracts::ipc::{
    error_payload_from_error, error_response_from_error, internal_error_payload,
    internal_error_response, ClientMessage, PongPayload, ServerEnvelope, ServerMessage,
    NIL_REQUEST_ID,
};
use lai_infra_ipc::codec::{
    decode_client_message, decode_server_message, encode_message, IpcCodec,
};
use serde_json::{json, Map, Value};
use uuid::Uuid;

fn envelope(type_: &str, payload: Value, extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut msg = Map::new();
    msg.insert("protocol_version".into(), json!(1));
    msg.insert("type".into(), json!(type_));
    msg.insert("request_id".into(), json!(Uuid::new_v4().to_string()));
    msg.insert("timestamp".into(), serde_json::to_value(utc_now()).unwrap());
    msg.insert("payload".into(), payload);
    for (k, v) in extra {
        msg.insert(k.to_string(), v.clone());
    }
    msg
}

fn encode(msg: &Map<String, Value>) -> Vec<u8> {
    serde_json::to_vec(msg).unwrap()
}

fn expect_error(data: &[u8], code: ErrorCode) -> LaiError {
    let err = decode_client_message(data).expect_err("must fail");
    assert!(err.is(ErrorKind::Protocol), "{err:?}");
    assert_eq!(err.code, code, "{err:?}");
    err
}

#[test]
fn valid_ping() {
    let msg = envelope(
        "system.ping",
        json!({"nonce": "abc"}),
        &[("timeout_ms", json!(1000))],
    );
    let decoded = decode_client_message(&encode(&msg)).unwrap();
    assert_eq!(
        decoded.request_id.to_string(),
        msg["request_id"].as_str().unwrap()
    );
    assert_eq!(decoded.timeout_ms, Some(1000));
    match decoded.message {
        ClientMessage::Ping(p) => assert_eq!(p.nonce.as_deref(), Some("abc")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn valid_hello_and_cancel() {
    let hello = envelope(
        "auth.hello",
        json!({"token": "a".repeat(43), "client_name": "x", "client_version": "1"}),
        &[],
    );
    assert!(matches!(
        decode_client_message(&encode(&hello)).unwrap().message,
        ClientMessage::AuthHello(_)
    ));
    let cancel = envelope(
        "request.cancel",
        json!({"target_request_id": Uuid::new_v4().to_string()}),
        &[],
    );
    assert!(matches!(
        decode_client_message(&encode(&cancel)).unwrap().message,
        ClientMessage::Cancel(_)
    ));
}

#[test]
fn unsupported_version_rejected_with_request_id() {
    for version in [0, 2, 99] {
        let msg = envelope(
            "system.ping",
            json!({}),
            &[("protocol_version", json!(version))],
        );
        let err = expect_error(&encode(&msg), ErrorCode::UnsupportedProtocolVersion);
        assert_eq!(
            err.request_id.unwrap().to_string(),
            msg["request_id"].as_str().unwrap()
        );
        assert_eq!(err.details["received"], json!(version));
        assert_eq!(err.details["supported"], json!([1]));
    }
}

#[test]
fn non_integer_version_is_validation_error() {
    for version in [json!("1"), json!(1.0), json!(true), Value::Null] {
        let msg = envelope("system.ping", json!({}), &[("protocol_version", version)]);
        expect_error(&encode(&msg), ErrorCode::ValidationFailed);
    }
}

#[test]
fn missing_version() {
    let mut msg = envelope("system.ping", json!({}), &[]);
    msg.remove("protocol_version");
    expect_error(&encode(&msg), ErrorCode::ValidationFailed);
}

#[test]
fn extra_envelope_field_rejected() {
    let msg = envelope("system.ping", json!({}), &[("admin", json!(true))]);
    let err = expect_error(&encode(&msg), ErrorCode::ValidationFailed);
    let errors = err.details["errors"].as_array().unwrap();
    assert!(errors.iter().any(|e| e.to_string().contains("extra")));
    assert_eq!(
        errors[0],
        json!({"loc": "system.ping.admin", "msg": "Extra inputs are not permitted", "type": "extra_forbidden"})
    );
}

#[test]
fn extra_payload_field_rejected() {
    let msg = envelope("system.health", json!({"verbose": true}), &[]);
    expect_error(&encode(&msg), ErrorCode::ValidationFailed);
}

#[test]
fn unknown_type() {
    let err = expect_error(
        &encode(&envelope("system.reboot", json!({}), &[])),
        ErrorCode::UnknownMessageType,
    );
    assert!(err.request_id.is_some());
    assert_eq!(err.message, "unknown message type");
}

#[test]
fn server_type_from_client_is_unknown() {
    let msg = envelope(
        "system.pong",
        json!({"nonce": null, "server_time": "x"}),
        &[],
    );
    expect_error(&encode(&msg), ErrorCode::UnknownMessageType);
}

#[test]
fn naive_timestamp_rejected() {
    let msg = envelope(
        "system.ping",
        json!({}),
        &[("timestamp", json!("2026-12-18T10:00:00"))],
    );
    expect_error(&encode(&msg), ErrorCode::ValidationFailed);
}

#[test]
fn bad_request_id() {
    let msg = envelope("system.ping", json!({}), &[("request_id", json!("nope"))]);
    let err = expect_error(&encode(&msg), ErrorCode::ValidationFailed);
    assert!(err.request_id.is_none());
}

#[test]
fn timeout_bounds_and_type() {
    for timeout in [
        json!(0),
        json!(-1),
        json!(600_001),
        json!(1.5),
        json!("100"),
    ] {
        let msg = envelope("system.ping", json!({}), &[("timeout_ms", timeout.clone())]);
        expect_error(&encode(&msg), ErrorCode::ValidationFailed);
    }
}

#[test]
fn strict_types_no_coercion() {
    let msg = envelope("system.ping", json!({"nonce": 5}), &[]);
    let err = expect_error(&encode(&msg), ErrorCode::ValidationFailed);
    assert_eq!(
        err.details["errors"],
        json!([{"loc": "system.ping.payload.nonce", "msg": "Input should be a valid string", "type": "string_type"}])
    );
}

#[test]
fn short_token_rejected() {
    let hello = envelope(
        "auth.hello",
        json!({"token": "zqzq", "client_name": "x", "client_version": "1"}),
        &[],
    );
    let err = expect_error(&encode(&hello), ErrorCode::ValidationFailed);
    assert!(
        !serde_json::to_string(&err.details)
            .unwrap()
            .contains("zqzq"),
        "input values must never be echoed back"
    );
}

#[test]
fn malformed_bodies() {
    for (data, code) in [
        (&b"\xff\xfe"[..], ErrorCode::BadFrame),
        (b"{not json", ErrorCode::BadFrame),
        (br#"{"protocol_version": NaN}"#, ErrorCode::BadFrame),
        (b"[1,2,3]", ErrorCode::ValidationFailed),
    ] {
        expect_error(data, code);
    }
}

#[test]
fn missing_type_is_validation_error() {
    let mut msg = envelope("system.ping", json!({}), &[]);
    msg.remove("type");
    expect_error(&encode(&msg), ErrorCode::ValidationFailed);
}

#[test]
fn cross_field_rule_on_inference_params() {
    let params = json!({"temperature": 0.7, "top_p": 0.95, "top_k": 40, "context_length": 1024, "max_tokens": 1024});
    let msg = envelope(
        "model.load",
        json!({"model_id": "gguf:abc", "params": params}),
        &[],
    );
    let data = encode(&msg);
    match decode_client_message(&data) {
        Ok(_) => panic!("max_tokens == context_length must be rejected"),
        Err(err) => {
            assert_eq!(err.code, ErrorCode::ValidationFailed, "{err:?}");
            assert_eq!(
                err.details["errors"][0],
                json!({"loc": "model.load.payload.params", "msg": "Value error, max_tokens must be smaller than context_length", "type": "value_error"})
            );
        }
    }
}

#[test]
fn server_message_roundtrip() {
    let pong = ServerEnvelope::response(
        Uuid::new_v4(),
        ServerMessage::Pong(PongPayload {
            nonce: Some("n".into()),
            server_time: utc_now(),
        }),
    );
    let decoded = decode_server_message(&encode_message(&pong)).unwrap();
    assert_eq!(decoded, pong);
}

#[test]
fn server_decode_rejects_client_types_and_bad_payloads() {
    let codec = IpcCodec::shared();
    let msg = envelope("system.ping", json!({}), &[]);
    assert_eq!(
        codec.decode_server_message(&encode(&msg)).unwrap_err().code,
        ErrorCode::UnknownMessageType
    );
    let mut bad = envelope(
        "system.pong",
        json!({"nonce": 5, "server_time": "2026-12-18T10:00:00Z"}),
        &[],
    );
    bad.remove("timestamp");
    assert_eq!(
        codec.decode_server_message(&encode(&bad)).unwrap_err().code,
        ErrorCode::ValidationFailed
    );
}

#[test]
fn error_mapping_for_lai_error() {
    let rid = Uuid::new_v4();
    let err = LaiError::not_found("missing").detail("key", "x");
    let resp = error_response_from_error(Some(rid), &err);
    assert_eq!(resp.request_id, rid);
    match resp.message {
        ServerMessage::Error(p) => {
            assert_eq!(p.code, ErrorCode::NotFound);
            assert!(!p.retryable);
            assert_eq!(p.details["key"], "x");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn error_mapping_hides_unexpected_exception_text() {
    let payload = internal_error_payload();
    assert_eq!(payload.code, ErrorCode::InternalError);
    assert!(!payload.message.contains("secret"));
    assert_eq!(
        error_payload_from_error(&LaiError::timeout("t")).code,
        ErrorCode::Timeout
    );
}

#[test]
fn unknown_request_id_uses_nil() {
    assert_eq!(internal_error_response(None).request_id, NIL_REQUEST_ID);
}

#[test]
fn retryable_flags() {
    assert!(LaiError::with_code(ErrorCode::Timeout, "x").retryable());
    assert!(LaiError::with_code(ErrorCode::ShuttingDown, "x").retryable());
    assert!(!LaiError::with_code(ErrorCode::AuthFailed, "x").retryable());
}

#[test]
fn every_checked_in_example_decodes() {
    let dir = lai_infra_ipc::codec::repo_schema_dir().join("examples");
    let mut count = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        let data = std::fs::read(&path).unwrap();
        let result = if ClientMessage::TYPES.contains(&stem.as_str()) {
            decode_client_message(&data).map(|e| e.message_type())
        } else {
            decode_server_message(&data).map(|e| e.message_type())
        };
        assert_eq!(result.unwrap_or_else(|e| panic!("{stem}: {e:?}")), stem);
        count += 1;
    }
    assert!(count > 50, "{count}");
}
