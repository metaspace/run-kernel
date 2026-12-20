// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    command::{self, CheckExitCode, Command},
    config::{self, RunConfig, Serial},
    output::{errln, outln, Waiting},
    signal,
    terminal::TerminalGuard,
};
use anyhow::{anyhow, Context};
use std::{
    ffi::OsStr,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

type Result<T = ()> = anyhow::Result<T>;
const INITRD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/initrd.img"));

/// Number of ports to try when the ssh forward port is picked automatically.
const SSH_PORT_ATTEMPTS: u32 = 5;

/// Time to watch qemu for an early exit, e.g. due to a failed port bind.
const QEMU_STARTUP_GRACE: Duration = Duration::from_secs(1);

/// Message qemu prints when it fails to bind a `hostfwd` port.
const HOSTFWD_ERROR: &[u8] = b"Could not set up host forwarding rule";

/// Bytes of qemu stderr to keep for detecting startup errors.
const STDERR_SCAN_LIMIT: usize = 64 * 1024;

/// Builds the NixOS system and returns its store path.
///
/// The out link is placed in a private temporary directory, so that
/// concurrent instances in the same working directory do not race on
/// `./result`. The out link acts as a garbage collector root, so the
/// returned directory must be kept alive while the VM runs.
fn build_nixos_expression(config: &RunConfig) -> Result<(tempfile::TempDir, PathBuf)> {
    let flake = format!(
        "{}#nixosConfigurations.vm.config.system.build.toplevel",
        config.flake
    );
    let out_link_dir = tempfile::Builder::new().prefix("run-kernel-").tempdir()?;
    let out_link = out_link_dir.path().join("result");
    let mut nix = Command::new("nix")
        .arg("build")
        .arg("--out-link")
        .arg(&out_link)
        .arg(flake)
        .spawn()?;
    signal::wait_child(&mut nix)?.check_status()?;
    let build_dir = std::fs::read_link(&out_link)?;
    Ok((out_link_dir, build_dir))
}

pub(crate) fn run_kernel(config: &RunConfig) -> Result {
    // Dropped last, after all children have exited.
    let _terminal_guard = TerminalGuard::save();

    let (_out_link_dir, build_dir) =
        build_nixos_expression(config).context("Failed to build nixos expression")?;

    let virtio_daemons = config
        .shares_iter()?
        .into_iter()
        .map(|share| {
            let (tag, path) = share;
            let socket_path = virtiofs_get_socket_path(config, &path)?;
            let daemon = virtiofsd_cmd(config, tag.as_str(), &path)?
                .spawn()
                .context("Failed to spawn virtiofsd")?;
            Ok((daemon, socket_path))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut virtio_guard = drop_guard::guard(virtio_daemons, |daemons| {
        for (mut daemon, socket_path) in daemons {
            let _ = daemon.kill();
            let _ = daemon.wait();
            // virtiofsd also leaves a pid file next to the socket.
            let mut pid_file = socket_path.clone().into_os_string();
            pid_file.push(".pid");
            let _ = std::fs::remove_file(pid_file);
            let _ = std::fs::remove_file(socket_path);
        }
    });

    signal::sleep_checked(Duration::from_secs(1))?;

    // spawn() only catches exec failures; unshare/virtiofsd can still exit
    // shortly after (bad subid mapping, missing socket dir, ...). Poll each
    // child so we surface that instead of silently launching qemu against a
    // socket nobody is listening on.
    for (daemon, _) in virtio_guard.iter_mut() {
        if let Some(status) = daemon.try_wait()? {
            return Err(anyhow!(
                "virtiofsd/unshare exited before qemu launch: {status}"
            ));
        }
    }

    let mut initrd = tempfile::NamedTempFile::new()?;
    initrd.write_all(INITRD)?;
    let initrd_path = initrd.into_temp_path();

    let (qemu, ssh_port) = start_qemu(config, &build_dir, &initrd_path)?;
    let mut qemu_guard = drop_guard::guard(qemu, |mut qemu| {
        signal::stop_child(&mut qemu);
    });

    errln!("run-kernel: ssh port {ssh_port}");
    if let Some(ssh_port_file) = &config.ssh_port_file {
        write_ssh_port_file(Path::new(ssh_port_file), ssh_port)
            .with_context(|| format!("Failed to write ssh port to {ssh_port_file}"))?;
    }

    if config.serial == Serial::StdIO {
        signal::wait_child(&mut qemu_guard)?;
        return Ok(());
    }

    if config.ping_ssh || config.ssh {
        if let Err(e) = ping_vm_ssh(ssh_port) {
            return Err(e);
        }
    }

    if config.ssh {
        let mut command = vm_ssh_cmd(ssh_port);
        if let Some(ssh_command) = &config.ssh_command {
            command.arg(ssh_command);
        }
        signal::wait_child(&mut command.spawn()?)?;
        vm_ssh_shutdown(ssh_port).context("Failed to shut down VM via ssh")?;
    } else {
        signal::wait_child(&mut qemu_guard)?;
        return Ok(());
    }

    {
        let mut ok = false;
        for _ in 0..10 {
            if qemu_guard.try_wait()?.is_some() {
                ok = true;
                break;
            }
            signal::sleep_checked(Duration::from_millis(500))?;
        }
        if !ok {
            outln!("Qemu did not shut down, killing it");
            drop(qemu_guard);
        }
    }

    outln!("qemu terminated");

    drop(virtio_guard);

    Ok(())
}

/// Returns a TCP port on the loopback interface that is currently free.
///
/// The port is released before returning, so another process may grab it
/// before qemu binds it. [`start_qemu`] retries with a new port in that case.
fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("Failed to bind a port for ssh forwarding")?;
    Ok(listener.local_addr()?.port())
}

/// Copies `input` to `output` and reports whether qemu failed to set up a
/// `hostfwd` rule.
///
/// Only the first [`STDERR_SCAN_LIMIT`] bytes are scanned, as the error is
/// printed during startup.
fn forward_qemu_stderr(mut input: impl Read, mut output: impl Write) -> bool {
    let mut scanned = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = match input.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let _ = output.write_all(&chunk[..count]);
        let _ = output.flush();
        if scanned.len() < STDERR_SCAN_LIMIT {
            scanned.extend_from_slice(&chunk[..count]);
        }
    }
    scanned
        .windows(HOSTFWD_ERROR.len())
        .any(|window| window == HOSTFWD_ERROR)
}

/// Polls `qemu` for [`QEMU_STARTUP_GRACE`] and returns its exit status if it
/// exits within that time.
fn wait_qemu_startup(qemu: &mut Child) -> Result<Option<ExitStatus>> {
    let start = Instant::now();
    while start.elapsed() < QEMU_STARTUP_GRACE {
        if let Some(status) = qemu.try_wait()? {
            return Ok(Some(status));
        }
        signal::sleep_checked(Duration::from_millis(50))?;
    }
    Ok(None)
}

/// Starts qemu and returns the running process and the host port forwarded
/// to the ssh port of the guest.
///
/// If `config.ssh_port` is 0, a free port is picked. Should qemu fail to bind
/// it because another process took it in the meantime, a new port is picked
/// and qemu is started again, up to [`SSH_PORT_ATTEMPTS`] times.
fn start_qemu(config: &RunConfig, build_dir: &Path, initrd_path: &Path) -> Result<(Child, u16)> {
    let automatic_port = config.ssh_port == 0;
    let attempts = if automatic_port { SSH_PORT_ATTEMPTS } else { 1 };

    for attempt in 1..=attempts {
        let ssh_port = if automatic_port {
            pick_free_port()?
        } else {
            config.ssh_port
        };

        let mut command = qemu_cmd(config, ssh_port, build_dir, initrd_path)?;
        command.stderr(Stdio::piped());
        let mut qemu = command.spawn().context("Failed to start qemu")?;
        let qemu_stderr = qemu.stderr.take().expect("qemu stderr is piped");
        let forwarder =
            thread::spawn(move || forward_qemu_stderr(qemu_stderr, Waiting(std::io::stderr())));

        let status = match wait_qemu_startup(&mut qemu) {
            Ok(None) => return Ok((qemu, ssh_port)),
            Ok(Some(status)) => status,
            Err(error) => {
                signal::stop_child(&mut qemu);
                return Err(error);
            }
        };

        if status.success() {
            return Ok((qemu, ssh_port));
        }

        let hostfwd_failed = forwarder.join().unwrap_or(false);
        if hostfwd_failed && attempt < attempts {
            errln!("run-kernel: ssh port {ssh_port} is in use, retrying with another port");
            continue;
        }

        return Err(anyhow!("qemu exited during startup: {status}"));
    }

    unreachable!("the last attempt always returns")
}

/// Writes `ssh_port` to `path`.
///
/// The file is replaced atomically, so readers never see partial content.
fn write_ssh_port_file(path: &Path, ssh_port: u16) -> Result {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(file, "{ssh_port}")?;
    file.persist(path)?;
    Ok(())
}

/// Returns the path of the virtiofsd socket for the share at `path`.
///
/// The name includes the process id, so that several instances can share
/// the same directory at the same time.
fn virtiofs_get_socket_path(config: &RunConfig, path: &Path) -> Result<PathBuf> {
    let mut socket_path = PathBuf::from(&config.virtiofsd_socket_dir);
    let path = std::path::absolute(std::fs::canonicalize(path)?)?;
    socket_path.push(format!(
        "{}{}",
        std::process::id(),
        path.as_os_str().to_string_lossy().replace('/', "_")
    ));
    Ok(socket_path)
}

fn virtiofsd_cmd(config: &RunConfig, tag: &str, path: &Path) -> Result<Command> {
    let socket_path = virtiofs_get_socket_path(config, path)?;
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--mount",
            "--map-auto",
            "--map-root-user",
            "--",
            &config.virtiofsd,
        ])
        .arg("--socket-path")
        .arg(socket_path)
        .arg("--tag")
        .arg(tag)
        .arg("--shared-dir")
        .arg(path)
        .arg("--sandbox=none");

    Ok(command)
}

