#!/bin/sh
set -eu

TARGET=/mnt/yakimo
STAGE3_DIR=/usr/share/yakimo
STAGE3_NAME=yakimo-stage3-0.1.0-x86_64.tar.xz
STAGE3=$STAGE3_DIR/$STAGE3_NAME
KERNEL_VERSION=6.19.14-yakimo

ROOT_DEV=
EFI_DEV=
TARGET_HOSTNAME=soupos-test
FORMAT_ROOT=0
ASSUME_YES=0
RESUME=0

MOUNTED_ROOT=0
MOUNTED_PROC=0
MOUNTED_SYS=0
MOUNTED_DEV=0
MOUNTED_RUN=0
MOUNTED_EFI=0

usage() {
    cat <<'EOF'
Usage: yakimo-install [--root DEV --efi DEV --hostname NAME]
                      [--format-root] [--yes] [--resume]

Install SoupOS from the embedded stage 3 archive onto existing partitions.
Interactive mode is used unless --yes is specified. --yes requires both
--root and --efi. --resume reuses an extracted target and cannot be combined
with --format-root. The EFI partition is never formatted.
EOF
}

warn() {
    printf 'yakimo-install: WARNING: %s\n' "$*" >&2
}

die() {
    printf 'yakimo-install: ERROR: %s\n' "$*" >&2
    exit 1
}

need_command() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

cleanup_mounts() {
    CLEANUP_STATUS=0

    if [ "$MOUNTED_EFI" -eq 1 ]; then
        if umount "$TARGET/boot/efi"; then
            MOUNTED_EFI=0
        else
            warn "could not unmount $TARGET/boot/efi"
            CLEANUP_STATUS=1
        fi
    fi
    if [ "$MOUNTED_PROC" -eq 1 ]; then
        if umount "$TARGET/proc"; then
            MOUNTED_PROC=0
        else
            warn "could not unmount $TARGET/proc"
            CLEANUP_STATUS=1
        fi
    fi
    if [ "$MOUNTED_RUN" -eq 1 ]; then
        if umount "$TARGET/run"; then
            MOUNTED_RUN=0
        else
            warn "could not unmount $TARGET/run"
            CLEANUP_STATUS=1
        fi
    fi
    if [ "$MOUNTED_SYS" -eq 1 ]; then
        if umount -R "$TARGET/sys"; then
            MOUNTED_SYS=0
        else
            warn "could not recursively unmount $TARGET/sys"
            CLEANUP_STATUS=1
        fi
    fi
    if [ "$MOUNTED_DEV" -eq 1 ]; then
        if umount -R "$TARGET/dev"; then
            MOUNTED_DEV=0
        else
            warn "could not recursively unmount $TARGET/dev"
            CLEANUP_STATUS=1
        fi
    fi
    if [ "$MOUNTED_ROOT" -eq 1 ]; then
        if umount "$TARGET"; then
            MOUNTED_ROOT=0
        else
            warn "could not unmount $TARGET"
            CLEANUP_STATUS=1
        fi
    fi

    return "$CLEANUP_STATUS"
}

on_exit() {
    EXIT_STATUS=$?
    trap - 0 HUP INT TERM
    if [ "$EXIT_STATUS" -ne 0 ]; then
        warn "installation did not complete; cleaning up installer-created mounts"
    fi
    if ! cleanup_mounts; then
        warn "cleanup was incomplete; no lazy unmount was attempted"
        if [ "$EXIT_STATUS" -eq 0 ]; then
            EXIT_STATUS=1
        fi
    fi
    exit "$EXIT_STATUS"
}

trap 'on_exit' 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

while [ "$#" -gt 0 ]; do
    case "$1" in
        --root)
            [ "$#" -ge 2 ] || die "--root requires a device"
            ROOT_DEV=$2
            shift 2
            ;;
        --efi)
            [ "$#" -ge 2 ] || die "--efi requires a device"
            EFI_DEV=$2
            shift 2
            ;;
        --hostname)
            [ "$#" -ge 2 ] || die "--hostname requires a name"
            TARGET_HOSTNAME=$2
            shift 2
            ;;
        --format-root)
            FORMAT_ROOT=1
            shift
            ;;
        --yes)
            ASSUME_YES=1
            shift
            ;;
        --resume)
            RESUME=1
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (use --help for usage)"
            ;;
    esac
