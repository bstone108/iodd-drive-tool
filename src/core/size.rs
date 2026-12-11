use crate::core::limits::{GIB, MAX_DISK_BYTES, MIB, MIN_DISK_BYTES};

/// Why a size string was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeError {
    Empty,
    Invalid,
    TooSmall,
    TooLarge,
}

impl std::fmt::Display for SizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "Enter an image size."),
            Self::Invalid => {
                write!(
                    f,
                    "Could not read that size. Use a number with K, M, G, or T."
                )
            }
            Self::TooSmall => write!(f, "Size is below the 1 MiB minimum."),
            Self::TooLarge => write!(f, "Size is above the 2040 GiB maximum."),
        }
    }
}

/// A parsed disk size, before and after rounding up to a whole MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedSize {
    pub requested_bytes: u64,
    pub rounded_bytes: u64,
}

/// Parse a binary size.
///
/// `K`/`M`/`G`/`T` and the `KiB`/`MiB`/`GiB`/`TiB` forms are powers of 1024.
/// `KB`/`MB`/`GB`/`TB` are accepted as the same binary units. A bare number is
/// a byte count. Values of at least 1 MiB are rounded up to the next whole
/// MiB. Anything under 1 MiB, or anything that rounds above 2040 GiB, is
/// rejected.
pub fn parse_size(input: &str) -> Result<ParsedSize, SizeError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(SizeError::Empty);
    }
    let split_at = text
        .find(|ch: char| ch.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split_at);
    let number = number.trim();
    let unit = unit.trim();
    if number.is_empty() || unit.chars().any(|ch| !ch.is_ascii_alphabetic()) {
        return Err(SizeError::Invalid);
    }
    let multiplier = unit_multiplier(unit).ok_or(SizeError::Invalid)?;
    let (numerator, denominator) = parse_decimal(number)?;
    let requested = mul_div_ceil(numerator, multiplier, denominator)?;
    let requested = u64::try_from(requested).map_err(|_| SizeError::TooLarge)?;
    if requested < MIN_DISK_BYTES {
        return Err(SizeError::TooSmall);
    }
    let rounded = requested.div_ceil(MIB) * MIB;
    if rounded > MAX_DISK_BYTES {
        return Err(SizeError::TooLarge);
    }
    Ok(ParsedSize {
        requested_bytes: requested,
        rounded_bytes: rounded,
    })
}

fn unit_multiplier(unit: &str) -> Option<u128> {
    match unit.to_ascii_lowercase().as_str() {
        "" | "b" | "byte" | "bytes" => Some(1),
        "k" | "kb" | "kib" => Some(1024),
        "m" | "mb" | "mib" => Some(u128::from(MIB)),
        "g" | "gb" | "gib" => Some(u128::from(GIB)),
        "t" | "tb" | "tib" => Some(1024u128.pow(4)),
        _ => None,
    }
}

/// Decimal text as `numerator / denominator`.
fn parse_decimal(text: &str) -> Result<(u128, u128), SizeError> {
    if text.starts_with(['+', '-']) {
        return Err(SizeError::Invalid);
    }
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => {
            if fraction.is_empty() || fraction.contains('.') {
                return Err(SizeError::Invalid);
            }
            (whole, fraction)
        }
        None => (text, ""),
    };
    if whole.is_empty() && fraction.is_empty() {
        return Err(SizeError::Invalid);
    }
    let digits = format!("{whole}{fraction}");
    if digits.is_empty()
        || !digits.chars().all(|ch| ch.is_ascii_digit())
        || !whole.chars().all(|ch| ch.is_ascii_digit())
        || !fraction.chars().all(|ch| ch.is_ascii_digit())
    {
        return Err(SizeError::Invalid);
    }
    if digits.len() > 39 {
        return Err(SizeError::TooLarge);
    }
    let numerator = digits.parse::<u128>().map_err(|_| SizeError::TooLarge)?;
    let denominator = 10u128
        .checked_pow(u32::try_from(fraction.len()).map_err(|_| SizeError::TooLarge)?)
        .ok_or(SizeError::TooLarge)?;
    Ok((numerator, denominator))
}

