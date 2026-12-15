//! Preferences: account, storage pickers, setup checks with fixes, upload settings.

use crate::spawn;
use crate::window::{self, Win};
use adw::prelude::*;
use blobdrop_core::arm::{ArmError, Container, PublicAccess, StorageAccount, Subscription};
use blobdrop_core::config::{BLOCK_SIZES_MIB, PARALLEL_RANGE};
use blobdrop_core::model::Tier;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Which list failed to load, so Check Again can load it again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Subscriptions,
    Accounts,
    Containers,
}

/// How a check row looks.
#[derive(Clone, Copy)]
enum Mark {
    Pending,
    Good,
    Bad,
    /// Nothing to check yet.
    Idle,
}

struct Prefs {
    win: std::rc::Weak<window::Inner>,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    /// Set while rows are refilled, so the selection changes that causes are not choices.
    loading: Cell<bool>,
    subs: RefCell<Vec<Subscription>>,
    accounts: RefCell<Vec<StorageAccount>>,
    containers: RefCell<Vec<Container>>,
    /// The choices in effect. A selection equal to one of these, or the placeholder, is
    /// ignored; a reply for anything else is stale.
    applied_sub: RefCell<Option<String>>,
    applied_acct: RefCell<Option<StorageAccount>>,
    applied_cont: RefCell<Option<String>>,
    failed: Cell<Option<Stage>>,
    /// Each check run gets a number; only the newest run's reply is shown.
    checks_run: Cell<u64>,
    /// Access level of the upload container from the last check.
    upload_access: Cell<Option<PublicAccess>>,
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

/// The open Preferences dialog, if any.
pub fn open_dialog() -> Option<adw::PreferencesDialog> {
    OPEN.with(|o| o.borrow().last().and_then(|p| p.dialog.upgrade()))
}

/// Closes every open Preferences dialog (on sign-out).
pub fn close_all() {
    let dialogs: Vec<adw::PreferencesDialog> = OPEN.with(|o| {
        o.borrow()
            .iter()
            .filter_map(|p| p.dialog.upgrade())
            .collect()
    });
    for d in dialogs {
        d.close();
    }
}

/// Replaces a row's items. The placeholder is item 0; `select` indexes `items`.
fn fill(p: &P, row: &adw::ComboRow, placeholder: &str, items: &[String], select: Option<usize>) {
    let mut all = vec![placeholder];
    all.extend(items.iter().map(String::as_str));
    p.loading.set(true);
    row.set_model(Some(&gtk::StringList::new(&all)));
    row.set_selected(select.map(|i| i as u32 + 1).unwrap_or(0));
    p.loading.set(false);
}

fn storage_row(title: &str) -> adw::ComboRow {
    adw::ComboRow::builder()
        .title(title)
        // The chosen value shows in full under the title, as plain text.
        .use_subtitle(true)
        .use_markup(false)
        .list_factory(&full_name_factory())
        .build()
}

/// List items with their whole name: the default ones cut it at 180 px ("Visual Studio
/// Enterprise…"). The chosen item has the same check mark as the default.
fn full_name_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .build();
        window::no_hyphens(&label);
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_valign(gtk::Align::Center);
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        b.append(&label);
        b.append(&check);
        item.set_child(Some(&b));
        item.bind_property("selected", &check, "opacity")
            .transform_to(|_, selected: bool| Some(if selected { 1.0f64 } else { 0.0 }))
            .sync_create()
            .build();
    });
    f.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let name = item
            .item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string());
        let label = item
            .child()
            .and_then(|b| b.first_child())
            .and_downcast::<gtk::Label>();
        if let (Some(name), Some(label)) = (name, label) {
            label.set_text(&name);
        }
    });
    f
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

