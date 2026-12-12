//! Pure-Rust QR Code encoder (ISO/IEC 18004, Byte mode, EC Level M, Versions 1-15)
//! and phone-scannable Wi-Fi payload formatter (`WIFI:T:...;S:...;P:...;;`).
//! Zero external crates, zero network calls.

// (total_data_cw, ec_cw_per_block, g1_blocks, g1_data_cw, g2_blocks, g2_data_cw) for EC Level M
const M_TABLE: [(usize, usize, usize, usize, usize, usize); 15] = [
    (16, 10, 1, 16, 0, 0),
    (28, 16, 1, 28, 0, 0),
    (44, 26, 1, 44, 0, 0),
    (64, 18, 2, 32, 0, 0),
    (86, 24, 2, 43, 0, 0),
    (108, 16, 4, 27, 0, 0),
    (124, 18, 4, 31, 0, 0),
    (154, 22, 2, 38, 2, 39),
    (182, 22, 3, 36, 2, 37),
    (216, 26, 4, 43, 1, 44),
    (254, 30, 1, 50, 4, 51),
    (290, 22, 6, 36, 2, 37),
    (334, 22, 8, 37, 1, 38),
    (365, 24, 4, 40, 5, 41),
    (415, 24, 5, 41, 5, 42),
];

const ALIGN: [&[usize]; 15] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
    &[6, 30, 54],
    &[6, 32, 58],
    &[6, 34, 62],
    &[6, 26, 46, 66],
    &[6, 26, 48, 70],
];

const REMAINDER: [usize; 15] = [0, 7, 7, 7, 7, 7, 0, 0, 0, 0, 0, 0, 0, 3, 3];

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf_tables() -> GfTables {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    for (i, slot) in exp.iter_mut().take(255).enumerate() {
        *slot = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= 0x11d;
        }
    }
    for i in 255..512usize {
        exp[i] = exp[i - 255];
    }
    GfTables { exp, log }
}

fn gf_mul(t: &GfTables, a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        t.exp[t.log[a as usize] as usize + t.log[b as usize] as usize]
    }
}

fn rs_gen(t: &GfTables, n: usize) -> Vec<u8> {
    let mut g = vec![1u8];
    for i in 0..n {
        let mut nxt = vec![0u8; g.len() + 1];
        let root = t.exp[i];
        for (j, &coef) in g.iter().enumerate() {
            nxt[j] ^= coef;
            nxt[j + 1] ^= gf_mul(t, coef, root);
        }
        g = nxt;
    }
    g
}

fn rs_ec(t: &GfTables, data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_gen(t, ec_len);
    let mut rem = Vec::with_capacity(data.len() + ec_len);
    rem.extend_from_slice(data);
    rem.resize(data.len() + ec_len, 0);
    for i in 0..data.len() {
        let coef = rem[i];
        if coef != 0 {
            for j in 1..gen.len() {
                rem[i + j] ^= gf_mul(t, gen[j], coef);
            }
        }
    }
    rem[data.len()..].to_vec()
}

fn escape_wifi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | ';' | ',' | '"' | ':') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Standard phone-scannable Wi-Fi QR string (`WIFI:T:...;S:...;P:...;;`).
pub fn wifi_payload(ssid: &str, security: &str, password: &str, hidden: bool) -> String {
    let sec = match security {
        "wpa-psk" | "sae" | "WPA" => "WPA",
        "wep" | "WEP" => "WEP",
        "open" | "none" | "owe" | "nopass" => "nopass",
        _ => "WPA",
    };
    let mut parts = vec![format!("T:{sec}"), format!("S:{}", escape_wifi(ssid))];
    if sec != "nopass" && !password.is_empty() {
        parts.push(format!("P:{}", escape_wifi(password)));
    }
    if hidden {
        parts.push("H:true".to_string());
    }
    format!("WIFI:{};;", parts.join(";"))
}

fn pick_version(byte_len: usize) -> Result<usize, String> {
    for v in 1..=15usize {
        let cc_bits = if v <= 9 { 8 } else { 16 };
        let cap_bytes = (M_TABLE[v - 1].0 * 8 - 4 - cc_bits) / 8;
        if byte_len <= cap_bytes {
            return Ok(v);
        }
    }
    Err(format!("Data too long for QR code ({byte_len} bytes)"))
}

