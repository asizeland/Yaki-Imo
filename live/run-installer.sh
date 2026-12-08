#!/bin/sh
# Boot the SoupOS installer ISO, or its installed target, under x86_64 UEFI.
set -eu

LIVE=$(cd "$(dirname "$0")" && pwd)
WS=$(cd "$LIVE/.." && pwd)
INSTALLED=0
[ "${1:-}" = "--installed" ] && { INSTALLED=1; shift; }
[ "$#" -eq 0 ] || { echo "usage: $0 [--installed]" >&2; exit 2; }

if [ -z "${YAKIMO_NIXPKGS:-}" ]; then
    NIXPKGS=$(nix eval --raw --impure --expr \
        "(builtins.getFlake \"git+file://$WS\").inputs.nixpkgs.outPath")
else
    NIXPKGS=$YAKIMO_NIXPKGS
fi
if [ -z "${YAKIMO_OVMF:-}" ]; then
    OVMF=$(nix-build "$NIXPKGS" -A OVMF.fd --no-out-link)
else
    OVMF=$YAKIMO_OVMF
fi
if [ -z "${YAKIMO_QEMU_INNER:-}" ]; then
    if [ "$INSTALLED" -eq 1 ]; then
        exec nix shell nixpkgs#qemu -c env YAKIMO_QEMU_INNER=1 \
            YAKIMO_NIXPKGS="$NIXPKGS" YAKIMO_OVMF="$OVMF" "$0" --installed
    fi
    exec nix shell nixpkgs#qemu -c env YAKIMO_QEMU_INNER=1 \
        YAKIMO_NIXPKGS="$NIXPKGS" YAKIMO_OVMF="$OVMF" "$0"
fi

ISO=${YAKIMO_INSTALLER_ISO:-$WS/image/out/yakimo-installer-0.1.0-x86_64.iso}
WORK=${YAKIMO_INSTALLER_WORK:-$LIVE/.build/installer}
DISK=${YAKIMO_INSTALLER_DISK:-$WORK/yakimo-installer-test.raw}
mkdir -p "$WORK"
if [ ! -f "$DISK" ]; then
    mkdir -p "$(dirname "$DISK")"
    qemu-img create -f raw "$DISK.tmp" "${YAKIMO_DISK_SIZE:-40G}" >/dev/null
    mv "$DISK.tmp" "$DISK"
fi
CODE=$(find "$OVMF" -type f -name OVMF_CODE.fd -print -quit)
VARS=$(find "$OVMF" -type f -name OVMF_VARS.fd -print -quit)
[ -n "$CODE" ] && [ -n "$VARS" ] || {
    echo "OVMF split firmware files were not found under $OVMF" >&2
    exit 1
}
VARS_COPY=${YAKIMO_OVMF_VARS:-$DISK.ovmf-vars.fd}
if [ ! -f "$VARS_COPY" ]; then
    cp "$VARS" "$VARS_COPY"
    chmod u+w "$VARS_COPY"
fi

ACCEL=tcg
CPU=max
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
    ACCEL=kvm
    CPU=host
fi
set -- qemu-system-x86_64 \
    -machine "q35,accel=$ACCEL" -cpu "$CPU" \
    -m "${YAKIMO_MEM:-6G}" -smp "${YAKIMO_SMP:-4}" \
    -drive "if=pflash,format=raw,readonly=on,file=$CODE" \
    -drive "if=pflash,format=raw,file=$VARS_COPY" \
    -drive "file=$DISK,if=virtio,format=raw" \
    -nic user,model=e1000 \
    -nographic -no-reboot
if [ "$INSTALLED" -eq 0 ]; then
    [ -f "$ISO" ] || { echo "missing installer ISO: $ISO" >&2; exit 1; }
    set -- "$@" -cdrom "$ISO" -boot once=d,menu=off
fi
exec "$@"
