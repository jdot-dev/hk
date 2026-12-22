use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) trait Restore: Send + Sync {
    fn restore(&self);
}
struct RealRestore;
impl Restore for RealRestore {
    fn restore(&self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
    }
}
#[derive(Clone, Default)]
pub(crate) struct PanicSignal {
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) thread: Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) draw_lock: Arc<std::sync::Mutex<()>>,
    pub(crate) draw_thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
}
impl PanicSignal {
    fn notify(&self) {
        let current = std::thread::current();
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(
            current
                .name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{:?}", current.id())),
        );
        self.cancel.cancel();
    }
    pub(crate) fn draw(&self, draw: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let _lock = self.draw_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        *self.draw_thread.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(std::thread::current().id());
        struct Clear<'a>(&'a std::sync::Mutex<Option<std::thread::ThreadId>>);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let _clear = Clear(&self.draw_thread);
        draw()
    }
    pub(crate) fn finish(&self) -> Result<(), crate::Error> {
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Err(crate::Error::Invalid(format!(
                "thread {thread} panicked; terminal restored"
            )))
        } else {
            Ok(())
        }
    }
}
pub(crate) struct Guard {
    active: Arc<AtomicBool>,
    backend: Arc<dyn Restore>,
}
impl Guard {
    pub(crate) fn mouse(enabled: bool) -> io::Result<()> {
        if enabled {
            execute!(io::stdout(), EnableMouseCapture)
        } else {
            execute!(io::stdout(), DisableMouseCapture)
        }
    }
    pub(crate) fn new(backend: Arc<dyn Restore>) -> Self {
        Self {
            active: Arc::new(AtomicBool::new(true)),
            backend,
        }
    }
    pub(crate) fn enter(signal: PanicSignal) -> io::Result<Self> {
        let guard = Self::new(Arc::new(RealRestore));
        guard.install_hook(signal);
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        Ok(guard)
    }
    fn install_hook(&self, signal: PanicSignal) {
        let active = self.active.clone();
        let backend = self.backend.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            signal.notify();
            // A panic on the drawing thread already owns the lock; other threads wait
            // until that frame is finished before restoring the terminal.
            let owner = *signal.draw_thread.lock().unwrap_or_else(|e| e.into_inner());
            let _lock = (owner != Some(std::thread::current().id()))
                .then(|| signal.draw_lock.lock().unwrap_or_else(|e| e.into_inner()));
            if active.swap(false, Ordering::SeqCst) {
                backend.restore();
            }
            previous(info);
        }));
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::SeqCst) {
            self.backend.restore();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn worker_panic_cancels_loop_and_names_thread() {
        let signal = super::PanicSignal::default();
        let child = signal.clone();
        std::thread::Builder::new()
            .name("fixture-worker".into())
            .spawn(move || child.notify())
            .unwrap()
            .join()
            .unwrap();
        assert!(signal.cancel.is_cancelled());
        assert_eq!(
            signal.thread.lock().unwrap().as_deref(),
            Some("fixture-worker")
        );
    }
}

#[cfg(test)]
mod panic_process_test {
    use super::*;
    #[test]
    fn actual_worker_panic_restores_stops_and_exits_nonzero() {
        if std::env::var_os("HSK_PANIC_CHILD").is_some() {
            struct Recorder(Arc<std::sync::atomic::AtomicUsize>);
            impl Restore for Recorder {
                fn restore(&self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let signal = PanicSignal::default();
            let guard = Guard::new(Arc::new(Recorder(count.clone())));
            guard.install_hook(signal.clone());
            let worker = std::thread::Builder::new()
                .name("panicking-reader".into())
                .spawn(|| panic!("synthetic reader failure"))
                .unwrap();
            assert!(worker.join().is_err());
            assert!(signal.cancel.is_cancelled());
            signal.draw(|| panic!("loop drew after panic")).unwrap();
            drop(guard);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            let error = signal.finish().unwrap_err();
            eprintln!("{error}; restore-count=1");
            std::process::exit(1);
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "terminal::panic_process_test::actual_worker_panic_restores_stops_and_exits_nonzero", "--nocapture"]).env("HSK_PANIC_CHILD","1").output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("panicking-reader")
                && stderr.contains("terminal restored; restore-count=1"),
            "{stderr}"
        );
    }
}
