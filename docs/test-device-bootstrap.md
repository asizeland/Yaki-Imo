# SoupOS test-machine installation: stage 3 only

This is the runbook for the first physical test machine. It describes one
installation method only: extract the stage 3 archive from another Linux
system, enter it through a private mount namespace, install the kernel, and add
a boot entry. The older source-bootstrap and container-bootstrap routes are
intentionally not part of this procedure.

## 1. Locate the stage 3 release

The stage 3 archive and its SHA-256 file are published as release assets at:

```text
https://github.com/asizeland/yakimo-stage3/releases/tag/Yakimo
```

The direct download commands below require this release and its assets to be
publicly accessible.

The archive contains 67 installed packages, the static `pkg` executable, the
package store and database, the installed recipe tree, a base userspace, a
compiler toolchain, Git, networking, SysVinit, and OpenRC. It does not contain a
kernel or bootloader. Those are installed or configured below.

The archive passed extraction, package-installation, and QEMU boot tests. The
ASUS test machine has also booted it into a root console. Networking and the
full package install/undo checks are not yet verified on physical hardware.
This is a published test artifact, not a production installation release.

## 2. Prepare another Linux system and download stage 3

Boot either the machine's existing Linux installation or another
distribution's live USB. A SoupOS ISO is not required. The environment must
provide network access, curl, standard disk and archive tools, and working
`unshare`, mount-namespace, and `pivot_root` support. The physical route below
was exercised from a Mint live environment. Other distributions can work, but
their namespace and security-policy behavior may differ.

Back up data you cannot replace. Partitioning and formatting can destroy data.
Keep the existing operating system and its boot entry available as a recovery
route.

Start one root shell and use it for all host-side commands:

```sh
sudo -i
```

Create a directory for the downloaded release files:

```sh
mkdir -p /tmp/yakimo-stage3
cd /tmp/yakimo-stage3
```

Download the archive:

```sh
curl -fL --retry 3 -O https://github.com/asizeland/yakimo-stage3/releases/download/Yakimo/yakimo-stage3-0.1.0-x86_64.tar.xz
```

Download its SHA-256 file:

```sh
curl -fL --retry 3 -O https://github.com/asizeland/yakimo-stage3/releases/download/Yakimo/yakimo-stage3-0.1.0-x86_64.tar.xz.sha256
```

Set the archive and target mount paths:

```sh
export STAGE3=/tmp/yakimo-stage3/yakimo-stage3-0.1.0-x86_64.tar.xz
export PKG_ROOT=/mnt/yakimo
```

Verify that both release files exist:

```sh
test -s "$STAGE3"
test -s "$STAGE3.sha256"
```

Verify the archive before writing anything to the target:

```sh
(cd "$(dirname "$STAGE3")" && sha256sum -c "$(basename "$STAGE3").sha256")
```

Do not continue unless the checksum command reports `OK`.

## 3. Identify the disk and existing boot layout

Inspect the machine before selecting a partition:

```sh
lsblk -o NAME,PATH,SIZE,FSTYPE,FSVER,LABEL,UUID,MOUNTPOINTS,MODEL
findmnt /
findmnt /boot/efi
ls -l /dev/disk/by-id/
```

For a UEFI installation, confirm that the live or installed system booted in
UEFI mode:

```sh
ls -d /sys/firmware/efi
```

Distinguish the **whole disk** from its **partitions**. For example,
`/dev/nvme0n1` is a disk and `/dev/nvme0n1p3` is a partition. The partition
editor operates on the whole disk; formatting and mounting operate on the new
partition.

Do not format the existing root, EFI, home, recovery, or swap partition. Reuse
the existing EFI system partition and bootloader. Device names can change
between an installed system and a live USB, so use the names reported now.

## 4. Create the SoupOS root partition

Use an existing disposable partition or unallocated space on the intended disk.
A 100 GiB or larger ext4 partition is a practical test layout. A separate
`/boot`, `/home`, or swap partition is not required.

If a suitable disposable partition already exists, skip ahead to the
`export TARGET_ROOT=...` command below. Otherwise, open `fdisk` on the **whole
disk**:

```sh
fdisk /dev/disk/by-id/CHANGE_ME_WHOLE_DISK
```

Inside `fdisk`:

1. Enter `p`. Check the disk model, size, partitions, and free space. Enter `q`
   to leave without saving if anything is wrong.
2. Enter `n` to create a partition in the intended unallocated space.
3. Accept the proposed partition number and first sector only if they refer to
   that free area. For the last sector, enter a size such as `+100G`, or accept
   the default to use the remaining free space.
4. If asked for a partition type, choose `Linux filesystem`. Do not choose EFI,
   swap, or RAID.
5. Enter `p` again. Confirm that every existing partition remains and that only
   the intended partition will be added.
