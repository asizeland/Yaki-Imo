# SoupOS installation media

The SoupOS installer ISO is a self-contained x86_64 UEFI test installation
environment. The live system is a pinned NixOS appliance; the system it installs
is SoupOS. It embeds the verified stage 3 archive, so the base system is not
downloaded during installation. Package source downloads still require network
access unless they are already cached.

The installer deliberately does not implement automatic whole-disk
partitioning. It installs onto existing root and EFI partitions, formats only
the root after explicit confirmation, and never formats the EFI partition.
Physical-machine installation remains subject to hardware and firmware testing.

## Build the ISO

From the main yakimo-stage3 checkout:

```sh
sh ../soupos-installer/build-installer.sh
```

The script uses the existing stage 3 archive at:

```text
../soupos-installer/out/yakimo-stage3-0.1.0-x86_64.tar.xz
```

If that file is absent, the script downloads it from the `Yakimo` release in
`asizeland/yakimo-stage3`. It must match this SHA-256 before the build starts:

```text
c14c5fcdd4323b4c9c3b3a80f35d72d305160182994e1f5af901bc7c930ebef9
```

The generated files are:

```text
../soupos-installer/out/yakimo-installer-0.1.0-x86_64.iso
../soupos-installer/out/yakimo-installer-0.1.0-x86_64.iso.sha256
```

Verify the ISO:

```sh
(cd image/out && sha256sum -c yakimo-installer-0.1.0-x86_64.iso.sha256)
```

The build needs an x86_64 Nix host, at least 8 GiB of free workspace, and network
access for Nix dependencies. It does not require Docker.

## Write the ISO to a USB device

Writing the ISO erases the selected **whole USB device**. Identify it carefully
and back up anything you need:

```sh
lsblk -o NAME,PATH,SIZE,TYPE,FSTYPE,LABEL,UUID,MOUNTPOINTS,MODEL
```

Unmount any mounted partitions belonging to the intended USB device. Then write
to the **whole device**, not one of its partitions:

```sh
sudo dd if=../soupos-installer/out/yakimo-installer-0.1.0-x86_64.iso \
    of=/dev/disk/by-id/CHANGE_ME_WHOLE_USB_DEVICE \
    bs=4M status=progress conv=fsync
```

Do not copy this command with the placeholder unchanged. Do not select the disk
containing the running system or the intended SoupOS installation.

## Boot and prepare partitions

Boot the USB through the machine's UEFI boot menu. The current ISO does not
provide Secure Boot signing, so Secure Boot may need to be disabled in firmware.

At the live prompt, inspect the disks:

```sh
lsblk -o NAME,PATH,SIZE,TYPE,FSTYPE,LABEL,UUID,MOUNTPOINTS,MODEL
```

The installer needs:

- An ext4 root partition, or an empty partition that may be formatted as ext4.
- An existing FAT32 EFI system partition.

The interactive installer offers `cfdisk` for partition-table editing. Create a
new EFI partition only when the disk deliberately has no EFI partition you need
to preserve. A new, empty EFI partition must be formatted explicitly:

```sh
sudo mkfs.vfat -F 32 /dev/CHANGE_ME_NEW_EFI_PARTITION
```

Never run that command on an existing EFI partition containing another operating
system's boot files.

## Run the guided installer

Start the installer:

```sh
sudo yakimo-install
```

It lists the selected devices and the exact operations before asking for `YES`
in capital letters. By default, the root filesystem must already be empty. To
allow the guided installer to erase and format the selected root partition, use:

```sh
sudo yakimo-install --format-root
```

The installer then:

1. Verifies the embedded stage 3 SHA-256 and extracts it.
2. Mounts the required kernel interfaces and creates a fresh target `/run`.
3. Tests user namespaces and Bubblewrap instead of disabling the sandbox.
4. Installs `linux` and `wireless-regdb` through the explicit local recipe tree.
5. Configures root and EFI UUIDs in fstab, plus hostname and hosts.
6. Installs GRUB under EFI ID `SoupOS` without formatting the EFI partition or
   deleting other operating systems' EFI entries.

Firmware implementations differ in how they present a newly created entry.
Check the UEFI boot menu and retain the previous operating system's entry as a
recovery route.

The kernel build can take a long time. Network access is required for source
archives not already present in the package cache.

## Explicit and resume modes

For an already reviewed command-line plan, specify both partitions:

```sh
sudo yakimo-install \
    --root /dev/disk/by-id/CHANGE_ME_ROOT_PARTITION \
    --efi /dev/disk/by-id/CHANGE_ME_EFI_PARTITION \
    --hostname yakimo-test \
    --format-root --yes
```

`--yes` accepts the displayed plan and `--format-root` erases the root
partition. The EFI partition is never formatted.

After a failed installation that reached successful stage 3 extraction, resume
without formatting or extracting again:

```sh
sudo yakimo-install \
    --root /dev/disk/by-id/CHANGE_ME_ROOT_PARTITION \
    --efi /dev/disk/by-id/CHANGE_ME_EFI_PARTITION \
    --hostname yakimo-test \
    --resume --yes
```

Do not use `--resume` to conceal an incomplete extraction or to install over an
unrelated populated system. When uncertain, inspect the target or restart with
a deliberately formatted root.

## QEMU testing

Boot the ISO with a persistent 40 GiB sparse test disk:

```sh
sh ../soupos-installer/run-installer.sh
```

Boot that disk after installation without the ISO:

```sh
sh ../soupos-installer/run-installer.sh --installed
```

Run the automated UEFI install-and-reboot test:

```sh
sh ../soupos-installer/verify-installer.sh
```

The test partitions only its virtual disk. Its disk, UEFI variables, and log are
kept for diagnosis:

```text
live/.build/installer/yakimo-installer-test.raw
live/.build/installer/yakimo-installer-test.raw.ovmf-vars.fd
../soupos-installer/out/installer-qemu.log
```

A successful full test ends with `YAKIMO_INSTALLER_E2E_OK`. Do not interpret a
Nix ISO build alone as a successful installation test.

## Security and current limits

The installed stage 3 configuration starts passwordless root consoles on tty1
and ttyS0. Use it only for isolated testing. Install and configure a real login
stack before production, multi-user, or untrusted use.

The first installer supports x86_64 UEFI and ext4 root only. It does not yet
provide BIOS boot, automatic whole-disk partitioning, initramfs generation,
early microcode setup, Secure Boot signing, or a production account setup.
Physical storage and other hardware may require kernel configuration changes.
