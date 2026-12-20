# `run-kernel` - a tool for booting Linux in qemu

`run-kernel` is a tool that boots a Linux kernel into a NixOS userland in
`qemu`. It is useful when hacking on the Linux kernel.

`run-kernel` creates an ephemeral VM instance without any disk images. It does
this by mapping the nix store into the virtual machine with virtiofs. For state
and file transfer, additional directories can be mounted over virtiofs in
read/write mode. To do so, use the `--share` option and modify your NixOS
configuration to mount the file system, or mount it manually. See [this
example](examples/configuration.nix) for details.

# Install

## `cargo`

```shell
cargo install --git https://github.com/metaspace/run-kernel
```

## `nix`

```shell
nix run github:metaspace/run-kernel <args>
```

# Configuration

Configuration is collected from (in?)sane defaults, a configuration file and
command line arguments. See [run-kernel.cfg](run-kernel.cfg) for a sample
configuration file with default values.

**NOTE**: The path of the derivation to boot is currently hard coded to `vm`,
meaning that the following flake path will be built:
`<url>#nixosConfigurations.vm.config.system.build.toplevel`.

# Example Usage

Sart a VM, attach to VM via stdio and share current
directory with VM via `virtiofs`:

```shell
mkdir nixos
cp <path/to/run/kernel/src>/examples/* nixos/
run-kernel --serial=stdio --share=share:./ --flake=./nixos --kernel=<path/to/your/kernel>
```

# SSH access

`run-kernel` forwards a TCP port on `127.0.0.1` of the host to port 22 of the
VM. The `--ssh`, `--ssh_command` and `--ping_ssh` options use this port to
reach the VM.

By default (`--ssh_port=0`), a free port is picked for each run, so several
VMs can run on the same host at the same time. Should another process grab the
port before `qemu` binds it, `run-kernel` picks a new port and starts `qemu`
again, up to 5 times. Use `--ssh_port=<port>` to use a fixed port instead. In
that case `run-kernel` fails if the port is in use.

Once `qemu` has started, `run-kernel` prints the port to stderr:

```text
run-kernel: ssh port 34567
```

Tools that need the port can pass `--ssh_port_file=<path>`. `run-kernel` then
writes the port number, followed by a newline, to `<path>` once `qemu` has
started and before the guest has booted. The file is replaced atomically and
is left in place when the VM exits. To connect manually:

```shell
ssh -p "$(cat <path>)" -l root -o UserKnownHostsFile=/dev/null -o StrictHostKeyChecking=off localhost
```

# Stopping a VM

A VM never outlives `run-kernel`. On `SIGTERM`, `SIGINT` or `SIGHUP`,
`run-kernel` stops `qemu`, `virtiofsd` and any `ssh` or `nix` process it
started, removes the `virtiofsd` sockets and temporary files, and then exits
by the same signal. If `run-kernel` is killed with `SIGKILL`, the kernel sends
`SIGTERM` to its children instead. In that case the `virtiofsd` pid files in
the socket directory and the temporary files are left behind.

With `--serial=stdio`, the terminal is in raw mode while `qemu` runs, so
Ctrl-C goes to the guest. Press Ctrl-A x to quit `qemu`.

# Requirements

 - cargo (build-time only)
 - virtiofsd
 - qemu
 - util-linux (for `unshare`; ≥ 2.39 for `--map-auto`)
 - uidmap (provides `newuidmap`/`newgidmap`, required by `unshare --map-auto`;
   must be installed setuid-root by the host — not wrapped into the package)
 - entries in `/etc/subuid` and `/etc/subgid` for the invoking user
 - openssh (for the `ssh` client used to talk to the VM)
 - nix

## Kernel configuration

The following configuration options can be used to boot NixOS with `run-kernel`.
The set is not minimal, as it includes configuration for virtio-blk and ext4.

Eventually I hope to be able to add configuration validation or augmentation to
`run-kernel`, so that it is easy to update a kernel configuration to work with
`run-kernel`.

```text
# kvm guest
CONFIG_HYPERVISOR_GUEST=y
CONFIG_PARAVIRT=y
CONFIG_KVM_GUEST=y
CONFIG_PVH=y
CONFIG_SERIAL_EARLYCON=y
CONFIG_SERIAL_8250=y
CONFIG_SERIAL_8250_CONSOLE=y

CONFIG_NR_CPUS=8
CONFIG_ACPI=y
CONFIG_ACPI_PROCESSOR=y

# NixOS
CONFIG_TMPFS=y
CONFIG_TMPFS_POSIX_ACL=y
CONFIG_DEVTMPFS=y
CONFIG_CGROUPS=y
CONFIG_NET=y
CONFIG_UNIX=y
CONFIG_INET=y
CONFIG_IPV6=y
CONFIG_PACKET=y
CONFIG_NETFILTER=y

CONFIG_VFAT_FS=y
CONFIG_NLS=y
CONFIG_NLS_DEFAULT="utf8"
CONFIG_NLS_CODEPAGE_437=y
CONFIG_NLS_ISO8859_1=y

CONFIG_EXT4_FS=y

CONFIG_FSNOTIFY=y
CONFIG_DNOTIFY=y
CONFIG_INOTIFY_USER=y

# virtio-network
CONFIG_PCI=y
CONFIG_PCI_MSI=y
CONFIG_VIRTIO_MENU=y
CONFIG_VIRTIO=y
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_NET=y
CONFIG_NETDEVICES=y
CONFIG_NET_CORE=y

# virtio-blk
CONFIG_PCI=y
CONFIG_PCI_MSI=y
CONFIG_BLK_DEV=y
CONFIG_VIRTIO_MENU=y
CONFIG_VIRTIO=y
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_BLK=y

# vritio-fs
CONFIG_MEMORY_HOTPLUG=y
CONFIG_MEMORY_HOTREMOVE=y
CONFIG_FUSE_FS=y
CONFIG_PCI=y
CONFIG_PCI_MSI=y
CONFIG_VIRTIO_MENU=y
CONFIG_VIRTIO=y
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_FS=y
CONFIG_DAX=y
CONFIG_FS_DAX=y
CONFIG_ZONE_DEVICE=y

# initramfs support
CONFIG_BLK_DEV_INITRD=y
CONFIG_INITRAMFS_SOURCE=""
CONFIG_RD_ZSTD=y
CONFIG_ZSTD_COMMON=y
CONFIG_ZSTD_DECOMPRESS=y
CONFIG_DECOMPRESS_ZSTD=y
```

# License

[GPL 3.0](COPYING)

