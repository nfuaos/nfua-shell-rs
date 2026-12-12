//! Policy rules, hard blocks, and warning levels (1:1 with `nfua-accounts/rules.py`).
//!
//! Hard blocks exist ONLY for actions that would break the running session or remove the last
//! administrator; every other sensitive change returns a warning verdict bound to `(name, uid)`.

use crate::accounts::{self as A, State, User};
use nfua_common_rs::i18n;
use serde_json::{json, Value};

pub const HELPER_NEEDED: &str = "needs the accounts helper (re-run the NFUA OS system setup)";
pub const KEYRING_TEXT: &str = "Your keyring keeps its own password; the browsers' and apps' \
    saved sign-ins are not affected. Use the new password the next time you sign in or unlock \
    the PC.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Plain,
    Confirm,
    Red,
    Typed,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Confirm => "confirm",
            Self::Red => "red",
            Self::Typed => "typed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub ok: bool,
    pub reason: Option<String>,
    pub level: Level,
    pub warning: Option<String>,
    pub typed: Option<String>,
    pub helper: bool,
    pub target: Vec<(String, Option<i64>)>,
}

impl Verdict {
    pub fn plain() -> Self {
        Self {
            ok: true,
            reason: None,
            level: Level::Plain,
            warning: None,
            typed: None,
            helper: false,
            target: Vec::new(),
        }
    }

    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
            level: Level::Plain,
            warning: None,
            typed: None,
            helper: false,
            target: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "reason": self.reason,
            "level": self.level.as_str(),
            "warning": self.warning,
            "typed": self.typed,
            "helper": self.helper,
        })
    }
}

pub fn target_of(user: &User) -> Vec<(String, Option<i64>)> {
    vec![(user.name.clone(), Some(user.uid))]
}

/// Verify every `(name, uid)` target is still the exact same account in `state`.
pub fn target_problem(state: &State, target: &[(String, Option<i64>)]) -> Option<String> {
    let is_en = i18n::active_locale() == "en";
    for (name, uid_opt) in target {
        let cur = state.user(name);
        match uid_opt {
            None => {
                if cur.is_some() {
                    return Some(if is_en {
                        format!(
                            "An account called {name} was created while this window was open. \
                             Nothing was changed."
                        )
                    } else {
                        format!("{} ({name})", i18n::tr("Action blocked."))
                    });
                }
            }
            Some(uid) => match cur {
                None => {
                    return Some(if is_en {
                        format!(
                            "The account {name} was renamed or deleted while this window was open. \
                             Nothing was changed."
                        )
                    } else {
                        format!("{} ({name})", i18n::tr("This account no longer exists."))
                    });
                }
                Some(u) if u.uid != *uid => {
                    return Some(if is_en {
                        format!(
                            "{name} is no longer the account you confirmed: it now names a different \
                             account (user number {}, before {uid}). Nothing was changed: check the \
                             account and try again.",
                            u.uid
                        )
                    } else {
                        format!("{}: {name} (UID {} != {uid})", i18n::tr("Action blocked."), u.uid)
                    });
                }
                Some(_) => {}
            },
        }
    }
    None
}

/// Confirm-time check combining anti-target-swap verification and typed-name check.
pub fn confirm_problem(
    state: &State,
    verdict: &Verdict,
    typed_text: Option<&str>,
) -> Option<String> {
    if let Some(why) = target_problem(state, &verdict.target) {
        return Some(why);
    }
    if verdict.level == Level::Typed {
        if let Some(want) = verdict.typed.as_deref() {
            if typed_text.map(str::trim) != Some(want) {
                return Some(if i18n::active_locale() == "en" {
                    format!("Type {want} to go ahead.")
                } else {
                    format!("{}: {want}", i18n::tr("Confirm"))
                });
            }
        }
    }
    None
}

/// True when `user` is the only usable administrator on this PC.
pub fn last_admin(state: &State, user: &User) -> bool {
    user.usable_admin() && state.admins(true).len() <= 1
}

