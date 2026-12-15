//! Main window (design direction C): sidebar, file grid/list, action bar, transfers, drop target.
//!
//! Threading: everything here runs on the GTK thread and only touches widgets and state.
//! Network, keyring and file work goes to the tokio runtime through `spawn`, and results
//! come back here. State lives in `Rc<Inner>`; every closure holds a `Weak` to it, and the
//! window keeps the one strong reference (`OPEN`) until it is destroyed.

use crate::{dialogs, prefs, spawn};
use adw::prelude::*;
use blobdrop_core::arm::{Arm, Container, PublicAccess};
use blobdrop_core::auth::{self, App as AzApp, Auth, AuthError, Store};
use blobdrop_core::blocks::MIB;
use blobdrop_core::config::Config;
use blobdrop_core::model::Tier;
use blobdrop_core::naming;
use blobdrop_core::storage::{BlobEntry, BlobTier, Storage};
use blobdrop_core::upload::{self, CommitOptions, UploadError, UploadJob};
use gtk::{gdk, gio, glib};
use std::cell::RefCell;
use std::collections::HashMap;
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
/// With random folders off, a name taken meanwhile is retried as "name (n)" this many times.
const MAX_RENAMES: u32 = 20;

thread_local! {
    /// Keeps each window's state alive exactly as long as the window exists.
    static OPEN: RefCell<Vec<Win>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Files,
    Uploading,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// What one upload needs to start, or to start again.
#[derive(Clone)]
struct Job {
    path: PathBuf,
    size: u64,
    tier: Tier,
    /// The name before any " (n)" suffix (the whole name when a random folder is used).
    base: String,
    blob: String,
    random: bool,
    /// Names already found taken, for the next " (n)".
    tried: Vec<String>,
    renames: u32,
    batch: u64,
}

struct Transfer {
    id: u64,
    job: Job,
    account: String,
    container: String,
    link: String,
    status: Status,
    token: CancellationToken,
    row: gtk::ListBoxRow,
    detail: gtk::Label,
    bar: gtk::ProgressBar,
    button: gtk::Button,
}

/// Uploads started together: their links are copied together when the last one ends.
struct Batch {
    left: usize,
    copy: bool,
    links: Vec<String>,
    failed: usize,
}

struct PendingSignIn {
    url: String,
    /// The state sent with this sign-in; a pasted address must carry it.
    state: String,
    /// Codes from pasted addresses, already checked on the GTK thread.
    code: async_channel::Sender<String>,
    cancel: CancellationToken,
    generation: u64,
}

pub struct State {
    pub cfg: Config,
    pub auth: Option<Arc<Auth>>,
    pub arm: Option<Arc<Arm>>,
    pub storage: Option<Arc<Storage>>,
    pub containers: Vec<Container>,
    /// The storage account that `containers`, `current` and `files` belong to.
    account: Option<String>,
    current: Option<String>,
    files: Vec<BlobEntry>,
    selected: Option<String>,
    view: View,
    transfers: Vec<Transfer>,
    next_id: u64,
    batches: HashMap<u64, Batch>,
    next_batch: u64,
    /// Requests in flight that show the header spinner.
    busy: usize,
    /// Plain text of the banner, when it is shown.
    banner: Option<String>,
    quitting: bool,
    /// The "Uploads Are Running" question while it is open, so a second close asks once.
    quit_ask: Option<glib::WeakRef<adw::AlertDialog>>,
    signin: Option<PendingSignIn>,
    signin_generation: u64,
}

pub struct Ui {
    pub win: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    /// The toast shown last; a new one dismisses it (see `show_toast`).
    last_toast: RefCell<Option<adw::Toast>>,
    root: gtk::Stack,
    setup_stack: gtk::Stack,
    tenant: adw::EntryRow,
    client: adw::EntryRow,
    custom: adw::ExpanderRow,
    signin: gtk::Button,
    paste_row: adw::EntryRow,
    account_title: gtk::Label,
    account_sub: gtk::Label,
    split: adw::NavigationSplitView,
    nav: gtk::ListBox,
    count_all: gtk::Label,
    count_up: gtk::Label,
    count_failed: gtk::Label,
    containers: gtk::ListBox,
    footer: gtk::Label,
    title: gtk::Label,
    search: gtk::SearchEntry,
    grid_btn: gtk::ToggleButton,
    list_btn: gtk::ToggleButton,
    views: gtk::Stack,
    store: gio::ListStore,
    filtered: gtk::FilterListModel,
    filter: gtk::CustomFilter,
    query: Rc<RefCell<String>>,
    selection: gtk::SingleSelection,
    transfers: gtk::ListBox,
    busy: gtk::Widget,
    banner: adw::Banner,
    actions: gtk::Revealer,
    sel_label: gtk::Label,
    tier_btn: gtk::MenuButton,
    /// Copy Link with its label, and the icon-only one shown instead on narrow windows.
    copy_btn: gtk::Button,
    copy_icon_btn: gtk::Button,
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

fn icon_for(name: &str) -> gio::Icon {
    let (ct, _) = gio::content_type_guess(Some(name), None);
    gio::content_type_get_icon(&ct)
}

fn dim(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("dim-label");
    l.add_css_class("caption");
    l
}

fn entry_of(obj: &glib::Object) -> Option<BlobEntry> {
    obj.downcast_ref::<glib::BoxedAnyObject>()
        .map(|b| b.borrow::<BlobEntry>().clone())
}

/// True when an error says the session is gone: the refresh token expired or was dropped.
fn session_gone(text: &str) -> bool {
    [AuthError::Expired, AuthError::NotSignedIn]
        .iter()
        .any(|e| text.contains(&e.to_string()))
}

/// Shows `text` (plain text, never markup). A toast is one line, so it shows the first line
/// that says something; the whole text goes to stderr. An error saying the session is gone
/// signs out instead, once: later replies from requests already in flight say the same and
/// are dropped.
pub fn toast(win: &Win, text: &str) {
    eprintln!("blobdrop: {text}");
    if session_gone(text) {
        if win.st.borrow().auth.is_some() {
            sign_out(win);
            show_toast(win, adw::Toast::new("Your sign-in ended. Sign in again."));
        }
        return;
    }
    let line = match auth::first_line(text) {
        "" => text.trim(),
        line => line,
    };
    show_toast(win, adw::Toast::new(&glib::markup_escape_text(line)));
}

/// Every toast goes through here. libadwaita shows one toast at a time and pauses a toast's
/// timeout while the window is inactive, so a new toast could wait unseen behind an old one
/// (Copy Link, the browser takes focus, back to an error): the newest replaces the last.
fn show_toast(win: &Win, t: adw::Toast) {
    let w = Rc::downgrade(win);
    t.connect_dismissed(move |t| {
        let Some(win) = upgrade(&w) else { return };
        let mut last = win.ui.last_toast.borrow_mut();
        if last.as_ref() == Some(t) {
            *last = None;
        }
    });
    // The borrow ends before `dismiss`, whose `dismissed` handler borrows again.
    let old = win.ui.last_toast.replace(Some(t.clone()));
    if let Some(old) = old {
        old.dismiss();
    }
    win.ui.toasts.add_toast(t);
}

/// Empties the paste row and resets its "changed since apply" state, which
/// `set_text` alone leaves set (the apply button would stay visible).
fn clear_paste_row(row: &adw::EntryRow) {
    row.set_show_apply_button(false);
    row.set_text("");
    row.set_show_apply_button(true);
}

/// libadwaita's spinner when the installed libadwaita has it (1.6 and
/// later), else GTK's. Built by type name so the binary still loads against
/// libadwaita 1.5 (Ubuntu 24.04).
fn new_spinner() -> gtk::Widget {
    let builder = gtk::Builder::new();
    let adw_spinner = r#"<interface><object class="AdwSpinner" id="s"/></interface>"#;
    if builder.add_from_string(adw_spinner).is_ok()
        && let Some(s) = builder.object::<gtk::Widget>("s")
    {
        return s;
    }
    let s = gtk::Spinner::new();
    s.set_spinning(true);
    s.upcast()
}

/// The header spinner counts requests: `on` starts one, `!on` ends one.
pub fn busy(win: &Win, on: bool) {
    {
        let mut st = win.st.borrow_mut();
        st.busy = if on {
            st.busy + 1
        } else {
            st.busy.saturating_sub(1)
        };
    }
    update_busy(win);
}

fn update_busy(win: &Win) {
    let show = {
        let st = win.st.borrow();
        st.busy > 0 || st.transfers.iter().any(|t| t.status == Status::Running)
    };
    win.ui.busy.set_visible(show);
}

pub fn save_cfg(win: &Win) {
    crate::save_config(win.st.borrow().cfg.clone());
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

pub fn open(app: &adw::Application) {
    let cfg = Config::load(&Config::default_path());
    let (cfg, cfg_error) = match cfg {
        Ok(c) => (c, None),
        Err(e) => (Config::default(), Some(e.to_string())),
    };
    let win = Rc::new(Inner {
        ui: build(app),
        st: RefCell::new(State {
            cfg,
            auth: None,
            arm: None,
            storage: None,
            containers: Vec::new(),
            account: None,
            current: None,
            files: Vec::new(),
            selected: None,
            view: View::Files,
            transfers: Vec::new(),
            next_id: 0,
            batches: HashMap::new(),
            next_batch: 0,
            busy: 0,
            banner: None,
            quitting: false,
            quit_ask: None,
            signin: None,
            signin_generation: 0,
        }),
    });
    OPEN.with(|o| o.borrow_mut().push(win.clone()));
    let w = Rc::downgrade(&win);
    win.ui.win.connect_destroy(move |_| {
        let Some(win) = upgrade(&w) else { return };
        for t in &win.st.borrow().transfers {
            t.token.cancel();
        }
        if let Some(s) = &win.st.borrow().signin {
            s.cancel.cancel();
        }
        OPEN.with(|o| o.borrow_mut().retain(|x| !Rc::ptr_eq(x, &win)));
    });
    connect(&win);
    let w = Rc::downgrade(&win);
    let errors = crate::config_errors();
    glib::spawn_future_local(async move {
        while let Ok(e) = errors.recv().await {
            match upgrade(&w) {
                Some(win) => toast(&win, &format!("Couldn't save settings: {e}")),
                None => return,
            }
        }
    });
    win.ui.win.present();
    if let Some(e) = cfg_error {
        toast(&win, &format!("Settings file ignored: {e}"));
    }
    start(&win);
}

fn grid_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let tile = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tile.set_margin_top(10);
        tile.set_margin_bottom(10);
        tile.set_margin_start(6);
        tile.set_margin_end(6);
        tile.set_width_request(150);
        let icon = gtk::Image::new();
        icon.set_pixel_size(48);
        let name = gtk::Label::new(None);
        name.set_wrap(true);
        name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        name.set_lines(2);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_justify(gtk::Justification::Center);
        name.set_max_width_chars(18);
        let meta = dim("");
        tile.append(&icon);
        tile.append(&name);
        tile.append(&meta);
        item.set_child(Some(&tile));
    });
    f.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(tile), Some(e)) = (item.child(), item.item().as_ref().and_then(entry_of)) else {
            return;
        };
        let icon = tile.first_child().and_downcast::<gtk::Image>();
        let name = icon
            .as_ref()
            .and_then(|i| i.next_sibling())
            .and_downcast::<gtk::Label>();
        let meta = name
            .as_ref()
            .and_then(|n| n.next_sibling())
            .and_downcast::<gtk::Label>();
        let n = display_name(&e.name);
        if let Some(i) = icon {
            i.set_from_gicon(&icon_for(n));
        }
        if let Some(l) = name {
            l.set_text(n);
        }
        if let Some(m) = meta {
            m.set_text(&format!(
                "{} · {}",
                glib::format_size(e.size),
                tier_text(e.tier)
            ));
        }
        tile.set_tooltip_text(Some(&e.name));
    });
    f
}