fn vm_ssh_cmd(ssh_port: u16) -> Command {
    let mut command = Command::new("ssh");

    command.args(["-l", "root", "-p", &ssh_port.to_string()]);
    command.args([
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "StrictHostKeyChecking=off",
        "localhost",
    ]);

    command
}

fn ping_vm_ssh(ssh_port: u16) -> Result<()> {
    let mut ping_ok = false;
    for _ in 0..10 {
        let mut command = vm_ssh_cmd(ssh_port);
        command.arg("true");
        let exit_code = signal::wait_child(&mut command.spawn()?)?
            .code()
            .ok_or(anyhow!("Failed to get exit status of ssh ping process"))?;
        if exit_code == 0 {
            ping_ok = true;
            break;
        }
        signal::sleep_checked(Duration::from_millis(300))?;
    }

    if !ping_ok {
        return Err(anyhow!("Failed to ping VM"));
    }

    Ok(())
}

fn vm_ssh_shutdown(ssh_port: u16) -> Result<()> {
    let mut command = vm_ssh_cmd(ssh_port);
    command.arg("poweroff");
    // ssh will return nonzero exit status when connection is dropped
    signal::wait_child(&mut command.spawn()?)?;
    Ok(())
}

fn qemu_virtiofs_args_one(
    config: &RunConfig,
    tag: &str,
    path: &Path,
) -> Result<impl IntoIterator<Item = impl AsRef<str>>> {
    let socket_path = virtiofs_get_socket_path(config, path)?;

    Ok(vec![
        format!("-chardev"),
        format!(
            "socket,id=virtiofs-{tag},path={}",
            socket_path.to_string_lossy()
        ),
        format!("-device"),
        format!("vhost-user-fs-pci,queue-size=1024,chardev=virtiofs-{tag},tag={tag}"),
    ])
}

