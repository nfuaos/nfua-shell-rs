//! Classic Notepad menu bar dropdowns, editor right-click context menu, and status bar cell menus
//! built on `nfua_common_rs::context_menu` (compile-time leak-proof RAII grab guards).

use nfua_common_rs::context_menu::{MenuItem, MenuMark};
use nfua_common_rs::i18n::{self, t, MsgKey};

use crate::doc::{Document, Encoding, Eol};
use crate::settings::NotepadSettings;

pub const TOP_MENUS: [&str; 5] = ["File", "Edit", "Format", "View", "Help"];

pub fn build_top_menu(
    idx: usize,
    doc: &Document,
    st: &NotepadSettings,
    code_mode: bool,
    md_preview: bool,
    has_clipboard: bool,
) -> Vec<MenuItem> {
    match idx {
        0 => build_file_menu(),
        1 => build_edit_menu(doc, has_clipboard),
        2 => build_format_menu(st),
        3 => build_view_menu(doc, st, code_mode, md_preview),
        4 => build_help_menu(),
        _ => Vec::new(),
    }
}

fn build_file_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("file_new", i18n::tr("New")).with_shortcut("Ctrl+N"),
        MenuItem::action("file_new_window", i18n::tr("New Window")).with_shortcut("Ctrl+Shift+N"),
        MenuItem::action("file_open", i18n::tr("Open...")).with_shortcut("Ctrl+O"),
        MenuItem::action("file_save", t(MsgKey::Save)).with_shortcut("Ctrl+S"),
        MenuItem::action("file_save_as", i18n::tr("Save As...")).with_shortcut("Ctrl+Shift+S"),
        MenuItem::Separator,
        MenuItem::action("file_page_setup", i18n::tr("Page Setup...")),
        MenuItem::action("file_print", i18n::tr("Print...")).with_shortcut("Ctrl+P"),
        MenuItem::Separator,
        MenuItem::action("file_exit", i18n::tr("Exit")),
    ]
}

fn build_edit_menu(doc: &Document, has_clipboard: bool) -> Vec<MenuItem> {
    let sel = doc.has_selection();
    let has_text = doc.lines.len() > 1 || !doc.lines[0].is_empty();
    vec![
        MenuItem::action("edit_undo", i18n::tr("Undo"))
            .with_shortcut("Ctrl+Z")
            .with_enabled(doc.can_undo()),
        MenuItem::action("edit_redo", i18n::tr("Redo"))
            .with_shortcut("Ctrl+Y")
            .with_enabled(doc.can_redo()),
        MenuItem::Separator,
        MenuItem::action("edit_cut", t(MsgKey::Cut))
            .with_shortcut("Ctrl+X")
            .with_enabled(sel),
        MenuItem::action("edit_copy", t(MsgKey::Copy))
            .with_shortcut("Ctrl+C")
            .with_enabled(sel),
        MenuItem::action("edit_paste", t(MsgKey::Paste))
            .with_shortcut("Ctrl+V")
            .with_enabled(has_clipboard),
        MenuItem::action("edit_delete", t(MsgKey::Delete))
            .with_shortcut("Del")
            .with_enabled(sel),
        MenuItem::Separator,
        MenuItem::action("edit_search_google", i18n::tr("Search the web..."))
            .with_shortcut("Ctrl+E")
            .with_enabled(sel),
        MenuItem::action("edit_find", i18n::tr("Find...")).with_shortcut("Ctrl+F"),
        MenuItem::action("edit_find_next", i18n::tr("Find Next"))
            .with_shortcut("F3")
            .with_enabled(has_text),
        MenuItem::action("edit_find_prev", i18n::tr("Find Previous"))
            .with_shortcut("Shift+F3")
            .with_enabled(has_text),
        MenuItem::action("edit_replace", i18n::tr("Replace...")).with_shortcut("Ctrl+H"),
        MenuItem::action("edit_goto", i18n::tr("Go To...")).with_shortcut("Ctrl+G"),
        MenuItem::Separator,
        MenuItem::action("edit_select_all", i18n::tr("Select All")).with_shortcut("Ctrl+A"),
        MenuItem::action("edit_time_date", i18n::tr("Time/Date")).with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("edit_format_json", i18n::tr("Format JSON"))
            .with_shortcut("Ctrl+Shift+F")
            .with_enabled(has_text),
    ]
}

