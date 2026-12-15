//! Preferences: account, storage pickers, setup checks with fixes, upload settings.

use crate::spawn;
use crate::window::{self, Win};
use adw::prelude::*;
use blobdrop_core::arm::{Container, PublicAccess, Rights, StorageAccount, Subscription};
use blobdrop_core::config::{BLOCK_SIZES_MIB, PARALLEL_RANGE};
use blobdrop_core::model::Tier;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

struct Prefs {
    win: std::rc::Weak<window::Inner>,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    loading: Cell<bool>,
    subs: RefCell<Vec<Subscription>>,
    accounts: RefCell<Vec<StorageAccount>>,
    containers: RefCell<Vec<Container>>,
    sub_row: adw::ComboRow,
    acct_row: adw::ComboRow,
    cont_row: adw::ComboRow,
    checks: [(adw::ActionRow, gtk::Image, gtk::Button); 3],
}

type P = Rc<Prefs>;

thread_local! {
    /// Keeps the open Preferences' state alive until its dialog closes.
    static OPEN: RefCell<Vec<P>> = const { RefCell::new(Vec::new()) };
}

fn fill(row: &adw::ComboRow, placeholder: &str, items: &[String], select: Option<usize>) {
    let mut all = vec![placeholder];
    all.extend(items.iter().map(String::as_str));
    row.set_model(Some(&gtk::StringList::new(&all)));
    row.set_selected(select.map(|i| i as u32 + 1).unwrap_or(0));
}

fn check_row(title: &str) -> (adw::ActionRow, gtk::Image, gtk::Button) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle("Checking…")
        .build();
    let icon = gtk::Image::from_icon_name("content-loading-symbolic");
    row.add_prefix(&icon);
    let fix = gtk::Button::builder()
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    fix.add_css_class("suggested-action");
    row.add_suffix(&fix);
    (row, icon, fix)
}