/// Index into a row's items from its selection; None for the placeholder.
fn chosen(row: &adw::ComboRow) -> Option<usize> {
    (row.selected() as usize).checked_sub(1)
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
        .subtitle(glib::markup_escape_text(&format!(
            "Tenant {}",
            cfg.tenant_id.as_deref().unwrap_or("")
        )))
        .build();
    let sign_out = gtk::Button::builder()
        .label("Sign Out")
        .valign(gtk::Align::Center)
        .build();
    who.add_suffix(&sign_out);
    account.add(&who);

    let storage = adw::PreferencesGroup::builder().title("Storage").build();
    let sub_row = storage_row("Subscription");
    let acct_row = storage_row("Storage Account");
    let cont_row = storage_row("Upload Container");
    for r in [&sub_row, &acct_row, &cont_row] {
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
        loading: Cell::new(false),
        subs: RefCell::default(),
        accounts: RefCell::default(),
        containers: RefCell::default(),
        applied_sub: RefCell::default(),
        applied_acct: RefCell::default(),
        applied_cont: RefCell::default(),
        failed: Cell::new(None),
        checks_run: Cell::new(0),
        upload_access: Cell::new(None),
        sub_row,
        acct_row,
        cont_row,
        checks,
    });
    fill(&p, &p.sub_row, "Loading…", &[], None);
    fill(&p, &p.acct_row, "Loading…", &[], None);
    fill(&p, &p.cont_row, "Loading…", &[], None);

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
            let mib = win.st.borrow().cfg.memory_per_upload_mib();
            memory_note(&pr, mib);
        }
    });
    let pw = Rc::downgrade(&p);
    parallel.connect_value_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        let n = r.value() as u32;
        set(&p, Box::new(move |c| c.parallel_blocks = n));
        if let Some(win) = p.win.upgrade() {
            let mib = win.st.borrow().cfg.memory_per_upload_mib();
            memory_note(r, mib);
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
        if let Some(win) = p.win.upgrade() {
            // Closes this dialog too.
            window::sign_out(&win);
        }
    });
    let pw = Rc::downgrade(&p);
    again.connect_clicked(move |_| {
        if let Some(p) = pw.upgrade() {
            check_again(&p);
        }
    });

    // The three pickers act only on a real choice that differs from the one in effect:
    // the placeholder (item 0) and repeats never change, clear or reload anything.
    let pw = Rc::downgrade(&p);
    p.sub_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let Some(sub) = chosen(r).and_then(|i| p.subs.borrow().get(i).cloned()) else {
            return;
        };
        if p.applied_sub.borrow().as_deref() == Some(sub.subscription_id.as_str()) {
            return;
        }
        *p.applied_sub.borrow_mut() = Some(sub.subscription_id.clone());
        load_accounts(&p, sub.subscription_id);
    });
    let pw = Rc::downgrade(&p);
    p.acct_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let Some(acct) = chosen(r).and_then(|i| p.accounts.borrow().get(i).cloned()) else {
            return;
        };
        let same = p
            .applied_acct
            .borrow()
            .as_ref()
            .is_some_and(|a| a.id.eq_ignore_ascii_case(&acct.id));
        if !same {
            choose_account(&p, acct);
        }
    });
    let pw = Rc::downgrade(&p);
    p.cont_row.connect_selected_notify(move |r| {
        let Some(p) = pw.upgrade() else { return };
        if p.loading.get() {
            return;
        }
        let Some(name) =
            chosen(r).and_then(|i| p.containers.borrow().get(i).map(|c| c.name.clone()))
        else {
            return;
        };
        if p.applied_cont.borrow().as_deref() == Some(name.as_str()) {
            return;
        }
        *p.applied_cont.borrow_mut() = Some(name.clone());
        if let Some(win) = p.win.upgrade() {
            win.st.borrow_mut().cfg.upload_container = Some(name);
            window::save_cfg(&win);
            window::load(&win);
        }
        run_checks(&p, false);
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

/// The window's settings as they are now (replies use these, not a copy from the request).
fn current_cfg(p: &P) -> Option<blobdrop_core::config::Config> {
    Some(p.win.upgrade()?.st.borrow().cfg.clone())
}

/// Shows `text` on every check; a check run still in flight is no longer shown.
fn idle_checks(p: &P, text: &str) {
    p.checks_run.set(p.checks_run.get() + 1);
    for i in 0..3 {
        set_check(p, i, Mark::Idle, text, None);
    }
}

fn load_subscriptions(p: &P) {
    let Some((_, arm, _)) = arm_and_cfg(p) else {
        return;
    };
    p.failed.set(None);
    p.subs.borrow_mut().clear();
    fill(p, &p.sub_row, "Loading…", &[], None);
    let pw = Rc::downgrade(p);
    spawn(async move { arm.subscriptions().await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        let Some(cfg) = current_cfg(&p) else { return };
        match r {
            Ok(subs) => {
                let names: Vec<String> = subs.iter().map(|s| s.display_name.clone()).collect();
                let sel = subs
                    .iter()
                    .position(|s| Some(&s.subscription_id) == cfg.subscription_id.as_ref());
                let applied = sel.map(|i| subs[i].subscription_id.clone());
                *p.subs.borrow_mut() = subs;
                *p.applied_sub.borrow_mut() = applied.clone();
                let placeholder = if names.is_empty() {
                    "None found"
                } else {
                    "Choose…"
                };
                fill(&p, &p.sub_row, placeholder, &names, sel);
                match applied {
                    Some(sub) => load_accounts(&p, sub),
                    None => {
                        p.accounts.borrow_mut().clear();
                        p.containers.borrow_mut().clear();
                        *p.applied_acct.borrow_mut() = None;
                        *p.applied_cont.borrow_mut() = None;
                        fill(&p, &p.acct_row, "Choose…", &[], None);
                        fill(&p, &p.cont_row, "Choose…", &[], None);
                        idle_checks(&p, "Choose a storage account");
                    }
                }
            }
            Err(e) => load_failed(&p, Stage::Subscriptions, &e),
        }
    });
}

fn load_accounts(p: &P, sub: String) {
    let Some((_, arm, _)) = arm_and_cfg(p) else {
        return;
    };
    p.failed.set(None);
    p.accounts.borrow_mut().clear();
    p.containers.borrow_mut().clear();
    fill(p, &p.acct_row, "Loading…", &[], None);
    fill(p, &p.cont_row, "Choose…", &[], None);
    let pw = Rc::downgrade(p);
    let sub2 = sub.clone();
    spawn(async move { arm.storage_accounts(&sub2).await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        // Another subscription was chosen meanwhile.
        if p.applied_sub.borrow().as_deref() != Some(sub.as_str()) {
            return;
        }
        let Some(cfg) = current_cfg(&p) else { return };
        match r {
            Ok(accts) => {
                let names: Vec<String> = accts
                    .iter()
                    .map(|a| format!("{} ({})", a.name, a.location))
                    .collect();
                let sel = accts
                    .iter()
                    .position(|a| Some(&a.name) == cfg.storage_account.as_ref());
                let applied = sel.map(|i| accts[i].clone());
                *p.accounts.borrow_mut() = accts;
                *p.applied_acct.borrow_mut() = applied.clone();
                let placeholder = if names.is_empty() {
                    "None found"
                } else {
                    "Choose…"
                };
                fill(&p, &p.acct_row, placeholder, &names, sel);
                match applied {
                    Some(a) => load_containers(&p, &a),
                    None => {
                        *p.applied_cont.borrow_mut() = None;
                        idle_checks(&p, "Choose a storage account");
                    }
                }
            }
            Err(e) => load_failed(&p, Stage::Accounts, &e),
        }
    });
}

/// A real choice of a different account: it becomes the window's account, and its
/// containers load (the upload container belonged to the old account, so it is cleared).
fn choose_account(p: &P, acct: StorageAccount) {
    let Some(win) = p.win.upgrade() else { return };
    *p.applied_acct.borrow_mut() = Some(acct.clone());
    *p.applied_cont.borrow_mut() = None;
    let sub = p.applied_sub.borrow().clone();
    {
        let mut st = win.st.borrow_mut();
        st.cfg.subscription_id = sub;
        st.cfg.resource_group = Some(acct.resource_group.clone());
        st.cfg.storage_account = Some(acct.name.clone());
        st.cfg.upload_container = None;
    }
    window::save_cfg(&win);
    window::load(&win);
    load_containers(p, &acct);
}

fn load_containers(p: &P, acct: &StorageAccount) {
    let Some((_, arm, _)) = arm_and_cfg(p) else {
        return;
    };
    p.failed.set(None);
    p.containers.borrow_mut().clear();
    fill(p, &p.cont_row, "Loading…", &[], None);
    let id = acct.id.clone();
    let name = acct.name.clone();
    let pw = Rc::downgrade(p);
    let id2 = id.clone();
    spawn(async move { arm.containers(&id2).await }, move |r| {
        let Some(p) = pw.upgrade() else { return };
        // Another account was chosen meanwhile.
        let current = p
            .applied_acct
            .borrow()
            .as_ref()
            .is_some_and(|a| a.id.eq_ignore_ascii_case(&id));
        if !current {
            return;
        }
        let Some(cfg) = current_cfg(&p) else { return };
        match r {
            Ok(cs) => {
                let names: Vec<String> = cs.iter().map(|c| c.name.clone()).collect();
                let sel = cs.iter().position(|c| {
                    Some(&c.name) == cfg.upload_container.as_ref()
                        && cfg.storage_account.as_deref() == Some(name.as_str())
                });
                *p.applied_cont.borrow_mut() = sel.map(|i| cs[i].name.clone());
                *p.containers.borrow_mut() = cs;
                let placeholder = if names.is_empty() {
                    "None found"
                } else {
                    "Choose…"
                };
                fill(&p, &p.cont_row, placeholder, &names, sel);
                run_checks(&p, false);
            }
            Err(e) => load_failed(&p, Stage::Containers, &e),
        }
    });
}

/// A list did not load: its row says so, the rows below it wait, and Check Again retries.
fn load_failed(p: &P, stage: Stage, e: &ArmError) {
    p.failed.set(Some(stage));
    if stage == Stage::Subscriptions {
        p.subs.borrow_mut().clear();
        fill(p, &p.sub_row, "Couldn't load", &[], None);
    }
    if stage != Stage::Containers {
        p.accounts.borrow_mut().clear();
        fill(
            p,
            &p.acct_row,
            if stage == Stage::Accounts {
                "Couldn't load"
            } else {
                "Choose…"
            },
            &[],
            None,
        );
    }
    p.containers.borrow_mut().clear();
    fill(
        p,
        &p.cont_row,
        if stage == Stage::Containers {
            "Couldn't load"
        } else {
            "Choose…"
        },
        &[],
        None,
    );
    idle_checks(p, "Not checked: the storage settings couldn't load");
    if let Some(win) = p.win.upgrade() {
        let what = match stage {
            Stage::Subscriptions => "Couldn't load the list",
            Stage::Accounts => "Accounts didn't load",
            Stage::Containers => "Containers didn't load",
        };
        window::toast_error(&win, what, &e.to_string());
    }
}

/// Check Again: loads again whatever failed to load, otherwise re-runs the checks.
fn check_again(p: &P) {
    let failed = p.failed.get();
    if p.subs.borrow().is_empty() || failed == Some(Stage::Subscriptions) {
        return load_subscriptions(p);
    }
    let sub = p.applied_sub.borrow().clone();
    let acct = p.applied_acct.borrow().clone();
    match (failed, sub, acct) {
        (Some(Stage::Accounts), Some(sub), _) => load_accounts(p, sub),
        (Some(Stage::Containers), _, Some(acct)) => load_containers(p, &acct),
        (Some(_), _, _) => load_subscriptions(p),
        (None, _, _) => run_checks(p, false),
    }
}

/// `subtitle` is plain text.
fn set_check(p: &P, i: usize, mark: Mark, subtitle: &str, fix: Option<&str>) {
    let (row, icon, button) = &p.checks[i];
    row.set_subtitle(&glib::markup_escape_text(subtitle));
    icon.set_icon_name(match mark {
        Mark::Good => Some("emblem-ok-symbolic"),
        Mark::Bad => Some("dialog-error-symbolic"),
        Mark::Pending => Some("content-loading-symbolic"),
        Mark::Idle => None,
    });
    icon.remove_css_class("success");
    icon.remove_css_class("error");
    match mark {
        Mark::Good => icon.add_css_class("success"),
        Mark::Bad => icon.add_css_class("error"),
        Mark::Pending | Mark::Idle => {}
    }
    button.set_visible(fix.is_some());
    if let Some(f) = fix {
        button.set_label(f);
    }
}

/// Runs the three checks for the window's account. The window's own banner check runs only
/// when `refresh_window` is set (after a fix); otherwise it already runs on its own.
fn run_checks(p: &P, refresh_window: bool) {
    let Some((win, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let run = p.checks_run.get() + 1;
    p.checks_run.set(run);
    let (Some(id), Some(sub)) = (window::account_id(&cfg), cfg.subscription_id.clone()) else {
        return idle_checks(p, "Choose a storage account");
    };
    for i in 0..3 {
        set_check(p, i, Mark::Pending, "Checking…", None);
    }
    let pw = Rc::downgrade(p);
    let w = Rc::downgrade(&win);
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
            // A newer run, or another account chosen meanwhile.
            let other_account = p
                .applied_acct
                .borrow()
                .as_ref()
                .is_some_and(|a| !a.id.eq_ignore_ascii_case(&id));
            if p.checks_run.get() != run || other_account {
                return;
            }
            let Some(cfg) = current_cfg(&p) else { return };
            let acct = cfg.storage_account.clone().unwrap_or_default();
            let write_account = rights.as_ref().is_ok_and(|r| r.write_account);
            match &accts {
                Ok(list)
                    if list
                        .iter()
                        .any(|a| a.id.eq_ignore_ascii_case(&id) && a.allow_blob_public_access) =>
                {
                    set_check(&p, 0, Mark::Good, &format!("Allowed on {acct}"), None)
                }
                Ok(_) => set_check(
                    &p,
                    0,
                    Mark::Bad,
                    "Off: no file in this account can be read from a link",
                    write_account.then_some("Allow…"),
                ),
                Err(e) => set_check(&p, 0, Mark::Bad, &e.to_string(), None),
            }
            match (&conts, &cfg.upload_container) {
                (_, None) => {
                    p.upload_access.set(None);
                    set_check(&p, 1, Mark::Idle, "Choose an upload container", None)
                }
                (Ok(list), Some(up)) => {
                    let access = list.iter().find(|c| &c.name == up).map(|c| c.public_access);
                    p.upload_access.set(access);
                    match access {
                        Some(PublicAccess::Blob) => set_check(
                            &p,
                            1,
                            Mark::Good,
                            &format!("{up}: files open from their link, the list stays private"),
                            None,
                        ),
                        Some(PublicAccess::Container) => set_check(
                            &p,
                            1,
                            Mark::Bad,
                            &format!("{up}: anyone can list its files"),
                            Some("Set to Blob"),
                        ),
                        _ => set_check(
                            &p,
                            1,
                            Mark::Bad,
                            &format!("{up} is private: links will not open"),
                            Some("Set to Blob"),
                        ),
                    }
                }
                (Err(e), _) => set_check(&p, 1, Mark::Bad, &e.to_string(), None),
            }
            match &rights {
                Ok(r) if r.read_write_delete_blobs => set_check(
                    &p,
                    2,
                    Mark::Good,
                    "You can upload, list and delete files",
                    None,
                ),
                Ok(r) if r.assign_roles => set_check(
                    &p,
                    2,
                    Mark::Bad,
                    "Missing: you can't upload yet",
                    Some("Grant to Me"),
                ),
                Ok(_) => set_check(
                    &p,
                    2,
                    Mark::Bad,
                    "Missing: ask an owner of the storage account to grant it",
                    None,
                ),
                Err(e) => set_check(
                    &p,
                    2,
                    Mark::Bad,
                    &format!("Couldn't read your permissions: {e}"),
                    None,
                ),
            }
            if refresh_window && let Some(win) = w.upgrade() {
                window::run_checks(&win);
            }
        },
    );
}

/// Sets a container to Blob access; its icon in the sidebar follows.
fn set_blob(
    win: std::rc::Weak<window::Inner>,
    arm: std::sync::Arc<blobdrop_core::arm::Arm>,
    id: String,
    container: String,
    after: impl FnOnce(Result<(), ArmError>, &'static str, &'static str) + 'static,
) {
    let (id2, c2) = (id.clone(), container.clone());
    spawn(
        async move {
            arm.set_container_access(&id2, &c2, PublicAccess::Blob)
                .await
        },
        move |r| {
            if r.is_ok()
                && let Some(win) = win.upgrade()
            {
                window::container_access_changed(&win, &id, &container, PublicAccess::Blob);
            }
            after(r, "Container set to Blob access", "Access change failed");
        },
    );
}

fn apply_fix(p: &P, i: usize) {
    let Some((_, arm, cfg)) = arm_and_cfg(p) else {
        return;
    };
    let Some(id) = window::account_id(&cfg) else {
        return;
    };
    let acct = cfg.storage_account.clone().unwrap_or_default();
    let pw = Rc::downgrade(p);
    let after = move |r: Result<(), ArmError>, ok: &'static str, failed: &'static str| {
        let Some(p) = pw.upgrade() else { return };
        let fixed = r.is_ok();
        if let Some(win) = p.win.upgrade() {
            match r {
                Ok(()) => window::toast(&win, ok),
                Err(e) => window::toast_error(&win, failed, &e.to_string()),
            }
        }
        // After a fix the window's banner may clear too.
        run_checks(&p, fixed);
    };
    let present = |d: &adw::AlertDialog| {
        if let Some(dlg) = p.dialog.upgrade() {
            d.present(Some(&dlg));
        }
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
                    move |r| after(r, "Anonymous access allowed", "Couldn't allow access"),
                );
            });
            present(&d);
        }
        1 => {
            let Some(c) = cfg.upload_container.clone() else {
                return;
            };
            if p.upload_access.get() == Some(PublicAccess::Container) {
                // Already public, and listable: Blob only narrows it. Nothing to confirm.
                return set_blob(p.win.clone(), arm, id, c, after);
            }
            let d = adw::AlertDialog::new(
                Some(&format!("Make {c} public?")),
                Some(&format!(
                    "Every file already in {c} becomes readable by anyone who has or guesses its link."
                )),
            );
            d.add_responses(&[("cancel", "Cancel"), ("public", "Make Public")]);
            d.set_response_appearance("public", adw::ResponseAppearance::Destructive);
            d.set_default_response(Some("cancel"));
            d.set_close_response("cancel");
            let w = p.win.clone();
            d.connect_response(Some("public"), move |_, _| {
                set_blob(w.clone(), arm.clone(), id.clone(), c.clone(), after.clone());
            });
            present(&d);
        }
        _ => {
            spawn(async move { arm.grant_data_role(&id).await }, move |r| {
                after(r, "Granted: may take 10 minutes", "Couldn't grant the role")
            });
        }
    }
}
