//! Upload dialog (tier per file) and New Container.

use crate::window::{self, Win};
use crate::{fit_height, spawn};
use adw::prelude::*;
use blobdrop_core::arm::{ArmError, PublicAccess};
use blobdrop_core::model::Tier;
use blobdrop_core::{naming, status};
use gtk::glib;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

const TIERS: [&str; 3] = ["Hot", "Cool", "Cold"];

fn tier_index(t: Tier) -> u32 {
    Tier::ALL.iter().position(|x| *x == t).unwrap_or(0) as u32
}

fn tier_row(title: &str, subtitle: &str, model: &gtk::StringList, tier: Tier) -> adw::ComboRow {
    let row = adw::ComboRow::builder()
        .title(glib::markup_escape_text(title))
        .subtitle(glib::markup_escape_text(subtitle))
        .model(model)
        .selected(tier_index(tier))
        .build();
    // File names wrap without a hyphen that is not in them.
    if let Some(l) = title_label(row.upcast_ref()) {
        window::no_hyphens(&l);
    }
    row
}

/// The title label inside a libadwaita row (style class `title`).
fn title_label(w: &gtk::Widget) -> Option<gtk::Label> {
    if let Some(l) = w.downcast_ref::<gtk::Label>()
        && l.has_css_class("title")
    {
        return Some(l.clone());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if let Some(l) = title_label(&c) {
            return Some(l);
        }
        child = c.next_sibling();
    }
    None
}

/// Keeps the All Files row in step with the files' own rows. While they differ it shows
/// "Mixed", a fourth item its list has only then. `syncing` marks the changes made here, so
/// they are not taken for the user's.
fn sync_all_files(
    all: &adw::ComboRow,
    model: &gtk::StringList,
    rows: &[glib::WeakRef<adw::ComboRow>],
    syncing: &Cell<bool>,
) {
    let tiers: Vec<Tier> = rows
        .iter()
        .filter_map(|r| r.upgrade())
        .map(|r| Tier::ALL[(r.selected() as usize).min(2)])
        .collect();
    let mixed = TIERS.len() as u32;
    syncing.set(true);
    match status::common_tier(&tiers) {
        Some(t) => {
            all.set_selected(tier_index(t));
            if model.n_items() > mixed {
                model.splice(mixed, 1, &[]);
            }
        }
        None => {
            if model.n_items() == mixed {
                model.append("Mixed");
            }
            all.set_selected(mixed);
        }
    }
    syncing.set(false);
}