fn session_block(user: &User, what: &str) -> Option<Verdict> {
    let is_en = i18n::active_locale() == "en";
    if user.me {
        return Some(Verdict::block(if is_en {
            format!("You can't {what} the account you are signed in with.")
        } else {
            format!(
                "{} ({})",
                i18n::tr("Action blocked."),
                i18n::tr("Current Session")
            )
        }));
    }
    if user.signed_in {
        return Some(Verdict::block(if is_en {
            format!(
                "Sign out of {} first. {} is signed in on this PC.",
                user.display(),
                user.display()
            )
        } else {
            format!(
                "{}: {} ({})",
                i18n::tr("Action blocked."),
                user.display(),
                i18n::tr("Signed in")
            )
        }));
    }
    None
}

pub fn delete(state: &State, user: &User, remove_files: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if let Some(b) = session_block(user, "delete") {
        return b;
    }
    if user.has_processes {
        return Verdict::block(if is_en {
            format!(
                "{} still has running processes. Stop all processes for {} before deleting or moving files.",
                user.display(),
                user.display()
            )
        } else {
            format!(
                "{}: {} ({})",
                i18n::tr("Action blocked."),
                user.display(),
                i18n::tr("Running processes")
            )
        });
    }
    if user.system || !(A::UID_MIN..=A::UID_MAX).contains(&user.uid) {
        return Verdict::block(i18n::tr("Built-in and system accounts can't be deleted."));
    }
    if last_admin(state, user) {
        return Verdict::block(if is_en {
            format!(
                "{} is the only administrator of this PC. Make another account an administrator first.",
                user.display()
            )
        } else {
            format!(
                "{}: {}",
                user.display(),
                i18n::tr(
                    "Only administrator on this PC — promote another account before changing your account type."
                )
            )
        });
    }
    if remove_files {
        Verdict {
            ok: true,
            reason: None,
            level: Level::Typed,
            typed: Some(user.name.clone()),
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "Delete {}'s account and all of {}'s files?\n\nThe home folder {} and everything \
                     in it (documents, pictures, downloads, settings, saved passwords) will be \
                     deleted. This can't be undone.",
                    user.display(),
                    user.display(),
                    user.home
                )
            } else {
                format!(
                    "{}: {} ({})\n\n{}",
                    i18n::tr("Delete Account"),
                    user.display(),
                    user.home,
                    i18n::tr("Delete Files")
                )
            }),
        }
    } else {
        Verdict {
            ok: true,
            reason: None,
            level: Level::Red,
            typed: None,
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "Delete {}'s account but leave the folder {} on this PC?\n\nOnly an administrator \
                     can open that folder after the account is gone, and the next new account may get \
                     the same user number and with it access to those files.",
                    user.display(),
                    user.home
                )
            } else {
                format!(
                    "{}: {} ({})\n\n{}",
                    i18n::tr("Delete Account"),
                    user.display(),
                    user.home,
                    i18n::tr("Leave Files")
                )
            }),
        }
    }
}

pub fn keep_files(state: &State, user: &User, helper_installed: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    let v = delete(state, user, true);
    if !v.ok {
        return v;
    }
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if is_en {
                format!("Keeping files on your desktop {HELPER_NEEDED}.")
            } else {
                format!("{}: {}", i18n::tr("Keep Files"), i18n::tr(HELPER_NEEDED))
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Confirm,
        typed: None,
        target: target_of(user),
        helper: true,
        warning: Some(if is_en {
            format!(
                "{}'s files will be copied to a new folder called \"{}'s files\" on your desktop, \
                 then the account and its home folder will be deleted.",
                user.display(),
                user.display()
            )
        } else {
            format!(
                "{}: {} ({})",
                i18n::tr("Keep Files"),
                user.display(),
                i18n::tr("Delete Account")
            )
        }),
    }
}

pub fn rename(_state: &State, user: &User) -> Verdict {
    if let Some(b) = session_block(user, "rename") {
        return b;
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Confirm,
        typed: None,
        target: target_of(user),
        helper: false,
        warning: Some(if i18n::active_locale() == "en" {
            format!(
                "The sign-in name changes, but the home folder stays {} and the personal group keeps \
                 its old name (the old profile folder is kept, nothing is moved).",
                user.home
            )
        } else {
            format!(
                "{}: {} ({})",
                i18n::tr("Rename Account"),
                user.name,
                user.home
            )
        }),
    }
}

