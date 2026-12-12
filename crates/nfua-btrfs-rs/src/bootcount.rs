//! The failed-start counter (the "boot guard").
//!
//! Only a start of a Linux system entry counts: GRUB's `recordfail` (called first by every Linux
//! entry of the distribution's menu) is extended to raise `nfua_tries` in the ESP environment block.
//! Choosing Windows, the firmware setup or a snapshot entry (a trial) never counts, and neither does
//! a recovery-mode entry. `nfua-snapshot boot-good` puts the counter back to `0` once the desktop is
//! up. Two counted starts in a row that never got that far make the next start pick the previous
//! working snapshot (as a read-only trial) by itself; that automatic choice is tagged
//! (`nfua.snapshot.auto=1`) so a trial picked by hand can be told apart. `nfua_next` is a one-time
//! choice (`BootOnce`): it names a trial entry inside the `nfua-snapshots` submenu, is used only when
//! it is one of the entries this menu really has, and only after GRUB saved it as consumed. A promote
//! entry is never chosen automatically.
//!
//! [`grub_start`] and [`linux_start`] are the exact model of [`grub_script`]; the tests drive the
//! model and check that the script carries the same names and numbers, so the two cannot drift apart
//! silently.

use crate::grubenv::{Env, EnvError};

pub const TRIES: &str = "nfua_tries";
pub const NEXT: &str = "nfua_next";
/// Id of the menu entry that starts the previous working snapshot.
pub const PREV_ENTRY: &str = "nfua-snap-prev";
/// Id of the submenu that holds every snapshot entry.
pub const SUBMENU: &str = "nfua-snapshots";
/// Kernel parameter of a fallback the boot guard chose by itself (not by hand).
pub const AUTO_PARAM: &str = "nfua.snapshot.auto=1";
/// Starts without a blessing before the fallback is taken (the fallback is taken at the next one).
pub const FALLBACK_AFTER: u32 = 2;
/// Seconds the menu stays visible after a start that did not finish.
pub const MENU_SECONDS: u32 = 10;

/// What the boot menu does at one start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The normal default entry.
    Default,
    /// A one-time entry asked for with `BootOnce` (the full submenu path GRUB selects).
    OneShot(String),
    /// The previous working snapshot, picked because the last starts never finished.
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub choice: Choice,
    pub menu_visible: bool,
}