fn encode_bits(payload: &[u8], version: usize) -> Vec<u8> {
    let total_data_cw = M_TABLE[version - 1].0;
    let mut bits: Vec<u8> = vec![0, 1, 0, 0]; // Byte mode (0100)
    let cc_bits = if version <= 9 { 8 } else { 16 };
    let n = payload.len();
    for shift in (0..cc_bits).rev() {
        bits.push(((n >> shift) & 1) as u8);
    }
    for &b in payload {
        for shift in (0..8).rev() {
            bits.push((b >> shift) & 1);
        }
    }
    let cap_bits = total_data_cw * 8;
    let term = 4.min(cap_bits.saturating_sub(bits.len()));
    bits.extend(std::iter::repeat_n(0u8, term));
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }
    const PAD: [u8; 2] = [0xec, 0x11];
    let mut pi = 0usize;
    while bits.len() < cap_bits {
        let val = PAD[pi % 2];
        for shift in (0..8).rev() {
            bits.push((val >> shift) & 1);
        }
        pi += 1;
    }
    bits.chunks(8)
        .map(|chunk| {
            let mut b = 0u8;
            for (k, &bit) in chunk.iter().enumerate() {
                b |= bit << (7 - k);
            }
            b
        })
        .collect()
}

fn interleave(t: &GfTables, data_cw: &[u8], version: usize) -> Vec<u8> {
    let (_tot, ec_len, g1_n, g1_len, g2_n, g2_len) = M_TABLE[version - 1];
    let mut blocks: Vec<&[u8]> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut pos = 0usize;
    for (count, length) in [(g1_n, g1_len), (g2_n, g2_len)] {
        for _ in 0..count {
            let blk = &data_cw[pos..pos + length];
            pos += length;
            blocks.push(blk);
            ec_blocks.push(rs_ec(t, blk, ec_len));
        }
    }
    let max_data = blocks.iter().map(|b| b.len()).max().unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..max_data {
        for blk in &blocks {
            if i < blk.len() {
                out.push(blk[i]);
            }
        }
    }
    for i in 0..ec_len {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }
    let mut bits = Vec::with_capacity(out.len() * 8 + REMAINDER[version - 1]);
    for cw in out {
        for shift in (0..8).rev() {
            bits.push((cw >> shift) & 1);
        }
    }
    bits.extend(std::iter::repeat_n(0u8, REMAINDER[version - 1]));
    bits
}

fn bch_format(mask_id: usize) -> u32 {
    let data = (mask_id & 0x7) as u32;
    let mut v = data << 10;
    for i in (0..=4).rev() {
        if (v & (1 << (i + 10))) != 0 {
            v ^= 0x537 << i;
        }
    }
    ((data << 10) | v) ^ 0x5412
}

fn bch_version(version: usize) -> u32 {
    let mut v = (version as u32) << 12;
    for i in (0..=5).rev() {
        if (v & (1 << (i + 12))) != 0 {
            v ^= 0x1f25 << i;
        }
    }
    ((version as u32) << 12) | v
}