6. Enter `w` to save the partition table. This is the operation that writes the
   changes.

Return to the shell and ask the kernel to reread the table:

```sh
partprobe /dev/disk/by-id/CHANGE_ME_WHOLE_DISK
```

Identify the new partition:

```sh
lsblk -o NAME,PATH,SIZE,FSTYPE,LABEL,UUID,MOUNTPOINTS,MODEL
ls -l /dev/disk/by-id/
```

If the kernel cannot reread the table because another partition on that disk is
in use, reboot and identify the partition again. Do not continue with stale
device information.

Set `TARGET_ROOT` to the **new partition**, not the whole disk:

```sh
export TARGET_ROOT=/dev/disk/by-id/CHANGE_ME_ROOT_PARTITION
```

Check the selected partition:

```sh
lsblk -f "$TARGET_ROOT"
findmnt --source "$TARGET_ROOT"
```

`findmnt --source` should print nothing. Stop if the target is mounted or used
as swap. Unmount or disable it only after confirming that it is the disposable
SoupOS partition.

## 5. Format and mount the target

The next command permanently erases `TARGET_ROOT`. Recheck the previous output
before running it:

```sh
mkfs.ext4 -L soupos "$TARGET_ROOT"
```

Create the mount point:

```sh
mkdir -p "$PKG_ROOT"
```

Mount only the new SoupOS partition:

```sh
mount "$TARGET_ROOT" "$PKG_ROOT"
```

Verify the mount and record its resolved device path, filesystem UUID, and
partition UUID. GRUB uses the filesystem UUID to find its files. The tested
physical boot entry uses the resolved device path as the kernel's root device:

```sh
findmnt "$PKG_ROOT"
export ROOT_DEVICE=$(readlink -f "$TARGET_ROOT")
export ROOT_UUID=$(blkid -s UUID -o value "$TARGET_ROOT")
export ROOT_PARTUUID=$(blkid -s PARTUUID -o value "$TARGET_ROOT")
printf 'ROOT_DEVICE=%s\nROOT_UUID=%s\nROOT_PARTUUID=%s\n' \
    "$ROOT_DEVICE" "$ROOT_UUID" "$ROOT_PARTUUID"
test -n "$ROOT_DEVICE"
test -n "$ROOT_UUID"
test -n "$ROOT_PARTUUID"
```

Do not continue unless `findmnt` shows the intended partition at `/mnt/yakimo`.

## 6. Extract the stage 3 archive

Extract the verified archive with numeric ownership preserved:

```sh
tar --numeric-owner -xJf "$STAGE3" -C "$PKG_ROOT"
```

Check that the package manager and base system are present:

```sh
test -x "$PKG_ROOT/usr/bin/pkg"
test -x "$PKG_ROOT/usr/bin/bash"
test -d "$PKG_ROOT/var/lib/pkg/recipes"
```

No host-side Cargo build, package build, or `PKG` variable is needed. The
archive's own recipe snapshot is sufficient for its original package set;
section 8 explains how to select a current ports checkout for newer fixes.

## 7. Mount the filesystems required by the target

Mount proc:

```sh
mount -t proc proc "$PKG_ROOT/proc"
```

Bind sys recursively and prevent mount events from propagating back:

```sh
mount --rbind /sys "$PKG_ROOT/sys"
mount --make-rslave "$PKG_ROOT/sys"
```

Bind dev recursively, including devpts, and prevent propagation back:

```sh
mount --rbind /dev "$PKG_ROOT/dev"
mount --make-rslave "$PKG_ROOT/dev"
```

Provide a temporary runtime filesystem:

```sh
mount -t tmpfs tmpfs "$PKG_ROOT/run"
```

Copy the host's DNS configuration so source downloads work in the target:

```sh
cp -L /etc/resolv.conf "$PKG_ROOT/etc/resolv.conf"
```

## 8. Enter the target and install its kernel

Use a private mount namespace and `pivot_root`, not plain `chroot`. On the
physical test machine, plain `chroot` prevented Bubblewrap from creating its
user namespace even though `unshare -U true` worked on the host. Run these
commands one at a time from the host root shell:

```sh
unshare -m /bin/bash
mount --make-rprivate /
cd "$PKG_ROOT"
mkdir -p mnt/host
pivot_root . mnt/host
cd /
unset PKG_ROOT STAGE3 TARGET_ROOT
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
exec /usr/bin/bash --login
```

The old live environment is visible at `/mnt/host` only inside this private
namespace. Do not install packages into it or modify its files. The following
commands run **inside the SoupOS target**.

Check the extracted package database, installed files, and build sandbox:

```sh
pkg db check
pkg check
bwrap --unshare-user --ro-bind / / /bin/true
```

Stop if the Bubblewrap check fails. Do not disable Yakimo's sandbox.

