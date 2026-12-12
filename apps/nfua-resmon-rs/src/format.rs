//! Exact number and unit formatting matching `nfua_common.fmt` and `nfua_resmon/ui/tabs.py`.

/// Format an integer with comma thousands separators (`1234567` -> `"1,234,567"`).
pub fn fmt_int(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a floating-point number with `decimals` decimal places and comma separators.
pub fn fmt_num(v: f64, decimals: usize) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    if decimals == 0 {
        return fmt_int(v.round() as i64);
    }
    let neg = v < 0.0;
    let abs = v.abs();
    let s = format!("{abs:.decimals$}");
    let (int_part, frac_part) = s.split_once('.').unwrap_or((&s, ""));
    let int_val = int_part.parse::<i64>().unwrap_or(0);
    let mut out = if neg && (int_val > 0 || frac_part.chars().any(|c| c != '0')) {
        format!("-{}", fmt_int(int_val))
    } else {
        fmt_int(int_val)
    };
    out.push('.');
    out.push_str(frac_part);
    out
}

pub fn n0(v: f64) -> String {
    fmt_num(v, 0)
}

pub fn n2(v: f64) -> String {
    fmt_num(v, 2)
}

pub fn pct0(v: f64) -> String {
    fmt_num(v, 0)
}

pub fn kb(bytes: u64) -> String {
    fmt_int((bytes / 1024) as i64)
}

pub fn mb(bytes: u64) -> String {
    fmt_int((bytes / (1024 * 1024)) as i64)
}

pub fn bits(bytes_per_sec: f64) -> String {
    let b = bytes_per_sec * 8.0;
    if b >= 1e6 {
        format!("{} Mbps", fmt_num(b / 1e6, 1))
    } else {
        format!("{} Kbps", fmt_num(b / 1e3, 0))
    }
}

pub fn bps_text(v: f64) -> String {
    if v >= (1u64 << 20) as f64 {
        format!("{} MB/sec", fmt_num(v / (1u64 << 20) as f64, 1))
    } else if v >= 1024.0 {
        format!("{} KB/sec", fmt_num(v / 1024.0, 0))
    } else {
        format!("{} B/sec", fmt_int(v as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_formatting() {
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(999), "999");
        assert_eq!(fmt_int(1000), "1,000");
        assert_eq!(fmt_int(19_454_327), "19,454,327");
        assert_eq!(n2(1.691), "1.69");
        assert_eq!(n2(0.0), "0.00");
        assert_eq!(kb(1_667_668 * 1024), "1,667,668");
        assert_eq!(mb(65_536 * 1024 * 1024), "65,536");
        assert_eq!(bits(27_625.0), "221 Kbps");
        assert_eq!(bits(2_000_000.0), "16.0 Mbps");
        assert_eq!(bps_text(22.5 * 1048576.0), "22.5 MB/sec");
        assert_eq!(bps_text(4096.0), "4 KB/sec");
        assert_eq!(bps_text(512.0), "512 B/sec");
    }
}
