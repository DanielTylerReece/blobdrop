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
