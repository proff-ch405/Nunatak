//! Byte sizes written by people: `800 GB`, `1.5 TiB`, `500000000`.

use serde::{Deserialize, Deserializer};

/// Parses a size. Decimal units (KB, MB, GB, TB, PB) are powers of 1000;
/// binary units (KiB, MiB, GiB, TiB, PiB) are powers of 1024. A bare number
/// is bytes. Units are case-insensitive and the space is optional.
pub fn parse(text: &str) -> Result<u64, String> {
    let t = text.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    if num.is_empty() {
        return Err(format!("{text:?} does not start with a number"));
    }
    let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        "pb" => 1_000_000_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        "pib" => 1 << 50,
        other => return Err(format!("unknown unit {other:?} in {text:?}")),
    };
    if let Ok(whole) = num.parse::<u64>() {
        return whole
            .checked_mul(multiplier)
            .ok_or_else(|| format!("{text:?} is too large"));
    }
    let value: f64 = num
        .parse()
        .map_err(|_| format!("{num:?} is not a number in {text:?}"))?;
    let bytes = value * multiplier as f64;
    if !bytes.is_finite() || bytes >= u64::MAX as f64 {
        return Err(format!("{text:?} is too large"));
    }
    Ok(bytes.round() as u64)
}

/// Deserializes a size from either an integer (bytes) or a string with a unit.
pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Int(u64),
        Text(String),
    }
    match Raw::deserialize(d)? {
        Raw::Int(n) => Ok(n),
        Raw::Text(s) => parse(&s).map_err(serde::de::Error::custom),
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_units() {
        assert_eq!(parse("1234").unwrap(), 1234);
        assert_eq!(parse("800 GB").unwrap(), 800_000_000_000);
        assert_eq!(parse("800gb").unwrap(), 800_000_000_000);
        assert_eq!(parse("2 TiB").unwrap(), 2 << 40);
        assert_eq!(parse("1.5 TB").unwrap(), 1_500_000_000_000);
        assert_eq!(parse(" 10 b ").unwrap(), 10);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse("").is_err());
        assert!(parse("GB").is_err());
        assert!(parse("10 bananas").is_err());
        assert!(parse("1.2.3 GB").is_err());
        assert!(parse("99999999999 PB").is_err());
    }
}
