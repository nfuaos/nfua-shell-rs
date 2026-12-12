//! GRUB side: the ESP router (systemd-boot mode), `/etc/default/grub` keys for the GRUB modes,
//! and a `grub-script-check` wrapper.

use std::fmt::Write as _;
use std::path::Path;

/// Router path on the ESP (next to the signed `grubx64.efi`, read via `$cmdpath`).
pub const ROUTER_REL: &str = "EFI/ubuntu/grub.cfg";
pub const ROUTER_HEADER: &str = "# NFUA OS boot router (nfua-bootctl).";
/// BIOS / GRUB-lean background picture.
pub const GRUB_BACKGROUND: &str = "/boot/grub/nfua-3x3.png";

/// One Secure Boot kernel on the ESP (`$esp/nfua/<kver>/{linux,initrd}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbKernel {
    pub kver: String,
}

/// A restore snapshot reachable under Secure Boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRoute {
    pub id: String,
    pub title: String,
    /// Signed kernel inside that snapshot (its files are kept on the ESP).
    pub kver: String,
    pub cmdline: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterInput {
    /// FAT volume id of the ESP (`ABCD-1234`); `None` keeps GRUB's own `$root`.
    pub esp_uuid: Option<String>,
    /// Kernels for Secure Boot, newest first (at most two are listed).
    pub sb_kernels: Vec<SbKernel>,
    /// `true` when the Secure Boot kernels are the MOK-signed NFUA ones.
    pub sb_nfua: bool,
    pub cmdline_sb: Vec<String>,
    pub snapshots: Vec<SnapshotRoute>,
    /// systemd-boot is on the ESP with something to start (the non-Secure-Boot default).
    pub sdboot: bool,
    /// grub-install's own `EFI/ubuntu/grub.cfg.orig` is on the ESP (the GRUB menu from `/boot`).
    pub orig: bool,
}

/// grub-install's config, kept next to the router and reachable from it.
pub const ORIG_REL: &str = "EFI/ubuntu/grub.cfg.orig";

