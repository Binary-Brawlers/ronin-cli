//! RAII terminal-mode guard.
//!
//! Raw mode, bracketed paste, and keyboard-enhancement flags are process-wide
//! terminal state. [`TerminalGuard`] restores all of it on drop and installs a
//! panic hook that restores it before the default panic message prints, so an
//! error or panic never leaves the user's shell unusable.

use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement},
};
use std::{
    io,
    panic::PanicHookInfo,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

type PanicHook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Whether keyboard-enhancement flags are pushed and must be popped on exit.
/// Global because the panic hook cannot borrow the guard.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

// A Tokio task may unwind through the panic hook while the UI survives.
static TERMINAL_RESTORED: AtomicBool = AtomicBool::new(false);

/// Owns interactive terminal modes for its lifetime.
pub(crate) struct TerminalGuard {
    previous_hook: Option<Arc<PanicHook>>,
    keyboard_supported: bool,
}

impl TerminalGuard {
    /// Enables raw mode and bracketed paste, plus unambiguous key reporting
    /// where the terminal supports it (so `Shift+Enter` is distinguishable).
    ///
    /// # Errors
    /// Returns the I/O error when raw mode cannot be enabled; nothing needs
    /// restoring in that case.
    pub(crate) fn enable() -> Result<Self, String> {
        if let Err(error) = enable_raw_mode() {
            return Err(format!("Could not enable raw terminal mode: {error}"));
        }
        // From here on, dropping `guard` (including on an early return)
        // restores every mode enabled below.
        let mut guard = Self {
            previous_hook: None,
            keyboard_supported: matches!(supports_keyboard_enhancement(), Ok(true)),
        };
        guard.apply_input_modes();
        guard.install_panic_hook();
        Ok(guard)
    }

    /// Restores interactive input after a caught panic. Fails if raw mode cannot resume.
    pub(crate) fn reapply_if_restored(&self) -> Result<(), String> {
        if TERMINAL_RESTORED.load(Ordering::SeqCst) {
            if let Err(error) = enable_raw_mode() {
                return Err(format!("Could not resume raw terminal mode: {error}"));
            }
            self.apply_input_modes();
        }
        Ok(())
    }

    fn apply_input_modes(&self) {
        TERMINAL_RESTORED.store(false, Ordering::SeqCst);
        let mut stdout = io::stdout();
        let _ = execute!(stdout, EnableBracketedPaste);
        if self.keyboard_supported
            && execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
    }

    fn install_panic_hook(&mut self) {
        let previous: Arc<PanicHook> = Arc::new(std::panic::take_hook());
        let chained = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            chained(info);
        }));
        self.previous_hook = Some(previous);
    }
}

/// Restores cooked mode, disables bracketed paste and keyboard enhancement,
/// and shows the cursor. Safe to call repeatedly.
pub(crate) fn restore_terminal() {
    let mut stdout = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(stdout, DisableBracketedPaste);
    let _ = disable_raw_mode();
    let _ = execute!(stdout, Show);
    TERMINAL_RESTORED.store(true, Ordering::SeqCst);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        let Some(previous) = self.previous_hook.take() else {
            return;
        };
        // Swapping hooks while unwinding would abort the process; the chained
        // hook already restored the terminal in that case.
        if std::thread::panicking() {
            return;
        }
        // Dropping our hook releases its clone of `previous`, so the original
        // hook can usually be reinstalled without an extra wrapper.
        drop(std::panic::take_hook());
        match Arc::try_unwrap(previous) {
            Ok(hook) => std::panic::set_hook(hook),
            Err(shared) => std::panic::set_hook(Box::new(move |info| shared(info))),
        }
    }
}