fn build_format_menu(st: &NotepadSettings) -> Vec<MenuItem> {
    vec![
        MenuItem::action("fmt_wrap", i18n::tr("Word Wrap")).with_mark(if st.wrap {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::action("fmt_font", i18n::tr("Font...")),
    ]
}

fn build_view_menu(
    doc: &Document,
    st: &NotepadSettings,
    code_mode: bool,
    md_preview: bool,
) -> Vec<MenuItem> {
    let tm = |k: &str| {
        if st.theme == k {
            MenuMark::Radio
        } else {
            MenuMark::None
        }
    };
    let mut items = vec![
        MenuItem::submenu(
            i18n::tr("Zoom"),
            vec![
                MenuItem::action("zoom_in", i18n::tr("Zoom In")).with_shortcut("Ctrl+Plus"),
                MenuItem::action("zoom_out", i18n::tr("Zoom Out")).with_shortcut("Ctrl+Minus"),
                MenuItem::action("zoom_reset", i18n::tr("Restore Default Zoom"))
                    .with_shortcut("Ctrl+0"),
            ],
        ),
        MenuItem::action("view_statusbar", i18n::tr("Status Bar")).with_mark(if st.statusbar {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::submenu(
            i18n::tr("Theme"),
            vec![
                MenuItem::action("theme_follow", i18n::tr("Follow the Shell"))
                    .with_mark(tm("follow")),
                MenuItem::action("theme_dark", t(MsgKey::Dark)).with_mark(tm("dark")),
                MenuItem::action("theme_light", t(MsgKey::Light)).with_mark(tm("light")),
            ],
        ),
        MenuItem::Separator,
        MenuItem::action("view_code_mode", i18n::tr("Code Mode"))
            .with_shortcut("Ctrl+Shift+M")
            .with_mark(if code_mode {
                MenuMark::Check
            } else {
                MenuMark::None
            }),
    ];
    if code_mode && doc.detected_lang().is_markdown() {
        items.push(
            MenuItem::action("view_md_preview", i18n::tr("Markdown Preview")).with_mark(
                if md_preview {
                    MenuMark::Check
                } else {
                    MenuMark::None
                },
            ),
        );
    }
    items.extend([
        MenuItem::Separator,
        MenuItem::action(
            "view_restore_unsaved",
            i18n::tr("Restore Unsaved Text on Start"),
        )
        .with_mark(if st.restore_unsaved {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::action(
            "view_keep_on_close",
            i18n::tr("Keep Unsaved Text When Closing"),
        )
        .with_enabled(st.restore_unsaved)
        .with_mark(if st.keep_on_close {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::action(
            "view_discard_sessions",
            i18n::tr("Discard Kept Unsaved Text..."),
        ),
    ]);
    items
}

fn build_help_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("help_view", i18n::tr("View Help")).with_shortcut("F1"),
        MenuItem::action("help_shortcuts", i18n::tr("Keyboard Shortcuts")),
        MenuItem::Separator,
        MenuItem::action("help_about", i18n::tr("About Notepad")),
    ]
}

pub fn build_editor_context_menu(doc: &Document, has_clipboard: bool) -> Vec<MenuItem> {
    let sel = doc.has_selection();
    vec![
        MenuItem::action("edit_undo", i18n::tr("Undo"))
            .with_shortcut("Ctrl+Z")
            .with_enabled(doc.can_undo()),
        MenuItem::Separator,
        MenuItem::action("edit_cut", t(MsgKey::Cut))
            .with_shortcut("Ctrl+X")
            .with_enabled(sel),
        MenuItem::action("edit_copy", t(MsgKey::Copy))
            .with_shortcut("Ctrl+C")
            .with_enabled(sel),
        MenuItem::action("edit_paste", t(MsgKey::Paste))
            .with_shortcut("Ctrl+V")
            .with_enabled(has_clipboard),
        MenuItem::action("edit_delete", t(MsgKey::Delete))
            .with_shortcut("Del")
            .with_enabled(sel),
        MenuItem::Separator,
        MenuItem::action("edit_select_all", i18n::tr("Select All")).with_shortcut("Ctrl+A"),
        MenuItem::Separator,
        MenuItem::action("edit_search_google", i18n::tr("Search the web..."))
            .with_shortcut("Ctrl+E")
            .with_enabled(sel),
    ]
}

pub fn build_encoding_menu(current: Encoding) -> Vec<MenuItem> {
    let make_item = |e: Encoding| {
        MenuItem::action(
            format!("enc_{}", e.key()),
            i18n::tr_dyn(e.menu_label()).into_owned(),
        )
        .with_mark(if current == e {
            MenuMark::Radio
        } else {
            MenuMark::None
        })
    };
    let mut items: Vec<MenuItem> = Encoding::PRIMARY.iter().copied().map(make_item).collect();
    items.push(MenuItem::Separator);
    let more_items: Vec<MenuItem> = Encoding::MORE.iter().copied().map(make_item).collect();
    items.push(MenuItem::submenu(i18n::tr("More Encodings"), more_items));
    items
}

pub fn build_status_cell_menu(cell: &str, doc: &Document, st: &NotepadSettings) -> Vec<MenuItem> {
    match cell {
        "pos" => vec![MenuItem::action("edit_goto", i18n::tr("Go To...")).with_shortcut("Ctrl+G")],
        "zoom" => [50, 75, 100, 125, 150, 200, 300]
            .into_iter()
            .map(|z| {
                MenuItem::action(format!("zoom_set_{z}"), format!("{z}%")).with_mark(
                    if st.zoom == z {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                )
            })
            .collect(),
        "eol" => [
            (Eol::Lf, "eol_lf", "LF"),
            (Eol::CrLf, "eol_crlf", "CRLF"),
            (Eol::Cr, "eol_cr", "CR"),
        ]
        .into_iter()
        .map(|(e, id, lbl)| {
            MenuItem::action(id, lbl).with_mark(if doc.default_eol == e && !doc.mixed_eol {
                MenuMark::Check
            } else {
                MenuMark::None
            })
        })
        .collect(),
        "enc" => build_encoding_menu(doc.encoding),
        _ => Vec::new(),
    }
}
