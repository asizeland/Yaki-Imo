#!/bin/sh
# Install SoupOS from the real ISO in UEFI QEMU, then boot and test the target.
set -eu

LIVE=$(cd "$(dirname "$0")" && pwd)
WS=$(cd "$LIVE/.." && pwd)
if [ -z "${YAKIMO_INSTALLER_VERIFY_INNER:-}" ]; then
    exec nix shell nixpkgs#expect -c env YAKIMO_INSTALLER_VERIFY_INNER=1 \
        "$0" "$@"
fi

export YAKIMO_INSTALLER_WORK=${YAKIMO_INSTALLER_WORK:-$LIVE/.build/installer}
export YAKIMO_INSTALLER_DISK=${YAKIMO_INSTALLER_DISK:-$YAKIMO_INSTALLER_WORK/yakimo-installer-test.raw}
export YAKIMO_MEM=${YAKIMO_MEM:-6G}
export YAKIMO_SMP=${YAKIMO_SMP:-4}
export YAKIMO_INSTALLER_LOG=${YAKIMO_INSTALLER_LOG:-$WS/image/out/installer-qemu.log}
mkdir -p "$YAKIMO_INSTALLER_WORK" "$(dirname "$YAKIMO_INSTALLER_LOG")"

expect <<'EXPECT'
set timeout 300
log_user 1
log_file -noappend $env(YAKIMO_INSTALLER_LOG)

proc fail {message} {
    puts stderr $message
    catch { exec kill [exp_pid] }
    exit 1
}
proc wait_prompt {} {
    expect {
        -re {YAKIMO-INSTALLER# $} {}
        timeout { fail "Timed out waiting for the installer prompt" }
        eof { fail "Installer VM exited at the live prompt" }
    }
}
proc send_command {command} {
    send -- "$command\r"
}

set fresh [expr {![file exists $env(YAKIMO_INSTALLER_DISK)]}]
spawn sh [file join [pwd] live/run-installer.sh]
wait_prompt
if {$fresh} {
    send_command "sgdisk --zap-all /dev/vda && sgdisk -n1:0:+1G -t1:EF00 -n2:0:0 -t2:8300 /dev/vda && mkfs.vfat -F 32 /dev/vda1 && echo QEMU_PARTITIONS_OK"
    expect {
        "QEMU_PARTITIONS_OK" {}
        timeout { fail "Could not partition the blank installer test disk" }
        eof { fail "Installer VM exited while partitioning" }
    }
    wait_prompt
}
send_command "yakimo-install --root /dev/vda2 --efi /dev/vda1 --hostname yakimo-qemu --format-root --yes"
set timeout 10800
expect {
    "YAKIMO_INSTALL_COMPLETE" {}
    -re {yakimo-install: ERROR:} { fail "The SoupOS installer reported an error" }
    timeout { fail "SoupOS installation exceeded three hours" }
    eof { fail "Installer VM exited before installation completed" }
}
wait_prompt
send_command "poweroff"
set timeout 180
expect {
    eof {}
    timeout { fail "Installer VM did not power off" }
}

spawn sh [file join [pwd] live/run-installer.sh] --installed
set timeout 300
expect {
    "YAKIMO_QEMU_READY" {}
    timeout { fail "Installed SoupOS did not reach its serial console" }
    eof { fail "Installed SoupOS VM exited before its console" }
}
after 1500
send_command "echo INSTALLED_COMMANDS_BEGIN; cat /proc/version; findmnt /; rc-status; pkg db check && pkg check && echo INSTALLED_DB_OK"
set timeout 180
expect {
    "INSTALLED_DB_OK" {}
    timeout { fail "Installed package database or file checks failed" }
    eof { fail "Installed SoupOS exited during database checks" }
}
send_command "ip -brief address; ip route; getent hosts github.com && curl -fsSI https://github.com >/dev/null && echo INSTALLED_NETWORK_OK"
expect {
    "INSTALLED_NETWORK_OK" {}
    timeout { fail "Installed SoupOS networking failed" }
    eof { fail "Installed SoupOS exited during network checks" }
}
send_command "pkg install -y --recipe-tree /var/lib/pkg/recipes tty-solitaire && test -x /usr/bin/ttysolitaire && pkg history && pkg undo -y && test ! -e /usr/bin/ttysolitaire && pkg db check && pkg check && echo YAKIMO_INSTALLED_SMOKE_OK"
set timeout 1800
expect {
    "YAKIMO_INSTALLED_SMOKE_OK" {}
    timeout { fail "Installed package install/undo checks failed" }
    eof { fail "Installed SoupOS exited during package checks" }
}
send_command "poweroff -f"
set timeout 120
expect {
    eof {}
    timeout { fail "Installed SoupOS did not power off" }
}
puts "YAKIMO_INSTALLER_E2E_OK"
log_file
EXPECT