fn build_base(version: usize) -> (Vec<Vec<bool>>, Vec<Vec<bool>>) {
    let size = 4 * version + 17;
    let mut mat = vec![vec![false; size]; size];
    let mut func = vec![vec![false; size]; size];

    let put = |mat: &mut [Vec<bool>], func: &mut [Vec<bool>], r: usize, c: usize, dark: bool| {
        mat[r][c] = dark;
        func[r][c] = true;
    };

    let finder = |mat: &mut [Vec<bool>], func: &mut [Vec<bool>], r0: isize, c0: isize| {
        for dr in -1isize..=7 {
            for dc in -1isize..=7 {
                let r = r0 + dr;
                let c = c0 + dc;
                if r >= 0 && r < size as isize && c >= 0 && c < size as isize {
                    let dark = (0..=6).contains(&dr)
                        && (0..=6).contains(&dc)
                        && (dr == 0
                            || dr == 6
                            || dc == 0
                            || dc == 6
                            || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                    put(mat, func, r as usize, c as usize, dark);
                }
            }
        }
    };

    finder(&mut mat, &mut func, 0, 0);
    finder(&mut mat, &mut func, 0, (size - 7) as isize);
    finder(&mut mat, &mut func, (size - 7) as isize, 0);

    for &r in ALIGN[version - 1] {
        for &c in ALIGN[version - 1] {
            if func[r][c] {
                continue;
            }
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let dark = dr.abs().max(dc.abs()) != 1;
                    put(
                        &mut mat,
                        &mut func,
                        (r as isize + dr) as usize,
                        (c as isize + dc) as usize,
                        dark,
                    );
                }
            }
        }
    }

    for i in 8..(size - 8) {
        put(&mut mat, &mut func, 6, i, i.is_multiple_of(2));
        put(&mut mat, &mut func, i, 6, i.is_multiple_of(2));
    }

    put(&mut mat, &mut func, 4 * version + 9, 8, true);

    for i in 0..9 {
        if i != 6 {
            func[8][i] = true;
            func[i][8] = true;
        }
    }
    for cell in &mut func[8][size - 8..size] {
        *cell = true;
    }
    for item in func.iter_mut().take(size).skip(size - 7) {
        item[8] = true;
    }

    if version >= 7 {
        let vbits = bch_version(version);
        for i in 0..18usize {
            let bit = ((vbits >> i) & 1) != 0;
            let r = i / 3;
            let c = size - 11 + (i % 3);
            put(&mut mat, &mut func, r, c, bit);
            put(&mut mat, &mut func, c, r, bit);
        }
    }
    (mat, func)
}

fn place_bits(mat: &mut [Vec<bool>], func: &[Vec<bool>], bits: &[u8]) {
    let size = mat.len();
    let mut idx = 0usize;
    let mut up = true;
    let mut c = size as isize - 1;
    while c > 0 {
        if c == 6 {
            c -= 1;
        }
        for step in 0..size {
            let r = if up { size - 1 - step } else { step };
            for dc in [0isize, -1] {
                let col = (c + dc) as usize;
                if !func[r][col] {
                    mat[r][col] = idx < bits.len() && bits[idx] != 0;
                    idx += 1;
                }
            }
        }
        up = !up;
        c -= 2;
    }
}

