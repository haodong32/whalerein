#![allow(dead_code)]

//! Rust side of the WhaleRein protobuf compatibility fixture.
//!
//! Compiles the same `proto/v1/whalerein.proto` with prost + pbjson and checks
//! that every fixture object serializes to the Node-generated binary and
//! round-trips to the same proto3 JSON.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::ExitCode;

mod proto {
    #![allow(clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/whalerein.v1.rs"));
    include!(concat!(env!("OUT_DIR"), "/whalerein.v1.serde.rs"));
}

fn check<T>(name: &str, json: &Value, expected_hex: &str) -> Result<(), String>
where
    T: prost::Message + Default + Serialize + DeserializeOwned,
{
    let value: T =
        serde_json::from_value(json.clone()).map_err(|err| format!("{name} JSON decode: {err}"))?;
    let encoded = value.encode_to_vec();
    if hex::encode(&encoded) != expected_hex {
        return Err(format!(
            "{name} binary differs: rust={} fixture={expected_hex}",
            hex::encode(&encoded)
        ));
    }
    let decoded = T::decode(encoded.as_slice()).map_err(|err| format!("{name} binary decode: {err}"))?;
    let roundtrip = serde_json::to_value(&decoded).map_err(|err| format!("{name} JSON encode: {err}"))?;
    if &roundtrip != json {
        return Err(format!(
            "{name} JSON differs:\nrust={}\nfixture={}",
            serde_json::to_string(&roundtrip).unwrap_or_default(),
            serde_json::to_string(json).unwrap_or_default()
        ));
    }
    Ok(())
}

fn run() -> Result<usize, String> {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        "../../../fixtures/proto/messages.json".to_string()
    });
    let raw = std::fs::read_to_string(&path).map_err(|err| format!("read {path}: {err}"))?;
    let fixture: Value = serde_json::from_str(&raw).map_err(|err| format!("parse fixture: {err}"))?;
    if fixture.get("schema").and_then(Value::as_str) != Some("whalerein/proto-json/v1") {
        return Err("unexpected fixture schema".into());
    }
    let messages = fixture
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "fixture has no messages array".to_string())?;
    let mut checked = 0;
    for entry in messages {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "message has no name".to_string())?;
        let json = entry
            .get("json")
            .ok_or_else(|| format!("{name} has no json"))?;
        let hex = entry
            .get("hex")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{name} has no hex"))?;
        match name {
            "whalerein.v1.HostRequest" => check::<proto::HostRequest>(name, json, hex)?,
            "whalerein.v1.HostResult" => check::<proto::HostResult>(name, json, hex)?,
            "whalerein.v1.RequestState" => check::<proto::RequestState>(name, json, hex)?,
            "whalerein.v1.PairingClaimRequest" => {
                check::<proto::PairingClaimRequest>(name, json, hex)?
            }
            "whalerein.v1.PairingClaimResponse" => {
                check::<proto::PairingClaimResponse>(name, json, hex)?
            }
            "whalerein.v1.EncryptedFrame" => check::<proto::EncryptedFrame>(name, json, hex)?,
            "whalerein.v1.HostList" => check::<proto::HostList>(name, json, hex)?,
            "whalerein.v1.CapabilitySet" => check::<proto::CapabilitySet>(name, json, hex)?,
            "whalerein.v1.RevocationNotice" => check::<proto::RevocationNotice>(name, json, hex)?,
            "whalerein.v1.Approval" => check::<proto::Approval>(name, json, hex)?,
            "whalerein.v1.EventPayload" => check::<proto::EventPayload>(name,json,hex)?,
            "whalerein.v1.HistoryPage" => check::<proto::HistoryPage>(name,json,hex)?,
            "whalerein.v1.SessionState" => check::<proto::SessionState>(name,json,hex)?,
            "whalerein.v1.RequestPayload" => check::<proto::RequestPayload>(name,json,hex)?,
            "whalerein.v1.ResponsePayload" => check::<proto::ResponsePayload>(name,json,hex)?,
            "whalerein.v1.SourceCapabilities" => check::<proto::SourceCapabilities>(name,json,hex)?,
            "whalerein.v1.QuestionDescriptor" => check::<proto::QuestionDescriptor>(name,json,hex)?,
            "whalerein.v1.QuestionPage" => check::<proto::QuestionPage>(name,json,hex)?,
            "whalerein.v1.WatchSession" => check::<proto::WatchSession>(name,json,hex)?,
            "whalerein.v1.WatchReady" => check::<proto::WatchReady>(name,json,hex)?,
            "whalerein.v1.HostReady" => check::<proto::HostReady>(name,json,hex)?,
            "whalerein.v1.PayloadReference" => check::<proto::PayloadReference>(name,json,hex)?,
            other => return Err(format!("unsupported fixture message {other}")),
        }
        checked += 1;
    }
    Ok(checked)
}

