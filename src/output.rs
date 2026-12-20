// SPDX-License-Identifier: GPL-3.0-only

//! Printing that survives a non-blocking terminal.
//!
//! `qemu` sets `O_NONBLOCK` on its stdio. When stdio of run-kernel is a
//! terminal, `qemu` inherits the same open file descriptions, so the flag
//! also applies to run-kernel, and a write to a full terminal fails with
//! `EAGAIN`. `println!` and `eprintln!` panic on that. The functions here
//! wait for the terminal to accept more data instead, and ignore other
//! errors, such as `EIO` after a hangup.

use std::{
    fmt,
    fs::File,
    io::{self, ErrorKind, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

/// Prints a line to stdout. See the module documentation.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::output::write_line(std::io::stdout(), format_args!($($arg)*))
    };
}

/// Prints a line to stderr. See the module documentation.
macro_rules! errln {
    ($($arg:tt)*) => {
        $crate::output::write_line(std::io::stderr(), format_args!($($arg)*))
    };
}

pub(crate) use {errln, outln};

/// Writes `args` and a newline to `output`, ignoring errors.
///
/// Bypasses the buffer of `output`. All output of run-kernel goes through
/// this function or is line buffered, so the buffer is empty.
pub(crate) fn write_line(output: impl AsFd, args: fmt::Arguments<'_>) {
    let line = format!("{args}\n");
    if let Ok(fd) = output.as_fd().try_clone_to_owned() {
        let _ = write_all_waiting(&mut File::from(fd), line.as_bytes());
    }
}

/// Writes all of `buffer` to `output`, waiting while `output` would block.
pub(crate) fn write_all_waiting(
    output: &mut (impl Write + AsFd),
    mut buffer: &[u8],
) -> io::Result<()> {
    while !buffer.is_empty() {
        match output.write(buffer) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(count) => buffer = &buffer[count..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => wait_writable(output.as_fd()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Waits until `fd` can be written to.
fn wait_writable(fd: BorrowedFd<'_>) {
    let mut poll_fd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `poll_fd` is valid for reads and writes, and the count is 1.
    // Errors are ignored, as the following write reports them.
    unsafe { libc::poll(&mut poll_fd, 1, -1) };
}

/// A writer that waits while the wrapped writer would block.
pub(crate) struct Waiting<T>(pub(crate) T);

impl<T: Write + AsFd> Write for Waiting<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        write_all_waiting(&mut self.0, buffer)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