/// `files` carries sizes already read on a background thread.
pub fn upload(win: &Win, files: Vec<(PathBuf, u64)>, default: Tier, copy: bool) {
    let n = files.len();
    let (account, container) = {
        let st = win.st.borrow();
        (
            st.cfg.storage_account.clone().unwrap_or_default(),
            st.cfg.upload_container.clone().unwrap_or_default(),
        )
    };
    let dialog = adw::Dialog::builder()
        .title(if n == 1 {
            "Upload 1 File".to_string()
        } else {
            format!("Upload {n} Files")
        })
        .content_width(560)
        .build();

    let group = adw::PreferencesGroup::builder()
        .description(glib::markup_escape_text(&format!(
            "To {container} on {account}. Anyone with a file's link can download it."
        )))
        .build();
    let all_model = gtk::StringList::new(&TIERS);
    let all = tier_row(
        "All Files",
        "Set one tier for every file",
        &all_model,
        default,
    );
    group.add(&all);
    let mut total = 0u64;
    let rows: Vec<adw::ComboRow> = files
        .iter()
        .map(|(p, size)| {
            let size = *size;
            total += size;
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            tier_row(
                &name,
                &glib::format_size(size),
                &gtk::StringList::new(&TIERS),
                default,
            )
        })
        .collect();
    for r in &rows {
        group.add(r);
    }
    let weak_rows: Vec<glib::WeakRef<adw::ComboRow>> = rows.iter().map(|r| r.downgrade()).collect();
    let syncing = Rc::new(Cell::new(false));
    let (wr, sy, m) = (weak_rows.clone(), syncing.clone(), all_model.clone());
    all.connect_selected_notify(move |a| {
        let i = a.selected();
        if sy.get() || i >= TIERS.len() as u32 {
            return;
        }
        sy.set(true);
        for r in wr.iter().filter_map(|r| r.upgrade()) {
            r.set_selected(i);
        }
        sy.set(false);
        // Later, not while this row is still changing its selection: drops "Mixed".
        let (a, wr, sy, m) = (a.downgrade(), wr.clone(), sy.clone(), m.clone());
        glib::idle_add_local_once(move || {
            if let Some(a) = a.upgrade() {
                sync_all_files(&a, &m, &wr, &sy);
            }
        });
    });
    for r in &rows {
        let (a, wr, sy, m) = (
            all.downgrade(),
            weak_rows.clone(),
            syncing.clone(),
            all_model.clone(),
        );
        r.connect_selected_notify(move |_| {
            if sy.get() {
                return;
            }
            if let Some(a) = a.upgrade() {
                sync_all_files(&a, &m, &wr, &sy);
            }
        });
    }

    let about = gtk::Label::new(None);
    about.set_markup(
        "<b>Hot</b>  Lowest cost to download. The default.\n\
         <b>Cool</b>  Cheaper to store, costs more to download. 30-day minimum.\n\
         <b>Cold</b>  Cheapest to store, costs most to download. 90-day minimum.\n\
         <b>Archive</b>  Not offered: archived files are offline for up to 15 hours, so the link would not work.",
    );
    about.set_wrap(true);
    about.set_xalign(0.0);
    about.add_css_class("dim-label");
    about.add_css_class("caption");
    let copy_row = adw::SwitchRow::builder()
        .title("Copy links when the uploads finish")
        .active(copy)
        .build();
    let opts = adw::PreferencesGroup::new();
    opts.add(&copy_row);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.set_margin_top(6);
    body.set_margin_bottom(18);
    body.set_margin_start(18);
    body.set_margin_end(18);
    body.append(&group);
    body.append(&about);
    body.append(&opts);

    let size = window_dim(&format!("{} in total", glib::format_size(total)));
    size.set_hexpand(true);
    size.set_xalign(0.0);
    // Wraps in a narrow (360 px) window, where the buttons leave little room.
    size.set_wrap(true);
    let cancel = gtk::Button::with_label("Cancel");
    let go_label = if n == 1 {
        "Upload".to_string()
    } else {
        format!("Upload {n} Files")
    };
    let go = gtk::Button::with_label(&go_label);
    go.add_css_class("suggested-action");
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    bottom.set_margin_top(12);
    bottom.set_margin_bottom(12);
    bottom.set_margin_start(18);
    bottom.set_margin_end(18);
    bottom.append(&size);
    bottom.append(&cancel);
    bottom.append(&go);

    let tb = adw::ToolbarView::new();
    tb.add_top_bar(&adw::HeaderBar::new());
    tb.set_content(Some(&fit_height::scrolled(&body)));
    tb.add_bottom_bar(&bottom);
    dialog.set_child(Some(&tb));

    let d = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    let d = dialog.downgrade();
    let w = Rc::downgrade(win);
    let copy_w = copy_row.downgrade();
    go.connect_clicked(move |button| {
        // One click starts the uploads; a second one must not start them again.
        button.set_sensitive(false);
        let (Some(win), Some(dialog)) = (w.upgrade(), d.upgrade()) else {
            return;
        };
        let items: Vec<(PathBuf, u64, Tier)> = files
            .iter()
            .zip(&weak_rows)
            .map(|((p, size), r)| {
                let i = r.upgrade().map(|r| r.selected()).unwrap_or(0) as usize;
                (p.clone(), *size, Tier::ALL[i.min(2)])
            })
            .collect();
        let copy = copy_w.upgrade().is_some_and(|c| c.is_active());
        dialog.close();
        window::start_uploads(&win, items, copy);
    });
    dialog.present(Some(&win.ui.win));
}

fn window_dim(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("dim-label");
    l
}