fn qemu_virtiofs_args_all(config: &RunConfig) -> Result<impl Iterator<Item = impl AsRef<OsStr>>> {
    let mut args = Vec::new();

    for (tag, path) in config.shares_iter()? {
        args.extend(
            qemu_virtiofs_args_one(config, tag.as_str(), &path)?
                .into_iter()
                .map(|s| s.as_ref().to_owned()),
        );
    }

    args.push("-object".to_owned());
    args.push(format!(
        "memory-backend-file,id=mem,size={}G,mem-path=/dev/shm,share=on",
        config.memory_gib
    ));
    args.extend(["-numa".to_owned(), "node,memdev=mem".to_owned()]);

    Ok(args.into_iter())
}

fn qemu_args<'a>(
    command: &'a mut Command,
    config: &RunConfig,
    ssh_port: u16,
    build_dir: &Path,
    initrd_path: impl AsRef<Path>,
) -> Result<&'a mut Command> {
    command::qemu_base_args(command, config).args([
        "-name",
        "kernel-test,debug-threads=on",
        "-nic",
        &format!("user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-smp",
        &format!("{}", config.smp),
    ]);

    if config.debug {
        command.args(["-s", "-S"]);
    }

    match config.serial {
        Serial::Telnet => command.args(["-serial", "telnet:localhost:4000,server"]),
        Serial::Log => command.args([
            "-chardev",
            "stdio,id=char0,mux=on,logfile=console.log",
            "-mon",
            "chardev=char0",
            "-serial",
            "chardev:char0",
        ]),
        Serial::Disconnected | Serial::StdIO => command.args(["-serial", "mon:stdio"]),
    };

    command.args(qemu_virtiofs_args_all(config)?);
    command.arg("-initrd").arg(initrd_path.as_ref());

    //let mut root_port = 3;
    // TODO: drives

    match config.boot {
        config::Boot::Direct => {
            command.args(["-kernel", &config.kernel, "-append"]);

            let console = if cfg!(target_arch = "aarch64") {
                "ttyAMA0"
            } else {
                "ttyS0"
            };
            let mut kernel_args = format!(
                "console={console} nokaslr rdinit=/init init={}/init",
                build_dir.to_string_lossy()
            );
            if let Some(args) = &config.kernel_extra_args {
                kernel_args += " ";
                kernel_args += args;
            }
            command.arg(kernel_args);
        }
    }

    command.args(&config.qemu_extra_args);
    Ok(command)
}