/// GRUB single-quoted string.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn safe_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn fat_uuid_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The ESP router: hidden and instant; Shift shows the menu. Secure Boot (`$lockdown` /
/// `$shim_lock`, exported by the signed GRUB) picks the signed kernel; otherwise GRUB chainloads
/// systemd-boot, which starts the NFUA UKI.
///
/// GRUB never ends at a `grub>` prompt: every entry checks its files (`[ -f ]`) before loading
/// them, and a numeric `fallback` chain follows the default (another signed kernel, grub-install's
/// own menu from `/boot`, firmware settings). An entry that loads nothing returns, and GRUB moves
/// to the next fallback.
pub fn render_router(r: &RouterInput) -> Result<String, String> {
    for k in &r.sb_kernels {
        if !crate::valid_kver(&k.kver) {
            return Err(format!("bad kernel version {:?}", k.kver));
        }
    }
    for w in r.cmdline_sb.iter().chain(r.snapshots.iter().flat_map(|s| s.cmdline.iter())) {
        if !crate::config::safe_word(w) {
            return Err(format!("unsupported kernel argument {w:?}"));
        }
    }
    if let Some(u) = &r.esp_uuid {
        if !fat_uuid_ok(u) {
            return Err(format!("bad ESP volume id {u:?}"));
        }
    }
    let (sb_id, sb_label) = if r.sb_nfua { ("secure", "NFUA kernel") } else { ("generic", "Canonical kernel") };
    let snaps: Vec<&SnapshotRoute> = r.snapshots.iter().filter(|x| safe_id(&x.id) && crate::valid_kver(&x.kver)).collect();
    let sb: Vec<&SbKernel> = r.sb_kernels.iter().take(2).collect();

    // top-level entries in menu order (index = position; the snapshot submenu counts as one)
    let mut order: Vec<&str> = Vec::new();
    if r.sdboot {
        order.push("sdboot");
    }
    let sb_ids: Vec<String> = (0..sb.len()).map(|i| if i == 0 { sb_id.to_string() } else { format!("{sb_id}-prev") }).collect();
    order.extend(sb_ids.iter().map(String::as_str));
    if !snaps.is_empty() {
        order.push("snapshots");
    }
    if r.orig {
        order.push("orig");
    }
    order.push("fw");
    let idx = |id: &str| order.iter().position(|o| *o == id).map(|i| i.to_string());
    let chain = |ids: &[&str]| -> (String, String) {
        let v: Vec<String> = ids.iter().filter_map(|i| idx(i)).collect();
        (v.first().cloned().unwrap_or_else(|| "fw".into()), v[1.min(v.len())..].join(" "))
    };
    let sb_chain: Vec<&str> = sb_ids.iter().map(String::as_str).chain(["orig", "fw"]).collect();
    let plain_chain: Vec<&str> = ["sdboot"].into_iter().chain(sb_ids.iter().map(String::as_str)).chain(["orig", "fw"]).collect();
    let (sb_default, sb_fallback) = chain(&sb_chain);
    let (default, fallback) = chain(&plain_chain);

    let mut s = String::new();
    let _ = writeln!(s, "{ROUTER_HEADER} Rewritten on every kernel, start-up image, grub or shim change.");
    s.push_str("set timeout_style=hidden\nset timeout=0\n");
    s.push_str("if keystatus --shift; then set timeout_style=menu; set timeout=-1; fi\n");
    s.push_str("set gfxpayload=keep\n");
    s.push_str("set esp=\"$root\"\n");
    if let Some(u) = &r.esp_uuid {
        let _ = writeln!(s, "search --no-floppy --fs-uuid --set=esp {u}");
    }
    s.push_str("set nfua_sb=n\n");
    s.push_str("if [ \"$lockdown\" = \"y\" ]; then set nfua_sb=y; fi\n");
    s.push_str("if [ \"$shim_lock\" = \"y\" ]; then set nfua_sb=y; fi\n");
    let _ = writeln!(s, "if [ \"$nfua_sb\" = \"y\" ]; then");
    let _ = writeln!(s, "\tset default={sb_default}\n\tset fallback=\"{sb_fallback}\"");
    if sb.is_empty() && !r.orig {
        // nothing signed to start: show the menu instead of waiting at a blank screen
        s.push_str("\tset timeout_style=menu\n\tset timeout=-1\n");
    }
    let _ = writeln!(s, "else\n\tset default={default}\n\tset fallback=\"{fallback}\"\nfi");
    if r.sdboot {
        s.push_str("menuentry 'NFUA OS' --id sdboot {\n\tif [ -f \"($esp)/EFI/systemd/systemd-bootx64.efi\" ]; then\n\t\tchainloader \"($esp)/EFI/systemd/systemd-bootx64.efi\"\n\tfi\n}\n");
    }
    let args = r.cmdline_sb.join(" ");
    let linux_body = |k: &str, args: &str, tab: &str| {
        format!(
            "{tab}if [ -f \"($esp)/nfua/{k}/linux\" ]; then\n{tab}\tif [ -f \"($esp)/nfua/{k}/initrd\" ]; then\n{tab}\t\tlinux \"($esp)/nfua/{k}/linux\" {args}\n{tab}\t\tinitrd \"($esp)/nfua/{k}/initrd\"\n{tab}\tfi\n{tab}fi\n"
        )
    };
    for (k, id) in sb.iter().zip(&sb_ids) {
        let title = format!("NFUA OS (Secure Boot, {sb_label} {})", k.kver);
        let _ = write!(s, "menuentry {} --id {id} {{\n{}}}\n", quote(&title), linux_body(&k.kver, &args, "\t"));
    }
    if !snaps.is_empty() {
        s.push_str("submenu 'Boot previous working snapshot' --id snapshots {\n");
        for sn in snaps {
            let _ = write!(s, "\tmenuentry {} --id snap-{} {{\n{}\t}}\n", quote(&sn.title), sn.id, linux_body(&sn.kver, &sn.cmdline.join(" "), "\t\t"));
        }
        s.push_str("}\n");
    }
    if r.orig {
        let _ = write!(s, "menuentry 'GRUB menu (all installed kernels)' --id orig {{\n\tif [ -f \"($esp)/{ORIG_REL}\" ]; then\n\t\tconfigfile \"($esp)/{ORIG_REL}\"\n\tfi\n}}\n");
    }
    s.push_str("menuentry 'Firmware settings' --id fw {\n\tfwsetup\n}\n");
    Ok(s)
}