pub fn new_container(win: &Win) {
    let (arm, cfg) = {
        let st = win.st.borrow();
        (st.arm.clone(), st.cfg.clone())
    };
    let (Some(arm), Some(id)) = (arm, window::account_id(&cfg)) else {
        return window::toast(win, "Choose a storage account first");
    };
    let account = cfg.storage_account.clone().unwrap_or_default();
    let d = adw::AlertDialog::new(Some("New Container"), None);
    // Enter creates, once the name is valid (the response is off until then).
    let name = adw::EntryRow::builder()
        .title("Name")
        .activates_default(true)
        .build();
    let public = adw::SwitchRow::builder()
        .title("Public Links")
        .subtitle("Files open from their link; nobody can list the container")
        .active(true)
        .build();
    let use_up = adw::SwitchRow::builder()
        .title("Use for Uploads")
        .active(true)
        .build();
    let list = |rows: &[&gtk::Widget]| {
        let lb = gtk::ListBox::new();
        lb.add_css_class("boxed-list");
        lb.set_selection_mode(gtk::SelectionMode::None);
        for r in rows {
            lb.append(*r);
        }
        lb
    };
    // The naming rules, then what is wrong with the typed name. Always there, so the dialog
    // does not change height while typing.
    const RULES: &str = "3 to 63 lowercase letters, numbers and hyphens";
    let hint = gtk::Label::new(Some(RULES));
    hint.add_css_class("caption");
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    hint.set_margin_start(12);
    hint.set_margin_end(12);
    let field = gtk::Box::new(gtk::Orientation::Vertical, 6);
    field.append(&list(&[name.upcast_ref()]));
    field.append(&hint);
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 12);
    extra.append(&field);
    extra.append(&list(&[public.upcast_ref(), use_up.upcast_ref()]));
    d.set_extra_child(Some(&extra));
    d.add_responses(&[("cancel", "Cancel"), ("create", "Create")]);
    d.set_response_appearance("create", adw::ResponseAppearance::Suggested);
    d.set_response_enabled("create", false);
    d.set_default_response(Some("create"));
    d.set_close_response("cancel");

    let dw = d.downgrade();
    let hint_w = hint.downgrade();
    name.connect_changed(move |e| {
        let (Some(d), Some(hint)) = (dw.upgrade(), hint_w.upgrade()) else {
            return;
        };
        let text = e.text();
        let r = naming::validate_container_name(&text);
        d.set_response_enabled("create", r.is_ok());
        let problem = r.err().filter(|_| !text.is_empty());
        if problem.is_some() {
            hint.remove_css_class("dim-label");
            hint.add_css_class("error");
        } else {
            hint.remove_css_class("error");
            hint.add_css_class("dim-label");
        }
        hint.set_text(&problem.map_or(RULES.to_string(), |p| p.to_string()));
    });
    let w = Rc::downgrade(win);
    d.connect_response(Some("create"), move |_, _| {
        let Some(win) = w.upgrade() else { return };
        let n = name.text().to_string();
        let access = if public.is_active() {
            PublicAccess::Blob
        } else {
            PublicAccess::None
        };
        let make_upload = use_up.is_active();
        let (arm, id2, n2) = (arm.clone(), id.clone(), n.clone());
        let (id, account) = (id.clone(), account.clone());
        let w = Rc::downgrade(&win);
        window::busy(&win, true);
        spawn(
            async move {
                // PUT would replace an existing container's access level: never send it for one.
                if arm.container_exists(&id2, &n2).await? {
                    return Ok(false);
                }
                arm.create_container(&id2, &n2, access).await?;
                Ok::<_, ArmError>(true)
            },
            move |r| {
                let Some(win) = w.upgrade() else { return };
                window::busy(&win, false);
                // The account may have changed while the request ran.
                let same = window::account_id(&win.st.borrow().cfg).as_deref() == Some(id.as_str());
                match r {
                    Ok(false) => window::toast(&win, "That name is already taken"),
                    Ok(true) if same => {
                        if make_upload {
                            win.st.borrow_mut().cfg.upload_container = Some(n.clone());
                            window::save_cfg(&win);
                        }
                        eprintln!("blobdrop: created {n} on {account}");
                        window::toast(&win, "Container created");
                        window::load(&win);
                    }
                    Ok(true) => {
                        eprintln!("blobdrop: created {n} on {account}");
                        window::toast(&win, "Created in the previous account")
                    }
                    Err(e) => window::toast_error(&win, "Container not created", &e.to_string()),
                }
            },
        );
    });
    d.present(Some(&win.ui.win));
}
