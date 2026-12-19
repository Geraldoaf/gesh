use super::LoopEvent;
use crossterm::terminal;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

pub(super) fn restore_terminal_modes() {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(b"\x1b[?2004l\x1b[?2026l");
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();
}

pub(super) struct RawTerminalGuard;

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        restore_terminal_modes();
    }
}

pub(super) struct ReaderShutdownGuard {
    pub(super) pty_closed: Arc<AtomicBool>,
    pub(super) panicked: Arc<AtomicBool>,
    pub(super) tx: mpsc::Sender<LoopEvent>,
}

impl Drop for ReaderShutdownGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.panicked.store(true, Ordering::Release);
        }
        self.pty_closed.store(true, Ordering::Release);
        let _ = self.tx.send(LoopEvent::PtyClosed);
    }
}

type PanicHookFn = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

struct PanicHookSlot {
    depth: usize,
    prev: Option<Arc<Mutex<Option<PanicHookFn>>>>,
}

static PANIC_HOOK_SLOT: Mutex<PanicHookSlot> = Mutex::new(PanicHookSlot {
    depth: 0,
    prev: None,
});

pub(super) struct TerminalPanicHookGuard;

impl TerminalPanicHookGuard {
    pub(super) fn install() -> Self {
        let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        if slot.depth == 0 {
            let prev_hook = std::panic::take_hook();
            let prev_cell = Arc::new(Mutex::new(Some(prev_hook)));
            let prev_for_hook = Arc::clone(&prev_cell);
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal_modes();
                if let Some(ref prev) = *prev_for_hook.lock().unwrap_or_else(|e| e.into_inner()) {
                    prev(info);
                }
            }));
            slot.prev = Some(prev_cell);
        }
        slot.depth += 1;
        Self
    }
}

impl Drop for TerminalPanicHookGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            restore_terminal_modes();
            let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
            slot.depth = slot.depth.saturating_sub(1);
            return;
        }
        let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        slot.depth = slot.depth.saturating_sub(1);
        if slot.depth == 0 {
            let _wrapper = std::panic::take_hook();
            if let Some(prev_cell) = slot.prev.take() {
                if let Some(prev_hook) = prev_cell.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    std::panic::set_hook(prev_hook);
                }
            }
        }
    }
}