pub fn set_real_name(_state: &State, _user: &User) -> Verdict {
    Verdict::plain()
}

pub fn set_type(state: &State, user: &User, account_type: i32) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    let cur = if user.admin() {
        A::ADMINISTRATOR
    } else {
        A::STANDARD
    };
    if account_type == cur {
        return Verdict::plain();
    }
    if account_type == A::STANDARD {
        if last_admin(state, user) {
            return Verdict::block(if is_en {
                format!(
                    "{} is the only administrator of this PC. Make another account an administrator \
                     first.",
                    user.display()
                )
            } else {
                format!(
                    "{}: {}",
                    user.display(),
                    i18n::tr(
                        "Only administrator on this PC — promote another account before changing your account type."
                    )
                )
            });
        }
        if user.me {
            return Verdict {
                ok: true,
                reason: None,
                level: Level::Typed,
                typed: Some(user.name.clone()),
                target: target_of(user),
                helper: false,
                warning: Some(if is_en {
                    format!(
                        "Make your own account a standard user?\n\nYou will no longer be able to \
                         approve administrator prompts (disks, firewall, services, accounts): they \
                         will ask for another administrator's password, and only that administrator \
                         can make you an administrator again. Sudo rules that name {} directly (in \
                         /etc/sudoers.d, for example) keep working; only the group-based rights go. \
                         Applies fully at your next sign-in.",
                        user.name
                    )
                } else {
                    format!(
                        "{}: {} -> {}",
                        i18n::tr("Change Account Type"),
                        user.display(),
                        i18n::tr("Standard user")
                    )
                }),
            };
        }
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Confirm,
            typed: None,
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "{} will no longer be able to approve administrator prompts or use sudo. Applies \
                     at {}'s next sign-in.",
                    user.display(),
                    user.display()
                )
            } else {
                format!(
                    "{}: {} -> {}",
                    i18n::tr("Change Account Type"),
                    user.display(),
                    i18n::tr("Standard user")
                )
            }),
        };
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Typed,
        typed: Some(user.name.clone()),
        target: target_of(user),
        helper: false,
        warning: Some(if is_en {
            format!(
                "Make {} an administrator?\n\nAdministrators can change anything on this PC: they can \
                 run any command as root with sudo, approve every administrator prompt, read every \
                 file and change or delete other accounts, including yours.",
                user.display()
            )
        } else {
            format!(
                "{}: {} -> {}",
                i18n::tr("Change Account Type"),
                user.display(),
                i18n::tr("Administrator")
            )
        }),
    }
}

pub fn set_locked(state: &State, user: &User, locked: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if !locked {
        return Verdict::plain();
    }
    if user.me {
        return Verdict::block(i18n::tr(
            "You can't disable the account you are signed in with: the lock screen could never be unlocked again.",
        ));
    }
    if last_admin(state, user) {
        return Verdict::block(if is_en {
            format!(
                "{} is the only administrator of this PC and can't be disabled.",
                user.display()
            )
        } else {
            format!(
                "{}: {}",
                user.display(),
                i18n::tr(
                    "Only administrator on this PC — promote another account before changing your account type."
                )
            )
        });
    }
    let w = if is_en {
        let mut s = format!(
            "{} won't be able to sign in until the account is enabled again.",
            user.display()
        );
        if user.signed_in {
            s.push_str(&format!(
                " {} is signed in now and can't unlock that session either.",
                user.display()
            ));
        }
        s
    } else {
        format!("{}: {}", i18n::tr("Account is disabled"), user.display())
    };
    Verdict {
        ok: true,
        reason: None,
        level: Level::Red,
        typed: None,
        target: target_of(user),
        helper: false,
        warning: Some(w),
    }
}

