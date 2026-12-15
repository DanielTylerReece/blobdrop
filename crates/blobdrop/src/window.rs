//! Main window (design direction C): sidebar, file grid/list, action bar, transfers, drop target.

use crate::{dialogs, prefs, spawn};
use adw::prelude::*;
use blobdrop_core::arm::{Arm, Container, PublicAccess};
use blobdrop_core::auth::{self, App as AzApp, Auth, Store};
use blobdrop_core::blocks::MIB;
use blobdrop_core::config::Config;
use blobdrop_core::model::Tier;
use blobdrop_core::naming;
use blobdrop_core::storage::{BlobEntry, BlobTier, Storage};
use blobdrop_core::upload::{self, CommitOptions, UploadError, UploadJob};
use gtk::{gdk, gio, glib};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// The app's own client ID, set at build time (`BLOBDROP_CLIENT_ID`). Without it,
/// the first-run page asks for a tenant ID and client ID.
pub const BUILTIN_CLIENT_ID: Option<&str> = option_env!("BLOBDROP_CLIENT_ID");

/// One upload at a time, so memory stays at block size × parallel blocks.
static UPLOAD_SLOT: Semaphore = Semaphore::const_new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Files,
    Uploading,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Done,
    Failed,
    Cancelled,
}

struct Transfer {
    id: u64,
    path: PathBuf,
    tier: Tier,
    blob: String,
    link: String,
    status: Status,
    token: CancellationToken,
    row: gtk::ListBoxRow,
    detail: gtk::Label,
    bar: gtk::ProgressBar,
    button: gtk::Button,
}

pub struct State {
    pub cfg: Config,
    pub auth: Option<Arc<Auth>>,
    pub arm: Option<Arc<Arm>>,
    pub storage: Option<Arc<Storage>>,
    pub containers: Vec<Container>,
    current: Option<String>,
    files: Vec<BlobEntry>,
    shown: Vec<String>,
    selected: Option<String>,
    view: View,
    transfers: Vec<Transfer>,
    next_id: u64,
    batch: Vec<String>,
    batch_left: usize,
    batch_copy: bool,
    quitting: bool,
}

pub struct Ui {
    pub win: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    root: gtk::Stack,
    tenant: adw::EntryRow,
    client: adw::EntryRow,
    custom: adw::ExpanderRow,
    signin: gtk::Button,
    account_title: gtk::Label,
    account_sub: gtk::Label,
    nav: gtk::ListBox,
    count_all: gtk::Label,
    count_up: gtk::Label,
    count_failed: gtk::Label,
    containers: gtk::ListBox,
    footer: gtk::Label,
    title: gtk::Label,
    search: gtk::SearchEntry,
    grid_btn: gtk::ToggleButton,
    views: gtk::Stack,
    flow: gtk::FlowBox,
    list: gtk::ListBox,
    transfers: gtk::ListBox,
    busy: adw::Spinner,
    banner: adw::Banner,
    actions: gtk::Revealer,
    sel_label: gtk::Label,
    tier_btn: gtk::MenuButton,
    copy_btn: gtk::Button,
}

pub struct Inner {
    pub ui: Ui,
    pub st: RefCell<State>,
}

pub type Win = Rc<Inner>;

fn upgrade(w: &Weak<Inner>) -> Option<Win> {
    w.upgrade()
}

pub fn account_id(cfg: &Config) -> Option<String> {
    Some(format!(
        "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Storage/storageAccounts/{}",
        cfg.subscription_id.as_deref()?,
        cfg.resource_group.as_deref()?,
        cfg.storage_account.as_deref()?
    ))
}

fn display_name(blob: &str) -> &str {
    blob.rsplit('/').next().unwrap_or(blob)
}

fn tier_text(t: BlobTier) -> &'static str {
    match t {
        BlobTier::Online(t) => t.as_str(),
        BlobTier::Archive => "Archive",
        BlobTier::Unknown => "",
    }
}