pub fn open(win: &Win) {
    let cfg = win.st.borrow().cfg.clone();
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title("Preferences");
    let page = adw::PreferencesPage::new();

    let account = adw::PreferencesGroup::builder()
        .title("Azure Account")
        .build();
    let who = adw::ActionRow::builder()
        .title("Signed in")
        .subtitle(format!("Tenant {}", cfg.tenant_id.as_deref().unwrap_or("")))
        .build();
    let sign_out = gtk::Button::builder()
        .label("Sign Out")
        .valign(gtk::Align::Center)
        .build();
    who.add_suffix(&sign_out);
    account.add(&who);

    let storage = adw::PreferencesGroup::builder().title("Storage").build();
    let sub_row = adw::ComboRow::builder().title("Subscription").build();
    let acct_row = adw::ComboRow::builder().title("Storage Account").build();
    let cont_row = adw::ComboRow::builder().title("Upload Container").build();
    for r in [&sub_row, &acct_row, &cont_row] {
        fill(r, "Loading…", &[], None);
        storage.add(r);
    }

    let checks_group = adw::PreferencesGroup::builder().title("Checks").build();
    let again = gtk::Button::builder()
        .label("Check Again")
        .valign(gtk::Align::Center)
        .build();
    again.add_css_class("flat");
    checks_group.set_header_suffix(Some(&again));
    let checks = [
        check_row("Anonymous Blob Access"),
        check_row("Upload Container Access"),
        check_row("Storage Blob Data Contributor"),
    ];
    for (r, _, _) in &checks {
        checks_group.add(r);
    }

    let uploads = adw::PreferencesGroup::builder().title("Uploads").build();
    let tier = adw::ComboRow::builder()
        .title("Default Tier")
        .model(&gtk::StringList::new(&["Hot", "Cool", "Cold"]))
        .selected(
            Tier::ALL
                .iter()
                .position(|t| *t == cfg.default_tier)
                .unwrap_or(0) as u32,
        )
        .build();
    let sizes: Vec<String> = BLOCK_SIZES_MIB.iter().map(|s| format!("{s} MiB")).collect();
    let block = adw::ComboRow::builder()
        .title("Block Size")
        .subtitle("Large files upload in pieces of this size")
        .model(&gtk::StringList::new(
            &sizes.iter().map(String::as_str).collect::<Vec<_>>(),
        ))
        .selected(
            BLOCK_SIZES_MIB
                .iter()
                .position(|s| *s == cfg.block_size_mib)
                .unwrap_or(1) as u32,
        )
        .build();
    let parallel = adw::SpinRow::with_range(
        *PARALLEL_RANGE.start() as f64,
        *PARALLEL_RANGE.end() as f64,
        1.0,
    );
    parallel.set_title("Parallel Blocks");
    parallel.set_value(cfg.parallel_blocks as f64);
    let memory_note = move |p: &adw::SpinRow, mib: u32| {
        p.set_subtitle(&format!(
            "Up to {mib} MiB of memory per upload. Raise both on a fast connection"
        ));
    };
    memory_note(&parallel, cfg.memory_per_upload_mib());
    let ask = adw::SwitchRow::builder()
        .title("Ask for a Tier on Every Drop")
        .subtitle("Off: uploads use the default tier with no dialog")
        .active(cfg.ask_tier)
        .build();
    let folder = adw::SwitchRow::builder()
        .title("Random Folder in Each Link")
        .subtitle("So links cannot be guessed from a file name")
        .active(cfg.random_folder)
        .build();
    let copy = adw::SwitchRow::builder()
        .title("Copy the Link When an Upload Finishes")
        .subtitle("Several files: one link per line")
        .active(cfg.copy_link)
        .build();
    let disp = adw::SwitchRow::builder()
        .title("Links Download Instead of Opening")
        .subtitle("PDFs and images save to disk rather than open in a tab")
        .active(cfg.download_disposition)
        .build();
    for r in [
        tier.upcast_ref::<gtk::Widget>(),
        block.upcast_ref(),
        parallel.upcast_ref(),
        ask.upcast_ref(),
        folder.upcast_ref(),
        copy.upcast_ref(),
        disp.upcast_ref(),
    ] {
        uploads.add(r);
    }

    for g in [&account, &storage, &checks_group, &uploads] {
        page.add(g);
    }
    dialog.add(&page);

    let p: P = Rc::new(Prefs {
        win: Rc::downgrade(win),
        dialog: dialog.downgrade(),
        loading: Cell::new(true),
        subs: RefCell::default(),
        accounts: RefCell::default(),
        containers: RefCell::default(),
        sub_row,
        acct_row,
        cont_row,
        checks,
    });

    // Upload settings save as they change.
    let set = |p: &P, f: Box<dyn Fn(&mut blobdrop_core::config::Config)>| {
        if let Some(win) = p.win.upgrade() {
            f(&mut win.st.borrow_mut().cfg);
            window::save_cfg(&win);
        }
    };
    let pw = Rc::downgrade(&p);
    tier.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        let t = Tier::ALL[(r.selected() as usize).min(2)];
        set(&p, Box::new(move |c| c.default_tier = t));
    });
    let pw = Rc::downgrade(&p);
    let parallel_w = parallel.downgrade();
    block.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        let mib = BLOCK_SIZES_MIB[(r.selected() as usize).min(BLOCK_SIZES_MIB.len() - 1)];
        set(&p, Box::new(move |c| c.block_size_mib = mib));
        if let (Some(win), Some(pr)) = (p.win.upgrade(), parallel_w.upgrade()) {
            memory_note(&pr, win.st.borrow().cfg.memory_per_upload_mib());
        }
    });
    let pw = Rc::downgrade(&p);
    parallel.connect_value_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        let n = r.value() as u32;
        set(&p, Box::new(move |c| c.parallel_blocks = n));
        if let Some(win) = p.win.upgrade() {
            memory_note(r, win.st.borrow().cfg.memory_per_upload_mib());
        }
    });
    for (row, f) in [
        (
            &ask,
            (|c: &mut blobdrop_core::config::Config, v| c.ask_tier = v) as fn(&mut _, bool),
        ),
        (&folder, |c, v| c.random_folder = v),
        (&copy, |c, v| c.copy_link = v),
        (&disp, |c, v| c.download_disposition = v),
    ] {
        let pw = Rc::downgrade(&p);
        row.connect_active_notify(move |r| {
            let Some(p) = pw.upgrade() else { return };
            let v = r.is_active();
            set(&p, Box::new(move |c| f(c, v)));
        });
    }

    let pw = Rc::downgrade(&p);
    sign_out.connect_clicked(move |_| {
        let Some(p) = pw.upgrade() else { return };
        if let Some(d) = p.dialog.upgrade() {
            d.close();
        }
        if let Some(win) = p.win.upgrade() {
            window::sign_out(&win);
        }
    });
    let pw = Rc::downgrade(&p);
    again.connect_clicked(move |_| {
        if let Some(p) = pw.upgrade() {
            run_checks(&p);
        }
    });
    let pw = Rc::downgrade(&p);
    p.sub_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let sub = (r.selected() as usize)
            .checked_sub(1)
            .and_then(|i| p.subs.borrow().get(i).cloned());
        load_accounts(&p, sub.map(|s| s.subscription_id));
    });
    let pw = Rc::downgrade(&p);
    p.acct_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let acct = (r.selected() as usize)
            .checked_sub(1)
            .and_then(|i| p.accounts.borrow().get(i).cloned());
        choose_account(&p, acct);
    });
    let pw = Rc::downgrade(&p);
    p.cont_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let c = (r.selected() as usize)
            .checked_sub(1)
            .and_then(|i| p.containers.borrow().get(i).map(|c| c.name.clone()));
        if let Some(win) = p.win.upgrade() {
            win.st.borrow_mut().cfg.upload_container = c;
            window::save_cfg(&win);
            window::load(&win);
        }
        run_checks(&p);
    });
    for (i, (_, _, fix)) in p.checks.iter().enumerate() {
        let pw = Rc::downgrade(&p);
        fix.connect_clicked(move |_| {
            if let Some(p) = pw.upgrade() {
                apply_fix(&p, i);
            }
        });
    }

    OPEN.with(|o| o.borrow_mut().push(p.clone()));
    let pw = Rc::downgrade(&p);
    dialog.connect_closed(move |_| {
        if let Some(p) = pw.upgrade() {
            OPEN.with(|o| o.borrow_mut().retain(|x| !Rc::ptr_eq(x, &p)));
        }
    });
    dialog.present(Some(&win.ui.win));
    load_subscriptions(&p);
}