pub fn force_change(state: &State, user: &User) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if user.me || user.autologin {
        return Verdict::block(if is_en {
            format!(
                "Not for {}: an expired password stops automatic sign-in, and changing it at the \
                 sign-in screen would also change the keyring's password and break its automatic \
                 unlock.",
                user.display()
            )
        } else {
            format!("{}: {}", i18n::tr("Action blocked."), user.display())
        });
    }
    if last_admin(state, user) {
        return Verdict::block(if is_en {
            format!("{} is the only administrator of this PC.", user.display())
        } else {
            format!(
                "{}: {}",
                user.display(),
                i18n::tr("Administrator")
            )
        });
    }
    Verdict::plain()
}

pub fn must_change(state: &State, user: &User, helper_installed: bool) -> Verdict {
    let v = force_change(state, user);
    if !v.ok {
        return v;
    }
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if i18n::active_locale() == "en" {
                format!("User must change password at next sign-in {HELPER_NEEDED}.")
            } else {
                format!(
                    "{}: {}",
                    i18n::tr("Must change password at next logon"),
                    i18n::tr(HELPER_NEEDED)
                )
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    Verdict {
        helper: true,
        ..Verdict::plain()
    }
}

pub fn password(_state: &State, user: &User, empty: bool, admin_after: Option<bool>) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    let admin = admin_after.unwrap_or_else(|| user.admin());
    if user.me {
        if empty {
            return Verdict {
                ok: true,
                reason: None,
                level: Level::Red,
                typed: None,
                target: target_of(user),
                helper: false,
                warning: Some(if is_en {
                    "Remove your password?\n\nAnyone at this PC can then sign in as you and \
                     unlock your screen, and sudo will run without a password. Your keyring keeps \
                     its own password; the browsers' and apps' saved sign-ins are not affected."
                        .into()
                } else {
                    format!(
                        "{}: {}\n\n{}",
                        i18n::tr("Change your password"),
                        i18n::tr("No password"),
                        i18n::tr(KEYRING_TEXT)
                    )
                }),
            };
        }
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Red,
            typed: None,
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!("Change your password?\n\n{KEYRING_TEXT}")
            } else {
                format!("{}\n\n{}", i18n::tr("Change your password"), i18n::tr(KEYRING_TEXT))
            }),
        };
    }
    let text = if is_en {
        format!(
            "You are resetting {}'s password. {}'s saved passwords (their keyring) stay locked with \
             the old password; {} can unlock them once by typing the old one.",
            user.display(),
            user.display(),
            user.display()
        )
    } else {
        format!(
            "{}: {}\n\n{}",
            i18n::tr("Reset Password"),
            user.display(),
            i18n::tr(KEYRING_TEXT)
        )
    };
    if empty && admin {
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Red,
            typed: None,
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "{text}\n\n{} is an administrator: without a password anyone at this PC can sign \
                     in as {} and run anything as root.",
                    user.display(),
                    user.display()
                )
            } else {
                format!("{text}\n\n{} ({})", i18n::tr("No password"), i18n::tr("Administrator"))
            }),
        };
    }
    if empty {
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Confirm,
            typed: None,
            target: target_of(user),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "{text}\n\nWithout a password anyone at this PC can sign in as {}.",
                    user.display()
                )
            } else {
                format!("{text}\n\n{}", i18n::tr("No password"))
            }),
        };
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Confirm,
        typed: None,
        target: target_of(user),
        helper: false,
        warning: Some(text),
    }
}

