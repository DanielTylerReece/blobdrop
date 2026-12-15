mod dialogs;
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

/// Settings are written on their own thread, newest snapshot wins, so the UI never waits on disk.
pub fn save_config(cfg: blobdrop_core::config::Config) {
    use std::sync::mpsc;
    static SAVER: OnceLock<mpsc::Sender<blobdrop_core::config::Config>> = OnceLock::new();
    let tx = SAVER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<blobdrop_core::config::Config>();
        std::thread::Builder::new()
            .name("config-writer".into())
            .spawn(move || {
                while let Ok(mut c) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        c = newer;
                    }
                    if let Err(e) = c.save(&blobdrop_core::config::Config::default_path()) {
                        let _ = config_error_channel().0.send_blocking(e.to_string());
                    }
                }
            })
            .expect("config writer thread");
        tx
    });
    let _ = tx.send(cfg);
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

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        if let Some(w) = app.active_window() {
            w.present();
            return;
        }
        window::open(app);
    });
    app.run()
}
