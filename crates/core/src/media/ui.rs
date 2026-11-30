// The GTK 4 thread that owns every window the media layer opens (mirror, video player, photos).
//
// GTK may only be used from the thread that initialised it. When the RustPlay GUI runs, that is
// its main thread and it calls `adopt_current_thread` after `gtk::init`; otherwise (CLI) the first
// window starts a dedicated thread that initialises GTK and runs the default main context.
// Code running elsewhere reaches GTK through `invoke` / `run`.

use std::sync::mpsc;
use std::sync::{Arc, OnceLock};

use gtk4 as gtk;
use gtk4::glib;

use crate::{Error, Result};

static READY: OnceLock<std::result::Result<(), String>> = OnceLock::new();

// Declares that the caller's thread already initialised GTK and iterates the default main
// context (the GUI's main thread). Must happen before the first window opens.
pub fn adopt_current_thread() {
    let _ = READY.set(Ok(()));
}

fn ensure_thread() -> Result<()> {
    READY
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("rustplay-ui".into())
                .spawn(move || {
                    let context = glib::MainContext::default();
                    let Ok(_guard) = context.acquire() else {
                        let _ = tx.send(Err(
                            "el contexto principal de GLib ya tiene dueño".to_string()
                        ));
                        return;
                    };
                    if let Err(e) = gtk::init() {
                        let _ = tx.send(Err(format!("no se pudo iniciar GTK: {e}")));
                        return;
                    }
                    let _ = tx.send(Ok(()));
                    glib::MainLoop::new(Some(&context), false).run();
                });
            if let Err(e) = spawned {
                return Err(e.to_string());
            }
            rx.recv()
                .unwrap_or_else(|_| Err("el hilo de GTK terminó inesperadamente".into()))
        })
        .clone()
        .map_err(Error::Media)
}

// Runs `f` on the GTK thread without waiting for it.
pub fn invoke(f: impl FnOnce() + Send + 'static) -> Result<()> {
    ensure_thread()?;
    glib::MainContext::default().invoke(f);
    Ok(())
}

// Runs `f` on the GTK thread and waits for its result.
pub fn run<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Result<R> {
    ensure_thread()?;
    let context = glib::MainContext::default();
    if context.is_owner() {
        return Ok(f());
    }
    let (tx, rx) = mpsc::channel();
    context.invoke(move || {
        let _ = tx.send(f());
    });
    rx.recv()
        .map_err(|_| Error::Media("el hilo de GTK no respondió".into()))
}

// A value that lives on the GTK thread but whose handle can be moved to other threads; it is
// only touched through `with` / `post`, which hop to the GTK thread.
pub struct UiHandle<T: 'static> {
    inner: Arc<glib::thread_guard::ThreadGuard<T>>,
}

impl<T: 'static> Clone for UiHandle<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: 'static> UiHandle<T> {
    // Must be called on the GTK thread.
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new(glib::thread_guard::ThreadGuard::new(value)),
        }
    }

    // Runs `f` with the value on the GTK thread and waits for its result.
    pub fn with<R: Send + 'static>(&self, f: impl FnOnce(&T) -> R + Send + 'static) -> Result<R> {
        let inner = Arc::clone(&self.inner);
        run(move || f(inner.get_ref()))
    }

    // Runs `f` with the value on the GTK thread without waiting.
    pub fn post(&self, f: impl FnOnce(&T) + Send + 'static) {
        let inner = Arc::clone(&self.inner);
        let _ = invoke(move || f(inner.get_ref()));
    }
}

// The last reference must be released on the GTK thread (ThreadGuard panics elsewhere), so a
// handle dropped on another thread sends one reference over to be dropped there.
impl<T: 'static> Drop for UiHandle<T> {
    fn drop(&mut self) {
        if glib::MainContext::default().is_owner() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        glib::MainContext::default().invoke(move || drop(inner));
    }
}