done

[ "$RESUME" -eq 0 ] || [ "$FORMAT_ROOT" -eq 0 ] || \
    die "--resume and --format-root cannot be used together"
if [ "$ASSUME_YES" -eq 1 ]; then
    [ -n "$ROOT_DEV" ] && [ -n "$EFI_DEV" ] || \
        die "--yes requires explicit --root and --efi devices"
fi

[ "$(id -u)" -eq 0 ] || die "this installer must run as root"
[ -d /sys/firmware/efi ] || die "the live system did not boot in UEFI mode"

for COMMAND in blkid cat chroot cp env find findmnt grub-install id lsblk mkdir \
    mount readlink sha256sum sync tar umount unshare; do
    need_command "$COMMAND"
done
if [ "$FORMAT_ROOT" -eq 1 ]; then
    need_command mkfs.ext4
fi

if [ "$ASSUME_YES" -eq 0 ]; then
    printf '\nAvailable block devices:\n'
    lsblk -o NAME,PATH,SIZE,TYPE,FSTYPE,FSVER,LABEL,UUID,MOUNTPOINTS,MODEL
    printf '\nOpen cfdisk to edit a partition table first? [y/N] '
    IFS= read -r REPLY || die "standard input closed while asking about cfdisk"
    case "$REPLY" in
        y|Y|yes|YES|Yes)
            need_command cfdisk
            printf 'Whole disk to edit (for example /dev/sda or /dev/nvme0n1): '
            IFS= read -r CFDISK_DEV || die "standard input closed while reading the disk"
            [ -b "$CFDISK_DEV" ] || die "not a block device: $CFDISK_DEV"
            CFDISK_DEV=$(readlink -f "$CFDISK_DEV") || die "cannot resolve disk device"
            [ "$(lsblk -dnro TYPE "$CFDISK_DEV")" = disk ] || \
                die "cfdisk must be opened on a whole disk, not a partition"
            cfdisk "$CFDISK_DEV" || die "cfdisk failed; inspect the partition table before retrying"
            printf '\nUpdated block devices:\n'
            lsblk -o NAME,PATH,SIZE,TYPE,FSTYPE,FSVER,LABEL,UUID,MOUNTPOINTS,MODEL
            ;;
    esac

    printf '\nRoot partition'
    if [ -n "$ROOT_DEV" ]; then
        printf ' [%s]' "$ROOT_DEV"
    fi
    printf ': '
    IFS= read -r REPLY || die "standard input closed while reading the root partition"
    if [ -n "$REPLY" ]; then
        ROOT_DEV=$REPLY
    fi

    printf 'Existing EFI system partition'
    if [ -n "$EFI_DEV" ]; then
        printf ' [%s]' "$EFI_DEV"
    fi
    printf ': '
    IFS= read -r REPLY || die "standard input closed while reading the EFI partition"
    if [ -n "$REPLY" ]; then
        EFI_DEV=$REPLY
    fi

    printf 'Hostname [%s]: ' "$TARGET_HOSTNAME"
    IFS= read -r REPLY || die "standard input closed while reading the hostname"
    if [ -n "$REPLY" ]; then
        TARGET_HOSTNAME=$REPLY
    fi
fi

[ -n "$ROOT_DEV" ] || die "no root partition was selected"
[ -n "$EFI_DEV" ] || die "no EFI partition was selected"
[ -b "$ROOT_DEV" ] || die "root selection is not a block device: $ROOT_DEV"
[ -b "$EFI_DEV" ] || die "EFI selection is not a block device: $EFI_DEV"
ROOT_DEV=$(readlink -f "$ROOT_DEV") || die "cannot resolve the root partition"
EFI_DEV=$(readlink -f "$EFI_DEV") || die "cannot resolve the EFI partition"
[ "$(lsblk -dnro TYPE "$ROOT_DEV")" = part ] || \
    die "root must be an existing partition, not a whole disk or other block device: $ROOT_DEV"