fn list_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_margin_top(8);
        row.set_margin_bottom(8);
        row.set_margin_start(12);
        row.set_margin_end(12);
        let icon = gtk::Image::new();
        icon.set_pixel_size(32);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let name = gtk::Label::new(None);
        name.set_xalign(0.0);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let meta = dim("");
        meta.set_xalign(0.0);
        text.append(&name);
        text.append(&meta);
        row.append(&icon);
        row.append(&text);
        item.set_child(Some(&row));
    });
    f.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(row), Some(e)) = (item.child(), item.item().as_ref().and_then(entry_of)) else {
            return;
        };
        let icon = row.first_child().and_downcast::<gtk::Image>();
        let text = icon.as_ref().and_then(|i| i.next_sibling());
        let name = text
            .as_ref()
            .and_then(|t| t.first_child())
            .and_downcast::<gtk::Label>();
        let meta = name
            .as_ref()
            .and_then(|n| n.next_sibling())
            .and_downcast::<gtk::Label>();
        let n = display_name(&e.name);
        if let Some(i) = icon {
            i.set_from_gicon(&icon_for(n));
        }
        if let Some(l) = name {
            l.set_text(n);
        }
        if let Some(m) = meta {
            m.set_text(&format!(
                "{} · {} · {}",
                glib::format_size(e.size),
                tier_text(e.tier),
                when_text(&e)
            ));
        }
        row.set_tooltip_text(Some(&e.name));
    });
    f
}

/// The smallest window (GNOME's 360×294): files are often dragged in from a file manager
/// beside it. Breakpoints keep every page inside it; see the end of `build`.
const MIN_WIDTH: i32 = 360;
const MIN_HEIGHT: i32 = 294;
/// Up to this width the search entry shrinks and Download and Delete show only icons. The
/// side-by-side layout needs the sidebar (240) and the content header (about 580 at the
/// largest: 11 pt text, minimize/maximize/close buttons, the busy spinner showing).
const MEDIUM: &str = "max-width: 860sp";
/// Up to this width the sidebar and the content are shown one at a time, and Upload and
/// Copy Link show only icons. Above it, sidebar 240 + compacted content (about 400) fit.
const NARROW: &str = "max-width: 680sp";
/// Up to this width the sign-in page stacks its three buttons (side by side they need
/// about 390 plus the page margins).
const TINY: &str = "max-width: 440sp";

/// The icon-only twin of a labelled button, shown in its place on narrow windows.
fn icon_twin(icon: &str, label: &str, action: &str) -> gtk::Button {
    let b = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(label)
        .action_name(action)
        .visible(false)
        .build();
    b.update_property(&[gtk::accessible::Property::Label(label)]);
    b
}

