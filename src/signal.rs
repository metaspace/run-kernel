// SPDX-License-Identifier: GPL-3.0-only

//! Clean shutdown on `SIGTERM`, `SIGINT` and `SIGHUP`.
//!
//! The handler only records the signal. Code that waits for a child polls
//! [`received`] and stops the child, so that the regular error path shuts
//! down the VM, the virtiofsd daemons and removes temporary files. Once that
//! is done, `main` calls [`exit_with_received`] to exit with the status of
//! the signal.

use anyhow::{anyhow, Result};
use std::{
    io::{self, Write},
    process::{Child, ExitStatus},
    sync::atomic::{AtomicI32, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

/// Signals that make run-kernel shut down the VM and exit.
const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// Interval for polling a child and [`RECEIVED`].
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Time a child gets to exit after `SIGTERM` before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The first signal in [`SIGNALS`] that was received, or 0.
static RECEIVED: AtomicI32 = AtomicI32::new(0);

extern "C" fn record_signal(signal: libc::c_int) {
    let _ = RECEIVED.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
}

/// Installs the handler for [`SIGNALS`].
///
/// Signals that are ignored when run-kernel starts, for example `SIGHUP`
/// under `nohup` or `SIGINT` in a background job of a shell without job
/// control, stay ignored.
///
/// `SA_RESTART` keeps blocking calls in other threads, such as the reader of
/// the qemu stderr, from failing with `EINTR`. Handlers are reset to the
/// default on `exec`, so children are not affected.
pub(crate) fn install_handlers() -> Result<()> {
    for signal in SIGNALS {
        // SAFETY: An all zero `sigaction` is valid, and the fields that
        // matter are set below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: `action` is valid for writes.
        if unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) } != 0 {
            return Err(anyhow!(
                "Failed to query handler for signal {signal}: {}",
                io::Error::last_os_error()
            ));
        }
        if action.sa_sigaction == libc::SIG_IGN {
            continue;
        }

        action.sa_sigaction = record_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: `action.sa_mask` is a valid signal set, and
        // `record_signal` is async-signal-safe.
        let result = unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        if result != 0 {
            return Err(anyhow!(
                "Failed to install handler for signal {signal}: {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Returns the termination signal that was received, if any.
pub(crate) fn received() -> Option<libc::c_int> {
    match RECEIVED.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// Returns an error if a termination signal was received.
pub(crate) fn check() -> Result<()> {
    match received() {
        Some(signal) => Err(anyhow!("Terminated by signal {signal}")),
        None => Ok(()),
    }
}

/// Sleeps for `duration`, but returns an error early if a termination signal
/// is received.
pub(crate) fn sleep_checked(duration: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        check()?;
        let elapsed = start.elapsed();
        if elapsed >= duration {
            return Ok(());
        }
        sleep(POLL_INTERVAL.min(duration - elapsed));
    }
}

/// Waits for `child` to exit.
///
/// If a termination signal is received first, `child` is stopped with
/// [`stop_child`] and an error is returned.
pub(crate) fn wait_child(child: &mut Child) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Err(error) = check() {
            stop_child(child);
            return Err(error);
        }
        sleep(POLL_INTERVAL);
    }
}

/// Stops `child` and reaps it.
///
/// The child gets `SIGTERM` and [`STOP_GRACE`] to exit, then it is killed.
/// `qemu` handles `SIGTERM` by shutting down the VM and restoring the
/// terminal.
pub(crate) fn stop_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }

    // The child is not reaped yet, so its pid cannot have been reused.
    // SAFETY: `kill` has no memory safety requirements.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };

    let start = Instant::now();
    while start.elapsed() < STOP_GRACE {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        sleep(POLL_INTERVAL);
    }

    let _ = child.kill();
    let _ = child.wait();
}

/// Exits with the received termination signal, if any.
///
/// Resets the handler to the default and raises the signal again, so the
/// parent sees that run-kernel was terminated by the signal.
pub(crate) fn exit_with_received() {
    let Some(signal) = received() else {
        return;
    };

    // stderr may be gone after a hangup, so ignore errors.
    let _ = writeln!(io::stderr(), "run-kernel: terminated by signal {signal}");

    // SAFETY: Resetting a handler to the default and raising a signal have
    // no memory safety requirements.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }

    // Not reached unless the signal is blocked.
    std::process::exit(128 + signal);
}