[ "$(lsblk -dnro TYPE "$EFI_DEV")" = part ] || \
    die "EFI must be an existing partition, not a whole disk or other block device: $EFI_DEV"
[ "$ROOT_DEV" != "$EFI_DEV" ] || die "root and EFI must be different partitions"

case "$TARGET_HOSTNAME" in
    ''|[!A-Za-z0-9]*|*[!A-Za-z0-9]|*[!A-Za-z0-9.-]*|*..*)
        die "invalid hostname: $TARGET_HOSTNAME"
        ;;
esac
[ "${#TARGET_HOSTNAME}" -le 253 ] || die "hostname is longer than 253 characters"

ROOT_MOUNTS=$(findmnt -rn -S "$ROOT_DEV" -o TARGET || :)
if [ -n "$ROOT_MOUNTS" ]; then
    if [ "$RESUME" -ne 1 ] || [ "$ROOT_MOUNTS" != "$TARGET" ]; then
        die "root partition is mounted; only a resume root already mounted at $TARGET is allowed: $ROOT_DEV"
    fi
fi
EFI_MOUNTS=$(findmnt -rn -S "$EFI_DEV" -o TARGET || :)
[ -z "$EFI_MOUNTS" ] || die "EFI partition must not be mounted when selected: $EFI_DEV ($EFI_MOUNTS)"

ROOT_USAGE=$(lsblk -dnro MOUNTPOINTS "$ROOT_DEV")
EFI_USAGE=$(lsblk -dnro MOUNTPOINTS "$EFI_DEV")
case "$ROOT_USAGE$EFI_USAGE" in
    *'[SWAP]'*) die "a selected partition is active as swap; disable it only after verifying the selection" ;;
esac

if [ "$FORMAT_ROOT" -eq 1 ]; then
    FORMAT_DESCRIPTION='yes - mkfs.ext4 -L yakimo (ERASES ROOT)'
else
    FORMAT_DESCRIPTION=no
fi
if [ "$RESUME" -eq 1 ]; then
    EXTRACTION_DESCRIPTION='skipped (--resume)'
else
    EXTRACTION_DESCRIPTION=$STAGE3
fi

cat <<EOF

Installation plan:
  Root partition:     $ROOT_DEV
  Format root:        $FORMAT_DESCRIPTION
  EFI partition:      $EFI_DEV (will be mounted, NEVER formatted)
  Target mount:       $TARGET
  Stage 3 extraction: $EXTRACTION_DESCRIPTION
  Hostname:           $TARGET_HOSTNAME
  Kernel:             $KERNEL_VERSION
  Bootloader:         GRUB x86_64 EFI, bootloader ID SoupOS
  Boot configuration: $TARGET/boot/grub/grub.cfg

The package database will be checked, sandbox support will be tested, and
linux and wireless-regdb will be installed using the embedded recipe tree.
No other EFI bootloader ID or NVRAM entry will be explicitly removed or
reordered. The root console configuration is passwordless and test-only.
EOF

if [ "$ASSUME_YES" -eq 0 ]; then
    printf '\nType YES in capital letters to accept this exact plan: '
    IFS= read -r CONFIRMATION || die "standard input closed before confirmation"
    [ "$CONFIRMATION" = YES ] || die "installation was not confirmed"
fi

if [ "$FORMAT_ROOT" -eq 1 ]; then
    mkfs.ext4 -L yakimo "$ROOT_DEV" || die "failed to format root partition $ROOT_DEV"
fi

