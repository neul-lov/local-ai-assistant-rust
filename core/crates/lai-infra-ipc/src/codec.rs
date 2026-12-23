//! Strict decoding of wire JSON into contract envelopes, with precise error codes.
//!
//! Order of checks (as in Python): UTF-8 and JSON (`BAD_FRAME`), a JSON object
//! (`VALIDATION_FAILED`), the `request_id` (kept for the error when it parses), `protocol_version`
//! (`VALIDATION_FAILED` / `UNSUPPORTED_PROTOCOL_VERSION`), the `type` tag (`UNKNOWN_MESSAGE_TYPE`),
//! then the message's JSON Schema (`VALIDATION_FAILED` with Pydantic-style `errors`), and finally
//! serde decoding into `lai_contracts::ipc` types plus the cross-field rules a schema cannot state.
//!
//! The schemas are the checked-in files under `schemas/ipc/v1`, embedded at build time
//! ([`IpcCodec::shared`]) or loaded from a directory ([`IpcCodec::from_dir`]). One validator per
//! message type is compiled on first use.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use jsonschema::error::{TypeKind, ValidationErrorKind};
use jsonschema::{JsonType, ValidationError, Validator};
use lai_contracts::base::{utc_now, JsonMap, JsonValue};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::ipc::{
    ClientEnvelope, ClientMessage, Envelope, MessageBody, ServerEnvelope,
    SUPPORTED_PROTOCOL_VERSIONS,
};
use serde_json::json;
use uuid::Uuid;

pub const CLIENT_SCHEMA_FILE: &str = "client_message.schema.json";
pub const SERVER_SCHEMA_FILE: &str = "server_message.schema.json";

const EMBEDDED_CLIENT_SCHEMA: &str =
    include_str!("../../../../schemas/ipc/v1/client_message.schema.json");
const EMBEDDED_SERVER_SCHEMA: &str =
    include_str!("../../../../schemas/ipc/v1/server_message.schema.json");

/// Most validation problems reported in `details.errors` (Python reports the first 20).
const MAX_REPORTED_ERRORS: usize = 20;

/// `<repo>/schemas/ipc/v1`, located from this crate's manifest directory (tests and tools).
pub fn repo_schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../schemas/ipc/v1")
}

/// The validators of one direction (client -> server or server -> client).
struct SchemaSet {
    schema_version: JsonValue,
    defs: JsonValue,
    /// `type` tag -> `$ref` of its envelope definition.
    mapping: HashMap<String, String>,
    validators: HashMap<String, OnceLock<Result<Validator, String>>>,
}

impl SchemaSet {
    fn parse(text: &str, name: &str) -> LaiResult<Self> {
        let invalid = |msg: String| {
            LaiError::config("invalid IPC schema")
                .detail("schema", name)
                .detail("error", msg)
        };
        let mut schema: JsonValue =
            serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
        let mapping = schema
            .pointer("/discriminator/mapping")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| invalid("discriminator mapping missing".into()))?;
        let mapping: HashMap<String, String> = mapping
            .iter()
            .filter_map(|(tag, target)| Some((tag.clone(), target.as_str()?.to_string())))
            .collect();
        let validators = mapping
            .keys()
            .map(|t| (t.clone(), OnceLock::new()))
            .collect();
        Ok(Self {
            schema_version: schema.get("$schema").cloned().unwrap_or(JsonValue::Null),
            defs: schema
                .get_mut("$defs")
                .map_or_else(|| json!({}), JsonValue::take),
            mapping,
            validators,
        })
    }

    /// The definitions `target` leads to. The validator keeps a copy of what it is given, and each
    /// message uses a few of the hundreds.
    fn defs_for(&self, target: &JsonValue) -> JsonMap {
        fn refs(value: &JsonValue, found: &mut Vec<String>) {
            match value {
                JsonValue::String(text) => {
                    found.extend(text.strip_prefix("#/$defs/").map(str::to_string));
                }
                JsonValue::Array(items) => items.iter().for_each(|v| refs(v, found)),
                JsonValue::Object(map) => map.values().for_each(|v| refs(v, found)),
                _ => {}
            }
        }
        let mut out = JsonMap::new();
        let mut open = Vec::new();
        refs(target, &mut open);
        while let Some(name) = open.pop() {
            if out.contains_key(&name) {
                continue;
            }
            if let Some(def) = self.defs.get(&name) {
                refs(def, &mut open);
                out.insert(name, def.clone());
            }
        }
        out
    }

    fn validator(&self, tag: &str) -> Option<&Result<Validator, String>> {
        let cell = self.validators.get(tag)?;
        Some(cell.get_or_init(|| {
            let mut doc = JsonMap::new();
            if !self.schema_version.is_null() {
                doc.insert("$schema".into(), self.schema_version.clone());
            }
            let target = JsonValue::String(self.mapping[tag].clone());
            doc.insert("$defs".into(), JsonValue::Object(self.defs_for(&target)));
            doc.insert("$ref".into(), target);
            jsonschema::options()
                .should_validate_formats(true)
                .build(&JsonValue::Object(doc))
                .map_err(|e| e.to_string())
        }))
    }
}

