#!/usr/bin/env bash
# Conffile materialization, declarative state hooks, and imported /etc configs.
set -euo pipefail

if [ -z "${E2E_INNER:-}" ]; then
    exec nix shell \
        nixpkgs#bash nixpkgs#gcc nixpkgs#cargo nixpkgs#rustc nixpkgs#bubblewrap \
        nixpkgs#coreutils nixpkgs#gnugrep nixpkgs#sqlite nixpkgs#pkgsStatic.busybox \
        -c env E2E_INNER=1 bash "$0" "$@"
fi

WS=$(cd "$(dirname "$0")/.." && pwd)
cd "$WS"
E2E=/tmp/pkg-e2e-config-hooks
ROOT=$E2E/root
RECIPES=$E2E/recipes
export PKG_ROOT=$ROOT

fail() { echo "FAIL: $1" >&2; exit 1; }
pass() { echo "PASS: $1"; }

trap 'rc=$?; if [ "$rc" -eq 0 ]; then rm -rf "$E2E"; fi' EXIT

cargo build --offline -q -p pkg-cli
PKG=$WS/target/debug/pkg-cli
rm -rf "$E2E"
mkdir -p "$RECIPES/base" "$RECIPES/a" "$ROOT/etc"

TOOLBIN=$E2E/toolbin
mkdir -p "$TOOLBIN" "$E2E/shim"
REAL_BWRAP=$(command -v bwrap)
for tool in sh bash env mkdir printf ln chmod rm cp mv cat grep sed dirname basename readlink stat; do
    p=$(type -P "$tool" || true)
    if [ -n "$p" ]; then
        ln -sf "$(readlink -f "$p")" "$TOOLBIN/$tool"
    fi
done

cat > "$E2E/shim/bwrap" <<EOF
#!/usr/bin/env bash
filtered() {
    while [ "\$#" -gt 0 ]; do
        case "\$1" in
            --ro-bind|--bind)
                if [ -e "\$2" ]; then
                    printf '%s\0%s\0%s\0' "\$1" "\$2" "\$3"
                fi
                shift 3 ;;
            --)
                if [ -d /nix/store ]; then
                    printf '%s\0' --ro-bind /nix/store /nix/store
                    printf '%s\0' --ro-bind "$TOOLBIN" /usr/bin
                fi
                printf '%s\0' "\$@"
                break ;;
            *) printf '%s\0' "\$1"; shift ;;
        esac
    done
}
mapfile -d '' -t argv < <(filtered "\$@")
exec "$REAL_BWRAP" "\${argv[@]}"
EOF
chmod +x "$E2E/shim/bwrap"
export PATH="$E2E/shim:$PATH"

cat > "$RECIPES/base/pkg-meta.toml" <<'EOF'
name = "base"
version = "1.0"
category = "app-misc"

[build]
system = "none"

[scripts]
build = ":"
install = '''
mkdir -p "$PKGDIR/etc"
printf 'root:x:0:0:root:/root:/bin/bash\n' > "$PKGDIR/etc/passwd"
printf 'root:x:0:\n' > "$PKGDIR/etc/group"
printf 'root:*:0:0:99999:7:::\n' > "$PKGDIR/etc/shadow"
chmod 0600 "$PKGDIR/etc/shadow"
printf 'base-v1\n' > "$PKGDIR/etc/base.conf"
'''
EOF

write_recipe_a() {
    local version=$1 a_content=$2 managed_content=$3
    cat > "$RECIPES/a/pkg-meta.toml" <<EOF
name = "a"
version = "$version"
category = "app-misc"

[build]
system = "none"

[scripts]
build = ":"
install = '''
mkdir -p "\$PKGDIR/etc/init.d"
printf '$a_content\\n' > "\$PKGDIR/etc/a.conf"
printf '#!/sbin/openrc-run\\n' > "\$PKGDIR/etc/init.d/testd"
chmod 0755 "\$PKGDIR/etc/init.d/testd"
printf '$managed_content\\n' > "\$PKGDIR/etc/managed.conf"
ln -s /etc/base.conf "\$PKGDIR/etc/rel-symlink"
'''

[[hooks.groups]]
name = "thgrp"
gid = 150

[[hooks.users]]
name = "thuser"
group = "thgrp"
uid = 150
home = "/var/empty"
shell = "/bin/false"

[[hooks.openrc_services]]
name = "testd"
EOF
}