/// The counter as a number; anything that is not a small number counts as 0 (GRUB compares text).
pub fn tries(env: &Env) -> u32 {
    match env.get(TRIES) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// The GRUB `default` value of a trial entry inside the snapshot submenu.
pub fn submenu_path(entry: &str) -> String {
    format!("{SUBMENU}>{entry}")
}

/// A one-time entry id: `nfua-snap-<id>` or `nfua-snap-<id>-k<n>`, plain characters only.
pub fn valid_entry(entry: &str) -> bool {
    entry.starts_with("nfua-snap-")
        && entry != PREV_ENTRY
        && !entry.ends_with("-r")
        && entry.len() <= 64
        && entry.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The menu choice at one start, before any entry runs. `has_prev` = the menu has a previous working
/// snapshot entry; `trials` = the trial entries the menu has (the only valid one-time choices);
/// `consumed` = GRUB could save the cleared one-time choice (else it is not used, so a failing
/// write can never replay it). Returns what is chosen and the block as GRUB leaves it.
pub fn grub_start(env: &Env, has_prev: bool, trials: &[String], consumed: bool) -> (Start, Env) {
    let mut after = env.clone();
    let t = tries(env);
    let next = env.get(NEXT).unwrap_or("").to_string();
    let start = if !next.is_empty() {
        let _ = after.set(NEXT, "");
        let ok = consumed && trials.contains(&next);
        if !consumed {
            after = env.clone();
        }
        let choice = if ok { Choice::OneShot(submenu_path(&next)) } else { Choice::Default };
        Start { choice, menu_visible: false }
    } else if t == FALLBACK_AFTER {
        let choice = if has_prev { Choice::Fallback } else { Choice::Default };
        Start { choice, menu_visible: true }
    } else if t == 1 {
        Start { choice: Choice::Default, menu_visible: true }
    } else {
        Start { choice: Choice::Default, menu_visible: false }
    };
    (start, after)
}

/// A Linux system entry (not recovery) starts: `recordfail` raises the counter.
pub fn linux_start(env: &Env) -> Env {
    let mut after = env.clone();
    let t = tries(env);
    let _ = after.set(TRIES, if t == 1 || t == 2 { "2" } else { "1" });
    after
}

/// This start reached a healthy desktop: the counter goes back to 0.
pub fn bless(env: &mut Env) -> Result<(), EnvError> {
    env.set(TRIES, "0")
}

/// The next start runs trial entry `entry` once.
pub fn boot_once(env: &mut Env, entry: &str) -> Result<(), EnvError> {
    if !valid_entry(entry) {
        return Err(EnvError::BadValue(entry.into()));
    }
    env.set(NEXT, entry)
}

/// After a promote (or "go back to the current system"): no counter, no one-time entry.
pub fn reset(env: &mut Env) -> Result<(), EnvError> {
    env.set(TRIES, "0")?;
    env.set(NEXT, "")
}

/// The GRUB script at the top of `nfua-snapshots.cfg`. `esp_uuid` is the FAT volume id (`1A2B-3C4D`);
/// `trials` are the trial entry ids inside the snapshot submenu (anything else is filtered out);
/// `boot_env_writable` = GRUB can write its own `grubenv` in `/boot` (not on btrfs), so the
/// distribution's `recordfail` keeps saving there exactly as before.
pub fn grub_script(esp_uuid: &str, has_prev: bool, trials: &[String], boot_env_writable: bool) -> String {
    let esp: String = esp_uuid.chars().filter(|c| c.is_ascii_hexdigit() || *c == '-').take(16).collect();
    let fallback = if has_prev {
        format!(
            "  elif [ \"${TRIES}\" = \"{FALLBACK_AFTER}\" ]; then\n    set default=\"{PREV_ENTRY}\"; set fallback=\"0\"; set nfua_auto=1; set timeout_style=menu; set timeout={MENU_SECONDS}\n"
        )
    } else {
        format!("  elif [ \"${TRIES}\" = \"{FALLBACK_AFTER}\" ]; then\n    set timeout_style=menu; set timeout={MENU_SECONDS}\n")
    };
    // The distribution's own recordfail, kept as it is (it saves only where GRUB can write).
    let save_recordfail = if boot_env_writable {
        "  if [ -n \"${have_grubenv}\" ]; then if [ -z \"${boot_once}\" ]; then save_env recordfail; fi; fi\n"
    } else {
        ""
    };
    let ids: Vec<&str> = trials.iter().map(String::as_str).filter(|e| valid_entry(e)).collect();
    // The cleared choice is saved first; only when that worked is it matched against the trial
    // entries this menu has (without any, it is only cleared).
    let once = if ids.is_empty() {
        format!("    save_env -f \"$nfua_env\" {NEXT}\n")
    } else {
        format!(
            "    if save_env -f \"$nfua_env\" {NEXT}; then\n\
             \x20     for nfua_e in {}; do\n\
             \x20       if [ \"$nfua_once\" = \"$nfua_e\" ]; then set default=\"{SUBMENU}>$nfua_e\"; fi\n\
             \x20     done\n\
             \x20   fi\n",
            ids.join(" ")
        )
    };
    format!(
        "set nfua_auto=\n\
         search --no-floppy --fs-uuid --set=nfua_esp {esp}\n\
         if [ -n \"$nfua_esp\" -a -f \"($nfua_esp)/EFI/nfua/grubenv\" ]; then\n\
         \x20 set nfua_env=\"($nfua_esp)/EFI/nfua/grubenv\"\n\
         \x20 load_env -f \"$nfua_env\" {TRIES} {NEXT}\n\
         \x20 export nfua_env\n\
         \x20 export {TRIES}\n\
         \x20 if [ -n \"${NEXT}\" ]; then\n\
         \x20   set nfua_once=\"${NEXT}\"; set {NEXT}=\n\
         {once}\
         {fallback}\
         \x20 elif [ \"${TRIES}\" = \"1\" ]; then\n\
         \x20   set timeout_style=menu; set timeout={MENU_SECONDS}\n\
         \x20 fi\n\
         fi\n\
         function nfua_count_start {{\n\
         \x20 if [ -z \"$nfua_env\" ]; then return; fi\n\
         \x20 if regexp \"recovery\" \"$chosen\"; then return; fi\n\
         \x20 if [ \"${TRIES}\" = \"1\" -o \"${TRIES}\" = \"2\" ]; then set {TRIES}=2; else set {TRIES}=1; fi\n\
         \x20 save_env -f \"$nfua_env\" {TRIES}\n\
         }}\n\
         function recordfail {{\n\
         \x20 set recordfail=1\n\
         {save_recordfail}\
         \x20 nfua_count_start\n\
         }}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trials() -> Vec<String> {
        vec!["nfua-snap-20261209-211400".into(), "nfua-snap-20261209-211400-k1".into()]
    }

    /// One boot: the menu choice, then (only for a Linux system entry) the count.
    fn boot(env: &Env, linux: bool) -> (Start, Env) {
        let (s, after) = grub_start(env, true, &trials(), true);
        let after = if linux && s.choice == Choice::Default { linux_start(&after) } else { after };
        (s, after)
    }

    #[test]
    fn two_unblessed_starts_fall_back_on_the_third() {
        let mut env = Env::new();
        // An update was installed; the machine restarts into a broken desktop and nobody blesses it.
        let (s1, e1) = boot(&env, true);
        assert_eq!(s1, Start { choice: Choice::Default, menu_visible: false });
        let (s2, e2) = boot(&e1, true);
        assert_eq!(s2, Start { choice: Choice::Default, menu_visible: true });
        let (s3, e3) = boot(&e2, true);
        assert_eq!(s3, Start { choice: Choice::Fallback, menu_visible: true });
        // It keeps starting the working snapshot until the user decides.
        let (s4, _) = boot(&e3, true);
        assert_eq!(s4.choice, Choice::Fallback);
        // A healthy start resets everything.
        env = e3;
        bless(&mut env).unwrap();
        let (s5, e5) = boot(&env, true);
        assert_eq!(s5, Start { choice: Choice::Default, menu_visible: false });
        assert_eq!(tries(&e5), 1);
    }

    #[test]
    fn blessed_starts_never_fall_back() {
        let mut env = Env::new();
        for _ in 0..10 {
            let (s, mut after) = boot(&env, true);
            assert_eq!(s.choice, Choice::Default);
            bless(&mut after).unwrap();
            env = after;
        }
    }

    /// Windows, the firmware setup, a recovery entry or a trial picked by hand: no Linux system
    /// start, no count. Any number of them never makes the next normal start fall back.
    #[test]
    fn starts_that_are_not_nfua_os_never_count() {
        let mut env = Env::new();
        for _ in 0..5 {
            let (s, after) = boot(&env, false);
            assert_eq!(s.choice, Choice::Default);
            env = after;
        }
        assert_eq!(tries(&env), 0);
        let (s, _) = boot(&env, true);
        assert_eq!(s, Start { choice: Choice::Default, menu_visible: false });
        // The script counts only in recordfail, never at the top, and skips recovery entries.
        let script = grub_script("1A2B-3C4D", true, &trials(), false);
        let top = script.split("function nfua_count_start").next().unwrap();
        assert!(!top.contains(&format!("set {TRIES}=")), "the menu itself never counts:\n{top}");
        assert!(!top.contains(&format!("save_env -f \"$nfua_env\" {TRIES}")));
        assert!(script.contains("function recordfail {") && script.contains("  nfua_count_start\n"));
        assert!(script.contains("if regexp \"recovery\" \"$chosen\"; then return; fi"));
        // Entries inside a submenu (the distribution's "Advanced options") run in a new GRUB context
        // that only sees exported variables: the counter must be exported to count there too.
        assert!(script.contains("  export nfua_env\n") && script.contains("  export nfua_tries\n"));
        // On btrfs /boot GRUB cannot save its own grubenv: recordfail stays as the distribution has it.
        assert!(!script.contains("save_env recordfail"));
        assert!(grub_script("1A2B-3C4D", true, &trials(), true).contains("save_env recordfail"));
    }

    #[test]
    fn without_a_previous_snapshot_the_menu_just_shows() {
        let mut env = Env::new();
        env.set(TRIES, "2").unwrap();
        assert_eq!(grub_start(&env, false, &trials(), true).0, Start { choice: Choice::Default, menu_visible: true });
    }

    #[test]
    fn one_shot_selects_the_submenu_entry_once_and_only_a_real_trial() {
        let mut env = Env::new();
        boot_once(&mut env, "nfua-snap-20261209-211400").unwrap();
        let (s, after) = grub_start(&env, true, &trials(), true);
        assert_eq!(s.choice, Choice::OneShot("nfua-snapshots>nfua-snap-20261209-211400".into()));
        assert_eq!(after.get(NEXT), Some(""));
        assert_eq!(grub_start(&after, true, &trials(), true).0.choice, Choice::Default);
        // The clear could not be saved: not used (never replayed), the block is as it was.
        let (s, kept) = grub_start(&env, true, &trials(), false);
        assert_eq!(s.choice, Choice::Default);
        assert_eq!(kept.get(NEXT), Some("nfua-snap-20261209-211400"));
        // An entry this menu does not have (deleted snapshot): cleared, the normal start runs.
        let mut gone = Env::new();
        boot_once(&mut gone, "nfua-snap-20200101-000000").unwrap();
        let (s, after) = grub_start(&gone, true, &trials(), true);
        assert_eq!(s.choice, Choice::Default);
        assert_eq!(after.get(NEXT), Some(""));
        for bad in ["menuentry", "nfua-snap-x;reboot", "nfua-snap-$x", "", PREV_ENTRY, "nfua-snap-20261209-211400-r"] {
            assert!(boot_once(&mut env, bad).is_err(), "{bad}");
        }
        reset(&mut env).unwrap();
        assert_eq!((env.get(TRIES), env.get(NEXT)), (Some("0"), Some("")));
        // The block stays inside its 1024 bytes.
        assert_eq!(env.encode().unwrap().len(), 1024);
    }

    #[test]
    #[ignore = "prints the script"]
    fn print_script() {
        println!("{}", grub_script("1A2B-3C4D", true, &trials(), false));
    }

    #[test]
    fn garbage_counter_counts_as_zero() {
        let mut env = Env::new();
        env.set(TRIES, "7").unwrap();
        assert_eq!(tries(&env), 0);
        assert_eq!(grub_start(&env, true, &trials(), true).0.choice, Choice::Default);
        assert_eq!(tries(&linux_start(&env)), 1);
    }

    #[test]
    fn the_script_matches_the_model() {
        let s = grub_script("1A2B-3C4D", true, &trials(), false);
        assert!(s.contains("search --no-floppy --fs-uuid --set=nfua_esp 1A2B-3C4D\n"));
        assert!(s.contains("load_env -f \"$nfua_env\" nfua_tries nfua_next"));
        assert!(s.contains(&format!("elif [ \"$nfua_tries\" = \"{FALLBACK_AFTER}\" ]")));
        // If the snapshot entry itself cannot load, GRUB falls back to the normal first entry.
        assert!(s.contains("set default=\"nfua-snap-prev\"; set fallback=\"0\"; set nfua_auto=1;"));
        assert!(s.contains("set timeout=10"));
        // The one-shot: cleared and saved first, then matched against the real trial entries, and
        // selected with its full submenu path.
        let clear = s.find("if save_env -f \"$nfua_env\" nfua_next; then").unwrap();
        let select = s.find("set default=\"nfua-snapshots>$nfua_e\"").unwrap();
        assert!(clear < select);
        assert!(s.contains("for nfua_e in nfua-snap-20261209-211400 nfua-snap-20261209-211400-k1; do"));
        assert!(!s.contains("set default=\"${nfua_next}\""), "a bare child id never reaches default");
        assert!(s.contains("save_env -f \"$nfua_env\" nfua_tries"));
        assert!(!grub_script("x", false, &[], false).contains("nfua-snap-prev"));
        assert!(!grub_script("x", false, &[], false).contains("for nfua_e"));
        // Nothing from the caller reaches the script unfiltered.
        assert!(!grub_script("1A2B\"; reboot; \"", true, &[], false).contains("reboot"));
        assert!(!grub_script("1A2B", true, &["nfua-snap-x;reboot".into(), "nfua-snap-1-r".into()], false).contains("reboot"));
        assert!(!grub_script("1A2B", true, &["nfua-snap-1-r".into()], false).contains("nfua-snap-1-r"));
        assert_eq!(s.matches('{').count(), s.matches('}').count());
    }

    /// GRUB's own parser accepts every variant (skipped where `grub-script-check` is missing).
    #[test]
    fn grub_script_check_accepts_the_script() {
        let tool = ["/usr/bin/grub-script-check", "/usr/sbin/grub-script-check"].into_iter().find(|p| std::path::Path::new(p).is_file());
        let Some(tool) = tool else { return };
        for (prev, t, w) in [(true, trials(), false), (false, vec![], true), (true, vec![], true)] {
            let dir = std::env::temp_dir().join(format!("nfua-bootcount-{}-{prev}-{}-{w}", std::process::id(), t.len()));
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join("s.cfg");
            std::fs::write(&f, grub_script("1A2B-3C4D", prev, &t, w)).unwrap();
            let out = std::process::Command::new(tool).arg(&f).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
