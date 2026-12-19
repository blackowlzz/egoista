//! JSON encoding that writes numbers the way `JSON.stringify` does where it
//! matters: the generated contract types hold every number as `f64`, and
//! serde_json would store a timestamp as `1700000000000.0`. Rows and pushes
//! written here keep the TS build's `1700000000000`.

use std::io;

use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter, Serializer};

/// Largest integer `JSON.stringify` writes without an exponent.
const PLAIN_INTEGER_LIMIT: f64 = 1e21;

#[derive(Clone, Copy, Debug, Default)]
struct JsFormatter;

impl Formatter for JsFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        if value.fract() == 0.0 && value.abs() < PLAIN_INTEGER_LIMIT {
            if value.abs() < 9_007_199_254_740_992.0 {
                // `-0` stringifies as `0`.
                return write!(writer, "{}", value as i64);
            }
            return write!(writer, "{value:.0}");
        }
        CompactFormatter.write_f64(writer, value)
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }
}

/// Serialize compactly with JS number formatting.
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<String> {
    let mut out = Vec::with_capacity(128);
    let mut serializer = Serializer::with_formatter(&mut out, JsFormatter);
    value.serialize(&mut serializer)?;
    // SAFETY-free: serde_json only writes valid UTF-8.
    Ok(String::from_utf8(out).expect("serde_json writes UTF-8"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn writes_integral_numbers_without_a_fraction() {
        let value = serde_json::json!({ "a": 1_700_000_000_000.0_f64, "b": 0.5, "c": -0.0_f64, "d": 3 });
        assert_eq!(super::to_string(&value).unwrap(), r#"{"a":1700000000000,"b":0.5,"c":0,"d":3}"#);
    }
}
