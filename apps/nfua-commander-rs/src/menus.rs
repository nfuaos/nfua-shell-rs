//! All menubar dropdowns, right-click context menus, drive/history/hotlist/tab popups
//! for NFUA Commander, powered by `nfua_common_rs::context_menu`.

use std::path::Path;

use nfua_common_rs::context_menu::{MenuItem, MenuMark};
use nfua_common_rs::i18n;

use crate::fs_model::{is_plain_archive, list_volumes, PanelState};
use crate::settings::{CommanderSettings, APP_NAME};

pub fn build_menubar_menu(
    menu_idx: usize,
    settings: &CommanderSettings,
    active: &PanelState,
) -> Vec<MenuItem> {
    match menu_idx {
        0 => build_files_menu(),
        1 => build_mark_menu(),
        2 => build_commands_menu(),
        3 => build_net_menu(settings),
        4 => build_show_menu(settings, active),
        5 => build_config_menu(settings),
        6 => build_start_menu(settings),
        7 => build_help_menu(),
        _ => Vec::new(),
    }
}

fn build_files_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("view", i18n::tr("View")).with_shortcut("F3").with_icon("document-preview"),
        MenuItem::action("edit", i18n::tr("Edit")).with_shortcut("F4").with_icon("document-edit"),
        MenuItem::action("new_file", i18n::tr("Edit new file…")).with_shortcut("Shift+F4").with_icon("document-new"),
        MenuItem::Separator,
        MenuItem::action("copy", i18n::tr("Copy…")).with_shortcut("F5").with_icon("edit-copy"),
        MenuItem::action("copy_same", i18n::tr("Copy in same directory…")).with_shortcut("Shift+F5"),
        MenuItem::action("move", i18n::tr("Rename / Move…")).with_shortcut("F6").with_icon("edit-cut"),
        MenuItem::action("rename", i18n::tr("Rename in place…")).with_shortcut("Shift+F6").with_icon("edit-rename"),
        MenuItem::action("multi_rename", i18n::tr("Multi-rename tool…")).with_shortcut("Ctrl+M").with_icon("edit-rename"),
        MenuItem::action("mkdir", i18n::tr("New folder…")).with_shortcut("F7").with_icon("folder-new"),
        MenuItem::action("symlink", i18n::tr("Create link…")).with_shortcut("Ctrl+Shift+F5").with_icon("insert-link"),
        MenuItem::action("chmod", i18n::tr("Change permissions (chmod)…")).with_icon("document-properties"),
        MenuItem::action("delete_trash", i18n::tr("Delete (to trash)")).with_shortcut("F8").with_icon("user-trash"),
        MenuItem::action("delete_perm", i18n::tr("Delete permanently"))
            .with_shortcut("Shift+F8")
            .with_icon("edit-delete")
            .with_danger(),
        MenuItem::Separator,
        MenuItem::action("pack", i18n::tr("Pack…")).with_shortcut("Alt+F5").with_icon("archive-insert"),
        MenuItem::action("unpack", i18n::tr("Unpack…")).with_shortcut("Alt+F9").with_icon("archive-extract"),
        MenuItem::action("compare_content", i18n::tr("Compare by content…"))
            .with_shortcut("Ctrl+Shift+F2")
            .with_icon("document-compare"),
        MenuItem::Separator,
        MenuItem::action("calc_space", i18n::tr("Calculate occupied space"))
            .with_shortcut("Ctrl+L")
            .with_icon("view-statistics"),
        MenuItem::action("copy_names", i18n::tr("Copy names to clipboard")).with_icon("edit-copy"),
        MenuItem::action("copy_paths", i18n::tr("Copy full paths to clipboard"))
            .with_shortcut("Ctrl+Shift+C")
            .with_icon("edit-copy"),
        MenuItem::Separator,
        MenuItem::action("quit", i18n::tr("Quit")).with_shortcut("Ctrl+Q").with_icon("application-exit"),
    ]
}

fn build_mark_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("mark_group", i18n::tr("Select group…")).with_shortcut("Num +").with_icon("edit-select"),
        MenuItem::action("unmark_group", i18n::tr("Unselect group…")).with_shortcut("Num -"),
        MenuItem::action("mark_all", i18n::tr("Select all")).with_shortcut("Ctrl+A").with_icon("edit-select-all"),
        MenuItem::action("unmark_all", i18n::tr("Unselect all")).with_shortcut("Ctrl+Shift+A").with_icon("edit-select-none"),
        MenuItem::action("invert_marks", i18n::tr("Invert selection")).with_shortcut("Num *").with_icon("edit-select-invert"),
        MenuItem::action("mark_same_ext", i18n::tr("Select all with same extension")).with_shortcut("Alt+Num +"),
        MenuItem::action("restore_marks", i18n::tr("Restore selection")).with_shortcut("Num /"),
        MenuItem::Separator,
        MenuItem::action("compare_dirs", i18n::tr("Compare directories")).with_shortcut("Shift+F2"),
    ]
}