fn mask_bit(mask_id: usize, r: usize, c: usize) -> bool {
    match mask_id {
        0 => (r + c).is_multiple_of(2),
        1 => r.is_multiple_of(2),
        2 => c.is_multiple_of(3),
        3 => (r + c).is_multiple_of(3),
        4 => ((r / 2) + (c / 3)).is_multiple_of(2),
        5 => ((r * c) % 2) + ((r * c) % 3) == 0,
        6 => (((r * c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        _ => (((r + c) % 2) + ((r * c) % 3)).is_multiple_of(2),
    }
}

fn apply_format(mat: &mut [Vec<bool>], mask_id: usize) {
    let size = mat.len();
    let fmt = bch_format(mask_id);
    const COORDS1: [(usize, usize); 15] = [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    for (i, &(r, c)) in COORDS1.iter().enumerate() {
        mat[r][c] = ((fmt >> (14 - i)) & 1) != 0;
    }
    for i in 0..7usize {
        mat[size - 1 - i][8] = ((fmt >> (14 - i)) & 1) != 0;
    }
    for i in 0..8usize {
        mat[8][size - 8 + i] = ((fmt >> (7 - i)) & 1) != 0;
    }
}

fn penalty(mat: &[Vec<bool>]) -> usize {
    let n = mat.len();
    let mut score = 0usize;
    for r in 0..n {
        let mut run_r = 1usize;
        let mut run_c = 1usize;
        for c in 1..n {
            if mat[r][c] == mat[r][c - 1] {
                run_r += 1;
            } else {
                if run_r >= 5 {
                    score += run_r - 2;
                }
                run_r = 1;
            }
            if mat[c][r] == mat[c - 1][r] {
                run_c += 1;
            } else {
                if run_c >= 5 {
                    score += run_c - 2;
                }
                run_c = 1;
            }
        }
        if run_r >= 5 {
            score += run_r - 2;
        }
        if run_c >= 5 {
            score += run_c - 2;
        }
    }
    for r in 0..(n - 1) {
        for c in 0..(n - 1) {
            let v = mat[r][c];
            if mat[r][c + 1] == v && mat[r + 1][c] == v && mat[r + 1][c + 1] == v {
                score += 3;
            }
        }
    }
    const P1: [bool; 11] = [true, false, true, true, true, false, true, false, false, false, false];
    const P2: [bool; 11] = [false, false, false, false, true, false, true, true, true, false, true];
    for r in 0..n {
        for i in 0..=(n - 11) {
            if mat[r][i..i + 11] == P1 || mat[r][i..i + 11] == P2 {
                score += 40;
            }
            let mut col_ok1 = true;
            let mut col_ok2 = true;
            for k in 0..11 {
                let v = mat[i + k][r];
                if v != P1[k] {
                    col_ok1 = false;
                }
                if v != P2[k] {
                    col_ok2 = false;
                }
            }
            if col_ok1 || col_ok2 {
                score += 40;
            }
        }
    }
    let dark = mat.iter().flatten().filter(|&&v| v).count();
    let pct = (dark * 100) / (n * n);
    let prev5 = pct.saturating_sub(pct % 5).abs_diff(50) / 5;
    let next5 = (pct + (5 - pct % 5)).abs_diff(50) / 5;
    score += prev5.min(next5) * 10;
    score
}

/// Encode UTF-8 text into a square QR boolean matrix (`true` = dark module).
pub fn encode(text: &str) -> Result<Vec<Vec<bool>>, String> {
    let payload = text.as_bytes();
    let version = pick_version(payload.len())?;
    let tables = gf_tables();
    let bits = interleave(&tables, &encode_bits(payload, version), version);
    let (mut base, func) = build_base(version);
    place_bits(&mut base, &func, &bits);
    let size = base.len();
    let mut best: Option<Vec<Vec<bool>>> = None;
    let mut best_score = usize::MAX;
    for mask_id in 0..8 {
        let mut cand = base.clone();
        for r in 0..size {
            for c in 0..size {
                if !func[r][c] && mask_bit(mask_id, r, c) {
                    cand[r][c] = !cand[r][c];
                }
            }
        }
        apply_format(&mut cand, mask_id);
        let sc = penalty(&cand);
        if sc < best_score {
            best_score = sc;
            best = Some(cand);
        }
    }
    best.ok_or_else(|| "QR encoding failed".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wifi_payload_escaping_and_modes() {
        assert_eq!(
            wifi_payload("My;Net:1", "wpa-psk", r#"pa"ss\1,2"#, false),
            r#"WIFI:T:WPA;S:My\;Net\:1;P:pa\"ss\\1\,2;;"#
        );
        assert_eq!(
            wifi_payload("Cafe", "open", "", false),
            "WIFI:T:nopass;S:Cafe;;"
        );
        assert_eq!(
            wifi_payload("Secret", "sae", "hunter22", true),
            "WIFI:T:WPA;S:Secret;P:hunter22;H:true;;"
        );
    }

    #[test]
    fn test_qr_encode_matrix_and_finders() {
        let payload = wifi_payload("Studio-5G", "wpa-psk", "supersecret99", false);
        let mat = encode(&payload).expect("encode QR");
        let n = mat.len();
        assert!(n >= 25 && (n - 17).is_multiple_of(4));
        assert!(mat.iter().all(|row| row.len() == n));
        // Top-left 7x7 finder corners must be dark, inner ring light, 3x3 center dark.
        assert!(mat[0][0] && mat[0][6] && mat[6][0] && mat[6][6]);
        assert!(!mat[1][1] && !mat[1][5] && !mat[5][1] && !mat[5][5]);
        assert!(mat[3][3]);
        // Top-right & bottom-left finder centers must be dark.
        assert!(mat[3][n - 4]);
        assert!(mat[n - 4][3]);
    }
}