type Setters = Vec<(glib::Object, &'static str, glib::Value)>;

fn build(app: &adw::Application) -> Ui {
    let win = adw::ApplicationWindow::builder()
        .application(app)
        .title("Blobdrop")
        .default_width(1120)
        .default_height(720)
        .build();
    // With breakpoints the window has no minimum size of its own.
    win.set_size_request(MIN_WIDTH, MIN_HEIGHT);
    let toasts = adw::ToastOverlay::new();
    // Each page is only as wide as it needs to be, not as wide as the widest.
    let root = gtk::Stack::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();

    // Restoring a session.
    let spinner = new_spinner();
    spinner.set_size_request(48, 48);
    spinner.set_halign(gtk::Align::Center);
    spinner.set_valign(gtk::Align::Center);
    let loading = adw::ToolbarView::new();
    loading.add_top_bar(&adw::HeaderBar::new());
    loading.set_content(Some(&spinner));
    root.add_named(&loading, Some("loading"));

    // First run: sign in, or the user's own app registration.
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
    let start_box = gtk::Box::new(gtk::Orientation::Vertical, 18);
    start_box.append(&signin);
    start_box.append(&ids);

    let wait_spin = new_spinner();
    wait_spin.set_size_request(32, 32);
    let wait_text = gtk::Label::new(Some("Continue in your browser to sign in."));
    wait_text.add_css_class("heading");
    wait_text.set_wrap(true);
    wait_text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    wait_text.set_justify(gtk::Justification::Center);
    let again = gtk::Button::builder()
        .label("Open Browser Again")
        .action_name("win.signin-open")
        .build();
    let copy = gtk::Button::builder()
        .label("Copy Link")
        .action_name("win.signin-copy")
        .build();
    let cancel = gtk::Button::builder()
        .label("Cancel")
        .action_name("win.signin-cancel")
        .build();
    let wait_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    wait_buttons.set_halign(gtk::Align::Center);
    wait_buttons.append(&again);
    wait_buttons.append(&copy);
    wait_buttons.append(&cancel);
    let paste_row = adw::EntryRow::builder()
        .title("Address the browser ended on")
        .show_apply_button(true)
        .build();
    let paste_hint = gtk::Label::new(Some(
        "For a browser on another computer: after signing in there, paste the address it shows.",
    ));
    paste_hint.add_css_class("dim-label");
    paste_hint.add_css_class("caption");
    paste_hint.set_wrap(true);
    paste_hint.set_justify(gtk::Justification::Center);
    let paste_list = gtk::ListBox::new();
    paste_list.add_css_class("boxed-list");
    paste_list.set_selection_mode(gtk::SelectionMode::None);
    paste_list.append(&paste_row);
    let wait_box = gtk::Box::new(gtk::Orientation::Vertical, 18);
    wait_box.append(&wait_spin);
    wait_box.append(&wait_text);
    wait_box.append(&wait_buttons);
    wait_box.append(&paste_list);
    wait_box.append(&paste_hint);

    let setup_stack = gtk::Stack::new();
    setup_stack.add_named(&start_box, Some("start"));
    setup_stack.add_named(&wait_box, Some("waiting"));
    setup_stack.set_width_request(460);
    setup_stack.set_halign(gtk::Align::Center);
    let status = adw::StatusPage::builder()
        .icon_name("folder-remote-symbolic")
        .title("Connect to Azure")
        .description("Sign in with your Microsoft account in your web browser.")
        .child(&setup_stack)
        .build();
    let setup = adw::ToolbarView::new();
    setup.add_top_bar(&adw::HeaderBar::new());
    setup.set_content(Some(&status));
    root.add_named(&setup, Some("setup"));

    // Sidebar.
    let account_title = gtk::Label::new(Some("Storage account"));
    account_title.set_xalign(0.0);
    account_title.add_css_class("heading");
    account_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let account_sub = dim("Not chosen");
    account_sub.set_xalign(0.0);
    account_sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let acct_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    acct_text.set_hexpand(true);
    acct_text.set_margin_top(10);
    acct_text.set_margin_bottom(10);
    acct_text.set_margin_start(10);
    acct_text.set_margin_end(10);
    acct_text.append(&account_title);
    acct_text.append(&account_sub);
    let acct_btn = gtk::Button::new();
    acct_btn.set_child(Some(&acct_text));
    acct_btn.add_css_class("card");
    // Same inset as the navigation-sidebar rows below it.
    acct_btn.set_margin_start(12);
    acct_btn.set_margin_end(12);
    acct_btn.set_margin_top(6);
    acct_btn.set_margin_bottom(6);
    acct_btn.set_action_name(Some("win.preferences"));
    acct_btn.set_tooltip_text(Some("Preferences"));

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
        .tooltip_text("Main menu")
        .build();
    side_head.pack_end(&menu_btn);
    let side_tb = adw::ToolbarView::new();
    side_tb.add_top_bar(&side_head);
    side_tb.set_content(Some(&side_all));

    // Content.
    let title = gtk::Label::new(Some("All Files"));
    title.add_css_class("heading");
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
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
    let busy = new_spinner();
    busy.set_visible(false);
    let upload_btn = gtk::Button::builder()
        .label("Upload")
        .action_name("win.upload")
        .build();
    upload_btn.add_css_class("suggested-action");
    let upload_icon = icon_twin("document-send-symbolic", "Upload", "win.upload");
    upload_icon.add_css_class("suggested-action");
    let head = adw::HeaderBar::new();
    head.pack_start(&title);
    head.set_title_widget(Some(&search));
    head.pack_end(&upload_btn);
    head.pack_end(&upload_icon);
    head.pack_end(&busy);
    head.pack_end(&toggles);

    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let query: Rc<RefCell<String>> = Rc::default();
    let q = query.clone();
    let filter = gtk::CustomFilter::new(move |obj| {
        let q = q.borrow();
        q.is_empty() || entry_of(obj).is_some_and(|e| e.name.to_lowercase().contains(q.as_str()))
    });
    let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
    let selection = gtk::SingleSelection::builder()
        .model(&filtered)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let grid = gtk::GridView::builder()
        .model(&selection)
        .factory(&grid_factory())
        // One column fits a narrow window; wider ones still get as many as fit.
        .min_columns(1)
        .max_columns(10)
        .build();
    grid.set_margin_top(12);
    grid.set_margin_start(12);
    grid.set_margin_end(12);
    let listv = gtk::ListView::builder()
        .model(&selection)
        .factory(&list_factory())
        .show_separators(true)
        .build();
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
        (grid.upcast_ref::<gtk::Widget>(), "grid"),
        (listv.upcast_ref(), "list"),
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
    let download_icon = icon_twin("folder-download-symbolic", "Download…", "win.download");
    let tier_btn = gtk::MenuButton::builder().label("Tier").build();
    // Ellipsizes rather than overflowing if a large font still does not fit.
    tier_btn.set_can_shrink(true);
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
    let delete_icon = icon_twin("user-trash-symbolic", "Delete", "win.delete");
    delete_icon.add_css_class("destructive-action");
    let copy_btn = gtk::Button::builder()
        .label("Copy Link")
        .action_name("win.copy-link")
        .build();
    copy_btn.add_css_class("suggested-action");
    let copy_icon_btn = icon_twin("edit-copy-symbolic", "Copy Link", "win.copy-link");
    copy_icon_btn.add_css_class("suggested-action");
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.set_margin_top(8);
    bar.set_margin_bottom(8);
    bar.set_margin_start(16);
    bar.set_margin_end(12);
    for w in [
        sel_label.upcast_ref::<gtk::Widget>(),
        download.upcast_ref(),
        download_icon.upcast_ref(),
        tier_btn.upcast_ref(),
        delete.upcast_ref(),
        delete_icon.upcast_ref(),
        copy_btn.upcast_ref(),
        copy_icon_btn.upcast_ref(),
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
    // Collapsed, the files show first: they are the drop target. Back shows the sidebar.
    split.set_show_content(true);
    root.add_named(&split, Some("main"));

    toasts.set_child(Some(&root));
    win.set_content(Some(&toasts));

    // Only one breakpoint applies at a time (the last that matches), so each narrower one
    // repeats the wider ones' setters.
    let set = |obj: &dyn AsRef<glib::Object>, prop: &'static str, value: glib::Value| {
        (obj.as_ref().clone(), prop, value)
    };
    let medium: Setters = vec![
        set(&search, "width-request", (-1i32).to_value()),
        set(&download, "visible", false.to_value()),
        set(&download_icon, "visible", true.to_value()),
        set(&delete, "visible", false.to_value()),
        set(&delete_icon, "visible", true.to_value()),
    ];
    let mut narrow = medium.clone();
    narrow.extend([
        set(&split, "collapsed", true.to_value()),
        set(&toggles, "visible", false.to_value()),
        set(&upload_btn, "visible", false.to_value()),
        set(&upload_icon, "visible", true.to_value()),
        set(&copy_btn, "visible", false.to_value()),
        set(&copy_icon_btn, "visible", true.to_value()),
        set(&setup_stack, "width-request", (-1i32).to_value()),
    ]);
    let mut tiny = narrow.clone();
    tiny.push(set(
        &wait_buttons,
        "orientation",
        gtk::Orientation::Vertical.to_value(),
    ));
    for (condition, setters) in [(MEDIUM, &medium), (NARROW, &narrow), (TINY, &tiny)] {
        let condition =
            adw::BreakpointCondition::parse(condition).expect("valid breakpoint condition");
        let bp = adw::Breakpoint::new(condition);
        for (obj, prop, value) in setters {
            bp.add_setter(obj, prop, Some(value));
        }
        win.add_breakpoint(bp);
    }
    let [count_all, count_up, count_failed]: [gtk::Label; 3] =
        counts.try_into().expect("three counts");
    Ui {
        win,
        toasts,
        last_toast: RefCell::new(None),
        root,
        setup_stack,
        tenant,
        client,
        custom,
        signin,
        paste_row,
        account_title,
        account_sub,
        split,
        nav,
        count_all,
        count_up,
        count_failed,
        containers,
        footer,
        title,
        search,
        grid_btn,
        list_btn,
        views,
        store,
        filtered,
        filter,
        query,
        selection,
        transfers,
        busy,
        banner,
        actions,
        sel_label,
        tier_btn,
        copy_btn,
        copy_icon_btn,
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
    action(win, "preferences", None, |w, _| {
        if w.st.borrow().arm.is_some() {
            prefs::open(w);
        }
    });
    action(win, "refresh", None, |w, _| load(w));
    action(win, "upload", None, |w, _| pick_files(w));
    action(win, "new-container", None, |w, _| dialogs::new_container(w));
    action(win, "copy-link", None, |w, _| copy_selected(w));
    action(win, "download", None, |w, _| download_selected(w));
    action(win, "delete", None, |w, _| delete_selected(w));
    action(
        win,
        "delete-container",
        Some(glib::VariantTy::STRING),
        |w, v| {
            if let Some(name) = v.and_then(|v| v.str()) {
                delete_container(w, name.to_string());
            }
        },
    );
    action(win, "set-tier", Some(glib::VariantTy::STRING), |w, v| {
        let tier = v
            .and_then(|v| v.str())
            .and_then(|s| Tier::ALL.into_iter().find(|t| t.as_str() == s));
        if let Some(t) = tier {
            set_tier_selected(w, t);
        }
    });
    action(win, "signin-open", None, |w, _| {
        let url = w.st.borrow().signin.as_ref().map(|s| s.url.clone());
        if let Some(u) = url {
            open_uri(w, &u);
        }
    });
    action(win, "signin-copy", None, |w, _| {
        let url = w.st.borrow().signin.as_ref().map(|s| s.url.clone());
        if let Some(u) = url {
            w.ui.win.clipboard().set_text(&u);
            toast(w, "Sign-in link copied");
        }
    });
    action(win, "signin-cancel", None, |w, _| cancel_sign_in(w));
    // Same path as the window's close button: running uploads ask first.
    action(win, "close", None, |w, _| w.ui.win.close());
    action(win, "search", None, |w, _| {
        // Collapsed, the search entry is on the content page.
        w.ui.split.set_show_content(true);
        w.ui.search.grab_focus();
    });
    set_signed_in_actions(win, false);

    // Escape on the waiting page cancels the sign-in. Bubble phase: whatever has focus
    // (a dialog, a popover) handles Escape first.
    let keys = gtk::EventControllerKey::new();
    let w = Rc::downgrade(win);
    keys.connect_key_pressed(move |_, key, _, mods| {
        let Some(win) = upgrade(&w) else {
            return glib::Propagation::Proceed;
        };
        let held = gdk::ModifierType::CONTROL_MASK
            | gdk::ModifierType::SHIFT_MASK
            | gdk::ModifierType::ALT_MASK
            | gdk::ModifierType::SUPER_MASK;
        let waiting = win.ui.root.visible_child_name().as_deref() == Some("setup")
            && win.ui.setup_stack.visible_child_name().as_deref() == Some("waiting");
        if key == gdk::Key::Escape && !mods.intersects(held) && waiting {
            cancel_sign_in(&win);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    win.ui.win.add_controller(keys);

    let w = Rc::downgrade(win);
    win.ui.signin.connect_clicked(move |_| {
        if let Some(win) = upgrade(&w) {
            sign_in(&win);
        }
    });
    // Own app registration: Enter in either field signs in; editing clears the error mark.
    for row in [&win.ui.tenant, &win.ui.client] {
        let w = Rc::downgrade(win);
        row.connect_entry_activated(move |_| {
            if let Some(win) = upgrade(&w) {
                sign_in(&win);
            }
        });
        row.connect_changed(|row| row.remove_css_class("error"));
    }
    // Emptied by hand: back to the pristine row (no apply button). Runs after
    // libadwaita's own handler, which marks the row as changed.
    win.ui.paste_row.connect_changed(|row| {
        if row.text().is_empty() {
            row.set_show_apply_button(false);
            row.set_show_apply_button(true);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.paste_row.connect_apply(move |row| {
        if row.text().trim().is_empty() {
            clear_paste_row(row);
            return;
        }
        let Some(win) = upgrade(&w) else { return };
        let pending = win
            .st
            .borrow()
            .signin
            .as_ref()
            .map(|s| (s.state.clone(), s.code.clone()));
        let Some((state, tx)) = pending else { return };
        match auth::parse_redirect(&row.text(), &state) {
            Ok(code) => {
                clear_paste_row(row);
                let _ = tx.try_send(code);
            }
            // The address was this sign-in's reply, and it says why sign-in failed.
            Err(e @ AuthError::Denied { .. }) => refusal(&win, &e),
            Err(e) => toast(&win, &format!("That address didn't work: {e}")),
        }
    });
    let w = Rc::downgrade(win);
    win.ui.nav.connect_row_selected(move |_, row| {
        let (Some(win), Some(row)) = (upgrade(&w), row) else {
            return;
        };
        let i = row.index();
        win.st.borrow_mut().view = match i {
            1 => View::Uploading,
            2 => View::Failed,
            _ => View::Files,
        };
        if i == 0 {
            win.ui.containers.unselect_all();
        }
        render(&win);
    });
    // Collapsed, choosing in the sidebar shows the content (also for the row already
    // selected, which `row-selected` does not report).
    let w = Rc::downgrade(win);
    win.ui.nav.connect_row_activated(move |_, _| {
        if let Some(win) = upgrade(&w) {
            win.ui.split.set_show_content(true);
        }
    });
    let w = Rc::downgrade(win);
    win.ui.containers.connect_row_activated(move |_, row| {
        let Some(win) = upgrade(&w) else { return };
        win.ui.split.set_show_content(true);
        let name = win
            .st
            .borrow()
            .containers
            .get(row.index() as usize)
            .map(|c| c.name.clone());
        let Some(n) = name else { return };
        {
            let mut st = win.st.borrow_mut();
            st.current = Some(n);
            st.view = View::Files;
            st.selected = None;
        }
        win.ui.nav.unselect_all();
        set_files(&win, Vec::new());
        refresh_files(&win);
    });
    let w = Rc::downgrade(win);
    win.ui.search.connect_search_changed(move |s| {
        let Some(win) = upgrade(&w) else { return };
        *win.ui.query.borrow_mut() = s.text().to_lowercase();
        win.ui.filter.changed(gtk::FilterChange::Different);
        render(&win);
    });
    let w = Rc::downgrade(win);
    win.ui.grid_btn.connect_toggled(move |_| {
        if let Some(win) = upgrade(&w) {
            render(&win);
        }
    });
    // Grid or List while transfers are showing goes back to the files, in that layout.
    // `clicked` also fires for the toggle that is already active.
    for b in [&win.ui.grid_btn, &win.ui.list_btn] {
        let w = Rc::downgrade(win);
        b.connect_clicked(move |_| {
            let Some(win) = upgrade(&w) else { return };
            if win.st.borrow().view != View::Files {
                show_files(&win);
            }
        });
    }
    // `selected-item` also changes when the search filter hides the selected file, which
    // `selection-changed` does not report.
    let w = Rc::downgrade(win);
    win.ui.selection.connect_selected_item_notify(move |s| {
        let Some(win) = upgrade(&w) else { return };
        let entry = s.selected_item().as_ref().and_then(entry_of);
        show_selection(&win, entry);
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
        // Already asking (Ctrl+Q or Ctrl+W pressed again): one question is enough.
        let asking = win
            .st
            .borrow()
            .quit_ask
            .as_ref()
            .is_some_and(|d| d.upgrade().is_some());
        if asking {
            return glib::Propagation::Stop;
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
        let w = Rc::downgrade(&win);
        d.connect_closed(move |_| {
            if let Some(win) = upgrade(&w) {
                win.st.borrow_mut().quit_ask = None;
            }
        });
        win.st.borrow_mut().quit_ask = Some(d.downgrade());
        d.present(Some(window));
        glib::Propagation::Stop
    });
}

/// Actions that need a signed-in session, with their shortcuts: off while signed out.
fn set_signed_in_actions(win: &Win, on: bool) {
    for name in [
        "upload",
        "preferences",
        "search",
        "refresh",
        "new-container",
    ] {
        if let Some(a) = win
            .ui
            .win
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            a.set_enabled(on);
        }
    }
}

/// Closes every window through its close request, so running uploads still ask first.
pub fn close_all() {
    let windows: Vec<adw::ApplicationWindow> =
        OPEN.with(|o| o.borrow().iter().map(|w| w.ui.win.clone()).collect());
    // OPEN is not borrowed here: closing can destroy a window, which updates it.
    for w in windows {
        w.close();
    }
}

/// Shows a sign-in refusal: its short message, and Entra's full reply on stderr.
fn refusal(win: &Win, e: &AuthError) {
    if let Some(detail) = e.detail() {
        eprintln!("blobdrop: sign-in refused: {detail}");
    }
    toast(win, &e.to_string());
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
    let client = cfg
        .client_id
        .clone()
        .or(BUILTIN_CLIENT_ID.map(str::to_string));
    let (Some(tenant), Some(client_id)) = (cfg.tenant_id, client) else {
        win.ui.root.set_visible_child_name("setup");
        return;
    };
    win.ui.root.set_visible_child_name("loading");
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
            } else {
                win.ui.root.set_visible_child_name("setup");
            }
        },
    );
}

fn end_sign_in(win: &Win) {
    win.st.borrow_mut().signin = None;
    win.ui.signin.set_sensitive(true);
    clear_paste_row(&win.ui.paste_row);
    win.ui.setup_stack.set_visible_child_name("start");
}

/// Cancel, or Escape on the waiting page.
fn cancel_sign_in(win: &Win) {
    let pending = win.st.borrow_mut().signin.take();
    if let Some(s) = pending {
        s.cancel.cancel();
    }
    // The page goes back now; the task's own result arrives later and is ignored.
    end_sign_in(win);
}

fn sign_in(win: &Win) {
    // Enter in a field while a sign-in is starting or waiting does not start another.
    if !win.ui.signin.get_sensitive() {
        return;
    }
    let own = win.ui.custom.enables_expansion() || BUILTIN_CLIENT_ID.is_none();
    let (tenant, client_id) = if own {
        let t = win.ui.tenant.text().trim().to_string();
        let c = win.ui.client.text().trim().to_string();
        let mark = |row: &adw::EntryRow, bad: bool| {
            if bad {
                row.add_css_class("error");
            }
        };
        if t.is_empty() || c.is_empty() {
            mark(&win.ui.tenant, t.is_empty());
            mark(&win.ui.client, c.is_empty());
            toast(win, "Enter the tenant ID and client ID first");
            return;
        }
        // A typo would only show as an error page in the browser, which the app never sees.
        if let Err(bad) = auth::check_ids(&t, &c) {
            mark(&win.ui.tenant, bad.tenant);
            mark(&win.ui.client, bad.client);
            toast(win, &bad.to_string());
            return;
        }
        (t, c)
    } else {
        (
            auth::ORGANIZATIONS.to_string(),
            BUILTIN_CLIENT_ID.unwrap_or_default().to_string(),
        )
    };
    win.ui.signin.set_sensitive(false);
    clear_paste_row(&win.ui.paste_row);
    let generation = {
        let mut st = win.st.borrow_mut();
        st.signin_generation += 1;
        st.signin_generation
    };
    let app = AzApp {
        tenant,
        client_id: client_id.clone(),
    };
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
            if win.st.borrow().signin_generation != generation {
                return;
            }
            let (listener, redirect, p, state, url, app) = match r {
                Ok(v) => v,
                Err(e) => {
                    win.ui.signin.set_sensitive(true);
                    return toast(&win, &format!("Couldn't start sign-in: {e}"));
                }
            };
            let (code_tx, code_rx) = async_channel::bounded::<String>(4);
            let cancel = CancellationToken::new();
            win.st.borrow_mut().signin = Some(PendingSignIn {
                url: url.clone(),
                state: state.clone(),
                code: code_tx,
                cancel: cancel.clone(),
                generation,
            });
            win.ui.setup_stack.set_visible_child_name("waiting");
            open_uri(&win, &url);
            let w = Rc::downgrade(&win);
            spawn(
                async move {
                    let auth = Arc::new(Auth::new(app, Store::open().await).await);
                    let code = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AuthError::Cancelled),
                        r = auth::wait_for_redirect(&listener, &state) => r?,
                        // Pasted codes were checked against the state on the GTK thread.
                        r = code_rx.recv() => r.map_err(|_| AuthError::Cancelled)?,
                    };
                    auth.finish_sign_in(&code, &redirect, &p.verifier).await?;
                    if cancel.is_cancelled() {
                        // Cancelled while the code was being redeemed: keep nothing.
                        auth.discard().await;
                        return Err(AuthError::Cancelled);
                    }
                    Ok::<_, AuthError>(auth)
                },
                move |r| {
                    let current = upgrade(&w).filter(|win| {
                        win.st
                            .borrow()
                            .signin
                            .as_ref()
                            .is_some_and(|s| s.generation == generation)
                    });
                    let Some(win) = current else {
                        // A cancelled or superseded sign-in that still succeeded: drop it,
                        // and its saved token with it.
                        if let Ok(auth) = r {
                            crate::rt().spawn(async move { auth.discard().await });
                        }
                        return;
                    };
                    end_sign_in(&win);
                    match r {
                        Ok(auth) => {
                            {
                                let mut st = win.st.borrow_mut();
                                st.cfg.client_id = own.then_some(client_id);
                                st.cfg.tenant_id = Some(auth.tenant());
                            }
                            save_cfg(&win);
                            if !auth.remembers() {
                                toast(
                                    &win,
                                    "The keyring is not available: sign-in will not be remembered",
                                );
                            }
                            connected(&win, auth);
                            if win.st.borrow().cfg.storage_account.is_none() {
                                prefs::open(&win);
                            }
                        }
                        Err(AuthError::Cancelled) => {}
                        Err(e) => refusal(&win, &e),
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
    set_signed_in_actions(win, true);
    win.ui.root.set_visible_child_name("main");
    load(win);
}

pub fn sign_out(win: &Win) {
    prefs::close_all();
    let auth = {
        let mut st = win.st.borrow_mut();
        for t in &st.transfers {
            t.token.cancel();
        }
        st.arm = None;
        st.storage = None;
        st.containers.clear();
        st.account = None;
        st.current = None;
        st.selected = None;
        st.auth.take()
    };
    set_files(win, Vec::new());
    render_containers(win);
    if let Some(a) = auth {
        spawn(async move { a.sign_out().await }, |_| {});
    }
    set_signed_in_actions(win, false);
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
        {
            let mut st = win.st.borrow_mut();
            st.storage = None;
            st.containers.clear();
            st.account = None;
            st.current = None;
            st.selected = None;
        }
        render_containers(win);
        set_files(win, Vec::new());
        show_banner(win, Some("Choose a storage account in Preferences"));
        return;
    };
    // Another account: nothing on screen belongs to it, even a container of the same name.
    let switched = {
        let mut st = win.st.borrow_mut();
        let switched = st.account.as_deref() != Some(account.as_str());
        if switched {
            st.account = Some(account.clone());
            st.containers.clear();
            st.current = None;
            st.selected = None;
        }
        switched
    };
    if switched {
        render_containers(win);
        set_files(win, Vec::new());
    }
    win.ui.account_title.set_text(&account);
    let sub = match &cfg.upload_container {
        Some(c) => format!("Uploads to {c}"),
        None => "No upload container".to_string(),
    };
    win.ui.account_sub.set_text(&sub);
    match Storage::new(&account, auth) {
        Ok(s) => win.st.borrow_mut().storage = Some(Arc::new(s)),
        Err(e) => return toast(win, &e.0),
    }
    let w = Rc::downgrade(win);
    let id2 = id.clone();
    let arm2 = arm.clone();
    busy(win, true);
    spawn(async move { arm2.containers(&id2).await }, move |r| {
        let Some(win) = upgrade(&w) else { return };
        busy(&win, false);
        // Ignore a reply for an account that is no longer selected.
        if account_id(&win.st.borrow().cfg).as_deref() != Some(id.as_str()) {
            return;
        }
        match r {
            Ok(list) => {
                let moved = {
                    let mut st = win.st.borrow_mut();
                    let keep = st
                        .current
                        .clone()
                        .filter(|c| list.iter().any(|x| &x.name == c));
                    let upload = st
                        .cfg
                        .upload_container
                        .clone()
                        .filter(|c| list.iter().any(|x| &x.name == c));
                    let next = keep
                        .or(upload)
                        .or_else(|| list.first().map(|c| c.name.clone()));
                    let moved = next != st.current;
                    if moved {
                        st.selected = None;
                    }
                    st.current = next;
                    st.containers = list;
                    moved
                };
                render_containers(&win);
                if moved {
                    set_files(&win, Vec::new());
                }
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
            if account_id(&cfg).as_deref() != Some(id.as_str()) {
                return;
            }
            let problem = match (&accounts, &containers, &rights) {
                (Err(e), _, _) => Some(format!("couldn't read the storage account ({e})")),
                (_, Err(e), _) => Some(format!("couldn't read the containers ({e})")),
                (_, _, Err(e)) => Some(format!("couldn't read your permissions ({e})")),
                (Ok(a), Ok(cs), Ok(r)) => {
                    if !a
                        .iter()
                        .any(|a| a.id.eq_ignore_ascii_case(&id) && a.allow_blob_public_access)
                    {
                        Some("anonymous access is off on this storage account".to_string())
                    } else if let Some(up) = &cfg.upload_container {
                        if !cs
                            .iter()
                            .any(|c| &c.name == up && c.public_access == PublicAccess::Blob)
                        {
                            Some(format!("{up} is not set to Blob access"))
                        } else if !r.read_write_delete_blobs {
                            Some("you don't have Storage Blob Data Contributor".to_string())
                        } else {
                            None
                        }
                    } else {
                        Some("no upload container is chosen".to_string())
                    }
                }
            };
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
    win.st.borrow_mut().banner = text.map(str::to_string);
    win.ui
        .banner
        .set_title(&glib::markup_escape_text(text.unwrap_or("")));
    win.ui.banner.set_revealed(text.is_some());
}

fn render_containers(win: &Win) {
    let lb = &win.ui.containers;
    while let Some(c) = lb.first_child() {
        lb.remove(&c);
    }
    let rows: Vec<(String, bool, &'static str)> = {
        let st = win.st.borrow();
        st.containers
            .iter()
            .map(|c| {
                let public = c.public_access != PublicAccess::None;
                let tag = if st.cfg.upload_container.as_deref() == Some(c.name.as_str()) {
                    "Uploads"
                } else if public {
                    "Public"
                } else {
                    "Private"
                };
                (c.name.clone(), public, tag)
            })
            .collect()
    };
    for (name, public, tag) in rows {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        b.append(&gtk::Image::from_icon_name(if public {
            "network-workgroup-symbolic"
        } else {
            "changes-prevent-symbolic"
        }));
        let l = gtk::Label::new(Some(&name));
        l.set_hexpand(true);
        l.set_xalign(0.0);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        b.append(&l);
        b.append(&dim(tag));
        // Per-container menu: the button, and a right-click anywhere on the row.
        let menu = gio::Menu::new();
        let delete = gio::MenuItem::new(Some("Delete Container…"), None);
        delete.set_action_and_target_value(Some("win.delete-container"), Some(&name.to_variant()));
        menu.append_item(&delete);
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&menu)
            .valign(gtk::Align::Center)
            .tooltip_text("Container menu")
            .build();
        more.add_css_class("flat");
        b.append(&more);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&b));
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        let more_w = more.downgrade();
        click.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(m) = more_w.upgrade() {
                m.popup();
            }
        });
        row.add_controller(click);
        lb.append(&row);
    }
    select_current_container(win);
}

/// Highlights the shown container in the sidebar.
fn select_current_container(win: &Win) {
    let current = {
        let st = win.st.borrow();
        st.current
            .as_ref()
            .and_then(|cur| st.containers.iter().position(|c| &c.name == cur))
    };
    if let Some(i) = current {
        let lb = &win.ui.containers;
        lb.select_row(lb.row_at_index(i as i32).as_ref());
    }
}

/// Back from Uploading or Failed to the files of the shown container.
fn show_files(win: &Win) {
    win.st.borrow_mut().view = View::Files;
    win.ui.nav.unselect_all();
    select_current_container(win);
    render(win);
}

/// Replaces the listed files, keeping the selection when the same blob is still there.
fn set_files(win: &Win, files: Vec<BlobEntry>) {
    let selected = win.st.borrow().selected.clone();
    win.st.borrow_mut().files = files.clone();
    let objs: Vec<glib::Object> = files
        .into_iter()
        .map(|f| glib::BoxedAnyObject::new(f).upcast())
        .collect();
    win.ui.store.splice(0, win.ui.store.n_items(), &objs);
    let pos = selected.and_then(|name| {
        (0..win.ui.filtered.n_items()).find(|&i| {
            win.ui
                .filtered
                .item(i)
                .as_ref()
                .and_then(entry_of)
                .is_some_and(|e| e.name == name)
        })
    });
    match pos {
        Some(i) => win.ui.selection.set_selected(i),
        None => {
            win.ui.selection.set_selected(gtk::INVALID_LIST_POSITION);
            show_selection(win, None);
        }
    }
    render(win);
}

fn refresh_files(win: &Win) {
    let (storage, account, current) = {
        let st = win.st.borrow();
        (st.storage.clone(), st.account.clone(), st.current.clone())
    };
    let (Some(storage), Some(container)) = (storage, current) else {
        return set_files(win, Vec::new());
    };
    busy(win, true);
    let w = Rc::downgrade(win);
    let c2 = container.clone();
    spawn(async move { storage.list(&c2).await }, move |r| {
        let Some(win) = upgrade(&w) else { return };
        busy(&win, false);
        // Ignore a listing for a container (or an account) that is no longer shown.
        let stale = {
            let st = win.st.borrow();
            st.current.as_deref() != Some(container.as_str()) || st.account != account
        };
        if stale {
            return;
        }
        match r {
            Ok(mut files) => {
                files.sort_by_key(|f| std::cmp::Reverse(f.last_modified));
                set_files(&win, files);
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
                set_files(&win, Vec::new());
            }
        }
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

/// Updates counts, title and which view is shown. Never rebuilds the file views.
fn render(win: &Win) {
    let ui = &win.ui;
    let st = win.st.borrow();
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
        drop(st);
        ui.views.set_visible_child_name("transfers");
        ui.actions.set_reveal_child(false);
        return;
    }
    ui.title
        .set_text(st.current.as_deref().unwrap_or("All Files"));
    let has_selection = st.selected.is_some();
    drop(st);
    let page = if ui.filtered.n_items() == 0 {
        "empty"
    } else if ui.grid_btn.is_active() {
        "grid"
    } else {
        "list"
    };
    ui.views.set_visible_child_name(page);
    ui.actions.set_reveal_child(has_selection);
}

fn show_selection(win: &Win, entry: Option<BlobEntry>) {
    let public = {
        let mut st = win.st.borrow_mut();
        st.selected = entry.as_ref().map(|e| e.name.clone());
        st.current
            .as_ref()
            .and_then(|c| st.containers.iter().find(|x| &x.name == c))
            .is_some_and(|c| c.public_access != PublicAccess::None)
    };
    let ui = &win.ui;
    match entry {
        Some(e) => {
            ui.sel_label
                .set_text(&format!("{} selected", display_name(&e.name)));
            ui.tier_btn
                .set_label(&format!("Tier: {}", tier_text(e.tier)));
            let linkable = public && e.tier != BlobTier::Archive;
            const NO_LINK: &str = "Private container or archived file: no public link";
            ui.copy_btn.set_sensitive(linkable);
            ui.copy_btn.set_tooltip_text((!linkable).then_some(NO_LINK));
            ui.copy_icon_btn.set_sensitive(linkable);
            ui.copy_icon_btn
                .set_tooltip_text(Some(if linkable { "Copy Link" } else { NO_LINK }));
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
    if !win.ui.copy_btn.is_sensitive() {
        return;
    }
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
        let Some(dest) = file.path() else {
            return toast(&win, "Only local folders can be downloaded to");
        };
        busy(&win, true);
        let w = Rc::downgrade(&win);
        spawn(
            async move { storage.download(&container, &blob, &dest).await },
            move |r| {
                let Some(win) = upgrade(&w) else { return };
                busy(&win, false);
                toast(
                    &win,
                    &r.map(|n| format!("Downloaded {}", glib::format_size(n)))
                        .unwrap_or_else(|e| e.0),
                );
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
    busy(win, true);
    let w = Rc::downgrade(win);
    spawn(
        async move { storage.set_tier(&container, &blob, tier).await },
        move |r| {
            let Some(win) = upgrade(&w) else { return };
            busy(&win, false);
            match r {
                Ok(()) => {
                    toast(&win, &format!("Tier set to {}", tier.as_str()));
                    refresh_files(&win);
                }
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
        busy(&win, true);
        spawn(
            async move { storage.delete(&container, &blob).await },
            move |r| {
                let Some(win) = upgrade(&w) else { return };
                busy(&win, false);
                match r {
                    Ok(()) => {
                        win.st.borrow_mut().selected = None;
                        toast(&win, "Deleted");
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

/// Dropped or picked files: sizes are read in the background, then the tier dialog
/// (if set) and the uploads.
fn offer_upload(win: &Win, paths: Vec<PathBuf>) {
    if paths.is_empty() {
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
    let banner = win.st.borrow().banner.clone();
    if let Some(text) = banner {
        return toast(win, &text);
    }
    let w = Rc::downgrade(win);
    spawn(
        async move {
            let mut files = Vec::new();
            let mut skipped = 0;
            for p in paths {
                match tokio::fs::metadata(&p).await {
                    Ok(m) if m.is_file() => files.push((p, m.len())),
                    _ => skipped += 1,
                }
            }
            (files, skipped)
        },
        move |(files, skipped): (Vec<(PathBuf, u64)>, usize)| {
            let Some(win) = upgrade(&w) else { return };
            if skipped > 0 {
                toast(&win, "Folders and unreadable items were skipped");
            }
            if files.is_empty() {
                return;
            }
            if ask {
                dialogs::upload(&win, files, tier, copy);
            } else {
                start_uploads(
                    &win,
                    files.into_iter().map(|(p, s)| (p, s, tier)).collect(),
                    copy,
                );
            }
        },
    );
}

/// A name for `base` in the upload container that is not known to be taken: not in its
/// listing (when that is the container shown), not uploading now, not already refused.
fn free_name(st: &State, base: &str, tried: &[String]) -> String {
    let upload = st.cfg.upload_container.as_deref();
    let account = st.cfg.storage_account.as_deref();
    let listed =
        st.current.is_some() && st.current.as_deref() == upload && st.account.as_deref() == account;
    naming::dedupe(base, |n| {
        tried.iter().any(|t| t == n)
            || (listed && st.files.iter().any(|f| f.name == n))
            || st.transfers.iter().any(|t| {
                t.status == Status::Running
                    && t.job.blob == n
                    && Some(t.container.as_str()) == upload
                    && Some(t.account.as_str()) == account
            })
    })
}

fn new_batch(st: &mut State, files: usize, copy: bool) -> u64 {
    st.next_batch += 1;
    st.batches.insert(
        st.next_batch,
        Batch {
            left: files,
            copy,
            links: Vec::new(),
            failed: 0,
        },
    );
    st.next_batch
}

pub fn start_uploads(win: &Win, items: Vec<(PathBuf, u64, Tier)>, copy: bool) {
    let batch = new_batch(&mut win.st.borrow_mut(), items.len(), copy);
    for (path, size, tier) in items {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let job = {
            let st = win.st.borrow();
            let random = st.cfg.random_folder;
            let (base, blob) = if random {
                let b = naming::blob_name(&file_name, Some(&naming::random_folder()));
                (b.clone(), b)
            } else {
                let base = naming::blob_name(&file_name, None);
                let blob = free_name(&st, &base, &[]);
                (base, blob)
            };
            Job {
                path,
                size,
                tier,
                base,
                blob,
                random,
                tried: Vec::new(),
                renames: 0,
                batch,
            }
        };
        start_one(win, job);
    }
    win.ui.nav.select_row(win.ui.nav.row_at_index(1).as_ref());
    // Collapsed, the uploads show even when they were dropped on the sidebar.
    win.ui.split.set_show_content(true);
}

fn start_one(win: &Win, job: Job) {
    let (storage, cfg) = {
        let st = win.st.borrow();
        (st.storage.clone(), st.cfg.clone())
    };
    let (Some(storage), Some(account), Some(container)) = (
        storage,
        cfg.storage_account.clone(),
        cfg.upload_container.clone(),
    ) else {
        // Nowhere to upload to: this file ends its part of the batch as failed.
        settle(win, job.batch, None, true);
        return;
    };
    let name = display_name(&job.blob).to_string();
    let (size, tier) = (job.size, job.tier);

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
    // A long error must not widen the window; the whole text is in the tooltip.
    detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let bar = gtk::ProgressBar::new();
    // Adwaita gives progress bars a 150 px minimum; see `TRANSFER_CSS` in main.rs.
    bar.add_css_class("transfer");
    text.append(&title);
    text.append(&detail);
    text.append(&bar);
    let button = gtk::Button::with_label("Cancel");
    button.set_valign(gtk::Align::Center);
    let icon = gtk::Image::from_gicon(&icon_for(&name));
    icon.set_pixel_size(32);
    b.append(&icon);
    b.append(&text);
    b.append(&button);
    row.set_child(Some(&b));
    win.ui.transfers.prepend(&row);

    let token = CancellationToken::new();
    let upload_job = UploadJob {
        path: job.path.clone(),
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
    let sink = Arc::new(storage.sink(&container, &job.blob));
    let id = {
        let mut st = win.st.borrow_mut();
        st.next_id += 1;
        let id = st.next_id;
        st.transfers.push(Transfer {
            id,
            link: naming::public_url(&account, &container, &job.blob),
            job,
            account,
            container,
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

    let (tx, rx) = async_channel::bounded::<u64>(64);
    let w = Rc::downgrade(win);
    glib::spawn_future_local(async move {
        while let Ok(mut done) = rx.recv().await {
            // Only the newest progress value matters.
            while let Ok(newer) = rx.try_recv() {
                done = newer;
            }
            let Some(win) = upgrade(&w) else { return };
            let st = win.st.borrow();
            let Some(t) = st
                .transfers
                .iter()
                .find(|t| t.id == id && t.status == Status::Running)
            else {
                continue;
            };
            t.bar.set_fraction(if size == 0 {
                1.0
            } else {
                (done as f64 / size as f64).min(1.0)
            });
            if done >= size {
                // Every block is staged; the commit cannot be cancelled half-way.
                t.detail.set_text(&format!(
                    "Finishing · {} · {}",
                    glib::format_size(size),
                    tier.as_str()
                ));
                t.button.set_label("Finishing…");
                t.button.set_sensitive(false);
            } else {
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
            // Waiting for the slot ends at once when the upload is cancelled.
            let _slot = tokio::select! {
                biased;
                _ = token.cancelled() => return Err(UploadError::Cancelled),
                slot = UPLOAD_SLOT.acquire() => slot,
            };
            upload::upload_file(sink, upload_job, token, move |d| {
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
    update_busy(win);
    render(win);
}

/// Counts one finished file in its batch. When it was the batch's last, copies the batch's
/// links (only while signed in) and, if nothing failed and no upload is left, goes back to
/// the files so the new ones show.
fn settle(win: &Win, batch: u64, link: Option<String>, failed: bool) {
    let ended = {
        let mut st = win.st.borrow_mut();
        let Some(b) = st.batches.get_mut(&batch) else {
            return;
        };
        if let Some(l) = link
            && b.copy
        {
            b.links.push(l);
        }
        if failed {
            b.failed += 1;
        }
        b.left = b.left.saturating_sub(1);
        if b.left > 0 {
            return;
        }
        st.batches.remove(&batch)
    };
    let Some(b) = ended else { return };
    let signed_in = win.st.borrow().auth.is_some();
    if signed_in && !b.links.is_empty() {
        let links = b.links;
        win.ui.win.clipboard().set_text(&links.join("\n"));
        let t = adw::Toast::new(if links.len() == 1 {
            "Link copied"
        } else {
            "Links copied, one per line"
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
        show_toast(win, t);
    }
    let back = b.failed == 0 && win.st.borrow().view == View::Uploading && running(win) == 0;
    if back {
        show_files(win);
    }
}

fn finish(win: &Win, id: u64, result: Result<u64, UploadError>) {
    // The name was taken while the file uploaded: try the next "name (n)" in its place.
    let rename = {
        let mut st = win.st.borrow_mut();
        let Some(i) = st.transfers.iter().position(|t| t.id == id) else {
            return;
        };
        let t = &st.transfers[i];
        let same_target = st.auth.is_some()
            && st.cfg.storage_account.as_deref() == Some(t.account.as_str())
            && st.cfg.upload_container.as_deref() == Some(t.container.as_str());
        if matches!(result, Err(UploadError::Exists))
            && !t.job.random
            && t.job.renames < MAX_RENAMES
            && same_target
        {
            let t = st.transfers.remove(i);
            let mut job = t.job;
            job.tried.push(job.blob.clone());
            job.renames += 1;
            job.blob = free_name(&st, &job.base, &job.tried);
            Some((t.row, job))
        } else {
            None
        }
    };
    if let Some((row, job)) = rename {
        win.ui.transfers.remove(&row);
        start_one(win, job);
        return;
    }

    let (batch, link, failed) = {
        let mut st = win.st.borrow_mut();
        let Some(t) = st.transfers.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.button.set_sensitive(true);
        match &result {
            Ok(_) => {
                t.status = Status::Done;
                t.bar.set_fraction(1.0);
                t.detail.set_text(&format!(
                    "Done · {} · {}",
                    glib::format_size(t.job.size),
                    t.job.tier.as_str()
                ));
                t.button.set_label("Copy Link");
            }
            Err(UploadError::Cancelled) => {
                t.status = Status::Cancelled;
                t.detail.set_text("Cancelled");
                t.detail.set_tooltip_text(None);
                t.button.set_label("Retry");
            }
            Err(e) => {
                t.status = Status::Failed;
                let text = format!("Failed: {e}");
                t.detail.set_text(auth::first_line(&text));
                t.detail.set_tooltip_text(Some(&text));
                t.button.set_label("Retry");
            }
        }
        (
            t.job.batch,
            result.is_ok().then(|| t.link.clone()),
            t.status == Status::Failed,
        )
    };
    settle(win, batch, link, failed);
    if let Err(e) = &result {
        let text = e.to_string();
        if session_gone(&text) {
            // Signs out (once) and says so.
            toast(win, &text);
        } else if text.contains("AuthorizationPermissionMismatch") {
            run_checks(win);
        }
    }
    update_busy(win);
    let refresh = {
        let st = win.st.borrow();
        result.is_ok()
            && st.current.is_some()
            && st.current == st.cfg.upload_container
            && st.account == st.cfg.storage_account
    };
    if refresh {
        refresh_files(win);
    }
    render(win);
}

fn transfer_button(win: &Win, id: u64) {
    let found = {
        let st = win.st.borrow();
        st.transfers
            .iter()
            .find(|t| t.id == id)
            .map(|t| (t.status, t.link.clone(), t.token.clone()))
    };
    let Some((status, link, token)) = found else {
        return;
    };
    match status {
        Status::Running => token.cancel(),
        Status::Done => {
            win.ui.win.clipboard().set_text(&link);
            toast(win, "Link copied");
        }
        Status::Failed | Status::Cancelled => {
            // A retry is a batch of its own, copying its link as Preferences say now.
            let retry = {
                let mut st = win.st.borrow_mut();
                let copy = st.cfg.copy_link;
                st.transfers.iter().position(|t| t.id == id).map(|i| {
                    let t = st.transfers.remove(i);
                    let mut job = t.job;
                    job.batch = new_batch(&mut st, 1, copy);
                    job.renames = 0;
                    (t.row, job)
                })
            };
            if let Some((row, job)) = retry {
                win.ui.transfers.remove(&row);
                start_one(win, job);
            }
        }
    }
}

/// Delete Container…: counts its files, then asks for the name typed out before deleting.
fn delete_container(win: &Win, name: String) {
    let (storage, arm, cfg) = {
        let st = win.st.borrow();
        (st.storage.clone(), st.arm.clone(), st.cfg.clone())
    };
    let (Some(storage), Some(arm), Some(id)) = (storage, arm, account_id(&cfg)) else {
        return;
    };
    busy(win, true);
    let w = Rc::downgrade(win);
    let n2 = name.clone();
    spawn(
        async move { storage.list(&n2).await.map(|files| files.len()) },
        move |count| {
            let Some(win) = upgrade(&w) else { return };
            busy(&win, false);
            if account_id(&win.st.borrow().cfg).as_deref() != Some(id.as_str()) {
                return;
            }
            // Counting needs the data role; deleting needs only the account role.
            confirm_delete_container(&win, arm, id, name, count.ok());
        },
    );
}

fn confirm_delete_container(
    win: &Win,
    arm: Arc<Arm>,
    id: String,
    name: String,
    files: Option<usize>,
) {
    let body = match files {
        Some(0) => format!("This deletes {name}. It has no files."),
        Some(1) => format!("This deletes {name} and its 1 file. Every link to it stops working."),
        Some(n) => {
            format!("This deletes {name} and its {n} files. Every link to them stops working.")
        }
        None => {
            format!("This deletes {name} and every file in it. Every link to them stops working.")
        }
    };
    let d = adw::AlertDialog::new(Some(&format!("Delete {name}?")), Some(&body));
    let entry = adw::EntryRow::builder()
        .title("Type the container name to confirm")
        .activates_default(true)
        .build();
    let lb = gtk::ListBox::new();
    lb.add_css_class("boxed-list");
    lb.set_selection_mode(gtk::SelectionMode::None);
    lb.append(&entry);
    d.set_extra_child(Some(&lb));
    d.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
    d.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    d.set_response_enabled("delete", false);
    // Enter deletes only once the name is typed exactly (the response is disabled until then).
    d.set_default_response(Some("delete"));
    d.set_close_response("cancel");
    let dw = d.downgrade();
    let expected = name.clone();
    entry.connect_changed(move |e| {
        if let Some(d) = dw.upgrade() {
            d.set_response_enabled("delete", e.text() == expected);
        }
    });
    let w = Rc::downgrade(win);
    d.connect_response(Some("delete"), move |_, _| {
        let Some(win) = upgrade(&w) else { return };
        let (arm, id2, n2) = (arm.clone(), id.clone(), name.clone());
        let (id, name) = (id.clone(), name.clone());
        busy(&win, true);
        let w = Rc::downgrade(&win);
        spawn(
            async move { arm.delete_container(&id2, &n2).await },
            move |r| {
                let Some(win) = upgrade(&w) else { return };
                busy(&win, false);
                if let Err(e) = r {
                    return toast(&win, &e.to_string());
                }
                let same = account_id(&win.st.borrow().cfg).as_deref() == Some(id.as_str());
                if same {
                    let (was_upload, was_shown) = {
                        let mut st = win.st.borrow_mut();
                        let was_upload = st.cfg.upload_container.as_deref() == Some(name.as_str());
                        if was_upload {
                            st.cfg.upload_container = None;
                        }
                        let was_shown = st.current.as_deref() == Some(name.as_str());
                        if was_shown {
                            st.current = None;
                            st.selected = None;
                        }
                        (was_upload, was_shown)
                    };
                    if was_upload {
                        save_cfg(&win);
                    }
                    if was_shown {
                        set_files(&win, Vec::new());
                    }
                    load(&win);
                }
                toast(&win, &format!("Deleted {name}"));
            },
        );
    });
    d.present(Some(&win.ui.win));
}
