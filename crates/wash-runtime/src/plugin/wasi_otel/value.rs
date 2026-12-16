//! Decoding of `wasi:otel` values.
//!
//! The WIT `value` type is a JSON document, with byte arrays written as a
//! base64 data URI string. Log bodies and log attributes decode to
//! [`AnyValue`], which can hold every JSON shape. Span, event, link and metric
//! attributes decode to [`Value`], which holds only scalars and arrays of one
//! scalar type.
//!
//! A value that is not decoded keeps its encoded text as a string.
//!
//! `serde_json` reads an integer past the `u64` and `i64` ranges as a double,
//! so such a number is rounded.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use opentelemetry::logs::AnyValue;
use opentelemetry::{Array, Key, KeyValue, StringValue, Value};
use serde_json::Value as Json;

const BYTES_PREFIX: &str = "data:application/octet-stream;base64,";

/// How many bytes of encoded arrays and objects the host decodes per log
/// record. A decoded element takes far more memory than its JSON text, records
/// wait in the export queue, and the guest picks their size.
const MAX_LOG_CONTAINER_BYTES: usize = 32 * 1024;

/// How deeply a decoded log value can nest. OTLP spends up to three protobuf
/// messages per level, and a receiver that hits its recursion limit rejects the
/// whole batch, including other workloads' records.
const MAX_LOG_DEPTH: usize = 16;

/// How many bytes of encoded arrays the host decodes per span or metric data
/// point. A span's events and links share its budget. A decoded element can
/// take several times the memory of its JSON text, and the guest picks how many
/// attributes a span or data point has. This bounds the decoding cost of each
/// span or data point, not of a whole export, which can hold many.
const MAX_ATTRIBUTE_ARRAY_BYTES: usize = 64 * 1024;

/// How many bytes of attribute keys and values the host keeps per span, with
/// its events and links, or per metric data point. Spans wait in an export
/// queue shared by every workload, so one guest's oversized text would crowd
/// out the others' spans.
const MAX_ATTRIBUTE_BYTES: usize = 128 * 1024;

/// Decodes the body and attributes of one log record, which share a budget
/// for arrays and objects.
pub(super) struct LogDecoder {
    container_bytes_left: usize,
}

impl Default for LogDecoder {
    fn default() -> Self {
        Self {
            container_bytes_left: MAX_LOG_CONTAINER_BYTES,
        }
    }
}

impl LogDecoder {
    /// Invalid JSON, nesting past [`MAX_LOG_DEPTH`] and containers past the
    /// record's budget stay strings.
    pub(super) fn decode(&mut self, encoded: &str) -> AnyValue {
        let as_text = || AnyValue::String(encoded.to_owned().into());

        if encoded.trim_start().starts_with(['[', '{']) {
            let Some(left) = self.container_bytes_left.checked_sub(encoded.len()) else {
                return as_text();
            };
            self.container_bytes_left = left;
        }

        serde_json::from_str(encoded)
            .ok()
            .filter(|json| fits_depth(json, MAX_LOG_DEPTH))
            .map_or_else(as_text, any_value)
    }
}

/// Whether `json` nests no more than `levels` arrays and objects.
fn fits_depth(json: &Json, levels: usize) -> bool {
    let fits_below = |child: &Json| {
        levels
            .checked_sub(1)
            .is_some_and(|below| fits_depth(child, below))
    };

    match json {
        Json::Array(items) => levels > 0 && items.iter().all(fits_below),
        Json::Object(entries) => levels > 0 && entries.values().all(fits_below),
        _ => true,
    }
}

/// `AnyValue` has no null, so null stays the string `null`. An integer between
/// `i64::MAX` and `u64::MAX` stays a string of its digits.
fn any_value(json: Json) -> AnyValue {
    match json {
        Json::Null => AnyValue::String("null".into()),
        Json::Bool(boolean) => AnyValue::Boolean(boolean),
        Json::Number(number) => {
            if let Some(integer) = number.as_i64() {
                AnyValue::Int(integer)
            } else if let Some(double) = number.as_f64().filter(|_| number.is_f64()) {
                AnyValue::Double(double)
            } else {
                AnyValue::String(number.to_string().into())
            }
        }
        Json::String(string) => match decode_bytes(&string) {
            Some(bytes) => AnyValue::Bytes(Box::new(bytes)),
            None => AnyValue::String(string.into()),
        },
        Json::Array(items) => {
            AnyValue::ListAny(Box::new(items.into_iter().map(any_value).collect()))
        }
        Json::Object(entries) => AnyValue::Map(Box::new(
            entries
                .into_iter()
                .map(|(key, value)| (Key::new(key), any_value(value)))
                .collect(),
        )),
    }
}