The archive includes its recipe tree at `/var/lib/pkg/recipes`. Select that
snapshot explicitly so package builds do not require a synchronized repository
manifest. Install the kernel and wireless regulatory database:

```sh
pkg install -y --recipe-tree /var/lib/pkg/recipes linux wireless-regdb
```

The published archive's recipe snapshot predates the Intel Wi-Fi fixes. To use
the current recipes, clone the ports repository and select it explicitly:

```sh
git clone https://github.com/asizeland/ports.git /usr/src/ports
pkg install -y --recipe-tree /usr/src/ports linux wireless-regdb intel-wifi-firmware
```

For Intel AX211 hardware, also ensure the compatibility links exist. They are
needed by the original stage 3 snapshot. The current `base-files` recipe adds
them and has passed clean build, activation, and resolution checks:

```sh
ls -ld /lib/modules /lib/firmware
```

If either path is reported missing, create only the missing link:

```sh
ln -s ../usr/lib/modules /lib/modules
ln -s ../usr/lib/firmware /lib/firmware
```

Do not replace an existing directory or link blindly.

Register the kernel modules:

```sh
depmod -b /usr -a 6.19.14-yakimo
```

Verify the kernel files:

```sh
test -s /boot/vmlinuz-6.19.14-yakimo
test -s /boot/config-6.19.14-yakimo
```

## 9. Configure the installed system

Remain inside the target. Write the real root filesystem UUID recorded on the
host to `/etc/fstab`:

```sh
printf 'UUID=%s  /  ext4  rw,relatime  0  1\n' "$ROOT_UUID" > /etc/fstab
```

Check the resulting file:

```sh
cat /etc/fstab
```

Set the test hostname:

```sh
printf 'soupos-test\n' > /etc/hostname
```

Set the matching local host entries:

```sh
cat > /etc/hosts <<'EOF'
127.0.0.1 localhost soupos-test
::1 localhost soupos-test
EOF
```

The supplied configuration starts SysVinit, OpenRC, eudev, D-Bus, and
NetworkManager. It also starts passwordless root consoles on tty1 and ttyS0.
**Those consoles grant root without authentication. Use them only for isolated
testing, and install a real login stack before production or multi-user use.**

On a physical machine without a usable serial console, disable the ttyS0 entry
to prevent the observed `cS` respawning loop:

```sh
sed -i 's/^cS:/#cS:/' /etc/inittab
```

The kernel boots the tested ext4 setup directly. Do not add an initrd entry
unless an initramfs has actually been built. Physical storage, early microcode,
and other hardware may require kernel or boot-configuration changes.

Leave the target and return to the host root shell:

```sh
exit
```

## 10. Add a boot entry from the host

The commands in this section run in the **host root shell** again. Keep the
existing host bootloader and default entry. Do not install a replacement
bootloader for this test.

Check the kernel that the host bootloader must load:

```sh
test -s "$PKG_ROOT/boot/vmlinuz-6.19.14-yakimo"
printf 'Root device: %s\nRoot filesystem UUID: %s\n' \
    "$ROOT_DEVICE" "$ROOT_UUID"
```

For an existing GRUB installation, add the following entry to the host's
`/etc/grub.d/40_custom`, preserving that file's existing contents. Replace the
device and UUID placeholders with the values printed above. The direct device
path is the form verified on the physical machine. Do not use
`root=UUID=...` without an initramfs: that form caused the physical machine's
kernel panic. `PARTUUID` is supported by Linux but has not yet been validated in
this SoupOS setup:

```grub
menuentry 'SoupOS test - 6.19.14' {
    search --no-floppy --fs-uuid --set=root CHANGE_ME_ROOT_UUID
    linux /boot/vmlinuz-6.19.14-yakimo root=CHANGE_ME_ROOT_DEVICE rootfstype=ext4 rw
}
```

There is deliberately no `initrd` line. Regenerate the host GRUB configuration:

```sh
grub-mkconfig -o /boot/grub/grub.cfg
```

If the host uses another bootloader, add the equivalent entry using that
bootloader's normal configuration mechanism instead. Do not overwrite the
host's existing SoupOS-independent recovery entry.

## 11. Unmount the target

Ensure that no process is still using the target, then synchronize writes:

```sh
sync
```

Unmount proc:

```sh
umount "$PKG_ROOT/proc"
```

Unmount the temporary runtime filesystem:

```sh
umount "$PKG_ROOT/run"
```

Unmount sys and its recursive binds:

```sh
umount -R "$PKG_ROOT/sys"
```

Unmount dev and its recursive binds:

```sh
umount -R "$PKG_ROOT/dev"
```

Finally unmount the SoupOS root:

```sh
umount "$PKG_ROOT"
```

If an unmount fails, identify and stop the process using the target. Do not hide
the problem with a lazy unmount.