pub fn autologin(state: &State, user: Option<&User>, on: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if on {
        let Some(u) = user else {
            return Verdict::block(i18n::tr("Choose an account."));
        };
        Verdict {
            ok: true,
            reason: None,
            level: Level::Red,
            typed: None,
            target: target_of(u),
            helper: false,
            warning: Some(if is_en {
                format!(
                    "Sign in automatically as {}?\n\nAnyone who turns on this PC gets {}'s desktop \
                     without a password. The lock screen still protects it after Win+L. An existing \
                     password-encrypted login keyring will stay locked and prompt for its password \
                     when browsers or apps open unless you set a blank keyring password. \
                     Takes effect the next time the PC starts.",
                    u.display(),
                    u.display()
                )
            } else {
                format!(
                    "{}: {}\n\n{}",
                    i18n::tr("Automatic Sign-in"),
                    u.display(),
                    i18n::tr("Done. Takes effect the next time the PC starts.")
                )
            }),
        }
    } else {
        let mut msg = i18n::tr(
            "Ask for a user name and password when this PC starts? Takes effect the next time the PC starts.",
        )
        .to_string();
        let home_to_check = user
            .map(|u| std::path::PathBuf::from(&u.home))
            .or_else(|| state.me().map(|u| std::path::PathBuf::from(&u.home)));
        if home_to_check
            .as_deref()
            .is_some_and(crate::autologin::has_plaintext_login_keyring)
        {
            msg.push_str(
                "\n\nNote: your login keyring (~/.local/share/keyrings/login.keyring) is currently \
                 unencrypted (plaintext) and will not be re-encrypted automatically.",
            );
        }
        Verdict {
            ok: true,
            reason: None,
            level: Level::Confirm,
            typed: None,
            target: Vec::new(),
            helper: false,
            warning: Some(msg),
        }
    }
}

pub fn group_member(
    state: &State,
    user: &User,
    group_name: &str,
    add: bool,
    helper_installed: bool,
) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if is_en {
                format!("Changing group membership {HELPER_NEEDED}.")
            } else {
                format!("{}: {}", i18n::tr("Group Memberships"), i18n::tr(HELPER_NEEDED))
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    let Some(g) = state.group(group_name) else {
        return Verdict::block(if is_en {
            format!("The group {group_name} doesn't exist.")
        } else {
            format!("{}: {group_name}", i18n::tr("Group"))
        });
    };
    if A::ADMIN_GROUPS.contains(&g.name.as_str()) {
        let mut v = set_type(state, user, if add { A::ADMINISTRATOR } else { A::STANDARD });
        v.helper = true;
        return v;
    }
    if !add
        && g.primary_of.iter().any(|n| n == &user.name)
        && !g.listed_members.iter().any(|n| n == &user.name)
    {
        return Verdict::block(if is_en {
            format!(
                "{} is {}'s primary group and can't be removed here.",
                g.name,
                user.display()
            )
        } else {
            format!("{}: {} ({})", i18n::tr("Action blocked."), g.name, user.display())
        });
    }
    let note = " Changes to a user's group membership are not effective until the next time the user logs on.";
    if add && A::POWERFUL_GROUPS.contains(&g.name.as_str()) {
        let desc = if g.description.is_empty() {
            g.name.as_str().into()
        } else {
            i18n::tr_dyn(g.description.as_str())
        };
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Typed,
            typed: Some(user.name.clone()),
            target: target_of(user),
            helper: true,
            warning: Some(if is_en {
                format!(
                    "Add {} to {}?\n\n{desc}: members of this group have powers close to an \
                     administrator's.{note}",
                    user.display(),
                    g.name
                )
            } else {
                format!(
                    "{}: {} -> {}\n\n{desc}",
                    i18n::tr("Group Memberships"),
                    user.display(),
                    g.name
                )
            }),
        };
    }
    if !add {
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Confirm,
            typed: None,
            target: target_of(user),
            helper: true,
            warning: Some(if is_en {
                format!("Remove {} from {}?{note}", user.display(), g.name)
            } else {
                format!("{}: {} ({})", i18n::tr("Remove"), user.display(), g.name)
            }),
        };
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Plain,
        typed: None,
        target: Vec::new(),
        helper: true,
        warning: Some(note.trim().to_string()),
    }
}