fn build_commands_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("find", i18n::tr("Search…")).with_shortcut("Alt+F7").with_icon("edit-find"),
        MenuItem::action("hotlist", i18n::tr("Directory hotlist")).with_shortcut("Ctrl+D").with_icon("bookmarks"),
        MenuItem::action("history", i18n::tr("Directory history")).with_shortcut("Alt+Down").with_icon("view-history"),
        MenuItem::Separator,
        MenuItem::action("back", i18n::tr("Back")).with_shortcut("Alt+Left").with_icon("go-previous"),
        MenuItem::action("forward", i18n::tr("Forward")).with_shortcut("Alt+Right").with_icon("go-next"),
        MenuItem::action("go_up", i18n::tr("Parent directory")).with_shortcut("Backspace").with_icon("go-up"),
        MenuItem::action("go_root", i18n::tr("Root directory")).with_shortcut("Ctrl+\\").with_icon("go-top"),
        MenuItem::action("go_home", i18n::tr("Home directory")).with_shortcut("Ctrl+`").with_icon("go-home"),
        MenuItem::action("open_left", i18n::tr("Open in left panel")).with_shortcut("Ctrl+Left"),
        MenuItem::action("open_right", i18n::tr("Open in right panel")).with_shortcut("Ctrl+Right"),
        MenuItem::action("swap", i18n::tr("Swap panels")).with_shortcut("Ctrl+U").with_icon("document-swap"),
        MenuItem::action("target_eq_src", i18n::tr("Target = Source")).with_shortcut("Alt+Shift+Enter"),
        MenuItem::Separator,
        MenuItem::action("new_tab", i18n::tr("New folder tab")).with_shortcut("Ctrl+T").with_icon("tab-new"),
        MenuItem::action("open_new_tab", i18n::tr("Open folder in new tab")).with_shortcut("Ctrl+Up").with_icon("tab-new"),
        MenuItem::action("close_tab", i18n::tr("Close tab")).with_shortcut("Ctrl+W").with_icon("tab-close"),
        MenuItem::action("next_tab", i18n::tr("Next tab")).with_shortcut("Ctrl+Tab"),
        MenuItem::action("prev_tab", i18n::tr("Previous tab")).with_shortcut("Ctrl+Shift+Tab"),
        MenuItem::Separator,
        MenuItem::action("terminal", i18n::tr("Open terminal here")).with_shortcut("F9").with_icon("utilities-terminal"),
        MenuItem::action("open_explorer", i18n::tr("Open in Explorer")).with_icon("system-file-manager"),
        MenuItem::action("cmd_copy_path", i18n::tr("Copy path to command line")).with_shortcut("Ctrl+P"),
        MenuItem::action("cmd_history", i18n::tr("Command line history")).with_shortcut("Alt+F8"),
        MenuItem::action("drive_left", i18n::tr("Left drive list")).with_shortcut("Alt+F1"),
        MenuItem::action("drive_right", i18n::tr("Right drive list")).with_shortcut("Alt+F2"),
    ]
}

fn build_net_menu(settings: &CommanderSettings) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if !settings.network_shares.trim().is_empty() {
        items.push(
            MenuItem::action(
                "net_shares",
                format!("{} ({})", i18n::tr("Shares"), settings.network_shares.trim()),
            )
            .with_icon("network-workgroup"),
        );
    }
    items.push(MenuItem::action("net_connect", i18n::tr("Connect to server…")).with_icon("network-connect"));
    items.push(MenuItem::action("net_gvfs", i18n::tr("Mounted network shares")).with_icon("folder-remote"));
    items
}

