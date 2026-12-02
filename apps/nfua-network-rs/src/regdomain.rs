//! Wireless regulatory domain reader (`regdomain.py` parity).

use crate::gate;
use crate::nm::NmClient;
use serde::{Deserialize, Serialize};
use std::env;
use std::path::Path;
use std::process::Command;

pub const WORLD: &str = "00";
pub const WORLD_WHY: &str = "Wi-Fi rules (which channels may be used and how strong the signal may be) differ by country. Until the country is known, Linux uses the world rules \"00\": only what every country allows, so some channels are missing, 5 GHz networks are found more slowly and the signal is weaker. Many adapters take the country from the router once connected.";
pub const CHANGE_NEEDS_HELPER: &str = "Changing the country needs the Hardware setup helper (NFUA OS's hardware setup installs it on computers with Wi-Fi). NFUA OS sets the country from your region and time zone at install.";
pub const CHANGE_HOW: &str =
    "Choose the country whose Wi-Fi rules apply. It needs an administrator password.";
pub const HELPER_BUS: &str = "io.github.nfuaos.HwSetup1";
pub const HELPER_OBJ: &str = "/io/github/nfuaos/HwSetup1";

pub const COUNTRIES: &[(&str, &str)] = &[
    ("US", "United States"),
    ("GB", "United Kingdom"),
    ("DE", "Germany"),
    ("FR", "France"),
    ("UA", "Ukraine"),
    ("PL", "Poland"),
    ("CA", "Canada"),
    ("JP", "Japan"),
    ("AU", "Australia"),
    ("NL", "Netherlands"),
    ("SE", "Sweden"),
    ("NO", "Norway"),
    ("FI", "Finland"),
    ("ES", "Spain"),
    ("IT", "Italy"),
    ("CH", "Switzerland"),
    ("AT", "Austria"),
    ("CZ", "Czechia"),
    ("RO", "Romania"),
    ("BR", "Brazil"),
    ("KR", "South Korea"),
    ("TW", "Taiwan"),
    ("SG", "Singapore"),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PhyDomain {
    pub phy: String,
    pub country: Option<String>,
    pub self_managed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegDomainInfo {
    pub available: bool,
    pub country: Option<String>,
    pub world: bool,
    pub dfs: String,
    pub phys: Vec<PhyDomain>,
    pub error: String,
}

fn find_iw() -> Option<String> {
    if gate::in_harness() {
        return env::var("NFUA_NETWORK_IW").ok().filter(|s| !s.is_empty());
    }
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        let p = Path::new(dir).join("iw");
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

pub fn parse(text: &str) -> (Option<String>, String, Vec<PhyDomain>) {
    let mut country = None;
    let mut dfs = String::new();
    let mut phys: Vec<PhyDomain> = Vec::new();
    let mut in_phy: Option<usize> = None;

    for raw_line in text.lines() {
        let s = raw_line.trim();
        if s == "global" {
            in_phy = None;
            continue;
        }
        if let Some(rest) = s.strip_prefix("phy#") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let idx = phys.len();
                phys.push(PhyDomain {
                    phy: format!("phy#{digits}"),
                    country: None,
                    self_managed: s.contains("self-managed"),
                });
                in_phy = Some(idx);
                continue;
            }
        }
        if let Some(rest) = s.strip_prefix("country ") {
            if rest.len() >= 3 && rest.as_bytes()[2] == b':' {
                let code = rest[..2].to_string();
                let after = rest[3..].trim();
                let dfs_part = after.split_whitespace().next().unwrap_or("").to_string();
                if let Some(idx) = in_phy {
                    phys[idx].country = Some(code);
                } else {
                    country = Some(code);
                    dfs = dfs_part;
                }
            }
        }
    }
    (country, dfs, phys)
}

pub fn read() -> RegDomainInfo {
    let mut out = RegDomainInfo::default();
    let Some(exe) = find_iw() else {
        out.error = "the iw tool is not installed".to_string();
        return out;
    };
    let res = Command::new(&exe)
        .args(["reg", "get"])
        .env("LC_ALL", "C")
        .output();
    let Ok(output) = res else {
        out.error = "iw could not be run".to_string();
        return out;
    };
    if !output.status.success() {
        let se = String::from_utf8_lossy(&output.stderr);
        let so = String::from_utf8_lossy(&output.stdout);
        let msg = if !se.trim().is_empty() {
            se.trim()
        } else if !so.trim().is_empty() {
            so.trim()
        } else {
            "iw reg get failed"
        };
        out.error = msg.lines().next().unwrap_or("iw reg get failed").chars().take(200).collect();
        return out;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (country, dfs, phys) = parse(&stdout);
    if country.is_none() && phys.is_empty() {
        out.error = "iw gave no regulatory domain".to_string();
        return out;
    }
    let used: Vec<&str> = {
        let p_codes: Vec<&str> = phys
            .iter()
            .filter_map(|p| p.country.as_deref())
            .collect();
        if !p_codes.is_empty() {
            p_codes
        } else {
            country.as_deref().into_iter().collect()
        }
    };
    out.available = true;
    out.world = used.contains(&WORLD);
    out.country = country;
    out.dfs = dfs;
    out.phys = phys;
    out
}

pub fn country_name(code: Option<&str>) -> String {
    let Some(c) = code else {
        return "Unknown".to_string();
    };
    match c {
        "00" => "World",
        "US" => "United States",
        "GB" => "United Kingdom",
        "DE" => "Germany",
        "FR" => "France",
        "UA" => "Ukraine",
        "PL" => "Poland",
        "CA" => "Canada",
        "JP" => "Japan",
        "AU" => "Australia",
        "NL" => "Netherlands",
        "SE" => "Sweden",
        "NO" => "Norway",
        "FI" => "Finland",
        "ES" => "Spain",
        "IT" => "Italy",
        "CH" => "Switzerland",
        "AT" => "Austria",
        "CZ" => "Czechia",
        "RO" => "Romania",
        "BR" => "Brazil",
        "KR" => "South Korea",
        "TW" => "Taiwan",
        "SG" => "Singapore",
        other => other,
    }
    .to_string()
}

pub fn summary(info: &RegDomainInfo) -> String {
    if !info.available {
        return format!(
            "Unknown ({})",
            if info.error.is_empty() {
                "not read"
            } else {
                &info.error
            }
        );
    }
    let mut codes: Vec<&str> = info
        .phys
        .iter()
        .filter_map(|p| p.country.as_deref())
        .collect();
    if codes.is_empty() {
        if let Some(ref c) = info.country {
            codes.push(c.as_str());
        }
    }
    let mut uniq = Vec::new();
    for c in codes {
        if !uniq.contains(&c) {
            uniq.push(c);
        }
    }
    let mut text = uniq
        .into_iter()
        .map(|c| format!("{} ({c})", country_name(Some(c))))
        .collect::<Vec<_>>()
        .join(", ");
    if info.world {
        text.push_str(": the world rules limit channels and signal strength");
    }
    text
}

pub fn helper_ready(client: &mut NmClient) -> bool {
    client.has_service(HELPER_BUS)
}

/// Apply Wi-Fi regulatory domain via `io.github.nfuaos.HwSetup1.SetRegdomain` (gated + polkit).
pub fn set_country(client: &mut NmClient, code: &str) -> Result<(), crate::nm::NmError> {
    let c = code.trim().to_ascii_uppercase();
    if c.len() != 2 || !c.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(crate::nm::NmError::new(
            "Invalid",
            "Country code must be two uppercase ISO letters (e.g. US, DE, UA).",
        ));
    }
    client.call_service_void_str(HELPER_BUS, HELPER_OBJ, HELPER_BUS, "SetRegdomain", &c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_iw_output() {
        let sample = "global\ncountry 00: DFS-UNSET\n\t(2402 - 2472 @ 40), (N/A, 20), (N/A)\nphy#0 (self-managed)\ncountry UA: DFS-ETSI\n";
        let (c, dfs, phys) = parse(sample);
        assert_eq!(c.as_deref(), Some("00"));
        assert_eq!(dfs, "DFS-UNSET");
        assert_eq!(phys.len(), 1);
        assert_eq!(phys[0].phy, "phy#0");
        assert!(phys[0].self_managed);
        assert_eq!(phys[0].country.as_deref(), Some("UA"));
    }
}
