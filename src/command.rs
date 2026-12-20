// SPDX-License-Identifier: GPL-3.0-only

use anyhow::{anyhow, Result};
use static_assertions::assert_cfg;
use std::{io, os::unix::process::CommandExt, process};

use crate::{config::RunConfig, output::outln};

pub(crate) struct Command {
    command: process::Command,
}

impl Command {
    /// Creates a command that is terminated when run-kernel exits.
    ///
    /// See [`terminate_with_parent`] for details.
    pub(crate) fn new(cmd: &str) -> Self {
        let mut command = process::Command::new(cmd);
        let parent = process::id();
        // SAFETY: `terminate_with_parent` only calls async-signal-safe
        // functions and does not allocate.
        unsafe {
            command.pre_exec(move || terminate_with_parent(parent));
        }
        Self { command }
    }

    pub(crate) fn spawn(&mut self) -> std::io::Result<process::Child> {
        outln!("Running command: {:?}", &self.command);
        self.command.spawn()
    }
}

/// Asks the kernel to send `SIGTERM` to the calling process when its parent
/// exits.
///
/// Runs in the child between `fork` and `exec`. `parent` is the process id
/// of run-kernel, read before the fork.
///
/// The signal is sent when the thread that forked the child exits, not the
/// process, so children must be spawned from a thread that lives as long as
/// run-kernel, such as the main thread. The setting survives `exec`, unless
/// the new program is setuid, setgid or has file capabilities. None of the
/// programs started by run-kernel is. `unshare` execs `virtiofsd` in place
/// and only runs the setuid `newuidmap` and `newgidmap` helpers in short
/// lived children of its own.
///
/// `SIGTERM` rather than `SIGKILL` lets `qemu` and `ssh` restore the terminal
/// settings before they exit.
fn terminate_with_parent(parent: u32) -> io::Result<()> {
    // SAFETY: `prctl` with `PR_SET_PDEATHSIG` takes a signal number and has
    // no memory safety requirements.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // If the parent exited before `prctl`, the signal was never sent and the
    // child was reparented. Fail the spawn instead of running unattended.
    // SAFETY: `getppid` has no safety requirements.
    if unsafe { libc::getppid() } as u32 != parent {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }

    Ok(())
}

pub(crate) trait CheckExitCode {
    fn check_status(&self) -> Result<()>;
}

impl CheckExitCode for process::ExitStatus {
    fn check_status(&self) -> Result<()> {
        if self.success() {
            Ok(())
        } else {
            Err(anyhow!("Process failed"))
        }
    }
}

impl std::ops::Deref for Command {
    type Target = process::Command;

    fn deref(&self) -> &Self::Target {
        &self.command
    }
}

impl std::ops::DerefMut for Command {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.command
    }
}

pub(crate) fn qemu_base_args<'a>(command: &'a mut Command, config: &RunConfig) -> &'a mut Command {
    assert_cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));

    command.args([
        "-nographic",
        "-cpu",
        "host",
        "-m",
        &format!("{}G", config.memory_gib),
    ]);

    if cfg!(target_os = "linux") {
        command.args(["-accel", "kvm"]);
    }
    if cfg!(target_os = "macos") {
        command.args(["-accel", "hvf"]);
    }
    if cfg!(target_arch = "aarch64") {
        command.args(["-machine", "virt"]);
    } else if cfg!(target_arch = "x86_64") {
        command.args(["-machine", "q35"]);
    }

    command
}