Reboot and select **SoupOS test - 6.19.14** from the boot menu. Keep the existing
operating system entry available as the recovery route.

## 12. Check the first boot

At the test-only root console, confirm the running kernel and root filesystem:

```sh
cat /proc/version
findmnt /
```

Check services:

```sh
rc-status
```

Check the installed package state:

```sh
pkg db check
pkg check
```

Check networking:

```sh
ip -brief address
ip route
getent hosts github.com
curl -fsSI https://github.com >/dev/null
```

Exercise the package manager using its installed recipe tree:

```sh
pkg install -y --recipe-tree /var/lib/pkg/recipes tty-solitaire
test -x /usr/bin/ttysolitaire
pkg history
pkg undo -y
test ! -e /usr/bin/ttysolitaire
pkg db check
pkg check
```

Record any failure with the exact command, relevant build log, `dmesg` excerpt,
and recipe-tree commit. Base boot and package-database checks have passed on the
ASUS machine, but networking and the package installation/undo exercise remain
outstanding.

## 13. Physical bring-up checkpoint

The verified machine is an ASUS ROG Zephyrus G16 GU605M1 with an Intel AX211
Wi-Fi device and an NVIDIA GPU. Its SoupOS root is `/dev/nvme0n1p2`. The
following results are established:

- The 6.19.14-yakimo kernel boots directly from that device into the Bash root
  console. The GRUB entry must not contain a nonexistent initrd.
- The failing serial console was disabled by commenting out the `cS:` line in
  `/etc/inittab`.
- `/lib/modules` and `/lib/firmware` point to their `/usr/lib` counterparts.
  `depmod -b /usr -a 6.19.14-yakimo` is the correct module-registration command.
- The revised Linux recipe builds `iwlwifi.ko` and `iwlmvm.ko`. The Intel
  firmware package installs the AX211 firmware. Both passed physical builds,
  and the resulting package database and file checks were clean.
- Loading `iwlmvm` creates `wlo1`. It does not yet happen automatically.

On the next boot, load the Wi-Fi operation module and inspect the interface and
service processes:

```sh
modprobe iwlmvm
ip -brief link
rc-status
pgrep -a dbus-daemon
pgrep -a NetworkManager
pgrep -a wpa_supplicant
```

OpenRC previously reported D-Bus and NetworkManager as started even though no
daemons were running. D-Bus had refused to start because `/run/dbus/pid` survived
a reboot. If `pgrep` confirms that D-Bus is not running, remove its stale runtime
files and start the services again:

```sh
rc-service dbus stop
rm -f /run/dbus/pid /run/dbus/system_bus_socket
rc-service dbus start
rc-service NetworkManager restart
```

Do not remove those files while a live `dbus-daemon` process is using them.
Making `/run` temporary early in every boot is the proper permanent fix. Its
place in the OpenRC/eudev startup order is not yet verified; do not add an
untested fstab entry and assume that it solves the problem.

Next check the `wpa_supplicant` D-Bus policy:

```sh
cat /etc/dbus-1/system.d/wpa_supplicant.conf
grep system.d /etc/dbus-1/system.conf
```

The second command should show that the main D-Bus configuration includes the
`system.d` directory. If the policy file is absent, create it with:

```sh
install -d -m 0755 /etc/dbus-1/system.d
cat > /etc/dbus-1/system.d/wpa_supplicant.conf <<'EOF'
<busconfig>
  <policy user="root">
    <allow own="fi.w1.wpa_supplicant1"/>
    <allow send_destination="fi.w1.wpa_supplicant1"/>
    <allow send_interface="fi.w1.wpa_supplicant1"/>
  </policy>
</busconfig>
EOF
```

The current ports recipe installs this policy and has passed clean build and
activation checks. After creating or correcting the policy, reload D-Bus and
start the supplicant only if it is not already running:

```sh
pkill -HUP dbus-daemon
wpa_supplicant -u -s -O /run/wpa_supplicant -B
pgrep -a wpa_supplicant
nmcli device status
nmcli device wifi list
```

Connect with an interactive password prompt so the password is not recorded in
shell history:

```sh
nmcli --ask device wifi connect 'YOUR_NETWORK_SSID'
```

After scanning and connection work, retest the installation and undo exercise in
section 12. The fresh local stage3 includes the corrected `wpa_supplicant` and
`base-files` recipes, user-namespace support, and the previously missing
`i915/mtl_dmc.bin` and `i915/mtl_guc_70.bin` files. These changes passed QEMU
checks but still need to be applied to the physical installation. Automatic
`iwlmvm` loading, early-boot `/run` setup, Wi-Fi, and graphics initialization
remain physical verification items. `nmtui` also remains unavailable until its
`newt` and `slang` dependencies are packaged.