fn decode_bytes(string: &str) -> Option<Vec<u8>> {
    STANDARD.decode(string.strip_prefix(BYTES_PREFIX)?).ok()
}

/// Decodes the attributes of one span, with its events and links, or of one
/// metric data point, which share a budget for arrays and one for all keys and
/// values.
pub(super) struct AttributeDecoder {
    array_bytes_left: usize,
    bytes_left: usize,
}

impl Default for AttributeDecoder {
    fn default() -> Self {
        Self {
            array_bytes_left: MAX_ATTRIBUTE_ARRAY_BYTES,
            bytes_left: MAX_ATTRIBUTE_BYTES,
        }
    }
}

impl AttributeDecoder {
    /// Decode a span, event, link or metric attribute. `None` when its key no
    /// longer fits the budget; a value that does not fit is cut short.
    pub(super) fn attribute(&mut self, key: &str, encoded: &str) -> Option<KeyValue> {
        self.bytes_left = self.bytes_left.checked_sub(key.len())?;
        Some(KeyValue::new(key.to_owned(), self.value(encoded)))
    }

    /// Guest text kept as it is, such as a span or event name, cut to fit the
    /// budget.
    pub(super) fn text(&mut self, text: &str) -> String {
        let kept = self.take_text_bytes(text);
        text[..kept].to_owned()
    }

    /// Objects are not parsed, since [`Value`] cannot hold them. Arrays past
    /// either budget stay strings.
    fn value(&mut self, encoded: &str) -> Value {
        let start = encoded.trim_start();
        let json = if start.starts_with('{') {
            None
        } else if start.starts_with('[') {
            self.take_array_bytes(encoded.len())
                .then(|| serde_json::from_str(encoded).ok())
                .flatten()
        } else {
            serde_json::from_str(encoded).ok()
        };

        match json {
            Some(Json::String(mut string)) => {
                string.truncate(self.take_text_bytes(&string));
                Value::String(string.into())
            }
            Some(json) => match scalar_or_array(json) {
                Some(Value::Array(array)) => {
                    self.bytes_left -= encoded.len();
                    Value::Array(array)
                }
                Some(scalar) => scalar,
                None => self.encoded_text(encoded),
            },
            None => self.encoded_text(encoded),
        }
    }

    /// Whether an encoded array of `bytes` fits both budgets, taking it from
    /// the array budget if so. The other budget is charged once it decodes.
    fn take_array_bytes(&mut self, bytes: usize) -> bool {
        let fits = bytes <= self.array_bytes_left && bytes <= self.bytes_left;
        if fits {
            self.array_bytes_left -= bytes;
        }
        fits
    }

    /// How much of `text` fits the budget, ending on a character boundary.
    fn take_text_bytes(&mut self, text: &str) -> usize {
        let kept = text.floor_char_boundary(self.bytes_left);
        self.bytes_left -= kept;
        kept
    }

    /// `encoded` kept as its text, cut to fit the budget.
    fn encoded_text(&mut self, encoded: &str) -> Value {
        Value::String(self.text(encoded).into())
    }
}

/// `None` for the shapes [`Value`] cannot hold: null, objects, nested or mixed
/// arrays, and integers past `i64`. Bytes have no type here either, so they
/// stay the data URI string.
fn scalar_or_array(json: Json) -> Option<Value> {
    match json {
        Json::Bool(boolean) => Some(Value::Bool(boolean)),
        Json::Number(number) => match number.as_i64() {
            Some(integer) => Some(Value::I64(integer)),
            None => number.as_f64().filter(|_| number.is_f64()).map(Value::F64),
        },
        Json::String(string) => Some(Value::String(string.into())),
        Json::Array(items) => array(&items).map(Value::Array),
        Json::Null | Json::Object(_) => None,
    }
}