ROOT_FSTYPE=$(blkid -s TYPE -o value "$ROOT_DEV") || die "cannot determine root filesystem type"
[ "$ROOT_FSTYPE" = ext4 ] || die "root partition must contain ext4, found: ${ROOT_FSTYPE:-unknown}"
EFI_FSTYPE=$(blkid -s TYPE -o value "$EFI_DEV") || die "cannot determine EFI filesystem type"
[ "$EFI_FSTYPE" = vfat ] || die "EFI partition must contain a FAT/vfat filesystem, found: ${EFI_FSTYPE:-unknown}"
ROOT_UUID=$(blkid -s UUID -o value "$ROOT_DEV") || die "cannot read the root filesystem UUID"
EFI_UUID=$(blkid -s UUID -o value "$EFI_DEV") || die "cannot read the EFI filesystem UUID"
[ -n "$ROOT_UUID" ] || die "root filesystem has no UUID"
[ -n "$EFI_UUID" ] || die "EFI filesystem has no UUID"

mkdir -p "$TARGET"
if [ -z "$ROOT_MOUNTS" ]; then
    if findmnt -rn -M "$TARGET" -o TARGET >/dev/null; then
        die "$TARGET is already mounted from another source"
    else
        FINDMNT_STATUS=$?
        [ "$FINDMNT_STATUS" -eq 1 ] || die "findmnt could not inspect $TARGET"
    fi
    mount "$ROOT_DEV" "$TARGET" || die "failed to mount $ROOT_DEV at $TARGET"
    MOUNTED_ROOT=1
fi

MOUNT_SOURCE=$(findmnt -rn -M "$TARGET" -o SOURCE) || die "cannot verify the target mount"
MOUNT_SOURCE=$(readlink -f "$MOUNT_SOURCE") || die "cannot resolve the mounted target source"
[ "$MOUNT_SOURCE" = "$ROOT_DEV" ] || \
    die "$TARGET is mounted from $MOUNT_SOURCE instead of $ROOT_DEV"

if [ "$RESUME" -eq 0 ] && [ "$FORMAT_ROOT" -eq 0 ]; then
    [ -z "$(find "$TARGET" -mindepth 1 -maxdepth 1 -print -quit)" ] || \
        die "target is not empty; select an empty filesystem, use --format-root after verifying the partition, or use --resume"
fi

[ -s "$STAGE3" ] || die "embedded stage 3 archive is missing or empty: $STAGE3"
[ -s "$STAGE3.sha256" ] || die "embedded stage 3 checksum is missing or empty: $STAGE3.sha256"
if ! (cd "$STAGE3_DIR" && sha256sum -c "$STAGE3_NAME.sha256"); then
    die "embedded stage 3 SHA-256 verification failed"
fi

if [ "$RESUME" -eq 0 ]; then
    tar --numeric-owner -xJf "$STAGE3" -C "$TARGET" || die "stage 3 extraction failed"
fi

[ -x "$TARGET/usr/bin/pkg" ] || die "target package manager is missing or not executable"
[ -x "$TARGET/usr/bin/bash" ] || die "target bash is missing or not executable"
[ -d "$TARGET/var/lib/pkg/recipes" ] || die "target recipe tree is missing"
[ -x "$TARGET/usr/bin/bwrap" ] || die "target Bubblewrap executable is missing"
[ -r /etc/resolv.conf ] || die "host DNS configuration is not readable: /etc/resolv.conf"

mkdir -p "$TARGET/proc" "$TARGET/sys" "$TARGET/dev" "$TARGET/run" \
    "$TARGET/etc" "$TARGET/boot/efi"
for MOUNTPOINT in "$TARGET/proc" "$TARGET/sys" "$TARGET/dev" "$TARGET/run" \
    "$TARGET/boot/efi"; do
    if findmnt -rn -M "$MOUNTPOINT" -o TARGET >/dev/null; then
        die "required target path is already a mountpoint: $MOUNTPOINT"
    else
        FINDMNT_STATUS=$?
        [ "$FINDMNT_STATUS" -eq 1 ] || die "findmnt could not inspect $MOUNTPOINT"
    fi
done

mount -t proc proc "$TARGET/proc" || die "failed to mount target proc"
MOUNTED_PROC=1
mount --rbind /sys "$TARGET/sys" || die "failed to recursively bind /sys"
MOUNTED_SYS=1
mount --make-rslave "$TARGET/sys" || die "failed to make target sys recursively slave"
mount --rbind /dev "$TARGET/dev" || die "failed to recursively bind /dev"
MOUNTED_DEV=1
mount --make-rslave "$TARGET/dev" || die "failed to make target dev recursively slave"
mount -t tmpfs tmpfs "$TARGET/run" || die "failed to mount fresh target tmpfs on /run"
MOUNTED_RUN=1
cp -L /etc/resolv.conf "$TARGET/etc/resolv.conf" || die "failed to copy DNS configuration"

