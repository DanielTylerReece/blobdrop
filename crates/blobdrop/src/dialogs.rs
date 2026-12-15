//! Upload dialog (tier per file) and New Container.

use crate::spawn;
use crate::window::{self, Win};
use adw::prelude::*;
use blobdrop_core::arm::{ArmError, PublicAccess};
use blobdrop_core::model::Tier;
use blobdrop_core::naming;
use gtk::glib;
use std::path::PathBuf;
use std::rc::Rc;

const TIERS: [&str; 3] = ["Hot", "Cool", "Cold"];

fn tier_index(t: Tier) -> u32 {
    Tier::ALL.iter().position(|x| *x == t).unwrap_or(0) as u32
}

fn tier_row(title: &str, subtitle: &str, selected: Tier) -> adw::ComboRow {
    adw::ComboRow::builder()
        .title(glib::markup_escape_text(title))
        .subtitle(glib::markup_escape_text(subtitle))
        .model(&gtk::StringList::new(&TIERS))
        .selected(tier_index(selected))
        .build()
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
    let all = tier_row("All Files", "Set one tier for every file", default);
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
            tier_row(&name, &glib::format_size(size), default)
        })
        .collect();
    for r in &rows {
        group.add(r);
    }
    let weak_rows: Vec<glib::WeakRef<adw::ComboRow>> = rows.iter().map(|r| r.downgrade()).collect();
    let wr = weak_rows.clone();
    all.connect_selected_notify(move |a| {
        for r in wr.iter().filter_map(|r| r.upgrade()) {
            r.set_selected(a.selected());
        }
    });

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
    let scroll = gtk::ScrolledWindow::builder()
        .child(&body)
        .propagate_natural_height(true)
        .max_content_height(600)
        .build();

    let size = window_dim(&format!("{} in total", glib::format_size(total)));
    size.set_hexpand(true);
    size.set_xalign(0.0);
    // Shrinks first, so the dialog fits a narrow (360 px) window.
    size.set_ellipsize(gtk::pango::EllipsizeMode::End);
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
    tb.set_content(Some(&scroll));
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
        return window::toast(win, "Choose a storage account in Preferences first");
    };
    let account = cfg.storage_account.clone().unwrap_or_default();
    let d = adw::AlertDialog::new(Some("New Container"), None);
    let name = adw::EntryRow::builder().title("Name").build();
    let public = adw::SwitchRow::builder()
        .title("Public Links")
        .subtitle("Files open from their link; nobody can list the container")
        .active(true)
        .build();
    let use_up = adw::SwitchRow::builder()
        .title("Use for Uploads")
        .active(true)
        .build();
    let lb = gtk::ListBox::new();
    lb.add_css_class("boxed-list");
    lb.set_selection_mode(gtk::SelectionMode::None);
    lb.append(&name);
    lb.append(&public);
    lb.append(&use_up);
    d.set_extra_child(Some(&lb));
    d.add_responses(&[("cancel", "Cancel"), ("create", "Create")]);
    d.set_response_appearance("create", adw::ResponseAppearance::Suggested);
    d.set_response_enabled("create", false);
    d.set_default_response(Some("create"));
    d.set_close_response("cancel");

    let dw = d.downgrade();
    name.connect_changed(move |e| {
        let Some(d) = dw.upgrade() else { return };
        let r = naming::validate_container_name(&e.text());
        d.set_response_enabled("create", r.is_ok());
        e.set_tooltip_text(r.err().map(|x| x.to_string()).as_deref());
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
                    Ok(false) => {
                        window::toast(&win, &format!("A container named {n} already exists"))
                    }
                    Ok(true) if same => {
                        if make_upload {
                            win.st.borrow_mut().cfg.upload_container = Some(n.clone());
                            window::save_cfg(&win);
                        }
                        window::toast(&win, &format!("Created {n}"));
                        window::load(&win);
                    }
                    Ok(true) => window::toast(&win, &format!("Created {n} on {account}")),
                    Err(e) => window::toast(&win, &e.to_string()),
                }
            },
        );
    });
    d.present(Some(&win.ui.win));
}