fn build_show_menu(settings: &CommanderSettings, active: &PanelState) -> Vec<MenuItem> {
    vec![
        MenuItem::action("toggle_hidden", i18n::tr("Hidden files"))
            .with_shortcut("Ctrl+H")
            .with_mark(if settings.show_hidden { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("filter", i18n::tr("Filter (show only matching files)…"))
            .with_shortcut("Ctrl+S")
            .with_icon("view-filter"),
        MenuItem::action("show_all", i18n::tr("Show all files")).with_shortcut("Ctrl+F10"),
        MenuItem::Separator,
        MenuItem::action("sort_name", i18n::tr("Sort by Name"))
            .with_shortcut("Ctrl+F3")
            .with_mark(if active.sort_col == 0 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("sort_ext", i18n::tr("Sort by Extension"))
            .with_shortcut("Ctrl+F4")
            .with_mark(if active.sort_col == 1 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("sort_size", i18n::tr("Sort by Size"))
            .with_shortcut("Ctrl+F6")
            .with_mark(if active.sort_col == 2 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("sort_date", i18n::tr("Sort by Date/time"))
            .with_shortcut("Ctrl+F5")
            .with_mark(if active.sort_col == 3 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("reverse_sort", i18n::tr("Reverse order")).with_shortcut("Ctrl+F7"),
        MenuItem::action("toggle_natural", i18n::tr("Natural sorting (file2 before file10)"))
            .with_mark(if settings.natural_sort { MenuMark::Check } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("reload", i18n::tr("Reread source")).with_shortcut("Ctrl+R").with_icon("view-refresh"),
        MenuItem::Separator,
        MenuItem::action("choose_font", i18n::tr("Font…")).with_icon("preferences-desktop-font"),
    ]
}

fn build_config_menu(settings: &CommanderSettings) -> Vec<MenuItem> {
    let theme_sub = vec![
        MenuItem::action("theme_follow", i18n::tr("Follow the shell"))
            .with_mark(if settings.theme_mode == "follow" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("theme_dark", i18n::tr("Dark"))
            .with_mark(if settings.theme_mode == "dark" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("theme_light", i18n::tr("Light"))
            .with_mark(if settings.theme_mode == "light" { MenuMark::Radio } else { MenuMark::None }),
    ];
    let folder_sub = vec![
        MenuItem::action("ficons_classic", i18n::tr("Classic"))
            .with_mark(if settings.folder_icons == "classic" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("ficons_esports", i18n::tr("Esports"))
            .with_mark(if settings.folder_icons == "esports" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("ficons_quick-access", i18n::tr("Fast Access"))
            .with_mark(if settings.folder_icons == "quick-access" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("ficons_explorer", i18n::tr("Same as Explorer"))
            .with_mark(if settings.folder_icons == "explorer" { MenuMark::Radio } else { MenuMark::None }),
    ];
    let options_sub = vec![
        MenuItem::action("choose_font", i18n::tr("Font…")).with_icon("preferences-desktop-font"),
        MenuItem::action("choose_editor", i18n::tr("Editor command…")).with_icon("document-edit"),
        MenuItem::Separator,
        MenuItem::submenu(i18n::tr("Dark / light mode"), theme_sub.clone()),
        MenuItem::submenu(i18n::tr("Folder icons"), folder_sub.clone()),
    ];
    vec![
        MenuItem::submenu(i18n::tr("Options"), options_sub),
        MenuItem::action("choose_font", i18n::tr("Font…")).with_icon("preferences-desktop-font"),
        MenuItem::Separator,
        MenuItem::submenu(i18n::tr("Dark / light mode"), theme_sub),
        MenuItem::action("toggle_dir_ext", i18n::tr("Show <DIR> in Ext column"))
            .with_mark(if settings.dir_in_ext { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("reset_columns", i18n::tr("Restore default column widths")).with_icon("edit-reset"),
        MenuItem::action("toggle_yellow", i18n::tr("Yellow folders"))
            .with_mark(if settings.yellow_folders { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_panel_bold", i18n::tr("Bold panel font"))
            .with_mark(if settings.panel_bold { MenuMark::Check } else { MenuMark::None }),
        MenuItem::submenu(i18n::tr("Folder icons"), folder_sub),
        MenuItem::action("toggle_archives", i18n::tr("Enter opens archives like folders"))
            .with_mark(if settings.browse_archives { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_single", i18n::tr("Only one window"))
            .with_mark(if settings.single_instance { MenuMark::Check } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("choose_editor", i18n::tr("Editor command…")).with_icon("document-edit"),
        MenuItem::action("save_settings", i18n::tr("Save position & settings")).with_icon("document-save"),
    ]
}

fn build_start_menu(settings: &CommanderSettings) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for (idx, line) in settings.start_menu.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "-" {
            items.push(MenuItem::Separator);
        } else if let Some((title, cmd)) = trimmed.split_once('=') {
            if !cmd.trim().is_empty() {
                let tr_full = i18n::tr_dyn(trimmed);
                let disp = if tr_full.as_ref() != trimmed {
                    tr_full
                        .split_once('=')
                        .map(|(t, _)| t.trim().to_string())
                        .unwrap_or_else(|| tr_full.into_owned())
                } else {
                    i18n::tr_dyn(title.trim()).into_owned()
                };
                items.push(MenuItem::action(format!("start:{idx}"), disp));
            }
        }
    }
    items
}

fn build_help_menu() -> Vec<MenuItem> {
    let about_prefix = i18n::tr("About (F1)").trim_end_matches(" (F1)");
    vec![
        MenuItem::action("shortcuts", i18n::tr("Keyboard shortcuts"))
            .with_shortcut("F1")
            .with_icon("help-contents"),
        MenuItem::action("about", format!("{about_prefix} — {APP_NAME}")).with_icon("help-about"),
    ]
}

pub fn build_item_context_menu(pane: &PanelState, on_item: bool) -> Vec<MenuItem> {
    let e = if on_item {
        pane.current_entry().filter(|x| !x.up)
    } else {
        None
    };
    let mut items = Vec::new();
    if let Some(ent) = e {
        items.push(MenuItem::action("open", i18n::tr("Open")).with_icon("document-open"));
        if ent.is_dir {
            items.push(
                MenuItem::action("open_new_tab", i18n::tr("Open in new tab"))
                    .with_shortcut("Ctrl+Up")
                    .with_icon("tab-new"),
            );
        } else {
            if !pane.in_archive() {
                items.push(MenuItem::action("open_with", i18n::tr("Open with…")).with_icon("document-open"));
            }
            items.push(MenuItem::action("view", i18n::tr("View")).with_shortcut("F3").with_icon("document-preview"));
            if !pane.in_archive() {
                items.push(MenuItem::action("edit", i18n::tr("Edit")).with_shortcut("F4").with_icon("document-edit"));
            }
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("clip_cut", i18n::tr("Cut")).with_shortcut("Ctrl+X").with_icon("edit-cut"));
        items.push(MenuItem::action("clip_copy", i18n::tr("Copy")).with_shortcut("Ctrl+C").with_icon("edit-copy"));
    }
    items.push(MenuItem::action("clip_paste", i18n::tr("Paste")).with_shortcut("Ctrl+V").with_icon("edit-paste"));
    if let Some(ent) = e {
        items.push(MenuItem::Separator);
        if !pane.in_archive() {
            items.push(MenuItem::action("rename", i18n::tr("Rename")).with_shortcut("Shift+F6").with_icon("edit-rename"));
            items.push(MenuItem::action("multi_rename", i18n::tr("Multi-rename tool…")).with_shortcut("Ctrl+M").with_icon("edit-rename"));
            items.push(MenuItem::action("chmod", i18n::tr("Permissions (chmod)…")).with_icon("document-properties"));
            if !ent.is_dir {
                items.push(MenuItem::action("compare_content", i18n::tr("Compare by content…")).with_shortcut("Ctrl+Shift+F2").with_icon("document-compare"));
            }
        }
        items.push(
            MenuItem::action("delete_trash", i18n::tr("Move to trash"))
                .with_shortcut("F8")
                .with_icon("user-trash"),
        );
        items.push(
            MenuItem::action("delete_perm", i18n::tr("Delete permanently"))
                .with_shortcut("Shift+F8")
                .with_icon("edit-delete")
                .with_danger(),
        );
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("pack", i18n::tr("Pack…")).with_shortcut("Alt+F5").with_icon("archive-insert"));
        if !ent.is_dir && is_plain_archive(&ent.name) {
            items.push(MenuItem::action("unpack", i18n::tr("Unpack…")).with_shortcut("Alt+F9").with_icon("archive-extract"));
        }
        items.push(MenuItem::action("copy_paths", i18n::tr("Copy full path")).with_icon("edit-copy"));
        items.push(MenuItem::action("copy_names", i18n::tr("Copy name")));
        if ent.is_dir && ent.dir_size < 0 {
            items.push(
                MenuItem::action("calc_cur_size", i18n::tr("Calculate size"))
                    .with_shortcut("Space")
                    .with_icon("view-statistics"),
            );
        }
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("mkdir", i18n::tr("New folder…")).with_shortcut("F7").with_icon("folder-new"));
    items.push(MenuItem::action("new_file", i18n::tr("New text file…")).with_shortcut("Shift+F4").with_icon("document-new"));
    items.push(
        MenuItem::action("terminal", i18n::tr("Open terminal here"))
            .with_shortcut("F9")
            .with_icon("utilities-terminal"),
    );
    items.push(MenuItem::action("reload", i18n::tr("Refresh")).with_shortcut("Ctrl+R").with_icon("view-refresh"));
    items
}

pub fn build_drive_menu(cur_path: &Path) -> Vec<(String, std::path::PathBuf, MenuItem)> {
    let vols = list_volumes();
    let here = format!("{}/", cur_path.to_string_lossy().trim_end_matches('/'));
    let mut best_idx = 0usize;
    let mut best_len = 0usize;
    for (i, v) in vols.iter().enumerate() {
        let pref = format!("{}/", v.root.to_string_lossy().trim_end_matches('/'));
        if here.starts_with(&pref) && pref.len() >= best_len {
            best_idx = i;
            best_len = pref.len();
        }
    }
    vols.into_iter()
        .enumerate()
        .map(|(i, v)| {
            let id = format!("drv:{i}");
            let lbl = format!("{}   ({})", v.label, v.root.display());
            let item = MenuItem::action(id.clone(), lbl)
                .with_icon(v.icon)
                .with_mark(if i == best_idx { MenuMark::Radio } else { MenuMark::None });
            (id, v.root, item)
        })
        .collect()
}

pub fn build_history_menu(pane: &PanelState) -> Vec<(String, std::path::PathBuf, MenuItem)> {
    let mut seen = Vec::new();
    for p in pane
        .back
        .iter()
        .rev()
        .chain(std::iter::once(&pane.path))
        .chain(pane.fwd.iter())
    {
        if !seen.contains(p) {
            seen.push(p.clone());
        }
        if seen.len() >= 30 {
            break;
        }
    }
    seen.into_iter()
        .enumerate()
        .map(|(i, p)| {
            let id = format!("hist:{i}");
            let is_cur = p == pane.path;
            let item = MenuItem::action(id.clone(), p.display().to_string())
                .with_mark(if is_cur { MenuMark::Check } else { MenuMark::None });
            (id, p, item)
        })
        .collect()
}

pub fn build_parents_menu(path: &Path) -> Vec<(String, std::path::PathBuf, MenuItem)> {
    let mut out = Vec::new();
    let mut cur = path.to_path_buf();
    let mut idx = 0usize;
    loop {
        let id = format!("par:{idx}");
        let item = MenuItem::action(id.clone(), cur.display().to_string()).with_icon("folder");
        out.push((id, cur.clone(), item));
        idx += 1;
        if let Some(parent) = cur.parent() {
            if parent == cur {
                break;
            }
            cur = parent.to_path_buf();
        } else {
            break;
        }
    }
    out
}

pub fn build_hotlist_menu(settings: &CommanderSettings, here: &Path) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for (i, p) in settings.hotlist.iter().enumerate() {
        items.push(MenuItem::action(format!("hot_go:{i}"), p).with_icon("folder-favorites"));
    }
    if !settings.hotlist.is_empty() {
        items.push(MenuItem::Separator);
    }
    let here_s = here.display().to_string();
    if settings.hotlist.iter().any(|x| x == &here_s) {
        items.push(
            MenuItem::action("hot_remove", format!("{} {here_s}", i18n::tr("Remove")))
                .with_icon("list-remove"),
        );
    } else {
        items.push(
            MenuItem::action("hot_add", format!("{} {here_s}", i18n::tr("Add")))
                .with_icon("list-add"),
        );
    }
    items
}

pub fn build_col_header_menu(settings: &CommanderSettings) -> Vec<MenuItem> {
    vec![
        MenuItem::action(
            "reset_col_this",
            i18n::tr("Restore default column widths (this panel)"),
        )
        .with_icon("edit-reset"),
        MenuItem::action(
            "reset_columns",
            i18n::tr("Restore default column widths (both panels)"),
        ),
        MenuItem::Separator,
        MenuItem::action("toggle_dir_ext", i18n::tr("Show <DIR> in Ext column"))
            .with_mark(if settings.dir_in_ext { MenuMark::Check } else { MenuMark::None }),
    ]
}

pub fn build_tab_menu(tab_idx: Option<usize>) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("tab_new", i18n::tr("New tab")).with_shortcut("Ctrl+T").with_icon("tab-new"),
    ];
    if let Some(i) = tab_idx {
        items.push(
            MenuItem::action(format!("tab_close:{i}"), i18n::tr("Close tab"))
                .with_shortcut("Ctrl+W")
                .with_icon("tab-close"),
        );
        items.push(MenuItem::action(
            format!("tab_close_others:{i}"),
            i18n::tr("Close all other tabs"),
        ));
    }
    items
}

pub fn build_cmd_history_menu(settings: &CommanderSettings) -> Vec<MenuItem> {
    settings
        .cmd_history
        .iter()
        .take(30)
        .enumerate()
        .map(|(i, cmd)| MenuItem::action(format!("cmdhist:{i}"), cmd))
        .collect()
}