fn array(items: &[Json]) -> Option<Array> {
    // An empty array has no element type; strings are as good as any.
    if items.is_empty() {
        return Some(Array::String(Vec::new()));
    }

    if let Some(booleans) = items.iter().map(Json::as_bool).collect() {
        return Some(Array::Bool(booleans));
    }
    if let Some(integers) = items.iter().map(Json::as_i64).collect() {
        return Some(Array::I64(integers));
    }
    if let Some(doubles) = items.iter().map(exact_double).collect() {
        return Some(Array::F64(doubles));
    }

    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(|string| StringValue::from(string.to_owned()))
        })
        .collect::<Option<_>>()
        .map(Array::String)
}

/// A number as `f64` without rounding. Some guests write a whole double such as
/// `1.0` as `1`, so a double array can hold integers.
fn exact_double(json: &Json) -> Option<f64> {
    if json.is_f64() {
        return json.as_f64();
    }

    json.as_i64()
        .filter(|integer| integer.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS)
        .map(|integer| integer as f64)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn text(string: &str) -> AnyValue {
        AnyValue::String(string.to_owned().into())
    }

    fn log_value(encoded: &str) -> AnyValue {
        LogDecoder::default().decode(encoded)
    }

    fn decoded(encoded: &str) -> Value {
        AttributeDecoder::default()
            .attribute("key", encoded)
            .unwrap()
            .value
    }

    fn strings(items: &[&str]) -> Value {
        Value::Array(Array::String(
            items.iter().map(|item| item.to_string().into()).collect(),
        ))
    }

    #[test]
    fn log_values_keep_their_json_type() {
        for (encoded, expected) in [
            (r#""hello""#, text("hello")),
            (r#""a \"quoted\"\nline""#, text("a \"quoted\"\nline")),
            (r#""42""#, text("42")),
            ("true", AnyValue::Boolean(true)),
            ("-7", AnyValue::Int(-7)),
            ("1.0", AnyValue::Double(1.0)),
            ("null", text("null")),
            ("18446744073709551615", text("18446744073709551615")),
            (
                r#"[1,"two",[false]]"#,
                AnyValue::ListAny(Box::new(vec![
                    AnyValue::Int(1),
                    text("two"),
                    AnyValue::ListAny(Box::new(vec![AnyValue::Boolean(false)])),
                ])),
            ),
            (
                r#"{"inner":{"bytes":"data:application/octet-stream;base64,AAH/"}}"#,
                AnyValue::Map(Box::new(HashMap::from([(
                    Key::new("inner"),
                    AnyValue::Map(Box::new(HashMap::from([(
                        Key::new("bytes"),
                        AnyValue::Bytes(Box::new(vec![0, 1, 255])),
                    )]))),
                )]))),
            ),
        ] {
            assert_eq!(log_value(encoded), expected, "{encoded}");
        }
    }

    #[test]
    fn attributes_keep_the_types_the_api_has() {
        for (encoded, expected) in [
            (r#""hello""#, Value::String("hello".into())),
            ("false", Value::Bool(false)),
            ("-7", Value::I64(-7)),
            ("2.5", Value::F64(2.5)),
            ("[true,false]", Value::Array(Array::Bool(vec![true, false]))),
            ("[1,2]", Value::Array(Array::I64(vec![1, 2]))),
            ("[1,2.5]", Value::Array(Array::F64(vec![1.0, 2.5]))),
            (r#"["a","b"]"#, strings(&["a", "b"])),
            ("[]", strings(&[])),
            (
                r#""data:application/octet-stream;base64,AAH/""#,
                Value::String("data:application/octet-stream;base64,AAH/".into()),
            ),
        ] {
            assert_eq!(decoded(encoded), expected, "{encoded}");
        }
    }

    #[test]
    fn attributes_keep_the_encoded_text_of_shapes_the_api_lacks() {
        for encoded in [
            "null",
            r#"{"a":1}"#,
            "[[1]]",
            r#"[1,"two"]"#,
            "[null]",
            "[9007199254740993,0.5]",
            "18446744073709551615",
        ] {
            assert_eq!(decoded(encoded), Value::String(encoded.into()), "{encoded}");
        }
    }

    #[test]
    fn invalid_json_stays_a_plain_string() {
        for encoded in [
            "",
            "hello",
            "/hello",
            "NaN",
            "1e999",
            r#""unterminated"#,
            "{} trailing",
            "data:application/octet-stream;base64,AAH/",
        ] {
            assert_eq!(log_value(encoded), text(encoded), "{encoded}");
            assert_eq!(decoded(encoded), Value::String(encoded.into()), "{encoded}");
        }
    }

    #[test]
    fn a_data_uri_that_is_not_base64_stays_a_string() {
        let uri = "data:application/octet-stream;base64,not base64!";
        assert_eq!(log_value(&format!("\"{uri}\"")), text(uri));
    }

    #[test]
    fn deeply_nested_input_stays_a_string() {
        let encoded = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(log_value(&encoded), text(&encoded));
        assert_eq!(decoded(&encoded), Value::String(encoded.into()));
    }

    #[test]
    fn integers_at_and_past_the_range_limits() {
        assert_eq!(log_value("-9223372036854775808"), AnyValue::Int(i64::MIN));
        assert_eq!(log_value("9223372036854775807"), AnyValue::Int(i64::MAX));
        assert_eq!(
            log_value("18446744073709551616"),
            AnyValue::Double(18_446_744_073_709_551_616.0)
        );
    }

    #[test]
    fn log_values_nest_only_to_the_depth_limit() {
        let nested = |levels| format!("{}{}", "[".repeat(levels), "]".repeat(levels));

        assert!(matches!(
            log_value(&nested(MAX_LOG_DEPTH)),
            AnyValue::ListAny(_)
        ));
        let too_deep = nested(MAX_LOG_DEPTH + 1);
        assert_eq!(log_value(&too_deep), text(&too_deep));
    }

    #[test]
    fn a_log_record_shares_one_budget_for_containers() {
        let list = format!("[{}0]", "0,".repeat(MAX_LOG_CONTAINER_BYTES / 4));
        let mut decoder = LogDecoder::default();

        assert!(matches!(decoder.decode(&list), AnyValue::ListAny(_)));
        assert_eq!(decoder.decode(&list), text(&list));
        assert_eq!(decoder.decode("1"), AnyValue::Int(1));
    }

    #[test]
    fn long_strings_are_decoded_and_long_arrays_are_not() {
        let long = "a".repeat(MAX_ATTRIBUTE_ARRAY_BYTES + 1);
        let encoded = format!("\"{long}\"");
        assert_eq!(log_value(&encoded), text(&long));
        assert_eq!(decoded(&encoded), Value::String(long.into()));

        let list = format!(" [{}0]", "0,".repeat(MAX_ATTRIBUTE_ARRAY_BYTES / 2));
        assert_eq!(decoded(&list), Value::String(list.into()));
    }

    #[test]
    fn a_span_or_data_point_shares_one_budget_for_arrays() {
        let list = format!("[{}0]", "0,".repeat(MAX_ATTRIBUTE_ARRAY_BYTES / 4));
        let mut decoder = AttributeDecoder::default();

        assert!(matches!(
            decoder.attribute("first", &list).unwrap().value,
            Value::Array(Array::I64(_))
        ));
        assert_eq!(
            decoder.attribute("second", &list).unwrap().value,
            Value::String(list.clone().into())
        );
        assert_eq!(
            decoder.attribute("scalar", "1").unwrap().value,
            Value::I64(1)
        );
    }

    #[test]
    fn text_past_the_budget_is_cut_and_keys_past_it_are_dropped() {
        let mut decoder = AttributeDecoder::default();
        // Leaves one byte, too few for the two-byte `é`.
        let filler = "a".repeat(MAX_ATTRIBUTE_BYTES - "first".len() - "second".len() - 1);
        assert_eq!(
            decoder
                .attribute("first", &format!("\"{filler}\""))
                .unwrap()
                .value,
            Value::String(filler.into())
        );
        assert_eq!(
            decoder.attribute("second", "\"é\"").unwrap().value,
            Value::String("".into())
        );
        assert_eq!(decoder.attribute("k", "1").unwrap().value, Value::I64(1));
        assert!(decoder.attribute("k", "1").is_none());
    }

    #[test]
    fn arrays_past_the_budget_for_all_text_stay_cut_strings() {
        let mut decoder = AttributeDecoder::default();
        let filler = "a".repeat(MAX_ATTRIBUTE_BYTES - "first".len() - "second".len() - 8);
        decoder.attribute("first", &format!("\"{filler}\""));

        let list = "[1,2,3,4,5]";
        assert_eq!(
            decoder.attribute("second", list).unwrap().value,
            Value::String(list[..8].to_owned().into())
        );
    }
}