fn decode_json_message(name: &str, json: &Value) -> Result<Value, String> {
    fn roundtrip<T>(name: &str, json: &Value) -> Result<Value, String>
    where
        T: DeserializeOwned + Serialize,
    {
        let value: T = serde_json::from_value(json.clone())
            .map_err(|err| format!("{name} JSON decode: {err}"))?;
        serde_json::to_value(&value).map_err(|err| format!("{name} JSON encode: {err}"))
    }
    match name {
        "whalerein.v1.HostRequest" => roundtrip::<proto::HostRequest>(name, json),
        "whalerein.v1.HostResult" => roundtrip::<proto::HostResult>(name, json),
        "whalerein.v1.ContentBlock" => roundtrip::<proto::ContentBlock>(name, json),
        other => Err(format!("unsupported additive-json vector message {other}")),
    }
}

fn contains_subset(expected: &Value, actual: &Value, path: &str) -> Result<(), String> {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, expected_value) in expected {
                let actual_value = actual
                    .get(key)
                    .ok_or_else(|| format!("{path}.{key} is missing from the Rust value"))?;
                contains_subset(expected_value, actual_value, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        _ if expected == actual => Ok(()),
        _ => Err(format!(
            "{path} differs: rust={} vector={}",
            serde_json::to_string(actual).unwrap_or_default(),
            serde_json::to_string(expected).unwrap_or_default()
        )),
    }
}

// The wire contract is additive: a reader ignores unknown proto3 JSON field
// names. The Rust peer exercises that policy against the portable vectors so
// its generated serde configuration cannot drift from the main crate.
fn run_additive_json(path: &str) -> Result<usize, String> {
    let raw = std::fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    let vectors: Value =
        serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))?;
    if vectors.get("schema").and_then(Value::as_str) != Some("whalerein/proto-compat-vectors/v1") {
        return Err("unexpected compatibility vector schema".into());
    }
    let entries = vectors
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or_else(|| "compatibility vectors have no vectors array".to_string())?;
    let mut checked = 0;
    for entry in entries {
        let languages = entry
            .get("languages")
            .and_then(Value::as_array)
            .ok_or_else(|| "compatibility vector has no languages".to_string())?;
        if !languages
            .iter()
            .any(|language| language.as_str() == Some("rust"))
        {
            continue;
        }
        if entry.get("kind").and_then(Value::as_str) != Some("json-decode") {
            continue;
        }
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "compatibility vector has no id".to_string())?;
        let name = entry
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{id} has no message"))?;
        let json = entry
            .get("json")
            .ok_or_else(|| format!("{id} has no json"))?;
        let expect = entry
            .get("expect")
            .ok_or_else(|| format!("{id} has no expect"))?;
        let actual = decode_json_message(name, json).map_err(|err| format!("{id}: {err}"))?;
        contains_subset(expect, &actual, id)?;
        checked += 1;
    }
    if checked == 0 {
        return Err("no Rust json-decode compatibility vectors were exercised".into());
    }
    Ok(checked)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--additive-json") {
        let path = std::env::args()
            .nth(2)
            .unwrap_or_else(|| "proto/v1/compat/vectors.json".to_string());
        return match run_additive_json(&path) {
            Ok(checked) => {
                println!("additive-json-ok {checked}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("rust additive-json peer failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match run() {
        Ok(checked) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "peer": "rust-prost-pbjson",
                    "description": "Rust protobuf binary and JSON values match all fixtures",
                    "messages": checked,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("rust protobuf peer failed: {error}");
            ExitCode::FAILURE
        }
    }
}
