mod dialogs;
mod fit_height;
mod prefs;
mod window;

use adw::prelude::*;
use gtk::glib;
use std::future::Future;
use std::sync::OnceLock;
use tokio::runtime::Runtime;

pub const APP_ID: &str = "io.github.danieltylerreece.Blobdrop";

/// Background runtime for network and file work. GTK objects never go there.
pub fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Runs `work` on the background runtime and `done` with its result on the GTK thread.
pub fn spawn<T, F>(work: F, done: impl FnOnce(T) + 'static)
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let handle = rt().spawn(work);
    glib::spawn_future_local(async move {
        if let Ok(v) = handle.await {
            done(v);
        }
    });
}

enum ConfigMsg {
    Save(blobdrop_core::config::Config),
    /// Answered once every save sent before it is on disk.
    Flush(std::sync::mpsc::Sender<()>),
}

fn config_writer() -> &'static std::sync::mpsc::Sender<ConfigMsg> {
    use std::sync::mpsc;
    static SAVER: OnceLock<mpsc::Sender<ConfigMsg>> = OnceLock::new();
    SAVER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ConfigMsg>();
        std::thread::Builder::new()
            .name("config-writer".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    // Newest snapshot wins; flushes are answered after it is written.
                    let mut latest = None;
                    let mut acks = Vec::new();
                    for msg in std::iter::once(first).chain(rx.try_iter()) {
                        match msg {
                            ConfigMsg::Save(c) => latest = Some(c),
                            ConfigMsg::Flush(ack) => acks.push(ack),
                        }
                    }
                    if let Some(c) = latest
                        && let Err(e) = c.save(&blobdrop_core::config::Config::default_path())
                    {
                        let _ = config_error_channel().0.send_blocking(e.to_string());
                    }
                    for ack in acks {
                        let _ = ack.send(());
                    }
                }
            })
            .expect("config writer thread");
        tx
    })
}

/// Settings are written on their own thread, newest snapshot wins, so the UI never waits on disk.
pub fn save_config(cfg: blobdrop_core::config::Config) {
    let _ = config_writer().send(ConfigMsg::Save(cfg));
}

/// Waits (up to `limit`) until every save sent so far is written. Used once, at exit.
fn flush_config(limit: std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    if config_writer().send(ConfigMsg::Flush(tx)).is_ok() {
        let _ = rx.recv_timeout(limit);
    }
}

type ErrorChannel = (
    async_channel::Sender<String>,
    async_channel::Receiver<String>,
);

fn config_error_channel() -> &'static ErrorChannel {
    static CH: OnceLock<ErrorChannel> = OnceLock::new();
    CH.get_or_init(async_channel::unbounded)
}

/// Errors from the settings writer, for the window to show.
pub fn config_errors() -> async_channel::Receiver<String> {
    config_error_channel().1.clone()
}

/// Adwaita gives horizontal progress bars a 150 px minimum width, which alone keeps an
/// upload row from fitting a narrow window. The file grid's spacing is inside it.
const CSS: &str = "\
progressbar.transfer > trough { min-width: 48px; }
gridview.files { padding: 12px; }";

/// Shortcuts. Actions that need a signed-in session are disabled while signed out, so
/// their shortcuts do nothing then.
const ACCELS: [(&str, &str); 5] = [
    ("app.quit", "<Control>q"),
    ("win.close", "<Control>w"),
    ("win.preferences", "<Control>comma"),
    ("win.upload", "<Control>o"),
    ("win.search", "<Control>f"),
];

fn startup(app: &adw::Application) {
    let quit = gtk::gio::SimpleAction::new("quit", None);
    // Through each window's close request, so running uploads still ask first.
    quit.connect_activate(|_, _| window::close_all());
    app.add_action(&quit);
    for (action, accel) in ACCELS {
        app.set_accels_for_action(action, &[accel]);
    }
    let css = gtk::CssProvider::new();
    css.load_from_string(CSS);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(startup);
    app.connect_activate(|app| {
        if let Some(w) = app.active_window() {
            w.present();
            return;
        }
        window::open(app);
    });
    let code = app.run();
    flush_config(std::time::Duration::from_secs(2));
    code
}
