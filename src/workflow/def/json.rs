//! Decode workflow JSON with round-trip float precision, scoped to definitions.

use serde::de::{Error, MapAccess, SeqAccess, Visitor};
use serde::Deserializer;
use serde_json::{value::RawValue, Map, Number, Value};
use std::fmt;

pub(in crate::workflow) fn parse(json: &str) -> serde_json::Result<Value> {
    decode(serde_json::from_str(json)?, 0)
}

fn decode(raw: &RawValue, depth: usize) -> serde_json::Result<Value> {
    let token = raw.get();
    match token.as_bytes().first() {
        Some(b'{' | b'[') => {
            // Raw slices bypass the normal recursive deserializer. Match
            // serde_json's default maximum of 127 nested containers here.
            if depth == 127 {
                return Err(serde_json::Error::custom(
                    "workflow JSON nesting limit exceeded",
                ));
            }
            serde_json::Deserializer::from_str(token)
                .deserialize_any(CompositeValues { depth: depth + 1 })
        }
        Some(b'-' | b'0'..=b'9') => decode_number(token).map(Value::Number),
        _ => serde_json::from_str(token),
    }
}

fn decode_number(token: &str) -> serde_json::Result<Number> {
    // Keep exact signed/unsigned integers, and retain the sign of JSON -0.
    if token != "-0" {
        if let Ok(integer) = token.parse::<u64>() {
            return Ok(integer.into());
        }
        if let Ok(integer) = token.parse::<i64>() {
            return Ok(integer.into());
        }
    }
    token
        .parse::<f64>()
        .ok()
        .and_then(Number::from_f64)
        .ok_or_else(|| serde_json::Error::custom("workflow JSON number is out of range"))
}

struct CompositeValues {
    depth: usize,
}

impl<'de> Visitor<'de> for CompositeValues {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a workflow JSON object or array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(raw) = seq.next_element::<&RawValue>()? {
            values.push(decode(raw, self.depth).map_err(A::Error::custom)?);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some((key, raw)) = map.next_entry::<String, &RawValue>()? {
            let value = decode(raw, self.depth).map_err(A::Error::custom)?;
            if values.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate workflow JSON field"));
            }
        }
        Ok(Value::Object(values))
    }
}