grep NoNewPrivs /proc/self/status || true
if ! unshare -Ur -m true; then
    die "host user/mount-namespace test failed; enable user namespaces instead of disabling the package sandbox"
fi

if ! env -u PKG_ROOT chroot "$TARGET" /usr/bin/pkg db check; then
    die "target package database check failed"
fi
if ! env -u PKG_ROOT chroot "$TARGET" /usr/bin/bwrap \
    --unshare-user --uid 65534 --gid 65534 \
    --ro-bind /usr /usr --ro-bind /lib64 /lib64 /usr/bin/true; then
    if command -v strace >/dev/null 2>&1; then
        strace -f -o /tmp/yakimo-installer-bwrap.strace \
            env -u PKG_ROOT chroot "$TARGET" /usr/bin/bwrap \
            --unshare-user --uid 65534 --gid 65534 \
            --ro-bind /usr /usr --ro-bind /lib64 /lib64 /usr/bin/true || true
        tail -50 /tmp/yakimo-installer-bwrap.strace >&2 || true
    fi
    die "target Bubblewrap sandbox test failed"
fi

if ! env -u PKG_ROOT chroot "$TARGET" /usr/bin/bash --login -c '
set -eu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
pkg install -y --recipe-tree /var/lib/pkg/recipes linux wireless-regdb
depmod -a 6.19.14-yakimo
test -s /boot/vmlinuz-6.19.14-yakimo
test -s /boot/config-6.19.14-yakimo
'; then
    die "kernel installation or kernel verification failed"
fi

[ -s "$TARGET/boot/vmlinuz-$KERNEL_VERSION" ] || die "installed kernel image is missing"
[ -s "$TARGET/boot/config-$KERNEL_VERSION" ] || die "installed kernel configuration is missing"

cat > "$TARGET/etc/fstab" <<EOF
UUID=$ROOT_UUID  /         ext4  rw,relatime             0  1
UUID=$EFI_UUID   /boot/efi vfat  rw,relatime,umask=0077  0  2
EOF
printf '%s\n' "$TARGET_HOSTNAME" > "$TARGET/etc/hostname"
cat > "$TARGET/etc/hosts" <<EOF
127.0.0.1 localhost $TARGET_HOSTNAME
::1 localhost $TARGET_HOSTNAME
EOF

mount "$EFI_DEV" "$TARGET/boot/efi" || die "failed to mount the existing EFI partition"
MOUNTED_EFI=1

grub-install \
    --target=x86_64-efi \
    --boot-directory="$TARGET/boot" \
    --efi-directory="$TARGET/boot/efi" \
    --bootloader-id=SoupOS || die "GRUB x86_64 EFI installation failed"

cat > "$TARGET/boot/grub/grub.cfg" <<EOF
set default=0
set timeout=5

menuentry 'SoupOS' {
    search --no-floppy --fs-uuid --set=root $ROOT_UUID
    linux /boot/vmlinuz-$KERNEL_VERSION root=UUID=$ROOT_UUID rootfstype=ext4 rw console=tty0 console=ttyS0,115200
}
EOF

sync || die "failed to synchronize writes"
if ! cleanup_mounts; then
    die "one or more installer-created mounts could not be unmounted cleanly"
fi
trap - 0 HUP INT TERM

cat <<'EOF'

WARNING: PASSWORDLESS TEST CONSOLES
The installed test configuration starts passwordless root consoles on tty1
and ttyS0. Anyone with local console or serial access can obtain full root
control without authentication. Use this installation only for isolated
testing. Install and configure a real login stack before production,
multi-user, or otherwise untrusted use.
EOF
printf '\nYAKIMO_INSTALL_COMPLETE\n'
