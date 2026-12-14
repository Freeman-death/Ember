use super::InterchangeError;
use serde::de::{Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};
use serde_saphyr::{budget, options, ser_options, MergeKeyPolicy, NonFiniteFloatPolicy};
use std::fmt;

pub(super) fn decode(text: &str) -> Result<Value, InterchangeError> {
    serde_saphyr::from_str_with_options::<YamlTree>(
        text,
        options! {
            merge_keys: MergeKeyPolicy::AsOrdinary,
            reject_unsupported_tags: true,
            strict_booleans: true,
            non_finite_float_policy: NonFiniteFloatPolicy::Strict,
            budget: budget! {
                max_depth: 127,
                max_documents: 1,
                max_aliases: 0,
                max_anchors: 0,
            },
        },
    )
    .map(|tree| tree.0)
    .map_err(|error| {
        let location = error.location();
        InterchangeError::Yaml {
            line: location.map_or(1, |location| location.line()),
            column: location.map_or(1, |location| location.column()),
        }
    })
}

pub(super) fn encode(value: &Value) -> Result<Vec<u8>, InterchangeError> {
    let yaml = serde_saphyr::to_string_with_options(value, ser_options! { quote_all: true })
        .map_err(|_| InterchangeError::YamlEncoding)?;
    Ok(yaml.into_bytes())
}

// Deserialize keys through the same untyped visitor as values, so YAML's
// implicit scalar types cannot be silently coerced into JSON object keys.
struct YamlTree(Value);

impl<'de> Deserialize<'de> for YamlTree {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(TreeVisitor).map(Self)
    }
}

struct TreeVisitor;

impl<'de> Visitor<'de> for TreeVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML value representable by JSON")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite workflow number"))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut array: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(YamlTree(value)) = array.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some((YamlTree(key), YamlTree(value))) = map.next_entry()? {
            let Value::String(key) = key else {
                return Err(A::Error::custom("workflow YAML map keys must be strings"));
            };
            if values.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate workflow YAML key"));
            }
        }
        Ok(Value::Object(values))
    }
}
