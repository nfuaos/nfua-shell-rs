//! Game name for clip folders and file names, decided once at capture start.
//!
//! Order: Steam app manifest name (`SteamAppId`) -> the game's folder under
//! `steamapps/common/` -> the `.exe` folder (skipping generic `bin`/`x64`/… levels) -> `comm`.

use std::fs;
use std::path::{Path, PathBuf};

/// Folder names that never name a game.
const GENERIC_DIRS: &[&str] = &[
    "bin", "bin32", "bin64", "binaries", "win32", "win64", "x64", "x86", "x86_64", "linux64", "linuxsteamrt64",
    "game", "games", "retail", "release", "shipping", "client", "build", "common", "steamapps", "drive_c",
    "program files", "program files (x86)", "pfx", "windows", "system32", "usr", "local", "opt", "home", "mnt",
    "media", "run", "tmp", "srv",
];

/// `"name"` of a Steam `appmanifest_<id>.acf`.
pub fn parse_acf_name(acf: &str) -> Option<String> {
    for line in acf.lines() {
        let mut q = line.trim().split('"').filter(|s| !s.trim().is_empty());
        if q.next().map(|k| k.eq_ignore_ascii_case("name")) == Some(true) {
            let v = q.next()?.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Every `"path"` of `libraryfolders.vdf`.
pub fn parse_library_paths(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.trim().split('"').filter(|s| !s.trim().is_empty()).collect();
            match parts.as_slice() {
                [k, v] if k.eq_ignore_ascii_case("path") => Some(PathBuf::from(v.replace("\\\\", "\\"))),
                _ => None,
            }
        })
        .collect()
}

/// Steam library roots of the user (`~/.local/share/Steam`, `~/.steam/steam` and every library).
pub fn steam_libraries(home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![home.join(".local/share/Steam"), home.join(".steam/steam")];
    for r in roots.clone() {
        if let Ok(t) = fs::read_to_string(r.join("steamapps/libraryfolders.vdf")) {
            roots.extend(parse_library_paths(&t));
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Name from the executable path.
pub fn name_from_exe(exe: &str) -> Option<String> {
    let norm = exe.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(i) = parts.iter().position(|p| p.eq_ignore_ascii_case("common")) {
        if i > 0 && parts[i - 1].eq_ignore_ascii_case("steamapps") {
            if let Some(dir) = parts.get(i + 1) {
                return Some((*dir).to_string());
            }
        }
    }
    // Walk up from the exe's folder past generic levels.
    parts
        .iter()
        .rev()
        .skip(1)
        .find(|d| !GENERIC_DIRS.contains(&d.to_ascii_lowercase().as_str()) && !d.starts_with('.') && **d != "~")
        .map(|d| d.to_string())
}

/// Longest sanitized name in bytes: with `_Replay_YYYY-MM-DD_HH-MM-SS_NNN.mp4` appended the
/// file name stays well under the 255-byte limit of every Linux file system, whatever the script.
pub const MAX_NAME_BYTES: usize = 200;

/// Safe file/folder name: letters, digits, space and `-_.()'+&!` only, single spaces, at most 64
/// chars and [`MAX_NAME_BYTES`] bytes, never empty, never `.`/`..`.
pub fn sanitize(name: &str) -> String {
    let mut out = String::new();
    let name = name.replace("..", " ");
    for c in name.chars() {
        let keep = c.is_alphanumeric() || " -_.()'+&!".contains(c);
        let c = if keep { c } else { ' ' };
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(c);
        if out.chars().count() >= 64 {
            break;
        }
    }
    let t = out.trim().trim_matches('.').trim().to_string();
    if t.is_empty() {
        "Game".into()
    } else {
        t
    }
}

/// Inputs for [`game_name`].
pub struct GameHints<'a> {
    pub steam_app_id: u32,
    pub exe: &'a str,
    pub comm: &'a str,
    pub libraries: &'a [PathBuf],
}

pub fn game_name(h: &GameHints) -> String {
    if h.steam_app_id != 0 {
        for root in h.libraries {
            let p = root.join(format!("steamapps/appmanifest_{}.acf", h.steam_app_id));
            if let Some(n) = fs::read_to_string(&p).ok().as_deref().and_then(parse_acf_name) {
                return sanitize(&n);
            }
        }
    }
    if let Some(n) = name_from_exe(h.exe) {
        return sanitize(&n);
    }
    sanitize(h.comm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acf_and_library_parsing() {
        let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n}\n";
        assert_eq!(parse_acf_name(acf).as_deref(), Some("Counter-Strike 2"));
        assert_eq!(parse_acf_name("\"appid\" \"1\""), None);
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/srv/player/.local/share/Steam\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"/mnt/games/SteamLibrary\"\n\t}\n}";
        assert_eq!(
            parse_library_paths(vdf),
            vec![PathBuf::from("/srv/player/.local/share/Steam"), PathBuf::from("/mnt/games/SteamLibrary")]
        );
    }

    #[test]
    fn long_names_fit_a_file_name_in_any_script() {
        for ch in ["a", "ї", "游", "𠀀"] {
            let n = sanitize(&ch.repeat(300));
            assert!(n.len() <= MAX_NAME_BYTES && n.chars().count() <= 64, "{ch}: {} bytes", n.len());
            assert!(n.chars().all(|c| c.to_string() == ch), "cut on a char boundary");
            let file = format!("{n}_Replay_2026-12-10_12-00-00_999.mp4");
            assert!(file.len() < 255, "{}", file.len());
        }
    }

    #[test]
    fn exe_paths_name_the_game_not_the_bin_folder() {
        assert_eq!(
            name_from_exe("/mnt/g/steamapps/common/Counter-Strike Global Offensive/game/bin/linuxsteamrt64/cs2").as_deref(),
            Some("Counter-Strike Global Offensive")
        );
        assert_eq!(name_from_exe("Z:\\Games\\Overwatch\\_retail_\\Overwatch.exe").as_deref(), Some("_retail_"));
        assert_eq!(name_from_exe("/opt/Dota/bin/win64/dota2.exe").as_deref(), Some("Dota"));
        assert_eq!(name_from_exe("/usr/bin/vkcube"), None, "system folders fall back to comm");
        assert_eq!(name_from_exe(""), None);
        assert_eq!(name_from_exe("~/Games/Foo/bin/foo").as_deref(), Some("Foo"), "home folded to ~ by the layer");
        assert_eq!(name_from_exe("~/foo"), None, "never the home folder itself");
    }

    #[test]
    fn names_are_safe_for_folders() {
        assert_eq!(sanitize("Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(sanitize("../../etc"), "etc");
        assert_eq!(sanitize("a/b\\c:d*e?"), "a b c d e");
        assert_eq!(sanitize("   "), "Game");
        assert_eq!(sanitize(".."), "Game");
        assert_eq!(sanitize("Сталкер 2"), "Сталкер 2", "Cyrillic kept");
        assert!(sanitize(&"x".repeat(500)).chars().count() <= 64);
    }

    #[test]
    fn manifest_beats_exe_beats_comm() {
        let dir = std::env::temp_dir().join(format!("nfua-capture-game-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("steamapps")).unwrap();
        fs::write(dir.join("steamapps/appmanifest_570.acf"), "\"AppState\"\n{\n\"name\" \"Dota 2\"\n}\n").unwrap();
        let libs = [dir.clone()];
        let h = GameHints { steam_app_id: 570, exe: "/x/bin/win64/dota2.exe", comm: "dota2", libraries: &libs };
        assert_eq!(game_name(&h), "Dota 2");
        let h = GameHints { steam_app_id: 999, exe: "/x/MyGame/bin/win64/g.exe", comm: "g", libraries: &libs };
        assert_eq!(game_name(&h), "MyGame");
        let h = GameHints { steam_app_id: 0, exe: "", comm: "vkcube", libraries: &libs };
        assert_eq!(game_name(&h), "vkcube");
        let _ = fs::remove_dir_all(&dir);
    }
}