pub fn group_delete(state: &State, group_name: &str, helper_installed: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if is_en {
                format!("Deleting a group {HELPER_NEEDED}.")
            } else {
                format!("{}: {}", i18n::tr("Delete"), i18n::tr(HELPER_NEEDED))
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    let Some(g) = state.group(group_name) else {
        return Verdict::block(if is_en {
            format!("The group {group_name} doesn't exist.")
        } else {
            format!("{}: {group_name}", i18n::tr("Group"))
        });
    };
    if g.builtin() {
        return Verdict::block(i18n::tr("Cannot perform this operation on built-in groups."));
    }
    if !g.primary_of.is_empty() {
        return Verdict::block(if is_en {
            format!(
                "{} is the primary group of {} and can't be deleted while that account exists.",
                g.name,
                g.primary_of.join(", ")
            )
        } else {
            format!(
                "{}: {} ({})",
                i18n::tr("Action blocked."),
                g.name,
                g.primary_of.join(", ")
            )
        });
    }
    Verdict {
        ok: true,
        reason: None,
        level: Level::Confirm,
        typed: None,
        target: Vec::new(),
        helper: true,
        warning: Some(if is_en {
            format!(
                "Each group has a unique number that keeps its rights to files. Deleting {} can't be \
                 undone: a new group with the same name gets a new number. Delete {}?",
                g.name, g.name
            )
        } else {
            format!("{} {}?", i18n::tr("Delete"), g.name)
        }),
    }
}

pub fn group_rename(state: &State, group_name: &str, helper_installed: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if is_en {
                format!("Renaming a group {HELPER_NEEDED}.")
            } else {
                format!("{}: {}", i18n::tr("Rename"), i18n::tr(HELPER_NEEDED))
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    let Some(g) = state.group(group_name) else {
        return Verdict::block(if is_en {
            format!("The group {group_name} doesn't exist.")
        } else {
            format!("{}: {group_name}", i18n::tr("Group"))
        });
    };
    if g.builtin() {
        return Verdict::block(i18n::tr("Cannot perform this operation on built-in groups."));
    }
    if g.personal() {
        return Verdict::block(if is_en {
            format!(
                "{} is {}'s personal group.",
                g.name,
                g.primary_of.first().map(|s| s.as_str()).unwrap_or("")
            )
        } else {
            format!("{}: {}", i18n::tr("Action blocked."), g.name)
        });
    }
    Verdict {
        helper: true,
        ..Verdict::plain()
    }
}

pub fn group_create(_state: &State, helper_installed: bool) -> Verdict {
    if !helper_installed {
        return Verdict {
            ok: false,
            reason: Some(if i18n::active_locale() == "en" {
                format!("Creating a group {HELPER_NEEDED}.")
            } else {
                format!("{}: {}", i18n::tr("Create Group"), i18n::tr(HELPER_NEEDED))
            }),
            helper: true,
            ..Verdict::plain()
        };
    }
    Verdict {
        helper: true,
        ..Verdict::plain()
    }
}

pub fn create(display: &str, login: &str, admin: bool, empty_password: bool) -> Verdict {
    let is_en = i18n::active_locale() == "en";
    if admin && empty_password {
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Typed,
            typed: Some(login.to_string()),
            target: vec![(login.to_string(), None)],
            helper: false,
            warning: Some(if is_en {
                format!(
                    "Create {display} as an administrator without a password?\n\nAdministrators can \
                     change anything on this PC and run any command as root with sudo. Without a \
                     password, anyone at this PC can sign in as {display} and do that."
                )
            } else {
                format!(
                    "{}: {display} ({}, {})",
                    i18n::tr("Create New Account"),
                    i18n::tr("Administrator"),
                    i18n::tr("No password")
                )
            }),
        };
    }
    if admin {
        return Verdict {
            ok: true,
            reason: None,
            level: Level::Typed,
            typed: Some(login.to_string()),
            target: vec![(login.to_string(), None)],
            helper: false,
            warning: Some(if is_en {
                format!(
                    "Create {display} as an administrator?\n\nAdministrators can change anything on \
                     this PC: they can run any command as root with sudo, approve every administrator \
                     prompt, read every file and change or delete other accounts, including yours."
                )
            } else {
                format!(
                    "{}: {display} ({})",
                    i18n::tr("Create New Account"),
                    i18n::tr("Administrator")
                )
            }),
        };
    }
    Verdict::plain()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{Group, State, User};

    fn sample_state() -> State {
        let alice = User {
            name: "alice".into(),
            uid: 1000,
            real_name: "Alice".into(),
            home: "/home/alice".into(),
            shell: "/bin/bash".into(),
            account_type: A::ADMINISTRATOR,
            groups: vec!["alice".into(), "sudo".into()],
            signed_in: true,
            me: true,
            known: true,
            ..User::default()
        };
        let bob = User {
            name: "bob".into(),
            uid: 1001,
            real_name: "Bob".into(),
            home: "/home/bob".into(),
            shell: "/bin/bash".into(),
            account_type: A::STANDARD,
            groups: vec!["bob".into(), "users".into()],
            signed_in: false,
            me: false,
            known: true,
            ..User::default()
        };
        State {
            users: vec![alice, bob],
            me_name: Some("alice".into()),
            groups: vec![
                Group {
                    name: "sudo".into(),
                    gid: 27,
                    members: vec!["alice".into()],
                    listed_members: vec!["alice".into()],
                    primary_of: Vec::new(),
                    description: A::group_word("sudo").into(),
                },
                Group {
                    name: "bob".into(),
                    gid: 1001,
                    members: vec!["bob".into()],
                    listed_members: Vec::new(),
                    primary_of: vec!["bob".into()],
                    description: String::new(),
                },
                Group {
                    name: "devs".into(),
                    gid: 1050,
                    members: vec!["bob".into()],
                    listed_members: vec!["bob".into()],
                    primary_of: Vec::new(),
                    description: "Developers".into(),
                },
            ],
            ..State::default()
        }
    }

    #[test]
    fn test_hard_blocks() {
        let st = sample_state();
        let alice = st.user("alice").unwrap();
        let bob = st.user("bob").unwrap();

        // Hard blocks on signed-in / own account & last admin
        assert!(!delete(&st, alice, true).ok);
        assert!(!rename(&st, alice).ok);
        assert!(!set_locked(&st, alice, true).ok);
        assert!(!set_type(&st, alice, A::STANDARD).ok);
        assert!(!force_change(&st, alice).ok);

        // Another signed-out standard user CAN be deleted (with typed confirmation) / disabled / renamed
        let dv = delete(&st, bob, true);
        assert!(dv.ok);
        assert_eq!(dv.level, Level::Typed);
        assert_eq!(dv.typed.as_deref(), Some("bob"));
        assert!(rename(&st, bob).ok);
        assert!(set_locked(&st, bob, true).ok);

        // Anti-target-swap binding
        let mut st2 = st.clone();
        st2.users[1].uid = 1099;
        assert!(confirm_problem(&st2, &dv, Some("bob")).is_some());
        assert!(confirm_problem(&st, &dv, Some("bob")).is_none());
        assert!(confirm_problem(&st, &dv, Some("wrong")).is_some());

        // Builtin group delete/rename blocked
        assert!(!group_delete(&st, "sudo", true).ok);
        assert!(!group_rename(&st, "sudo", true).ok);
        assert!(group_delete(&st, "devs", true).ok);
        assert!(!group_delete(&st, "devs", false).ok);

        // Running processes block both Delete and Keep Files
        let mut st_proc = st.clone();
        st_proc.users[1].has_processes = true;
        assert!(!delete(&st_proc, &st_proc.users[1], true).ok);
        assert!(!delete(&st_proc, &st_proc.users[1], false).ok);
        assert!(!keep_files(&st_proc, &st_proc.users[1], true).ok);

        // Typed confirmation cannot be bypassed with None
        assert!(confirm_problem(&st, &dv, None).is_some());

        // New powerful groups require typed confirmation & warning
        let mut st_grp = st.clone();
        for gname in [
            "nopasswdlogin",
            "input",
            "incus-admin",
            "systemd-journal",
            "kmem",
            "wheel",
        ] {
            st_grp.groups.push(Group {
                name: gname.into(),
                gid: 900,
                members: Vec::new(),
                listed_members: Vec::new(),
                primary_of: Vec::new(),
                description: A::group_word(gname).into(),
            });
            let gv = group_member(&st_grp, &st_grp.users[1], gname, true, true);
            assert!(gv.ok);
            assert_eq!(gv.level, Level::Typed, "{gname} must require typed confirm");
            assert_eq!(gv.typed.as_deref(), Some("bob"));
        }
    }
}
