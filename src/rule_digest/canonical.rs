use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::hex;

/// Calculate the scheme 2 rule digest. Reject unsupported values and object
/// keys that collide after line ending normalization.
pub(super) fn digest(input: Value) -> Result<String> {
    let canonical = canonicalize(input)?;
    let bytes = serde_json::to_vec(&canonical)?;
    Ok(format!("v2:sha256:{}", hex(&Sha256::digest(bytes))))
}

fn canonicalize(value: Value) -> Result<Value> {
    match value {
        Value::String(string) => Ok(Value::String(normalize_line_endings(&string))),
        Value::Bool(_) => Ok(value),
        Value::Number(ref number) if number.is_i64() => Ok(value),
        Value::Array(items) => Ok(Value::Array(
            items.into_iter().map(canonicalize).collect::<Result<_>>()?,
        )),
        Value::Object(members) => {
            // Order normalized keys even if serde_json's preserve_order feature is enabled.
            let mut sorted = BTreeMap::new();
            for (key, value) in members {
                let key = normalize_line_endings(&key);
                let previous = sorted.insert(key, canonicalize(value)?);
                ensure!(
                    previous.is_none(),
                    "duplicate rule digest key after line ending normalization"
                );
            }
            Ok(Value::Object(sorted.into_iter().collect()))
        }
        Value::Null | Value::Number(_) => {
            bail!("rule digest input cannot contain null, floats or integers beyond 64 bits")
        }
    }
}

pub(crate) fn normalize_line_endings(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}