/// Validates and decodes IPC frames (Python `codec` module).
pub struct IpcCodec {
    client: SchemaSet,
    server: OnceLock<SchemaSet>,
}

impl IpcCodec {
    /// A codec over the schema files embedded at build time (shared, compiled lazily).
    pub fn shared() -> Arc<IpcCodec> {
        static SHARED: OnceLock<Arc<IpcCodec>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                Arc::new(IpcCodec {
                    client: SchemaSet::parse(EMBEDDED_CLIENT_SCHEMA, CLIENT_SCHEMA_FILE)
                        .expect("embedded IPC schemas are valid"),
                    server: OnceLock::new(),
                })
            })
            .clone()
    }

    /// The schemas of server messages. Only a client reads those, so the shared codec parses them
    /// (about 1 MB) when the first one arrives: in the core itself, never.
    fn server(&self) -> &SchemaSet {
        self.server.get_or_init(|| {
            SchemaSet::parse(EMBEDDED_SERVER_SCHEMA, SERVER_SCHEMA_FILE)
                .expect("embedded IPC schemas are valid")
        })
    }

    pub fn from_schemas(client_schema: &str, server_schema: &str) -> LaiResult<Self> {
        Ok(Self {
            client: SchemaSet::parse(client_schema, CLIENT_SCHEMA_FILE)?,
            server: SchemaSet::parse(server_schema, SERVER_SCHEMA_FILE)?.into(),
        })
    }

    /// Load `client_message.schema.json` and `server_message.schema.json` from `dir`.
    pub fn from_dir(dir: &Path) -> LaiResult<Self> {
        let read = |name: &str| {
            std::fs::read_to_string(dir.join(name)).map_err(|e| {
                LaiError::config("IPC schema file could not be read")
                    .detail("path", dir.join(name).display().to_string())
                    .detail("error", e.to_string())
            })
        };
        Self::from_schemas(&read(CLIENT_SCHEMA_FILE)?, &read(SERVER_SCHEMA_FILE)?)
    }

    /// Compile every validator now (startup checks and tests); errors name the failing types.
    pub fn warm_up(&self) -> LaiResult<()> {
        let mut failures = Vec::new();
        for set in [&self.client, self.server()] {
            for tag in set.mapping.keys() {
                if let Some(Err(e)) = set.validator(tag) {
                    failures.push(format!("{tag}: {e}"));
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            failures.sort();
            Err(LaiError::config("invalid IPC schema").detail("errors", failures))
        }
    }

    /// Validate a client frame. Errors are `ProtocolError`s (with `request_id` when known).
    pub fn decode_client_message(&self, data: &[u8]) -> LaiResult<ClientEnvelope> {
        let raw = parse_object(data)?;
        let request_id = request_id_of(&raw);
        check_version(&raw, request_id)?;
        let tag = check_tag(&raw, &self.client, request_id)?;
        let raw = JsonValue::Object(raw);
        validate_against(&self.client, &tag, &raw, request_id)?;
        let envelope: ClientEnvelope = deserialize(raw, &tag, request_id)?;
        check_client_rules(&envelope, &tag, request_id)?;
        Ok(envelope)
    }

    /// Validate a server frame (used by the client).
    pub fn decode_server_message(&self, data: &[u8]) -> LaiResult<ServerEnvelope> {
        let mut raw = parse_object(data)?;
        let request_id = request_id_of(&raw);
        check_version(&raw, request_id)?;
        let tag = check_tag(&raw, self.server(), request_id)?;
        // Responses default their timestamp when absent (Python `_Response`).
        if !raw.contains_key("timestamp") {
            raw.insert(
                "timestamp".into(),
                serde_json::to_value(utc_now()).unwrap_or_default(),
            );
        }
        let raw = JsonValue::Object(raw);
        validate_against(self.server(), &tag, &raw, request_id)?;
        deserialize(raw, &tag, request_id)
    }
}

/// Serialize an envelope to its wire JSON (Python `encode_message`).
pub fn encode_message<M: MessageBody>(message: &Envelope<M>) -> Vec<u8> {
    serde_json::to_vec(message).expect("envelopes always serialize")
}

/// [`IpcCodec::decode_client_message`] with the shared codec.
pub fn decode_client_message(data: &[u8]) -> LaiResult<ClientEnvelope> {
    IpcCodec::shared().decode_client_message(data)
}

/// [`IpcCodec::decode_server_message`] with the shared codec.
pub fn decode_server_message(data: &[u8]) -> LaiResult<ServerEnvelope> {
    IpcCodec::shared().decode_server_message(data)
}

// --------------------------------------------------------------------------- steps

fn protocol_error(message: &str, code: ErrorCode, request_id: Option<Uuid>) -> LaiError {
    let mut err = LaiError::protocol(message).code(code);
    err.request_id = request_id;
    err
}

fn parse_object(data: &[u8]) -> LaiResult<JsonMap> {
    let text = std::str::from_utf8(data)
        .map_err(|_| protocol_error("frame is not valid UTF-8", ErrorCode::BadFrame, None))?;
    // serde_json rejects NaN / Infinity like Python's `parse_constant` hook.
    let parsed: JsonValue = serde_json::from_str(text)
        .map_err(|_| protocol_error("frame is not valid JSON", ErrorCode::BadFrame, None))?;
    match parsed {
        JsonValue::Object(map) => Ok(map),
        _ => Err(protocol_error(
            "message must be a JSON object",
            ErrorCode::ValidationFailed,
            None,
        )),
    }
}

fn request_id_of(raw: &JsonMap) -> Option<Uuid> {
    raw.get("request_id")
        .and_then(JsonValue::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

fn check_version(raw: &JsonMap, request_id: Option<Uuid>) -> LaiResult<()> {
    let version = match raw.get("protocol_version") {
        Some(JsonValue::Number(n)) if n.is_i64() || n.is_u64() => n,
        _ => {
            return Err(protocol_error(
                "protocol_version is missing or not an integer",
                ErrorCode::ValidationFailed,
                request_id,
            ))
        }
    };
    if version
        .as_i64()
        .is_some_and(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(&v))
    {
        return Ok(());
    }
    Err(protocol_error(
        "unsupported protocol version",
        ErrorCode::UnsupportedProtocolVersion,
        request_id,
    )
    .detail("received", JsonValue::Number(version.clone()))
    .detail("supported", SUPPORTED_PROTOCOL_VERSIONS.to_vec()))
}

fn validation_failed(errors: Vec<JsonValue>, request_id: Option<Uuid>) -> LaiError {
    protocol_error(
        "message failed validation",
        ErrorCode::ValidationFailed,
        request_id,
    )
    .detail("errors", errors)
}

fn issue(loc: &str, msg: impl Into<String>, kind: &str) -> JsonValue {
    json!({"loc": loc, "msg": msg.into(), "type": kind})
}

fn check_tag(raw: &JsonMap, set: &SchemaSet, request_id: Option<Uuid>) -> LaiResult<String> {
    match raw.get("type") {
        None => Err(validation_failed(
            vec![issue(
                "",
                "Unable to extract tag using discriminator 'type'",
                "union_tag_not_found",
            )],
            request_id,
        )),
        Some(JsonValue::String(tag)) if set.mapping.contains_key(tag) => Ok(tag.clone()),
        Some(_) => Err(protocol_error(
            "unknown message type",
            ErrorCode::UnknownMessageType,
            request_id,
        )),
    }
}

fn validate_against(
    set: &SchemaSet,
    tag: &str,
    raw: &JsonValue,
    request_id: Option<Uuid>,
) -> LaiResult<()> {
    let validator = match set.validator(tag) {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(LaiError::internal("IPC schema could not be compiled")
                .detail("type", tag)
                .detail("error", e.clone()))
        }
        None => {
            return Err(protocol_error(
                "unknown message type",
                ErrorCode::UnknownMessageType,
                request_id,
            ))
        }
    };
    let mut errors = Vec::new();
    for error in validator.iter_errors(raw) {
        collect_issues(tag, &error, &mut errors);
        if errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    errors.truncate(MAX_REPORTED_ERRORS);
    Err(validation_failed(errors, request_id))
}

fn deserialize<M: MessageBody>(
    raw: JsonValue,
    tag: &str,
    request_id: Option<Uuid>,
) -> LaiResult<Envelope<M>> {
    serde_json::from_value(raw).map_err(|e| {
        validation_failed(
            vec![issue(tag, format!("Value error, {e}"), "value_error")],
            request_id,
        )
    })
}

/// Model validators the schema cannot express.
fn check_client_rules(
    envelope: &ClientEnvelope,
    tag: &str,
    request_id: Option<Uuid>,
) -> LaiResult<()> {
    let params = match &envelope.message {
        ClientMessage::ModelEstimate(p)
        | ClientMessage::ModelLoad(p)
        | ClientMessage::ModelSwitch(p) => p.params.as_ref(),
        _ => None,
    };
    if let Some(params) = params {
        if let Err(e) = params.validate() {
            return Err(validation_failed(
                vec![issue(
                    &format!("{tag}.payload.params"),
                    format!("Value error, {}", e.message),
                    "value_error",
                )],
                request_id,
            ));
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- schema errors -> Pydantic style

fn loc_of(tag: &str, pointer: &str) -> String {
    let mut loc = tag.to_string();
    for segment in pointer.split('/').skip(1) {
        loc.push('.');
        loc.push_str(&segment.replace("~1", "/").replace("~0", "~"));
    }
    loc
}

fn join_loc(base: &str, field: &str) -> String {
    format!("{base}.{field}")
}

fn py_repr(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => format!("'{s}'"),
        JsonValue::Null => "None".into(),
        JsonValue::Bool(true) => "True".into(),
        JsonValue::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn choices(options: &JsonValue) -> String {
    let items: Vec<String> = options
        .as_array()
        .map(|a| a.iter().map(py_repr).collect())
        .unwrap_or_default();
    match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

fn type_issue(kind: JsonType) -> (&'static str, &'static str) {
    match kind {
        JsonType::String => ("Input should be a valid string", "string_type"),
        JsonType::Integer => ("Input should be a valid integer", "int_type"),
        JsonType::Number => ("Input should be a valid number", "float_type"),
        JsonType::Boolean => ("Input should be a valid boolean", "bool_type"),
        JsonType::Object => ("Input should be a valid dictionary", "dict_type"),
        JsonType::Array => ("Input should be a valid list", "list_type"),
        JsonType::Null => ("Input should be None", "none_required"),
    }
}

fn is_null_type_error(error: &ValidationError<'_>) -> bool {
    matches!(
        error.kind(),
        ValidationErrorKind::Type {
            kind: TypeKind::Single(JsonType::Null)
        }
    )
}

fn looks_naive_datetime(value: &JsonValue) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let Some((_, time)) = text.split_once(['T', 't', ' ']) else {
        return false;
    };
    !(time.ends_with(['Z', 'z']) || time.contains('+') || time.contains('-'))
}

/// Translate one schema error into Pydantic-like `{loc, msg, type}` entries. Never includes the
/// offending input value (tokens must not be echoed back).
fn collect_issues(tag: &str, error: &ValidationError<'_>, out: &mut Vec<JsonValue>) {
    let loc = loc_of(tag, error.instance_path().as_str());
    let number = |v: &JsonValue| v.to_string();
    let push = |out: &mut Vec<JsonValue>, msg: String, kind: &str| out.push(issue(&loc, msg, kind));
    match error.kind() {
        ValidationErrorKind::AdditionalProperties { unexpected }
        | ValidationErrorKind::UnevaluatedProperties { unexpected } => {
            for name in unexpected {
                out.push(issue(
                    &join_loc(&loc, name),
                    "Extra inputs are not permitted",
                    "extra_forbidden",
                ));
            }
        }
        ValidationErrorKind::Required { property } => {
            let name = property
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| property.to_string());
            out.push(issue(&join_loc(&loc, &name), "Field required", "missing"));
        }
        ValidationErrorKind::Type { kind } => match kind {
            TypeKind::Single(t) => {
                let (msg, kind) = type_issue(*t);
                push(out, msg.into(), kind);
            }
            TypeKind::Multiple(set) => {
                let first = set.iter().find(|t| *t != JsonType::Null);
                match first {
                    Some(t) => {
                        let (msg, kind) = type_issue(t);
                        push(out, msg.into(), kind);
                    }
                    None => push(out, "Input should be None".into(), "none_required"),
                }
            }
        },
        ValidationErrorKind::Constant { expected_value } => push(
            out,
            format!("Input should be {}", py_repr(expected_value)),
            "literal_error",
        ),
        ValidationErrorKind::Enum { options } => {
            push(out, format!("Input should be {}", choices(options)), "enum")
        }
        ValidationErrorKind::MinLength { limit } => push(
            out,
            format!(
                "String should have at least {limit} character{}",
                if *limit == 1 { "" } else { "s" }
            ),
            "string_too_short",
        ),
        ValidationErrorKind::MaxLength { limit } => push(
            out,
            format!(
                "String should have at most {limit} character{}",
                if *limit == 1 { "" } else { "s" }
            ),
            "string_too_long",
        ),
        ValidationErrorKind::MinItems { limit } => {
            let n = error.instance().as_array().map_or(0, Vec::len);
            push(
                out,
                format!(
                    "List should have at least {limit} item{} after validation, not {n}",
                    if *limit == 1 { "" } else { "s" }
                ),
                "too_short",
            )
        }
        ValidationErrorKind::MaxItems { limit } => {
            let n = error.instance().as_array().map_or(0, Vec::len);
            push(
                out,
                format!(
                    "List should have at most {limit} item{} after validation, not {n}",
                    if *limit == 1 { "" } else { "s" }
                ),
                "too_long",
            )
        }
        ValidationErrorKind::Minimum { limit } => push(
            out,
            format!("Input should be greater than or equal to {}", number(limit)),
            "greater_than_equal",
        ),
        ValidationErrorKind::Maximum { limit } => push(
            out,
            format!("Input should be less than or equal to {}", number(limit)),
            "less_than_equal",
        ),
        ValidationErrorKind::ExclusiveMinimum { limit } => push(
            out,
            format!("Input should be greater than {}", number(limit)),
            "greater_than",
        ),
        ValidationErrorKind::ExclusiveMaximum { limit } => push(
            out,
            format!("Input should be less than {}", number(limit)),
            "less_than",
        ),
        ValidationErrorKind::Pattern { pattern } => push(
            out,
            format!("String should match pattern '{pattern}'"),
            "string_pattern_mismatch",
        ),
        ValidationErrorKind::Format { format } => match format.as_str() {
            "uuid" => push(out, "Input should be a valid UUID".into(), "uuid_parsing"),
            "date-time" if looks_naive_datetime(error.instance()) => push(
                out,
                "Input should have timezone info".into(),
                "timezone_aware",
            ),
            "date-time" => push(
                out,
                "Input should be a valid datetime".into(),
                "datetime_parsing",
            ),
            other => push(
                out,
                format!("Input should be a valid {other}"),
                "value_error",
            ),
        },
        ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
            // Like Pydantic's handling of `X | None`: report the non-null branches only.
            let before = out.len();
            for branch in context {
                if branch.len() == 1 && is_null_type_error(&branch[0]) {
                    continue;
                }
                for inner in branch {
                    collect_issues(tag, inner, out);
                }
            }
            if out.len() == before {
                push(
                    out,
                    "Input does not match any allowed type".into(),
                    "union_tag_invalid",
                );
            }
        }
        ValidationErrorKind::UniqueItems => {
            push(out, "List items should be unique".into(), "value_error")
        }
        other => push(
            out,
            format!("Value error, failed '{}'", other.keyword()),
            "value_error",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_type_compiles_and_matches_contracts() {
        let codec = IpcCodec::shared();
        codec.warm_up().unwrap();
        let mut client: Vec<&str> = codec.client.mapping.keys().map(String::as_str).collect();
        client.sort();
        let mut expected: Vec<&str> = ClientMessage::TYPES.to_vec();
        expected.sort();
        assert_eq!(client, expected);
        let mut server: Vec<&str> = codec.server().mapping.keys().map(String::as_str).collect();
        server.sort();
        let mut expected: Vec<&str> = lai_contracts::ipc::ServerMessage::TYPES.to_vec();
        expected.sort();
        assert_eq!(server, expected);
    }

    #[test]
    fn loads_from_repo_dir() {
        let codec = IpcCodec::from_dir(&repo_schema_dir()).unwrap();
        assert!(codec.client.mapping.contains_key("system.ping"));
    }

    #[test]
    fn loc_unescapes_pointer() {
        assert_eq!(loc_of("t", "/payload/a~1b/0"), "t.payload.a/b.0");
        assert_eq!(loc_of("t", ""), "t");
    }
}