fn mul_div_ceil(numerator: u128, multiplier: u128, denominator: u128) -> Result<u128, SizeError> {
    if denominator == 0 {
        return Err(SizeError::Invalid);
    }
    let product = numerator
        .checked_mul(multiplier)
        .ok_or(SizeError::TooLarge)?;
    Ok(product.div_ceil(denominator))
}

/// Integer byte count with thousands separators.
pub fn format_bytes(bytes: u64) -> String {
    let text = bytes.to_string();
    let mut out = String::with_capacity(text.len() + text.len() / 3);
    for (index, ch) in text.chars().enumerate() {
        if index > 0 && (text.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Short binary size for free-space labels.
pub fn format_bytes_short(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_binary_units_and_rounds_up_to_a_mib() {
        let one = parse_size("1 MiB").unwrap();
        assert_eq!(one.requested_bytes, MIB);
        assert_eq!(one.rounded_bytes, MIB);

        assert_eq!(parse_size("1M").unwrap().rounded_bytes, MIB);
        assert_eq!(parse_size("1 mb").unwrap().rounded_bytes, MIB);
        assert_eq!(parse_size("1024 KiB").unwrap().rounded_bytes, MIB);
        assert_eq!(parse_size("8 GiB").unwrap().rounded_bytes, 8 * GIB);
        assert_eq!(parse_size("1.5GiB").unwrap().rounded_bytes, (3 * GIB) / 2);

        let partial = parse_size("100.1 MiB").unwrap();
        assert_eq!(partial.rounded_bytes, 101 * MIB);
        assert!(partial.requested_bytes < partial.rounded_bytes);
        assert_eq!(partial.rounded_bytes % MIB, 0);

        let one_point_two_five = parse_size("1.25 MiB").unwrap();
        assert_eq!(one_point_two_five.rounded_bytes, 2 * MIB);
    }

    #[test]
    fn rejects_boundaries() {
        assert_eq!(parse_size("").unwrap_err(), SizeError::Empty);
        assert_eq!(parse_size("   ").unwrap_err(), SizeError::Empty);
        assert_eq!(parse_size("MiB").unwrap_err(), SizeError::Invalid);
        assert_eq!(parse_size("1.2.3 MiB").unwrap_err(), SizeError::Invalid);
        assert_eq!(parse_size("-1 MiB").unwrap_err(), SizeError::Invalid);
        assert_eq!(parse_size("1,5 MiB").unwrap_err(), SizeError::Invalid);
        assert_eq!(parse_size("lots").unwrap_err(), SizeError::Invalid);

        assert_eq!(parse_size("1 KiB").unwrap_err(), SizeError::TooSmall);
        assert_eq!(parse_size("0.5 MiB").unwrap_err(), SizeError::TooSmall);
        assert_eq!(parse_size("1023 KiB").unwrap_err(), SizeError::TooSmall);
        assert_eq!(parse_size("512 KiB").unwrap_err(), SizeError::TooSmall);
        assert_eq!(
            parse_size(&(MIB - 1).to_string()).unwrap_err(),
            SizeError::TooSmall
        );

        assert_eq!(parse_size("2041 GiB").unwrap_err(), SizeError::TooLarge);
        assert_eq!(parse_size("8 TiB").unwrap_err(), SizeError::TooLarge);
        assert_eq!(parse_size("2040.1 GiB").unwrap_err(), SizeError::TooLarge);
    }

    #[test]
    fn accepts_the_exact_maximum_and_rounds_just_under_it() {
        let max = parse_size("2040 GiB").unwrap();
        assert_eq!(max.requested_bytes, MAX_DISK_BYTES);
        assert_eq!(max.rounded_bytes, MAX_DISK_BYTES);

        let just_under = parse_size("2039.1 GiB").unwrap();
        assert!(just_under.rounded_bytes > 2039 * GIB);
        assert!(just_under.rounded_bytes <= MAX_DISK_BYTES);
        assert_eq!(just_under.rounded_bytes % MIB, 0);
    }

    #[test]
    fn formats_bytes_with_separators() {
        assert_eq!(format_bytes(1474560), "1,474,560");
        assert_eq!(format_bytes(MIB), "1,048,576");
        assert_eq!(format_bytes(999), "999");
    }
}
