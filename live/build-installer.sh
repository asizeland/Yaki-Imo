#!/bin/sh
# Build the self-contained x86_64 UEFI SoupOS installer ISO.
set -eu

LIVE=$(cd "$(dirname "$0")" && pwd)
WS=$(cd "$LIVE/.." && pwd)
OUT=${YAKIMO_IMAGE_OUT:-$WS/image/out}
NAME=yakimo-stage3-0.1.0-x86_64.tar.xz
EXPECTED=c14c5fcdd4323b4c9c3b3a80f35d72d305160182994e1f5af901bc7c930ebef9
URL=https://github.com/asizeland/yakimo-stage3/releases/download/Yakimo/$NAME
STAGE3=${YAKIMO_STAGE3:-$OUT/$NAME}
ISO_NAME=yakimo-installer-0.1.0-x86_64.iso

for tool in nix nix-build sha256sum find awk df; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "missing build tool: $tool" >&2
        exit 1
    }
done
mkdir -p "$OUT"
AVAILABLE=$(df -Pk "$OUT" | awk 'NR == 2 { print $4 }')
[ "${AVAILABLE:-0}" -ge 8000000 ] || {
    echo "at least 8 GiB of free workspace is required" >&2
    exit 1
}

if [ ! -s "$STAGE3" ]; then
    command -v curl >/dev/null 2>&1 || { echo "curl is required to fetch stage 3" >&2; exit 1; }
    mkdir -p "$(dirname "$STAGE3")"
    TMP=$STAGE3.download.tmp
    rm -f "$TMP"
    trap 'rm -f "$TMP"' EXIT INT TERM
    curl -fL --retry 3 -o "$TMP" "$URL"
    mv "$TMP" "$STAGE3"
    trap - EXIT INT TERM
fi
ACTUAL=$(sha256sum "$STAGE3" | awk '{ print $1 }')
[ "$ACTUAL" = "$EXPECTED" ] || {
    echo "stage 3 SHA-256 mismatch: expected $EXPECTED, got $ACTUAL" >&2
    exit 1
}

if [ -z "${YAKIMO_NIXPKGS:-}" ]; then
    NIXPKGS=$(nix eval --raw --impure --expr \
        "(builtins.getFlake \"git+file://$WS\").inputs.nixpkgs.outPath")
else
    NIXPKGS=$YAKIMO_NIXPKGS
fi

nix-build "$LIVE/installer.nix" -I "nixpkgs=$NIXPKGS" \
    --arg stage3 "$STAGE3" -o "$LIVE/result-installer"
ISO=$(find "$LIVE/result-installer/iso" -maxdepth 1 -type f -name '*.iso' -print -quit)
[ -n "$ISO" ] && [ -f "$ISO" ] || {
    echo "Nix build completed without an ISO" >&2
    exit 1
}

TMP=$OUT/$ISO_NAME.tmp
install -m 0644 "$ISO" "$TMP"
mv "$TMP" "$OUT/$ISO_NAME"
(
    cd "$OUT"
    sha256sum "$ISO_NAME" > "$ISO_NAME.sha256"
)
printf 'installer ISO: %s\n' "$OUT/$ISO_NAME"