check_db_clean() {
    "$PKG" db check >/dev/null || fail "pkg db check failed ($1)"
    local fk_out
    fk_out=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" 'PRAGMA foreign_key_check;')
    [ -z "$fk_out" ] || fail "foreign_key_check reported rows ($1): $fk_out"
}

check_regular() {
    [ -f "$1" ] && [ ! -L "$1" ] || fail "$1 is not a regular non-symlink file"
}

write_recipe_a "9.0" "a-v1" "package-default"
"$PKG" install -y "$RECIPES/base" "$RECIPES/a" >"$E2E/install1.log" 2>&1 \
    || { cat "$E2E/install1.log" >&2; fail "initial install of base and a"; }

check_regular "$ROOT/etc/passwd"
check_regular "$ROOT/etc/group"
check_regular "$ROOT/etc/shadow"
check_regular "$ROOT/etc/base.conf"
check_regular "$ROOT/etc/a.conf"
check_regular "$ROOT/etc/managed.conf"
[ "$(stat -c '%a' "$ROOT/etc/shadow")" = "600" ] || fail "shadow mode not 0600"
[ -L "$ROOT/etc/rel-symlink" ] || fail "payload symlink rel-symlink not a symlink"
[ -L "$ROOT/etc/init.d/testd" ] || fail "etc/init.d/testd not a store symlink"
grep -q '^thuser:x:150:150:thuser:/var/empty:/bin/false$' "$ROOT/etc/passwd" \
    || fail "thuser line missing or wrong in /etc/passwd"
grep -q '^thgrp:' "$ROOT/etc/group" || fail "thgrp missing in /etc/group"
grep -q 'thuser:\*:' "$ROOT/etc/shadow" || fail "thuser shadow entry missing"
[ -L "$ROOT/etc/runlevels/default/testd" ] || fail "runlevel link missing"
[ "$(readlink "$ROOT/etc/runlevels/default/testd")" = "../../init.d/testd" ] \
    || fail "runlevel link target wrong"

store_base=""
for d in "$ROOT/usr/lib/pkg/.store"/base-1+*; do
    [ -d "$d" ] && store_base=$d
done
[ -n "$store_base" ] || fail "base store dir not found"
! grep -q 'thuser' "$store_base/etc/passwd" || fail "hook mutated store passwd"
check_db_clean "after initial install"
pass "conffiles are real files at modes, symlinks stay symlinks, state hooks apply and spare store"

printf 'user-edited\n' > "$ROOT/etc/a.conf"
write_recipe_a "9.1" "a-v2" "package-default"
"$PKG" install -y "$RECIPES/a" >"$E2E/install2.log" 2>&1 \
    || { cat "$E2E/install2.log" >&2; fail "upgrade install of a 9.1"; }
[ "$(cat "$ROOT/etc/a.conf")" = "user-edited" ] || fail "modified a.conf overwritten on upgrade"
[ -f "$ROOT/etc/a.conf.pkg-new" ] || fail "a.conf.pkg-new not created"
grep -qx 'a-v2' "$ROOT/etc/a.conf.pkg-new" || fail "a.conf.pkg-new content wrong"
[ ! -e "$ROOT/etc/a.pkg-new" ] || fail "wrong with_extension .pkg-new name created"
check_db_clean "after upgrade"
pass "modified conffile survives upgrade with exact .pkg-new name and new pristine"

"$PKG" undo -y >"$E2E/undo.log" 2>&1 || { cat "$E2E/undo.log" >&2; fail "pkg undo"; }
[ "$(cat "$ROOT/etc/a.conf")" = "user-edited" ] || fail "undo reverted /etc/a.conf content"
"$PKG" info a | grep -q '^a 9+' || fail "undo did not restore package a 9.0"
check_db_clean "after undo"
pass "undo restores package set and conffile rows without reverting /etc bytes"

"$PKG" install -y "$RECIPES/a" >"$E2E/install3.log" 2>&1 \
    || { cat "$E2E/install3.log" >&2; fail "re-upgrade of a to 9.1"; }
[ "$(cat "$ROOT/etc/a.conf")" = "user-edited" ] || fail "re-upgrade clobbered modified a.conf"

mkdir -p "$ROOT/etc/pkg/config.d"
write_managed_toml() {
    local content_body=$1 extra=$2
    cat > "$ROOT/etc/pkg/config.d/managed.toml" <<EOF
[[config_file]]
path = "/etc/managed.conf"
owner = "$(id -u)"
group = "$(id -g)"
mode = "0644"
$content_body
EOF
    if [ -n "$extra" ]; then
        printf '%s\n' "$extra" >> "$ROOT/etc/pkg/config.d/managed.toml"
    fi
}

