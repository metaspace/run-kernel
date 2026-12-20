// SPDX-License-Identifier: GPL-3.0-only

//! Restoring the terminal settings after a child that changed them.

/// Terminal settings of stdin, restored when the guard is dropped.
///
/// `qemu` with a stdio serial console and `ssh` put the terminal in raw
/// mode, and they restore it when they exit normally or on `SIGTERM`. If
/// they are killed with `SIGKILL`, the terminal is left in raw mode.
pub(crate) struct TerminalGuard {
    saved: Option<libc::termios>,
}

impl TerminalGuard {
    /// Saves the terminal settings of stdin.
    ///
    /// Does nothing if stdin is not a terminal or run-kernel is not in the
    /// foreground process group of the terminal.
    pub(crate) fn save() -> Self {
        if !stdin_is_foreground_terminal() {
            return Self { saved: None };
        }

        // SAFETY: An all zero `termios` is valid.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `termios` is valid for writes.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut termios) } != 0 {
            return Self { saved: None };
        }
        Self {
            saved: Some(termios),
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // A process in a background process group that changes the terminal
        // settings is stopped with `SIGTTOU`, so check again.
        if let Some(termios) = &self.saved {
            if stdin_is_foreground_terminal() {
                // SAFETY: `termios` is valid for reads. Errors, for example
                // after a hangup, are ignored.
                unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, termios) };
            }
        }
    }
}

fn stdin_is_foreground_terminal() -> bool {
    // SAFETY: These functions take no pointers.
    unsafe {
        libc::isatty(libc::STDIN_FILENO) == 1
            && libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp()
    }
}