fn qemu_cmd(
    config: &RunConfig,
    ssh_port: u16,
    build_dir: &Path,
    initrd_path: impl AsRef<Path>,
) -> Result<Command> {
    let mut command = Command::new(&config.qemu);
    qemu_args(&mut command, config, ssh_port, build_dir, initrd_path)?;
    if config.serial != Serial::StdIO {
        command.stdin(Stdio::null());
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picked_port_is_free() {
        let port = pick_free_port().unwrap();
        assert_ne!(port, 0);
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    }

    #[test]
    fn ssh_port_file_contains_port() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("port");
        write_ssh_port_file(&path, 1234).unwrap();
        write_ssh_port_file(&path, 4321).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4321\n");
    }

    #[test]
    fn forward_detects_hostfwd_error() {
        let message = b"qemu-system-x86_64: -nic user,hostfwd=tcp:127.0.0.1:1-:22: \
Could not set up host forwarding rule 'tcp:127.0.0.1:1-:22'\n";
        let mut output = Vec::new();
        assert!(forward_qemu_stderr(&message[..], &mut output));
        assert_eq!(output, message);
    }

    #[test]
    fn forward_ignores_other_errors() {
        let message = b"qemu-system-x86_64: failed to initialize kvm\n";
        let mut output = Vec::new();
        assert!(!forward_qemu_stderr(&message[..], &mut output));
        assert_eq!(output, message);
    }
}