write_managed_toml "content = '''
imported-content
'''" ""
"$PKG" config apply >"$E2E/apply1.log" 2>&1 \
    || { cat "$E2E/apply1.log" >&2; fail "pkg config apply initial"; }
check_regular "$ROOT/etc/managed.conf"
[ "$(cat "$ROOT/etc/managed.conf")" = "imported-content" ] || fail "managed.conf content not imported"
live_hash=$(sha256sum "$ROOT/etc/managed.conf" | cut -d ' ' -f1)
row_hash=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT original_hash FROM conffile_state WHERE path = '/etc/managed.conf';")
[ "$live_hash" = "$row_hash" ] || fail "conffile_state original_hash not updated to imported hash"
pass "pkg config apply writes imported file and records imported hash as original_hash"

write_recipe_a "9.2" "a-v2" "package-default-v2"
"$PKG" install -y "$RECIPES/a" >"$E2E/install4.log" 2>&1 \
    || { cat "$E2E/install4.log" >&2; fail "upgrade of a to 9.2 with import"; }
[ "$(cat "$ROOT/etc/managed.conf")" = "imported-content" ] \
    || fail "package default overwrote imported managed.conf on upgrade"
[ ! -e "$ROOT/etc/managed.conf.pkg-new" ] || fail ".pkg-new written for imported path"
check_db_clean "after imported precedence upgrade"
pass "imported config is authoritative over package conffile default and .pkg-new"

cat > "$ROOT/etc/pkg/config.d/zz-dup.toml" <<'EOF'
[[config_file]]
path = "/etc/managed.conf"
owner = "0"
group = "0"
content = "must-not-apply\n"
EOF
if "$PKG" config apply >"$E2E/dup.log" 2>&1; then
    fail "duplicate config path returned success"
fi
[ "$(cat "$ROOT/etc/managed.conf")" = "imported-content" ] \
    || fail "validation error partially applied config"
rm "$ROOT/etc/pkg/config.d/zz-dup.toml"
pass "duplicate config path fails before writing any file"

write_managed_toml "content = '''
imported-content-v2
'''" 'restart_services = ["nonexistent-svc"]'
if "$PKG" config apply >"$E2E/restart.log" 2>&1; then
    fail "failing restart_services returned success"
fi
grep -q 'restart nonexistent-svc' "$E2E/restart.log" || fail "restart failure message missing"
[ "$(cat "$ROOT/etc/managed.conf")" = "imported-content-v2" ] || fail "file not written before restart failure"
[ -f "$ROOT/etc/managed.conf.pkg-prev" ] || fail ".pkg-prev backup missing"
[ "$(cat "$ROOT/etc/managed.conf.pkg-prev")" = "imported-content" ] || fail ".pkg-prev has wrong bytes"

write_managed_toml "content = '''
imported-content
'''" ""
"$PKG" config apply >"$E2E/apply2.log" 2>&1 \
    || { cat "$E2E/apply2.log" >&2; fail "pkg config apply recovery"; }
pass "restart_services failure exits non-zero after writing file with .pkg-prev backup"

rm "$ROOT/etc/pkg/config.d/managed.toml"
write_recipe_a "9.3" "a-v3" "package-default-v3"
"$PKG" install -y "$RECIPES/a" >"$E2E/install5.log" 2>&1 \
    || { cat "$E2E/install5.log" >&2; fail "upgrade after dropping import"; }
[ "$(cat "$ROOT/etc/managed.conf")" = "imported-content" ] \
    || fail "dropped import was overwritten with package default"
[ -f "$ROOT/etc/managed.conf.pkg-new" ] \
    && [ "$(cat "$ROOT/etc/managed.conf.pkg-new")" = "package-default-v3" ] \
    || fail "dropped import missing package default .pkg-new"
check_db_clean "after dropped-import upgrade"
write_managed_toml "content = '''
imported-content
'''" ""
"$PKG" config apply >"$E2E/apply3.log" 2>&1 \
    || { cat "$E2E/apply3.log" >&2; fail "pkg config apply re-import"; }
pass "dropped import keeps live file and later upgrades treat it as user-modified"

"$PKG" remove -y a >"$E2E/remove.log" 2>&1 || { cat "$E2E/remove.log" >&2; fail "pkg remove a"; }
[ -f "$ROOT/etc/a.conf" ] || fail "user-modified a.conf deleted on removal"
[ "$(cat "$ROOT/etc/a.conf")" = "user-edited" ] || fail "removed package a.conf content changed"
[ ! -e "$ROOT/etc/runlevels/default/testd" ] && [ ! -L "$ROOT/etc/runlevels/default/testd" ] \
    || fail "runlevel link not removed with sole owner package"
grep -q '^thuser:' "$ROOT/etc/passwd" || fail "thuser deleted on package removal"
grep -q '^thgrp:' "$ROOT/etc/group" || fail "thgrp deleted on package removal"
[ -f "$ROOT/etc/managed.conf" ] || fail "imported managed.conf deleted on package removal"
managed_rows=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT count(*) FROM conffile_state WHERE path = '/etc/managed.conf';")
[ "$managed_rows" = "0" ] || fail "conffile_state row left pointing at removed package"
check_db_clean "after removal"
pass "removal drops runlevel link and conffile rows, keeps modified/imported files and users"

mkdir -p "$RECIPES/b"
cat > "$RECIPES/b/pkg-meta.toml" <<'EOF'
name = "b"
version = "1"
category = "app-misc"

[build]
system = "none"

[scripts]
build = ":"
install = '''
mkdir -p "$PKGDIR/usr/share/b-data" "$PKGDIR/etc"
printf 'b-payload-v1\n' > "$PKGDIR/usr/share/b-data/payload"
printf 'b-conf-v1\n' > "$PKGDIR/etc/b.conf"
'''
EOF

"$PKG" install -y "$RECIPES/b" >"$E2E/install-b.log" 2>&1 \
    || { cat "$E2E/install-b.log" >&2; fail "install b for undo test"; }
rm -f "$ROOT/etc/managed.conf.pkg-prev"
printf 'user-diverged\n' > "$ROOT/etc/managed.conf"
"$PKG" undo -y >"$E2E/undo-imported.log" 2>&1 \
    || { cat "$E2E/undo-imported.log" >&2; fail "undo with diverged imported config"; }
[ "$(cat "$ROOT/etc/managed.conf")" = "user-diverged" ] \
    || fail "undo re-applied imported config over diverged live bytes"
[ ! -e "$ROOT/etc/managed.conf.pkg-prev" ] || fail "undo wrote .pkg-prev for imported config"
if "$PKG" info b >/dev/null 2>&1; then fail "undo did not remove unrelated package b"; fi
check_db_clean "after undo with diverged import"
pass "undo skips imported config pass and never touches diverged live bytes or .pkg-prev"

printf '[[config_file\npath = "/etc/broken\n' > "$ROOT/etc/pkg/config.d/broken.toml"
if "$PKG" install -y "$RECIPES/b" >"$E2E/broken-install.log" 2>&1; then
    fail "install with broken config.d TOML returned success"
fi
grep -q 'imported-config' "$E2E/broken-install.log" || fail "broken config failure key not reported"
grep -q 'pkg config apply' "$E2E/broken-install.log" || fail "config apply remediation not suggested"
"$PKG" info b >/dev/null || fail "package b not committed despite broken config.d TOML"
[ -L "$ROOT/usr/share/b-data/payload" ] || fail "FHS symlink for b missing after broken config install"
[ "$(cat "$ROOT/usr/share/b-data/payload")" = "b-payload-v1" ] || fail "b payload symlink broken"
check_regular "$ROOT/etc/b.conf"
check_db_clean "after broken config.d install"
if "$PKG" hooks status | grep -q 'imported-config'; then
    fail "imported-config pseudo-key persisted into hook_failures"
fi
rm "$ROOT/etc/pkg/config.d/broken.toml"
"$PKG" config apply >"$E2E/apply-clean.log" 2>&1 \
    || { cat "$E2E/apply-clean.log" >&2; fail "config apply after removing broken.toml"; }
pass "broken config.d TOML during install commits packages with consistent FHS tree and reports config failure"

write_recipe_u() {
    local version=$1 plain_content=$2 runlevel=$3
    mkdir -p "$RECIPES/u"
    cat > "$RECIPES/u/pkg-meta.toml" <<EOF
name = "u"
version = "$version"
category = "app-misc"

[build]
system = "none"

[scripts]
build = ":"
install = '''
mkdir -p "\$PKGDIR/etc/init.d"
printf '$plain_content\\n' > "\$PKGDIR/etc/plain.conf"
printf '#!/sbin/openrc-run\\n' > "\$PKGDIR/etc/init.d/ud"
chmod 0755 "\$PKGDIR/etc/init.d/ud"
'''

[[hooks.openrc_services]]
name = "ud"
runlevel = "$runlevel"
EOF
}

write_recipe_u "1" "plain-v1" "default"
"$PKG" install -y "$RECIPES/u" >"$E2E/install-u1.log" 2>&1 \
    || { cat "$E2E/install-u1.log" >&2; fail "install u 1"; }
grep -qx 'plain-v1' "$ROOT/etc/plain.conf" || fail "plain.conf initial content wrong"
[ -L "$ROOT/etc/runlevels/default/ud" ] || fail "ud default runlevel link missing on install"

write_recipe_u "2" "plain-v2" "default"
"$PKG" install -y "$RECIPES/u" >"$E2E/install-u2.log" 2>&1 \
    || { cat "$E2E/install-u2.log" >&2; fail "unmodified upgrade u 1 -> 2"; }
grep -qx 'plain-v2' "$ROOT/etc/plain.conf" || fail "unmodified conffile not updated on upgrade"
check_regular "$ROOT/etc/plain.conf"
[ ! -e "$ROOT/etc/plain.conf.pkg-new" ] || fail "spurious plain.conf.pkg-new on unmodified upgrade"
check_db_clean "after unmodified upgrade u"
pass "unmodified conffile auto-updates on version upgrade without .pkg-new"

write_recipe_u "2" "plain-v3" "boot"
"$PKG" build --no-cache "$RECIPES/u" >"$E2E/rebuild-u.log" 2>&1 \
    || { cat "$E2E/rebuild-u.log" >&2; fail "same-identity rebuild of u"; }
grep -qx 'plain-v3' "$ROOT/etc/plain.conf" \
    || fail "unmodified conffile not updated on same-identity rebuild"
[ ! -e "$ROOT/etc/plain.conf.pkg-new" ] || fail "spurious .pkg-new on unmodified rebuild"
[ ! -e "$ROOT/etc/runlevels/default/ud" ] && [ ! -L "$ROOT/etc/runlevels/default/ud" ] \
    || fail "old default runlevel link not cleaned up on rebuild-in-place"
[ "$(readlink "$ROOT/etc/runlevels/boot/ud")" = "../../init.d/ud" ] \
    || fail "new boot runlevel link missing on rebuild-in-place"
check_db_clean "after unmodified rebuild u"
pass "unmodified rebuild-in-place updates conffile and moves openrc runlevel link default to boot"

cat > "$ROOT/etc/pkg/config.d/plain.toml" <<EOF
[[config_file]]
path = "/etc/plain.conf"
owner = "$(id -u)"
group = "$(id -g)"
mode = "0644"
content = '''
plain-imported
'''
EOF
"$PKG" config apply >"$E2E/plain-apply.log" 2>&1 \
    || { cat "$E2E/plain-apply.log" >&2; fail "apply plain.toml import"; }
grep -qx 'plain-imported' "$ROOT/etc/plain.conf" || fail "plain import not applied"
tracked_count=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT count(*) FROM imported_config_paths WHERE path = '/etc/plain.conf';")
[ "$tracked_count" = "1" ] || fail "imported_config_paths tracking row missing"
rm "$ROOT/etc/pkg/config.d/plain.toml"
"$PKG" config apply >"$E2E/plain-drop.log" 2>&1 \
    || { cat "$E2E/plain-drop.log" >&2; fail "apply after dropping plain.toml"; }
grep -qx 'plain-imported' "$ROOT/etc/plain.conf" || fail "dropped import file rewritten on config apply"
pristine_hash=$(printf 'plain-v3\n' | sha256sum | cut -d ' ' -f1)
row_hash=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT original_hash FROM conffile_state WHERE path = '/etc/plain.conf';")
[ "$row_hash" = "$pristine_hash" ] || fail "dropped import baseline not reset to package pristine hash"
tracked_count=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT count(*) FROM imported_config_paths WHERE path = '/etc/plain.conf';")
[ "$tracked_count" = "0" ] || fail "dropped import tracking row not deleted"
"$PKG" build --no-cache "$RECIPES/u" >"$E2E/rebuild-u2.log" 2>&1 \
    || { cat "$E2E/rebuild-u2.log" >&2; fail "activation after dropped import"; }
grep -qx 'plain-imported' "$ROOT/etc/plain.conf" \
    || fail "dropped import auto-overwritten as unmodified on later activation"
check_db_clean "after dropped plain import checks"
pass "config apply resets dropped import baseline to package pristine and keeps live bytes user-modified"

for pair in "c1:151" "c2:152"; do
    pkg_name=${pair%%:*}
    pkg_gid=${pair##*:}
    mkdir -p "$RECIPES/$pkg_name"
    cat > "$RECIPES/$pkg_name/pkg-meta.toml" <<EOF
name = "$pkg_name"
version = "1"
category = "app-misc"

[build]
system = "none"

[scripts]
build = ":"
install = '''
mkdir -p "\$PKGDIR/usr/share/$pkg_name"
printf '$pkg_name\\n' > "\$PKGDIR/usr/share/$pkg_name/file"
'''

[[hooks.groups]]
name = "confgrp"
gid = $pkg_gid
EOF
done

if "$PKG" install -y "$RECIPES/c1" "$RECIPES/c2" >"$E2E/conflict-install.log" 2>&1; then
    fail "install with conflicting group declarations returned success"
fi
"$PKG" info c1 >/dev/null || fail "conflict package c1 not committed"
"$PKG" info c2 >/dev/null || fail "conflict package c2 not committed"
status_out=$("$PKG" hooks status)
echo "$status_out" | grep -q 'group:confgrp' || fail "conflict row missing from status"
echo "$status_out" | grep -q 'c1' || fail "conflict summary does not name package c1"
echo "$status_out" | grep -q 'c2' || fail "conflict summary does not name package c2"
! grep -q '^confgrp:' "$ROOT/etc/group" || fail "conflicted group was partially applied"
conf_decl=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT declaration FROM hook_failures WHERE operation = 'group:confgrp';")
[ -z "$conf_decl" ] || fail "conflict row stored a replayable single-side declaration"

if "$PKG" hooks retry >"$E2E/conflict-retry1.log" 2>&1; then
    fail "retry on unresolved conflict returned success"
fi
! grep -q '^confgrp:' "$ROOT/etc/group" || fail "retry applied one side of unresolved conflict"
"$PKG" hooks status | grep -q 'group:confgrp' || fail "conflict row cleared by retry"

sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" <<'SQL'
INSERT INTO hook_failures (operation, first_failed_at, last_failed_at, attempts, log_path, error_summary, declaration)
VALUES ('group:badrow', 1, 1, 1, '/var/log/pkg/hook-group_badrow.log', 'seeded invalid row', 'invalid = ['),
       ('group:okretry', 1, 1, 1, '/var/log/pkg/hook-group_okretry.log', 'seeded valid row', 'verb = "group"
name = "okretry"
');
SQL
if "$PKG" hooks retry >"$E2E/mixed-retry.log" 2>&1; then
    fail "mixed retry with bad rows returned success"
fi
grep -q '^okretry:' "$ROOT/etc/group" || fail "valid row was not retried alongside bad rows"
if "$PKG" hooks status | grep -q 'group:okretry'; then
    fail "succeeded valid retry row not cleared"
fi
! grep -q '^confgrp:' "$ROOT/etc/group" || fail "mixed retry applied conflicted group"
conf_rows=$(sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "SELECT count(*) FROM hook_failures WHERE operation IN ('group:confgrp', 'group:badrow');")
[ "$conf_rows" = "2" ] || fail "unresolved conflict/bad rows were not preserved"

sqlite3 "$ROOT/var/lib/pkg/db/pkg.sqlite" "DELETE FROM hook_failures WHERE operation = 'group:badrow';"
"$PKG" remove -y c2 >"$E2E/remove-c2.log" 2>&1 \
    || { cat "$E2E/remove-c2.log" >&2; fail "remove c2 to resolve conflict"; }
grep -q '^confgrp:x:151:' "$ROOT/etc/group" || fail "group not created from c1 after c2 removal"
[ "$("$PKG" hooks status)" = "no failed hooks" ] || fail "conflict failure row not cleared after resolution"
check_db_clean "after conflict resolution"
pass "conflict names requesting packages, retry never replays a side and continues other valid rows"

[ ! -e /etc/pkg/config.d/managed.toml ] || fail "test touched host /etc/pkg/config.d"
echo "CONFIG AND HOOKS E2E PASSED"