/// Replace (or append) `KEY=value` lines in a shell-style defaults file; a commented-out
/// `#KEY=` line is replaced in place. Other lines are kept byte for byte.
pub fn set_keys(existing: &str, keys: &[(&str, String)]) -> String {
    let mut done = vec![false; keys.len()];
    let mut out = String::new();
    for line in existing.lines() {
        let t = line.trim_start();
        let bare = t.trim_start_matches('#').trim_start();
        let key = bare.split('=').next().unwrap_or("").trim();
        if bare.contains('=') {
            if let Some(i) = keys.iter().position(|(k, _)| *k == key) {
                let commented = t.starts_with('#');
                if !done[i] {
                    let _ = writeln!(out, "{}={}", keys[i].0, keys[i].1);
                    done[i] = true;
                    continue;
                } else if !commented {
                    continue; // later duplicate of a key we just set
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    for (i, (k, v)) in keys.iter().enumerate() {
        if !done[i] {
            let _ = writeln!(out, "{k}={v}");
        }
    }
    out
}

/// `/etc/default/grub` keys for a fast GRUB start (GRUB-lean and BIOS modes). A dual-boot
/// computer keeps its visible menu and os-prober.
pub fn fast_grub_keys(dual_boot: bool, timeout: u32, bios_background: bool) -> Vec<(&'static str, String)> {
    let mut k: Vec<(&'static str, String)> = vec![("GRUB_GFXPAYLOAD_LINUX", "keep".into()), ("GRUB_RECORDFAIL_TIMEOUT", "5".into())];
    if !dual_boot {
        if timeout == 0 {
            k.push(("GRUB_TIMEOUT_STYLE", "hidden".into()));
        } else {
            k.push(("GRUB_TIMEOUT_STYLE", "menu".into()));
        }
        k.push(("GRUB_TIMEOUT", timeout.to_string()));
    }
    if bios_background {
        k.push(("GRUB_BACKGROUND", GRUB_BACKGROUND.into()));
    }
    k
}

/// Run `grub-script-check` on a script. `None` when the tool is not installed.
pub fn script_check(text: &str) -> Option<Result<(), String>> {
    let tool = ["/usr/bin/grub-script-check", "/usr/sbin/grub-script-check"].into_iter().find(|p| Path::new(p).exists())?;
    let tmp = std::env::temp_dir().join(format!("nfua-bootctl-check-{}-{}.cfg", std::process::id(), crate::unique()));
    if let Err(e) = std::fs::write(&tmp, text) {
        return Some(Err(e.to_string()));
    }
    let out = std::process::Command::new(tool).arg(&tmp).output();
    let _ = std::fs::remove_file(&tmp);
    Some(match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))),
        Err(e) => Err(e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn input() -> RouterInput {
        RouterInput {
            esp_uuid: Some("1A2B-3C4D".into()),
            sb_kernels: vec![SbKernel { kver: "7.0.0-48-generic".into() }, SbKernel { kver: "7.0.0-45-generic".into() }],
            sb_nfua: false,
            cmdline_sb: words("root=UUID=0f0e rootflags=subvol=@ ro quiet loglevel=3"),
            snapshots: vec![SnapshotRoute {
                id: "20261209T140200".into(),
                title: "Before apt upgrade (09.12.2026 14:02) it's fine".into(),
                kver: "7.0.0-45-generic".into(),
                cmdline: words("root=UUID=0f0e rootflags=subvol=@restore/20261209T140200 ro quiet nfua.snapshot=20261209T140200"),
            }],
            sdboot: true,
            orig: true,
        }
    }

    fn check(text: &str) {
        match script_check(text) {
            Some(Ok(())) => {}
            Some(Err(e)) => panic!("grub-script-check rejected:\n{text}\n{e}"),
            None => eprintln!("grub-script-check not installed: syntax check skipped"),
        }
    }

    /// Top-level menu entry ids in order (what GRUB's numeric `default` / `fallback` index).
    fn top_ids(t: &str) -> Vec<String> {
        t.lines()
            .filter(|l| l.starts_with("menuentry ") || l.starts_with("submenu "))
            .map(|l| l.split(" --id ").nth(1).unwrap().split(' ').next().unwrap().to_string())
            .collect()
    }

    /// `(default, fallback)` of the Secure Boot (`true`) or the plain branch.
    fn branch(t: &str, secure: bool) -> (String, Vec<String>) {
        let body: &str = if secure { t.split("then\n\tset default=").nth(1).unwrap() } else { t.split("else\n\tset default=").nth(1).unwrap() };
        let ids = top_ids(t);
        let def = body.lines().next().unwrap();
        let fb = body.lines().nth(1).unwrap().trim().trim_start_matches("set fallback=").trim_matches('"');
        let name = |n: &str| n.parse::<usize>().map(|i| ids[i].clone()).unwrap_or_else(|_| n.to_string());
        (name(def), fb.split_whitespace().map(name).collect())
    }

    #[test]
    fn router_sb_on_and_off_paths() {
        let t = render_router(&input()).unwrap();
        check(&t);
        assert!(t.starts_with(ROUTER_HEADER));
        assert_eq!(top_ids(&t), ["sdboot", "generic", "generic-prev", "snapshots", "orig", "fw"]);
        assert_eq!(branch(&t, false), ("sdboot".into(), vec!["generic".into(), "generic-prev".into(), "orig".into(), "fw".into()]));
        assert_eq!(branch(&t, true), ("generic".into(), vec!["generic-prev".into(), "orig".into(), "fw".into()]));
        assert!(t.contains("if [ \"$lockdown\" = \"y\" ]; then set nfua_sb=y; fi\n"));
        assert!(t.contains("if [ \"$shim_lock\" = \"y\" ]; then set nfua_sb=y; fi\n"));
        // every load is guarded: a missing file returns to the fallback chain, never to grub>
        assert!(t.contains("\tif [ -f \"($esp)/EFI/systemd/systemd-bootx64.efi\" ]; then\n\t\tchainloader \"($esp)/EFI/systemd/systemd-bootx64.efi\"\n\tfi\n"));
        assert!(t.contains("search --no-floppy --fs-uuid --set=esp 1A2B-3C4D\n"));
        assert!(t.contains("--id generic {\n\tif [ -f \"($esp)/nfua/7.0.0-48-generic/linux\" ]; then\n\t\tif [ -f \"($esp)/nfua/7.0.0-48-generic/initrd\" ]; then\n\t\t\tlinux \"($esp)/nfua/7.0.0-48-generic/linux\" root=UUID=0f0e rootflags=subvol=@ ro quiet loglevel=3\n"));
        for l in t.lines().filter(|l| l.trim_start().starts_with("linux ") || l.trim_start().starts_with("initrd ") || l.trim_start().starts_with("chainloader ") || l.trim_start().starts_with("configfile ")) {
            let indent = l.len() - l.trim_start().len();
            assert!(indent >= 2, "unguarded load: {l}");
        }
        assert!(t.contains("configfile \"($esp)/EFI/ubuntu/grub.cfg.orig\""), "grub-install's menu stays reachable");
        assert!(t.contains("submenu 'Boot previous working snapshot' --id snapshots {"));
        assert!(t.contains("'Before apt upgrade (09.12.2026 14:02) it'\\''s fine'"));
        assert!(t.contains("rootflags=subvol=@restore/20261209T140200"));
        assert!(t.contains("fwsetup"));
        assert!(t.contains("set timeout=0\n"));
        assert!(!t.contains("nfua.boot="));
        assert_eq!(t, render_router(&input()).unwrap(), "deterministic");
    }

    #[test]
    fn router_without_signed_kernel_never_chainloads_under_secure_boot() {
        let r = RouterInput { sb_kernels: vec![], snapshots: vec![], esp_uuid: None, ..input() };
        let t = render_router(&r).unwrap();
        check(&t);
        assert_eq!(branch(&t, true), ("orig".into(), vec!["fw".into()]), "Secure Boot: grub-install's menu from /boot");
        assert_eq!(branch(&t, false), ("sdboot".into(), vec!["orig".into(), "fw".into()]));
        assert!(!t.contains("--id generic"));
        assert!(!t.contains("search "));
        // nothing signed and no GRUB menu either: show the menu (firmware settings) and wait
        let r = RouterInput { orig: false, ..r };
        let t = render_router(&r).unwrap();
        check(&t);
        assert_eq!(branch(&t, true), ("fw".into(), vec![]));
        assert!(t.contains("\tset timeout_style=menu\n\tset timeout=-1\n"));
    }

    #[test]
    fn router_without_systemd_boot_starts_the_signed_kernel() {
        let r = RouterInput { sdboot: false, ..input() };
        let t = render_router(&r).unwrap();
        check(&t);
        assert!(!t.contains("chainloader"));
        assert_eq!(branch(&t, false), ("generic".into(), vec!["generic-prev".into(), "orig".into(), "fw".into()]));
        let r = RouterInput { sdboot: false, sb_kernels: vec![], snapshots: vec![], ..input() };
        let t = render_router(&r).unwrap();
        assert_eq!(branch(&t, false), ("orig".into(), vec!["fw".into()]));
    }

    #[test]
    fn router_nfua_secure_boot_kernel_opt_in() {
        let r = RouterInput { sb_kernels: vec![SbKernel { kver: "7.3.8-nfua2".into() }], sb_nfua: true, snapshots: vec![], ..input() };
        let t = render_router(&r).unwrap();
        check(&t);
        assert_eq!(branch(&t, true).0, "secure");
        assert!(t.contains("linux \"($esp)/nfua/7.3.8-nfua2/linux\""));
    }

    #[test]
    fn router_refuses_injection() {
        let mut r = input();
        r.cmdline_sb.push("x;reboot".into());
        assert!(render_router(&r).is_err());
        let mut r = input();
        r.sb_kernels[0].kver = "7.0}/../x".into();
        assert!(render_router(&r).is_err());
        let mut r = input();
        r.esp_uuid = Some("x y".into());
        assert!(render_router(&r).is_err());
    }

    #[test]
    fn defaults_keys_are_set_in_place() {
        let before = "GRUB_DEFAULT=0\nGRUB_TIMEOUT=5\n#GRUB_GFXPAYLOAD_LINUX=text\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\nGRUB_TIMEOUT=7\n";
        let after = set_keys(before, &fast_grub_keys(false, 0, false));
        assert_eq!(
            after,
            "GRUB_DEFAULT=0\nGRUB_TIMEOUT=0\nGRUB_GFXPAYLOAD_LINUX=keep\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\nGRUB_RECORDFAIL_TIMEOUT=5\nGRUB_TIMEOUT_STYLE=hidden\n"
        );
        // dual boot keeps the visible menu
        let dual = set_keys(before, &fast_grub_keys(true, 0, true));
        assert!(dual.contains("GRUB_TIMEOUT=5\n"));
        assert!(!dual.contains("GRUB_TIMEOUT_STYLE"));
        assert!(dual.contains("GRUB_BACKGROUND=/boot/grub/nfua-3x3.png\n"));
        // idempotent
        assert_eq!(set_keys(&after, &fast_grub_keys(false, 0, false)), after);
    }

    #[test]
    fn shipped_grub_d_router_script_output_is_valid_grub() {
        // the text 01_nfua_sb_router prints, with a sample id
        let id = "gnulinux-advanced-0f0e>gnulinux-7.0.0-48-generic-advanced-0f0e";
        let t = format!(
            "if [ \"$lockdown\" = \"y\" ]; then set default=\"{id}\"; fi\nif [ \"$shim_lock\" = \"y\" ]; then set default=\"{id}\"; fi\n"
        );
        check(&t);
    }
}
