//! Classic desktop 3-significant-digit byte size formatter matching `nfua_common.fmt.size`.
//!
//! Examples:
//! - `0` -> `"0 bytes"`
//! - `1024` -> `"1.00 KB"`
//! - `655360` -> `"640 KB"`
//! - `1228800` -> `"1.17 MB"`
//! - `15728640` -> `"15.0 MB"`
//! - `1213486160` -> `"1.13 GB"`

const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB", "PB"];

fn three_digits(n: u128, div: u128) -> String {
    let h = (n * 100) / div; // truncated hundredths (never rounded up)
    if h >= 10000 {
        format!("{}", h / 100)
    } else if h >= 1000 {
        format!("{}.{}", h / 100, (h % 100) / 10)
    } else {
        format!("{}.{:02}", h / 100, h % 100)
    }
}

/// Format a byte count with three significant digits (truncated, unit switches at 1000).
pub fn fmt_size(bytes: u64) -> String {
    let n = bytes as u128;
    let step: u128 = 1024;
    if n < step {
        return format!("{n} {}", UNITS[0]);
    }
    let mut div = step;
    for (idx, unit) in UNITS.iter().enumerate().skip(1) {
        if n < 1000 * div || idx == UNITS.len() - 1 {
            return format!("{} {unit}", three_digits(n, div));
        }
        div *= step;
    }
    format!("{n} bytes")
}

/// Parse sizes such as `"1.8G"`, `"120.5M"`, `"512K"`, `"900B"` into bytes.
pub fn parse_size(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let num_str = &text[start..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() {
                let unit = match bytes[i] {
                    b'B' => Some(1.0_f64),
                    b'K' => Some(1024.0_f64),
                    b'M' => Some(1024.0_f64 * 1024.0),
                    b'G' => Some(1024.0_f64 * 1024.0 * 1024.0),
                    b'T' => Some(1024.0_f64 * 1024.0 * 1024.0 * 1024.0),
                    _ => None,
                };
                if let (Some(mult), Ok(val)) = (unit, num_str.parse::<f64>()) {
                    return Some((val * mult) as u64);
                }
            }
        } else {
            i += 1;
        }
    }
    None
}