fn arm_and_cfg(
    p: &P,
) -> Option<(
    Win,
    std::sync::Arc<blobdrop_core::arm::Arm>,
    blobdrop_core::config::Config,
)> {
    let win = p.win.upgrade()?;
    let (arm, cfg) = {
        let st = win.st.borrow();
        (st.arm.clone()?, st.cfg.clone())
    };
    Some((win, arm, cfg))
}

fn load_subscriptions(p: &P) {
    let Some((_, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let pw = Rc::downgrade(p);
    spawn(async move { arm.subscriptions().await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        match r {
            Ok(subs) => {
                let names: Vec<String> = subs.iter().map(|s| s.display_name.clone()).collect();
                let sel = subs
                    .iter()
                    .position(|s| Some(&s.subscription_id) == cfg.subscription_id.as_ref());
                *p.subs.borrow_mut() = subs;
                p.loading.set(true);
                fill(&p.sub_row, "Choose a subscription", &names, sel);
                p.loading.set(false);
                load_accounts(&p, cfg.subscription_id.clone().filter(|_| sel.is_some()));
            }
            Err(e) => error(&p, &e.to_string()),
        }
    });
}

fn load_accounts(p: &P, sub: Option<String>) {
    let Some((_, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    p.loading.set(true);
    fill(
        &p.acct_row,
        if sub.is_some() {
            "Loading…"
        } else {
            "Choose a subscription first"
        },
        &[],
        None,
    );
    fill(&p.cont_row, "Choose a storage account first", &[], None);
    p.loading.set(false);
    let Some(sub) = sub else { return };
    let pw = Rc::downgrade(p);
    spawn(async move { arm.storage_accounts(&sub).await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        match r {
            Ok(accts) => {
                let names: Vec<String> = accts
                    .iter()
                    .map(|a| format!("{}  ({})", a.name, a.location))
                    .collect();
                let sel = accts
                    .iter()
                    .position(|a| Some(&a.name) == cfg.storage_account.as_ref());
                p.loading.set(true);
                fill(
                    &p.acct_row,
                    if accts.is_empty() {
                        "No storage accounts"
                    } else {
                        "Choose a storage account"
                    },
                    &names,
                    sel,
                );
                p.loading.set(false);
                let chosen = sel.map(|i| accts[i].clone());
                *p.accounts.borrow_mut() = accts;
                if let Some(a) = chosen {
                    load_containers(&p, &a);
                }
            }
            Err(e) => error(&p, &e.to_string()),
        }
    });
}

fn choose_account(p: &P, acct: Option<StorageAccount>) {
    let Some(win) = p.win.upgrade() else { return };
    let sub = {
        let i = (p.sub_row.selected() as usize).checked_sub(1);
        i.and_then(|i| p.subs.borrow().get(i).map(|s| s.subscription_id.clone()))
    };
    {
        let mut st = win.st.borrow_mut();
        st.cfg.subscription_id = sub;
        st.cfg.resource_group = acct.as_ref().map(|a| a.resource_group.clone());
        st.cfg.storage_account = acct.as_ref().map(|a| a.name.clone());
        st.cfg.upload_container = None;
    }
    window::save_cfg(&win);
    window::load(&win);
    match acct {
        Some(a) => load_containers(p, &a),
        None => {
            p.loading.set(true);
            fill(&p.cont_row, "Choose a storage account first", &[], None);
            p.loading.set(false);
        }
    }
}

fn load_containers(p: &P, acct: &StorageAccount) {
    let Some((_, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let id = acct.id.clone();
    let pw = Rc::downgrade(p);
    spawn(async move { arm.containers(&id).await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        match r {
            Ok(cs) => {
                let names: Vec<String> = cs.iter().map(|c| c.name.clone()).collect();
                let sel = cs
                    .iter()
                    .position(|c| Some(&c.name) == cfg.upload_container.as_ref());
                *p.containers.borrow_mut() = cs;
                p.loading.set(true);
                fill(
                    &p.cont_row,
                    if names.is_empty() {
                        "No containers: use + in the sidebar"
                    } else {
                        "Choose a container"
                    },
                    &names,
                    sel,
                );
                p.loading.set(false);
                run_checks(&p);
            }
            Err(e) => error(&p, &e.to_string()),
        }
    });
}

fn set_check(p: &P, i: usize, ok: Option<bool>, subtitle: &str, fix: Option<&str>) {
    let (row, icon, button) = &p.checks[i];
    row.set_subtitle(subtitle);
    icon.set_icon_name(Some(match ok {
        Some(true) => "emblem-ok-symbolic",
        Some(false) => "dialog-error-symbolic",
        None => "content-loading-symbolic",
    }));
    icon.remove_css_class("success");
    icon.remove_css_class("error");
    if let Some(ok) = ok {
        icon.add_css_class(if ok { "success" } else { "error" });
    }
    button.set_visible(fix.is_some());
    if let Some(f) = fix {
        button.set_label(f);
    }
}

fn run_checks(p: &P) {
    let Some((win, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let (Some(id), Some(sub)) = (window::account_id(&cfg), cfg.subscription_id.clone()) else {
        for i in 0..3 {
            set_check(p, i, None, "Choose a storage account", None);
        }
        return;
    };
    for i in 0..3 {
        set_check(p, i, None, "Checking…", None);
    }
    let pw = Rc::downgrade(p);
    spawn(
        async move {
            (
                arm.storage_accounts(&sub).await,
                arm.containers(&id).await,
                arm.rights(&id).await,
                id,
            )
        },
        move |(accts, conts, rights, id)| {
            let Some(p) = pw.upgrade() else { return };
            let acct = cfg.storage_account.clone().unwrap_or_default();
            let rights: Option<Rights> = rights.as_ref().ok().copied();
            match &accts {
                Ok(list)
                    if list
                        .iter()
                        .any(|a| a.id.eq_ignore_ascii_case(&id) && a.allow_blob_public_access) =>
                {
                    set_check(&p, 0, Some(true), &format!("Allowed on {acct}"), None)
                }
                Ok(_) => set_check(
                    &p,
                    0,
                    Some(false),
                    "Off: no file in this account can be read from a link",
                    rights.is_some_and(|r| r.write_account).then_some("Allow…"),
                ),
                Err(e) => set_check(&p, 0, Some(false), &e.to_string(), None),
            }
            match (&conts, &cfg.upload_container) {
                (_, None) => set_check(&p, 1, None, "Choose an upload container", None),
                (Ok(list), Some(up)) => {
                    match list.iter().find(|c| &c.name == up).map(|c| c.public_access) {
                        Some(PublicAccess::Blob) => set_check(
                            &p,
                            1,
                            Some(true),
                            &format!("{up}: files open from their link, the list stays private"),
                            None,
                        ),
                        Some(PublicAccess::Container) => set_check(
                            &p,
                            1,
                            Some(false),
                            &format!("{up}: anyone can list its files"),
                            Some("Set to Blob"),
                        ),
                        _ => set_check(
                            &p,
                            1,
                            Some(false),
                            &format!("{up} is private: links will not open"),
                            Some("Set to Blob"),
                        ),
                    }
                }
                (Err(e), _) => set_check(&p, 1, Some(false), &e.to_string(), None),
            }
            match rights {
                Some(r) if r.read_write_delete_blobs => set_check(
                    &p,
                    2,
                    Some(true),
                    "You can upload, list and delete files",
                    None,
                ),
                Some(r) if r.assign_roles => set_check(
                    &p,
                    2,
                    Some(false),
                    "Missing: you can't upload yet",
                    Some("Grant to Me"),
                ),
                Some(_) => set_check(
                    &p,
                    2,
                    Some(false),
                    "Missing: ask an owner of the storage account to grant it",
                    None,
                ),
                None => set_check(&p, 2, Some(false), &rights_error(&p, &win), None),
            }
            window::run_checks(&win);
        },
    );
}

fn rights_error(_p: &P, _win: &Win) -> String {
    "Could not read your permissions".to_string()
}

fn apply_fix(p: &P, i: usize) {
    let Some((win, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let Some(id) = window::account_id(&cfg) else {
        return;
    };
    let acct = cfg.storage_account.clone().unwrap_or_default();
    let pw = Rc::downgrade(p);
    let after = move |r: Result<(), blobdrop_core::arm::ArmError>, ok: &'static str| {
        let Some(p) = pw.upgrade() else { return };
        if let Some(win) = p.win.upgrade() {
            window::toast(
                &win,
                &r.map(|_| ok.to_string()).unwrap_or_else(|e| e.to_string()),
            );
        }
        run_checks(&p);
    };
    match i {
        0 => {
            let d = adw::AlertDialog::new(
                Some("Allow Anonymous Access?"),
                Some(&format!(
                    "This lets containers in {acct} be set to public. Containers stay private unless set to Blob or Container."
                )),
            );
            d.add_responses(&[("cancel", "Cancel"), ("allow", "Allow")]);
            d.set_response_appearance("allow", adw::ResponseAppearance::Suggested);
            d.set_close_response("cancel");
            d.connect_response(Some("allow"), move |_, _| {
                let (arm, id, after) = (arm.clone(), id.clone(), after.clone());
                spawn(
                    async move { arm.allow_public_access(&id).await },
                    move |r| after(r, "Anonymous access allowed"),
                );
            });
            if let Some(dlg) = p.dialog.upgrade() {
                d.present(Some(&dlg));
            }
        }
        1 => {
            let Some(c) = cfg.upload_container.clone() else {
                return;
            };
            spawn(
                async move { arm.put_container(&id, &c, PublicAccess::Blob).await },
                move |r| after(r, "Container set to Blob access"),
            );
        }
        _ => {
            spawn(async move { arm.grant_data_role(&id).await }, move |r| {
                after(r, "Granted. It can take up to 10 minutes to apply")
            });
        }
    }
    let _ = win;
}

fn error(p: &P, msg: &str) {
    if let Some(win) = p.win.upgrade() {
        window::toast(&win, msg);
    }
}