fn when_text(e: &BlobEntry) -> String {
    e.last_modified
        .and_then(|t| glib::DateTime::from_unix_utc(t.unix_timestamp()).ok())
        .and_then(|d| d.to_local().ok())
        .and_then(|d| d.format("%b %e, %H:%M").ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn icon_for(name: &str) -> gtk::Image {
    let (ct, _) = gio::content_type_guess(Some(name), None);
    let img = gtk::Image::from_gicon(&gio::content_type_get_icon(&ct));
    img.set_pixel_size(48);
    img
}

fn dim(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("dim-label");
    l.add_css_class("caption");
    l
}

pub fn toast(win: &Win, text: &str) {
    eprintln!("blobdrop: {text}");
    win.ui.toasts.add_toast(adw::Toast::new(text));
}

thread_local! {
    /// Keeps each window's state alive exactly as long as the window exists.
    static OPEN: RefCell<Vec<Win>> = const { RefCell::new(Vec::new()) };
}

/// Opens a URL in the default browser: the GTK launcher, then GIO, then the clipboard.
pub fn open_uri(win: &Win, url: &str) {
    let w = Rc::downgrade(win);
    let u = url.to_string();
    gtk::UriLauncher::new(url).launch(Some(&win.ui.win), gio::Cancellable::NONE, move |r| {
        let Err(e) = r else { return };
        eprintln!("blobdrop: UriLauncher failed: {e}");
        if let Err(e) = gio::AppInfo::launch_default_for_uri(&u, gio::AppLaunchContext::NONE)
            && let Some(win) = upgrade(&w)
        {
            win.ui.win.clipboard().set_text(&u);
            toast(&win, &format!("Couldn't open a browser ({e}). The link is on the clipboard: paste it into one."));
        }
    });
}

pub fn save_cfg(win: &Win) {
    let cfg = win.st.borrow().cfg.clone();
    if let Err(e) = cfg.save(&Config::default_path()) {
        toast(win, &e.to_string());
    }
}

pub fn open(app: &adw::Application) {
    let cfg = Config::load(&Config::default_path()).unwrap_or_default();
    let win = Rc::new(Inner {
        ui: build(app),
        st: RefCell::new(State {
            cfg,
            auth: None,
            arm: None,
            storage: None,
            containers: Vec::new(),
            current: None,
            files: Vec::new(),
            shown: Vec::new(),
            selected: None,
            view: View::Files,
            transfers: Vec::new(),
            next_id: 0,
            batch: Vec::new(),
            batch_left: 0,
            batch_copy: false,
            quitting: false,
        }),
    });
    OPEN.with(|o| o.borrow_mut().push(win.clone()));
    let w = Rc::downgrade(&win);
    win.ui.win.connect_destroy(move |_| {
        if let Some(win) = upgrade(&w) {
            OPEN.with(|o| o.borrow_mut().retain(|x| !Rc::ptr_eq(x, &win)));
        }
    });
    connect(&win);
    win.ui.win.present();
    start(&win);
}

fn build(app: &adw::Application) -> Ui {
    let win = adw::ApplicationWindow::builder()
        .application(app)
        .title("Blobdrop")
        .default_width(1120)
        .default_height(720)
        .build();
    let toasts = adw::ToastOverlay::new();
    let root = gtk::Stack::new();

    // First run: app registration + sign in.
    let tenant = adw::EntryRow::builder().title("Tenant ID").build();
    let client = adw::EntryRow::builder().title("Client ID").build();
    let custom = adw::ExpanderRow::builder()
        .title("Use Your Own App Registration")
        .subtitle("Sign in with a tenant ID and client ID")
        .show_enable_switch(true)
        .enable_expansion(false)
        .build();
    custom.add_row(&tenant);
    custom.add_row(&client);
    if BUILTIN_CLIENT_ID.is_none() {
        custom.set_subtitle("This build has no built-in app registration");
        custom.set_show_enable_switch(false);
        custom.set_enable_expansion(true);
        custom.set_expanded(true);
    }
    let ids = gtk::ListBox::new();
    ids.add_css_class("boxed-list");
    ids.set_selection_mode(gtk::SelectionMode::None);
    ids.append(&custom);
    let signin = gtk::Button::with_label("Sign In with Microsoft");
    signin.add_css_class("pill");
    signin.add_css_class("suggested-action");
    signin.set_halign(gtk::Align::Center);
    let setup_box = gtk::Box::new(gtk::Orientation::Vertical, 18);
    setup_box.set_width_request(420);
    setup_box.set_halign(gtk::Align::Center);
    setup_box.append(&signin);
    setup_box.append(&ids);
    let status = adw::StatusPage::builder()
        .icon_name("folder-remote-symbolic")
        .title("Connect to Azure")
        .description("Sign in with your Microsoft account. Your browser opens for sign-in.")
        .child(&setup_box)
        .build();
    let setup = adw::ToolbarView::new();
    setup.add_top_bar(&adw::HeaderBar::new());
    setup.set_content(Some(&status));
    root.add_named(&setup, Some("setup"));

    // Sidebar.
    let account_title = gtk::Label::new(Some("Storage account"));
    account_title.set_xalign(0.0);
    account_title.add_css_class("heading");
    let account_sub = dim("Not chosen");
    account_sub.set_xalign(0.0);
    let acct_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    acct_text.append(&account_title);
    acct_text.append(&account_sub);
    let acct_btn = gtk::Button::new();
    acct_btn.set_child(Some(&acct_text));
    acct_btn.add_css_class("card");
    acct_btn.set_margin_start(8);
    acct_btn.set_margin_end(8);
    acct_btn.set_margin_bottom(8);
    acct_btn.set_action_name(Some("win.preferences"));

    let nav = gtk::ListBox::new();
    nav.add_css_class("navigation-sidebar");
    let mut counts = Vec::new();
    for (icon, label) in [
        ("text-x-generic-symbolic", "All Files"),
        ("go-up-symbolic", "Uploading"),
        ("dialog-warning-symbolic", "Failed"),
    ] {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        b.append(&gtk::Image::from_icon_name(icon));
        let l = gtk::Label::new(Some(label));
        l.set_hexpand(true);
        l.set_xalign(0.0);
        b.append(&l);
        let c = dim("0");
        b.append(&c);
        nav.append(&b);
        counts.push(c);
    }
    let cont_head = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    cont_head.set_margin_start(14);
    cont_head.set_margin_end(6);
    cont_head.set_margin_top(12);
    let ch = gtk::Label::new(Some("Containers"));
    ch.add_css_class("heading");
    ch.add_css_class("dim-label");
    ch.set_hexpand(true);
    ch.set_xalign(0.0);
    let plus = gtk::Button::from_icon_name("list-add-symbolic");
    plus.add_css_class("flat");
    plus.add_css_class("circular");
    plus.set_tooltip_text(Some("New container"));
    plus.set_action_name(Some("win.new-container"));
    cont_head.append(&ch);
    cont_head.append(&plus);
    let containers = gtk::ListBox::new();
    containers.add_css_class("navigation-sidebar");
    let footer = dim("");
    footer.set_wrap(true);
    footer.set_xalign(0.0);
    footer.set_margin_start(16);
    footer.set_margin_end(16);
    footer.set_margin_bottom(12);
    let side_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    side_box.append(&acct_btn);
    side_box.append(&nav);
    side_box.append(&cont_head);
    side_box.append(&containers);
    let side_scroll = gtk::ScrolledWindow::builder()
        .child(&side_box)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let side_all = gtk::Box::new(gtk::Orientation::Vertical, 0);
    side_all.append(&side_scroll);
    side_all.append(&footer);
    let side_head = adw::HeaderBar::new();
    let menu = gio::Menu::new();
    menu.append(Some("Preferences"), Some("win.preferences"));
    menu.append(Some("Refresh"), Some("win.refresh"));
    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .build();
    side_head.pack_end(&menu_btn);
    let side_tb = adw::ToolbarView::new();
    side_tb.add_top_bar(&side_head);
    side_tb.set_content(Some(&side_all));

    // Content.
    let title = gtk::Label::new(Some("All Files"));
    title.add_css_class("heading");
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search")
        .width_request(260)
        .build();
    let grid_btn = gtk::ToggleButton::builder()
        .icon_name("view-grid-symbolic")
        .active(true)
        .tooltip_text("Grid")
        .build();
    let list_btn = gtk::ToggleButton::builder()
        .icon_name("view-list-symbolic")
        .group(&grid_btn)
        .tooltip_text("List")
        .build();
    let toggles = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    toggles.add_css_class("linked");
    toggles.append(&grid_btn);
    toggles.append(&list_btn);
    let busy = adw::Spinner::new();
    busy.set_visible(false);
    let upload_btn = gtk::Button::builder()
        .label("Upload")
        .action_name("win.upload")
        .build();
    upload_btn.add_css_class("suggested-action");
    let head = adw::HeaderBar::new();
    head.pack_start(&title);
    head.set_title_widget(Some(&search));
    head.pack_end(&upload_btn);
    head.pack_end(&busy);
    head.pack_end(&toggles);

    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .homogeneous(true)
        .min_children_per_line(2)
        .max_children_per_line(8)
        .row_spacing(12)
        .column_spacing(12)
        .valign(gtk::Align::Start)
        .build();
    flow.set_margin_top(18);
    flow.set_margin_bottom(18);
    flow.set_margin_start(18);
    flow.set_margin_end(18);
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_margin_top(18);
    list.set_margin_start(18);
    list.set_margin_end(18);
    list.set_valign(gtk::Align::Start);
    let transfers = gtk::ListBox::new();
    transfers.add_css_class("boxed-list");
    transfers.set_selection_mode(gtk::SelectionMode::None);
    transfers.set_margin_top(18);
    transfers.set_margin_start(18);
    transfers.set_margin_end(18);
    transfers.set_valign(gtk::Align::Start);
    let empty = adw::StatusPage::builder()
        .icon_name("document-send-symbolic")
        .title("Drop Files Here")
        .description("Each file gets a public link")
        .build();
    let views = gtk::Stack::new();
    for (w, name) in [
        (flow.upcast_ref::<gtk::Widget>(), "grid"),
        (list.upcast_ref(), "list"),
        (transfers.upcast_ref(), "transfers"),
        (empty.upcast_ref(), "empty"),
    ] {
        let sc = gtk::ScrolledWindow::builder()
            .child(w)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        views.add_named(&sc, Some(name));
    }

    let sel_label = gtk::Label::new(None);
    sel_label.add_css_class("heading");
    sel_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    sel_label.set_hexpand(true);
    sel_label.set_xalign(0.0);
    let download = gtk::Button::builder()
        .label("Download…")
        .action_name("win.download")
        .build();
    let tier_btn = gtk::MenuButton::builder().label("Tier").build();
    let tier_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    for t in Tier::ALL {
        let b = gtk::Button::with_label(t.as_str());
        b.add_css_class("flat");
        b.set_action_name(Some("win.set-tier"));
        b.set_action_target_value(Some(&t.as_str().to_variant()));
        tier_box.append(&b);
    }
    tier_btn.set_popover(Some(&gtk::Popover::builder().child(&tier_box).build()));
    let delete = gtk::Button::builder()
        .label("Delete")
        .action_name("win.delete")
        .build();
    delete.add_css_class("destructive-action");
    let copy_btn = gtk::Button::builder()
        .label("Copy Link")
        .action_name("win.copy-link")
        .build();
    copy_btn.add_css_class("suggested-action");
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.set_margin_top(8);
    bar.set_margin_bottom(8);
    bar.set_margin_start(16);
    bar.set_margin_end(12);
    for w in [
        sel_label.upcast_ref::<gtk::Widget>(),
        download.upcast_ref(),
        tier_btn.upcast_ref(),
        delete.upcast_ref(),
        copy_btn.upcast_ref(),
    ] {
        bar.append(w);
    }
    let actions = gtk::Revealer::builder()
        .child(&bar)
        .transition_type(gtk::RevealerTransitionType::SlideUp)
        .build();
    let banner = adw::Banner::new("");
    banner.set_button_label(Some("Preferences"));
    banner.set_action_name(Some("win.preferences"));
    let content_tb = adw::ToolbarView::new();
    content_tb.add_top_bar(&head);
    content_tb.add_top_bar(&banner);
    content_tb.set_content(Some(&views));
    content_tb.add_bottom_bar(&actions);

    let split = adw::NavigationSplitView::new();
    split.set_sidebar(Some(&adw::NavigationPage::new(&side_tb, "Blobdrop")));
    split.set_content(Some(&adw::NavigationPage::new(&content_tb, "Files")));
    split.set_min_sidebar_width(240.0);
    root.add_named(&split, Some("main"));

    toasts.set_child(Some(&root));
    win.set_content(Some(&toasts));
    let [count_all, count_up, count_failed]: [gtk::Label; 3] =
        counts.try_into().expect("three counts");
    Ui {
        win,
        toasts,
        root,
        tenant,
        client,
        custom,
        signin,
        account_title,
        account_sub,
        nav,
        count_all,
        count_up,
        count_failed,
        containers,
        footer,
        title,
        search,
        grid_btn,
        views,
        flow,
        list,
        transfers,
        busy,
        banner,
        actions,
        sel_label,
        tier_btn,
        copy_btn,
    }
}

fn action(
    win: &Win,
    name: &str,
    param: Option<&glib::VariantTy>,
    f: impl Fn(&Win, Option<&glib::Variant>) + 'static,
) {
    let a = gio::SimpleAction::new(name, param);
    let w = Rc::downgrade(win);
    a.connect_activate(move |_, v| {
        if let Some(win) = upgrade(&w) {
            f(&win, v);
        }
    });
    win.ui.win.add_action(&a);
}

fn connect(win: &Win) {
    action(win, "preferences", None, |w, _| prefs::open(w));
    action(win, "refresh", None, |w, _| load(w));
    action(win, "upload", None, |w, _| pick_files(w));
    action(win, "new-container", None, |w, _| dialogs::new_container(w));
    action(win, "copy-link", None, |w, _| copy_selected(w));
    action(win, "download", None, |w, _| download_selected(w));
    action(win, "delete", None, |w, _| delete_selected(w));
    action(win, "set-tier", Some(glib::VariantTy::STRING), |w, v| {
        let tier = v
            .and_then(|v| v.str())
            .and_then(|s| Tier::ALL.into_iter().find(|t| t.as_str() == s));
        if let Some(t) = tier {
            set_tier_selected(w, t);
        }
    });

    let w = Rc::downgrade(win);
    win.ui.signin.connect_clicked(move |_| {
        if let Some(win) = upgrade(&w) {
            sign_in(&win);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.nav.connect_row_selected(move |_, row| {
        let (Some(win), Some(row)) = (upgrade(&w), row) else {
            return;
        };
        win.st.borrow_mut().view = match row.index() {
            1 => View::Uploading,
            2 => View::Failed,
            _ => View::Files,
        };
        if row.index() == 0 {
            win.ui.containers.unselect_all();
        }
        render(&win);
    });
    let w = Rc::downgrade(win);
    win.ui.containers.connect_row_activated(move |_, row| {
        let Some(win) = upgrade(&w) else { return };
        let name = win
            .st
            .borrow()
            .containers
            .get(row.index() as usize)
            .map(|c| c.name.clone());
        if let Some(n) = name {
            {
                let mut st = win.st.borrow_mut();
                st.current = Some(n);
                st.view = View::Files;
                st.selected = None;
            }
            win.ui.nav.unselect_all();
            refresh_files(&win);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.search.connect_search_changed(move |_| {
        if let Some(win) = upgrade(&w) {
            render(&win);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.grid_btn.connect_toggled(move |_| {
        if let Some(win) = upgrade(&w) {
            render(&win);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.flow.connect_selected_children_changed(move |f| {
        let Some(win) = upgrade(&w) else { return };
        let i = f.selected_children().first().map(|c| c.index());
        select(&win, i);
    });
    let w = Rc::downgrade(win);
    win.ui.list.connect_row_selected(move |_, row| {
        if let Some(win) = upgrade(&w) {
            select(&win, row.map(|r| r.index()));
        }
    });

    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let w = Rc::downgrade(win);
    drop.connect_drop(move |_, value, _, _| {
        let (Some(win), Ok(list)) = (upgrade(&w), value.get::<gdk::FileList>()) else {
            return false;
        };
        let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
        offer_upload(&win, paths);
        true
    });
    win.ui.win.add_controller(drop);

    // Quitting with uploads running asks first.
    let w = Rc::downgrade(win);
    win.ui.win.connect_close_request(move |window| {
        let Some(win) = upgrade(&w) else {
            return glib::Propagation::Proceed;
        };
        if running(&win) == 0 || win.st.borrow().quitting {
            return glib::Propagation::Proceed;
        }
        let d = adw::AlertDialog::new(
            Some("Uploads Are Running"),
            Some("Quitting now cancels them. Their links will not work."),
        );
        d.add_responses(&[("keep", "Keep Uploading"), ("quit", "Quit")]);
        d.set_response_appearance("quit", adw::ResponseAppearance::Destructive);
        d.set_close_response("keep");
        let w = Rc::downgrade(&win);
        d.connect_response(Some("quit"), move |_, _| {
            if let Some(win) = upgrade(&w) {
                win.st.borrow_mut().quitting = true;
                win.ui.win.close();
            }
        });
        d.present(Some(window));
        glib::Propagation::Stop
    });
}

/// Restores the session from the keyring, or shows the first-run page.
fn start(win: &Win) {
    let cfg = win.st.borrow().cfg.clone();
    // A saved client ID means the user's own registration; none means the built-in one.
    if cfg.client_id.is_some() {
        win.ui.custom.set_enable_expansion(true);
        win.ui
            .tenant
            .set_text(cfg.tenant_id.as_deref().unwrap_or(""));
        win.ui
            .client
            .set_text(cfg.client_id.as_deref().unwrap_or(""));
    }
    win.ui.root.set_visible_child_name("setup");
    let client = cfg
        .client_id
        .clone()
        .or(BUILTIN_CLIENT_ID.map(str::to_string));
    let (Some(tenant), Some(client_id)) = (cfg.tenant_id, client) else {
        return;
    };
    let w = Rc::downgrade(win);
    spawn(
        async move {
            let auth = Arc::new(Auth::new(AzApp { tenant, client_id }, Store::open().await).await);
            let signed_in = auth.is_signed_in().await;
            (auth, signed_in)
        },
        move |(auth, signed_in)| {
            let Some(win) = upgrade(&w) else { return };
            if signed_in {
                connected(&win, auth);
            }
        },
    );
}

fn sign_in(win: &Win) {
    let own = win.ui.custom.enables_expansion() || BUILTIN_CLIENT_ID.is_none();
    let (tenant, client_id) = if own {
        let t = win.ui.tenant.text().trim().to_string();
        let c = win.ui.client.text().trim().to_string();
        if t.is_empty() || c.is_empty() {
            toast(win, "Enter the tenant ID and client ID first");
            return;
        }
        (t, c)
    } else {
        (
            auth::ORGANIZATIONS.to_string(),
            BUILTIN_CLIENT_ID.unwrap_or_default().to_string(),
        )
    };
    win.st.borrow_mut().cfg.client_id = own.then(|| client_id.clone());
    win.ui.signin.set_sensitive(false);
    let app = AzApp { tenant, client_id };
    let w = Rc::downgrade(win);
    spawn(
        async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let redirect = format!("http://localhost:{}", listener.local_addr()?.port());
            let p = auth::pkce();
            let state = auth::random_state();
            let url = app.authorize_url(&redirect, &p.challenge, &state);
            Ok::<_, std::io::Error>((listener, redirect, p, state, url, app))
        },
        move |r| {
            let Some(win) = upgrade(&w) else { return };
            let (listener, redirect, p, state, url, app) = match r {
                Ok(v) => v,
                Err(e) => {
                    win.ui.signin.set_sensitive(true);
                    return toast(&win, &e.to_string());
                }
            };
            open_uri(&win, &url);
            let w = Rc::downgrade(&win);
            spawn(
                async move {
                    let auth = Arc::new(Auth::new(app, Store::open().await).await);
                    let code = auth::wait_for_redirect(&listener, &state).await?;
                    auth.finish_sign_in(&code, &redirect, &p.verifier).await?;
                    Ok::<_, auth::AuthError>(auth)
                },
                move |r| {
                    let Some(win) = upgrade(&w) else { return };
                    win.ui.signin.set_sensitive(true);
                    match r {
                        Ok(auth) => {
                            win.st.borrow_mut().cfg.tenant_id = Some(auth.tenant());
                            save_cfg(&win);
                            if !auth.remembers() {
                                toast(&win, "No keyring found: sign-in will not be remembered");
                            }
                            connected(&win, auth);
                            if win.st.borrow().cfg.storage_account.is_none() {
                                prefs::open(&win);
                            }
                        }
                        Err(e) => toast(&win, &e.to_string()),
                    }
                },
            );
        },
    );
}

fn connected(win: &Win, auth: Arc<Auth>) {
    {
        let mut st = win.st.borrow_mut();
        st.arm = Some(Arc::new(Arm::new(auth.clone())));
        st.auth = Some(auth);
    }
    win.ui.root.set_visible_child_name("main");
    load(win);
}

pub fn sign_out(win: &Win) {
    let auth = win.st.borrow_mut().auth.take();
    {
        let mut st = win.st.borrow_mut();
        st.arm = None;
        st.storage = None;
        st.containers.clear();
        st.files.clear();
    }
    if let Some(a) = auth {
        spawn(async move { a.sign_out().await }, |_| {});
    }
    win.ui.root.set_visible_child_name("setup");
}

/// (Re)connects to the configured account: containers, files and checks.
pub fn load(win: &Win) {
    let (arm, auth, cfg) = {
        let st = win.st.borrow();
        (st.arm.clone(), st.auth.clone(), st.cfg.clone())
    };
    let (Some(arm), Some(auth)) = (arm, auth) else {
        return;
    };
    let (Some(id), Some(account)) = (account_id(&cfg), cfg.storage_account.clone()) else {
        win.ui.account_title.set_text("Storage account");
        win.ui.account_sub.set_text("Not chosen");
        show_banner(win, Some("Choose a storage account in Preferences"));
        return;
    };
    win.ui.account_title.set_text(&account);
    win.ui.account_sub.set_text(
        cfg.upload_container
            .as_deref()
            .map(|c| format!("Uploads to {c}"))
            .as_deref()
            .unwrap_or("No upload container"),
    );
    match Storage::new(&account, auth) {
        Ok(s) => win.st.borrow_mut().storage = Some(Arc::new(s)),
        Err(e) => return toast(win, &e.to_string()),
    }
    let w = Rc::downgrade(win);
    let arm2 = arm.clone();
    let id2 = id.clone();
    spawn(async move { arm2.containers(&id2).await }, move |r| {
        let Some(win) = upgrade(&w) else { return };
        match r {
            Ok(list) => {
                {
                    let mut st = win.st.borrow_mut();
                    let keep = st
                        .current
                        .clone()
                        .filter(|c| list.iter().any(|x| &x.name == c));
                    st.current = keep
                        .or_else(|| st.cfg.upload_container.clone())
                        .or_else(|| list.first().map(|c| c.name.clone()));
                    st.containers = list;
                }
                render_containers(&win);
                refresh_files(&win);
            }
            Err(e) => toast(&win, &e.to_string()),
        }
    });
    run_checks(win);
}

/// Sets the banner from the three checks; uploads are paused while any fails.
pub fn run_checks(win: &Win) {
    let (arm, cfg) = {
        let st = win.st.borrow();
        (st.arm.clone(), st.cfg.clone())
    };
    let (Some(arm), Some(id), Some(sub)) = (arm, account_id(&cfg), cfg.subscription_id.clone())
    else {
        return;
    };
    let w = Rc::downgrade(win);
    spawn(
        async move {
            let rights = arm.rights(&id).await;
            let accounts = arm.storage_accounts(&sub).await;
            let containers = arm.containers(&id).await;
            (id, rights, accounts, containers)
        },
        move |(id, rights, accounts, containers)| {
            let Some(win) = upgrade(&w) else { return };
            let cfg = win.st.borrow().cfg.clone();
            let mut problem = None;
            if let Ok(a) = &accounts
                && !a
                    .iter()
                    .any(|a| a.id.eq_ignore_ascii_case(&id) && a.allow_blob_public_access)
            {
                problem = Some("anonymous access is off on this storage account".to_string());
            }
            if let (Ok(cs), Some(up)) = (&containers, &cfg.upload_container)
                && !cs
                    .iter()
                    .any(|c| &c.name == up && c.public_access == PublicAccess::Blob)
            {
                problem.get_or_insert(format!("{up} is not set to Blob access"));
            }
            if let Ok(r) = &rights
                && !r.read_write_delete_blobs
            {
                problem.get_or_insert("you don't have Storage Blob Data Contributor".to_string());
            }
            if cfg.upload_container.is_none() {
                problem.get_or_insert("no upload container is chosen".to_string());
            }
            show_banner(
                &win,
                problem
                    .map(|p| format!("Uploads are paused: {p}"))
                    .as_deref(),
            );
        },
    );
}

fn show_banner(win: &Win, text: Option<&str>) {
    win.ui.banner.set_title(text.unwrap_or(""));
    win.ui.banner.set_revealed(text.is_some());
}

fn render_containers(win: &Win) {
    let lb = &win.ui.containers;
    while let Some(c) = lb.first_child() {
        lb.remove(&c);
    }
    let st = win.st.borrow();
    for c in &st.containers {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let public = c.public_access != PublicAccess::None;
        b.append(&gtk::Image::from_icon_name(if public {
            "network-workgroup-symbolic"
        } else {
            "changes-prevent-symbolic"
        }));
        let l = gtk::Label::new(Some(&c.name));
        l.set_hexpand(true);
        l.set_xalign(0.0);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        b.append(&l);
        let tag = if st.cfg.upload_container.as_deref() == Some(c.name.as_str()) {
            "Uploads"
        } else if public {
            "Public"
        } else {
            "Private"
        };
        b.append(&dim(tag));
        lb.append(&b);
    }
    if let Some(i) = st
        .current
        .as_ref()
        .and_then(|cur| st.containers.iter().position(|c| &c.name == cur))
    {
        lb.select_row(lb.row_at_index(i as i32).as_ref());
    }
}

fn refresh_files(win: &Win) {
    let (storage, current) = {
        let st = win.st.borrow();
        (st.storage.clone(), st.current.clone())
    };
    let (Some(storage), Some(container)) = (storage, current) else {
        win.st.borrow_mut().files.clear();
        return render(win);
    };
    win.ui.busy.set_visible(true);
    let w = Rc::downgrade(win);
    spawn(async move { storage.list(&container).await }, move |r| {
        let Some(win) = upgrade(&w) else { return };
        win.ui.busy.set_visible(running(&win) > 0);
        match r {
            Ok(mut files) => {
                files.sort_by_key(|f| std::cmp::Reverse(f.last_modified));
                win.st.borrow_mut().files = files;
            }
            Err(e) => {
                if e.is_missing_role() {
                    show_banner(
                        &win,
                        Some("Uploads are paused: you don't have Storage Blob Data Contributor"),
                    );
                } else {
                    toast(&win, &e.0);
                }
                win.st.borrow_mut().files.clear();
            }
        }
        render(&win);
    });
}

fn running(win: &Win) -> usize {
    win.st
        .borrow()
        .transfers
        .iter()
        .filter(|t| t.status == Status::Running)
        .count()
}

/// Redraws the content area for the current view, search and container.
fn render(win: &Win) {
    let ui = &win.ui;
    let query = ui.search.text().to_lowercase();
    let mut st = win.st.borrow_mut();
    ui.count_all.set_text(&st.files.len().to_string());
    ui.count_up.set_text(
        &st.transfers
            .iter()
            .filter(|t| t.status == Status::Running)
            .count()
            .to_string(),
    );
    ui.count_failed.set_text(
        &st.transfers
            .iter()
            .filter(|t| t.status == Status::Failed)
            .count()
            .to_string(),
    );
    let total: u64 = st.files.iter().map(|f| f.size).sum();
    ui.footer.set_text(&match &st.current {
        Some(c) => format!("{} in {c}", glib::format_size(total)),
        None => String::new(),
    });

    if st.view != View::Files {
        let failed = st.view == View::Failed;
        ui.title
            .set_text(if failed { "Failed" } else { "Uploading" });
        for t in &st.transfers {
            t.row.set_visible((t.status == Status::Failed) == failed);
        }
        ui.views.set_visible_child_name("transfers");
        ui.actions.set_reveal_child(false);
        return;
    }
    ui.title
        .set_text(st.current.as_deref().unwrap_or("All Files"));
    let shown: Vec<BlobEntry> = st
        .files
        .iter()
        .filter(|f| f.name.to_lowercase().contains(&query))
        .cloned()
        .collect();
    st.shown = shown.iter().map(|f| f.name.clone()).collect();
    let selected = st.selected.clone();
    drop(st);

    while let Some(c) = ui.flow.first_child() {
        ui.flow.remove(&c);
    }
    while let Some(c) = ui.list.first_child() {
        ui.list.remove(&c);
    }
    for f in &shown {
        let name = display_name(&f.name);
        let meta = format!("{} · {}", glib::format_size(f.size), tier_text(f.tier));
        let tile = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tile.set_margin_top(10);
        tile.set_margin_bottom(10);
        tile.append(&icon_for(name));
        let l = gtk::Label::new(Some(name));
        l.set_wrap(true);
        l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        l.set_lines(2);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_justify(gtk::Justification::Center);
        l.set_max_width_chars(18);
        tile.append(&l);
        tile.append(&dim(&meta));
        tile.set_tooltip_text(Some(&f.name));
        ui.flow.append(&tile);

        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(name))
            .subtitle(format!("{meta} · {}", when_text(f)))
            .build();
        let icon = icon_for(name);
        icon.set_pixel_size(32);
        row.add_prefix(&icon);
        ui.list.append(&row);
    }
    let empty = shown.is_empty();
    ui.views.set_visible_child_name(if empty {
        "empty"
    } else if ui.grid_btn.is_active() {
        "grid"
    } else {
        "list"
    });
    match selected.and_then(|s| shown.iter().position(|f| f.name == s)) {
        Some(i) => {
            if let Some(c) = ui.flow.child_at_index(i as i32) {
                ui.flow.select_child(&c);
            }
            ui.list.select_row(ui.list.row_at_index(i as i32).as_ref());
        }
        None => select(win, None),
    }
}

fn select(win: &Win, index: Option<i32>) {
    let mut st = win.st.borrow_mut();
    let entry = index
        .and_then(|i| st.shown.get(i as usize))
        .and_then(|n| st.files.iter().find(|f| &f.name == n))
        .cloned();
    st.selected = entry.as_ref().map(|e| e.name.clone());
    let public = st
        .current
        .as_ref()
        .and_then(|c| st.containers.iter().find(|x| &x.name == c))
        .is_some_and(|c| c.public_access != PublicAccess::None);
    drop(st);
    let ui = &win.ui;
    match entry {
        Some(e) => {
            ui.sel_label
                .set_text(&format!("{} selected", display_name(&e.name)));
            ui.tier_btn
                .set_label(&format!("Tier: {}", tier_text(e.tier)));
            let linkable = public && e.tier != BlobTier::Archive;
            ui.copy_btn.set_sensitive(linkable);
            ui.copy_btn.set_tooltip_text(if linkable {
                None
            } else {
                Some("Private container or archived file: no public link")
            });
            ui.actions.set_reveal_child(true);
        }
        None => ui.actions.set_reveal_child(false),
    }
}

fn selected_link(win: &Win) -> Option<(String, String, String)> {
    let st = win.st.borrow();
    let account = st.cfg.storage_account.clone()?;
    let container = st.current.clone()?;
    let blob = st.selected.clone()?;
    Some((
        naming::public_url(&account, &container, &blob),
        container,
        blob,
    ))
}

fn copy_selected(win: &Win) {
    if let Some((link, _, _)) = selected_link(win) {
        win.ui.win.clipboard().set_text(&link);
        toast(win, "Link copied");
    }
}

fn download_selected(win: &Win) {
    let Some((_, container, blob)) = selected_link(win) else {
        return;
    };
    let Some(storage) = win.st.borrow().storage.clone() else {
        return;
    };
    let dialog = gtk::FileDialog::builder()
        .title("Download")
        .initial_name(display_name(&blob))
        .build();
    let w = Rc::downgrade(win);
    dialog.save(Some(&win.ui.win), gio::Cancellable::NONE, move |r| {
        let (Some(win), Ok(file)) = (upgrade(&w), r) else {
            return;
        };
        let Some(dest) = file.path() else { return };
        let w = Rc::downgrade(&win);
        spawn(
            async move { storage.download(&container, &blob, &dest).await },
            move |r| {
                if let Some(win) = upgrade(&w) {
                    toast(
                        &win,
                        &r.map(|n| format!("Downloaded {}", glib::format_size(n)))
                            .unwrap_or_else(|e| e.0),
                    );
                }
            },
        );
    });
}

fn set_tier_selected(win: &Win, tier: Tier) {
    let Some((_, container, blob)) = selected_link(win) else {
        return;
    };
    let Some(storage) = win.st.borrow().storage.clone() else {
        return;
    };
    win.ui.tier_btn.popdown();
    let w = Rc::downgrade(win);
    spawn(
        async move { storage.set_tier(&container, &blob, tier).await },
        move |r| {
            let Some(win) = upgrade(&w) else { return };
            match r {
                Ok(()) => refresh_files(&win),
                Err(e) => toast(&win, &e.0),
            }
        },
    );
}

fn delete_selected(win: &Win) {
    let Some((_, container, blob)) = selected_link(win) else {
        return;
    };
    let Some(storage) = win.st.borrow().storage.clone() else {
        return;
    };
    let d = adw::AlertDialog::new(
        Some("Delete File?"),
        Some(&format!(
            "{} will be deleted and its link will stop working.",
            display_name(&blob)
        )),
    );
    d.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
    d.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    let w = Rc::downgrade(win);
    d.connect_response(Some("delete"), move |_, _| {
        let Some(win) = upgrade(&w) else { return };
        let (storage, container, blob) = (storage.clone(), container.clone(), blob.clone());
        let w = Rc::downgrade(&win);
        spawn(
            async move { storage.delete(&container, &blob).await },
            move |r| {
                let Some(win) = upgrade(&w) else { return };
                match r {
                    Ok(()) => {
                        win.st.borrow_mut().selected = None;
                        refresh_files(&win);
                    }
                    Err(e) => toast(&win, &e.0),
                }
            },
        );
    });
    d.present(Some(&win.ui.win));
}

fn pick_files(win: &Win) {
    let dialog = gtk::FileDialog::builder().title("Upload Files").build();
    let w = Rc::downgrade(win);
    dialog.open_multiple(Some(&win.ui.win), gio::Cancellable::NONE, move |r| {
        let (Some(win), Ok(model)) = (upgrade(&w), r) else {
            return;
        };
        let paths = (0..model.n_items())
            .filter_map(|i| model.item(i).and_downcast::<gio::File>())
            .filter_map(|f| f.path())
            .collect();
        offer_upload(&win, paths);
    });
}

/// Dropped or picked files: asks for tiers (if set) and starts the uploads.
fn offer_upload(win: &Win, paths: Vec<PathBuf>) {
    let (files, dirs): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.is_file());
    if !dirs.is_empty() {
        toast(win, "Folders are not uploaded, only files");
    }
    if files.is_empty() {
        return;
    }
    let (ready, ask, tier, copy) = {
        let st = win.st.borrow();
        (
            st.storage.is_some() && st.cfg.upload_container.is_some(),
            st.cfg.ask_tier,
            st.cfg.default_tier,
            st.cfg.copy_link,
        )
    };
    if !ready {
        return toast(
            win,
            "Choose a storage account and upload container in Preferences",
        );
    }
    if win.ui.banner.is_revealed() {
        return toast(win, &win.ui.banner.title());
    }
    if ask {
        dialogs::upload(win, files, tier, copy);
    } else {
        start_uploads(win, files.into_iter().map(|p| (p, tier)).collect(), copy);
    }
}

pub fn start_uploads(win: &Win, items: Vec<(PathBuf, Tier)>, copy: bool) {
    {
        let mut st = win.st.borrow_mut();
        st.batch.clear();
        st.batch_left += items.len();
        st.batch_copy = copy;
    }
    for (path, tier) in items {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let blob = {
            let st = win.st.borrow();
            if st.cfg.random_folder {
                naming::blob_name(&file_name, Some(&naming::random_folder()))
            } else {
                naming::dedupe(&naming::blob_name(&file_name, None), |n| {
                    st.files.iter().any(|f| f.name == n)
                })
            }
        };
        start_one(win, path, tier, blob);
    }
    win.ui.nav.select_row(win.ui.nav.row_at_index(1).as_ref());
}

fn start_one(win: &Win, path: PathBuf, tier: Tier, blob: String) {
    let (storage, cfg) = {
        let st = win.st.borrow();
        (st.storage.clone(), st.cfg.clone())
    };
    let (Some(storage), Some(account), Some(container)) = (
        storage,
        cfg.storage_account.clone(),
        cfg.upload_container.clone(),
    ) else {
        return;
    };
    let name = display_name(&blob).to_string();
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let row = gtk::ListBoxRow::new();
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    b.set_margin_top(10);
    b.set_margin_bottom(10);
    b.set_margin_start(12);
    b.set_margin_end(12);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
    text.set_hexpand(true);
    let title = gtk::Label::new(Some(&name));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let detail = dim(&format!(
        "Waiting · {} · {}",
        glib::format_size(size),
        tier.as_str()
    ));
    detail.set_xalign(0.0);
    let bar = gtk::ProgressBar::new();
    text.append(&title);
    text.append(&detail);
    text.append(&bar);
    let button = gtk::Button::with_label("Cancel");
    button.set_valign(gtk::Align::Center);
    b.append(&icon_for(&name));
    b.append(&text);
    b.append(&button);
    row.set_child(Some(&b));
    win.ui.transfers.prepend(&row);

    let token = CancellationToken::new();
    let id = {
        let mut st = win.st.borrow_mut();
        st.next_id += 1;
        let id = st.next_id;
        st.transfers.push(Transfer {
            id,
            path: path.clone(),
            tier,
            blob: blob.clone(),
            link: naming::public_url(&account, &container, &blob),
            status: Status::Running,
            token: token.clone(),
            row,
            detail,
            bar,
            button: button.clone(),
        });
        id
    };
    let w = Rc::downgrade(win);
    button.connect_clicked(move |_| {
        if let Some(win) = upgrade(&w) {
            transfer_button(&win, id);
        }
    });

    let job = UploadJob {
        path,
        block_size: cfg.block_size_mib as u64 * MIB,
        parallel: cfg.parallel_blocks as usize,
        commit: CommitOptions {
            tier,
            content_type: naming::content_type(&name),
            content_disposition: cfg
                .download_disposition
                .then(|| naming::attachment_disposition(&name)),
        },
    };
    let sink = Arc::new(storage.sink(&container, &blob));
    let (tx, rx) = async_channel::unbounded::<u64>();
    let w = Rc::downgrade(win);
    glib::spawn_future_local(async move {
        while let Ok(done) = rx.recv().await {
            let Some(win) = upgrade(&w) else { return };
            if let Some(t) = win
                .st
                .borrow()
                .transfers
                .iter()
                .find(|t| t.id == id && t.status == Status::Running)
            {
                t.bar.set_fraction(if size == 0 {
                    1.0
                } else {
                    done as f64 / size as f64
                });
                t.detail.set_text(&format!(
                    "{} of {} · {}",
                    glib::format_size(done),
                    glib::format_size(size),
                    tier.as_str()
                ));
            }
        }
    });
    let w = Rc::downgrade(win);
    spawn(
        async move {
            let _slot = UPLOAD_SLOT.acquire().await;
            upload::upload_file(sink, job, token, move |d| {
                let _ = tx.try_send(d);
            })
            .await
        },
        move |r| {
            if let Some(win) = upgrade(&w) {
                finish(&win, id, r);
            }
        },
    );
    win.ui.busy.set_visible(true);
    render(win);
}

fn finish(win: &Win, id: u64, result: Result<u64, UploadError>) {
    let mut copy_now = None;
    {
        let mut st = win.st.borrow_mut();
        let batch_copy = st.batch_copy;
        let Some(t) = st.transfers.iter_mut().find(|t| t.id == id) else {
            return;
        };
        match &result {
            Ok(_) => {
                t.status = Status::Done;
                t.bar.set_fraction(1.0);
                t.detail.set_text(&format!("Done · {}", t.tier.as_str()));
                t.button.set_label("Copy Link");
            }
            Err(UploadError::Cancelled) => {
                t.status = Status::Cancelled;
                t.detail.set_text("Cancelled");
                t.button.set_label("Retry");
            }
            Err(e) => {
                t.status = Status::Failed;
                t.detail.set_text(&format!("Failed: {e}"));
                t.button.set_label("Retry");
            }
        }
        let link = t.link.clone();
        if result.is_ok() && batch_copy {
            st.batch.push(link);
        }
        st.batch_left = st.batch_left.saturating_sub(1);
        if st.batch_left == 0 && !st.batch.is_empty() {
            copy_now = Some(std::mem::take(&mut st.batch));
        }
    }
    if let Some(links) = copy_now {
        win.ui.win.clipboard().set_text(&links.join("\n"));
        let t = adw::Toast::new(if links.len() == 1 {
            "Link copied"
        } else {
            "Links copied"
        });
        if links.len() == 1 {
            t.set_button_label(Some("Open"));
            let w = Rc::downgrade(win);
            let link = links[0].clone();
            t.connect_button_clicked(move |_| {
                if let Some(win) = upgrade(&w) {
                    open_uri(&win, &link);
                }
            });
        }
        win.ui.toasts.add_toast(t);
    }
    if let Err(e) = &result
        && e.to_string().contains("AuthorizationPermissionMismatch")
    {
        run_checks(win);
    }
    win.ui.busy.set_visible(running(win) > 0);
    let upload_container = win.st.borrow().cfg.upload_container.clone();
    if result.is_ok() && win.st.borrow().current == upload_container {
        refresh_files(win);
    } else {
        render(win);
    }
}

fn transfer_button(win: &Win, id: u64) {
    let (status, link, retry) = {
        let st = win.st.borrow();
        let Some(t) = st.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        (
            t.status,
            t.link.clone(),
            (t.path.clone(), t.tier, t.blob.clone()),
        )
    };
    match status {
        Status::Running => {
            if let Some(t) = win.st.borrow().transfers.iter().find(|t| t.id == id) {
                t.token.cancel();
            }
        }
        Status::Done => {
            win.ui.win.clipboard().set_text(&link);
            toast(win, "Link copied");
        }
        Status::Failed | Status::Cancelled => {
            let row = {
                let mut st = win.st.borrow_mut();
                let i = st.transfers.iter().position(|t| t.id == id);
                i.map(|i| st.transfers.remove(i).row)
            };
            if let Some(r) = row {
                win.ui.transfers.remove(&r);
            }
            {
                let mut st = win.st.borrow_mut();
                st.batch_left += 1;
            }
            start_one(win, retry.0, retry.1, retry.2);
        }
    }
}
