# SoupOS bootstrap handoff

This document is the starting point for continuing SoupOS and Yakimo development
in a new session or on a new host. It records the current development checkpoint,
not a second installation guide. Use `docs/test-device-bootstrap.md` for the
physical installation procedure and `docs/installation-media.md` for the
experimental installer ISO.

## 1. Names and repositories

**SoupOS** is the distribution. **Yakimo** is its package manager. The `pkg`
command, `pkg-*` crate names, internal paths, archive names, and release tag
`Yakimo` remain unchanged.

Three Git repositories form the development workspace:

| Repository | Remote | Purpose |
|---|---|---|
| Ỳaki-Imo/` | `https://github.com/asizeland/Yaki-Imo` | Rust package manager, tests, documentation, and live-image tooling |
| `ports/` | `https://github.com/asizeland/ports.git` | Independent recipe tree |
| `yakimo-stage3/` | `https://github.com/asizeland/yakimo-stage3.git` | Independent stage3 build scripts and package selection |

## 2. Current checkpoint

The package manager and a broad seed recipe set have passed container and
end-to-end testing. The last complete workspace unit-test run passed **511
tests**. Formatting and `git diff --check` also passed.

The published stage3 archive has passed extraction, package installation, and
QEMU boot tests. An ASUS ROG Zephyrus G16 GU605M1 booted it on physical hardware
into a root console with a 6.19.14-yakimo kernel. Package database and installed
file checks passed there.

Recent source changes add or correct:

- SoupOS identity in `base-files` and stage3 metadata.
- `/usr/lib/modules` and `/usr/lib/firmware` compatibility links.
- Intel Wi-Fi firmware, wireless regulatory data, and Meteor Lake graphics
  firmware in the stage3 package set.
- `iwlwifi` and `iwlmvm` kernel modules, plus user-namespace support for
  Bubblewrap package builds in the installed system.
- The upstream `wpa_supplicant` D-Bus policy and activation service.
- The packaged GCC `cc` alias and self-hosted `tty-solitaire` build dependencies.
- Stage3 tests for these payloads, links, compiler, and kernel options.

A fresh local 70-package stage3 archive has passed extraction, package
installation, and QEMU boot. An extended snapshot-only QEMU run also passed
early `/run` tmpfs setup, D-Bus and NetworkManager processes, the supplicant
policy, manual `iwlmvm` loading, firmware payload checks, networking,
`tty-solitaire` installation and undo, and clean `pkg db check` and `pkg check`
results. Physical automatic module loading, Wi-Fi, and graphics initialization
remain unverified. The currently published archive predates the local archive;
do not replace the release asset without maintainer approval.

`docs/SoupOS_Handbook.odt` are maintainer-managed documents. Do not rewrite or 
remove them as part of routine development.

## 3. Prepare the new host

A NixOS host is suitable, but an ordinary Linux host with Nix, Docker, and QEMU
can also work. The host needs network access and substantial disk space for
source caches, package artifacts, container layers, and VM images.

Run the ordinary workspace checks first:

```sh
nix shell nixpkgs#gcc nixpkgs#cargo nixpkgs#rustc -c cargo test --workspace
nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#rustfmt -c cargo fmt --all -- --check
git diff --check
```

Build the disposable Debian test container:

```sh
docker build -f dockerfile -t yakimo-test .
```

The stage3 scripts also require the released static package manager at:

```text
release/v0.1.0/pkg
```

That binary is ignored by Git. Restore the released `pkg` artifact and its
checksum from the v0.1.0 release, then verify it before use. The system libc in
SoupOS remains glibc; the static binary is only the bootstrap and installation
tool.

Stage3 builds reuse two machine-local caches:

```text
/tmp/pkg-e2e-ports/root/var/lib/pkg/cache
/tmp/pkg-e2e-ports/root/var/cache/pkg/sources
```

Caches are not release inputs or proof of correctness. Copy them from the old
host if available, or rebuild them with the established ports end-to-end flow.
Do not assume a cache exists merely because its parent directory exists. The
build scripts accept explicit output and cache-root arguments when a different
location is preferable.

## 4. First development task: validate a fresh stage3

From the main checkout, with the container, static `pkg`, and caches ready:

```sh
sh image/build-stage3.sh
sh e2e/stage3.sh
```

The test must cover archive verification and extraction, exclusion of runtime
and cache state, installation of Linux through the archive's own `pkg`, and a
QEMU boot. It also checks the SoupOS hostname, wireless payloads, service
policy, compatibility links, and kernel configuration.

If this fails, fix the source or recipe and rerun the complete test. Do not
publish an archive that passed only a partial or older test. After a successful
run, retain the new archive and `.sha256` file together and record the main and
ports revisions from `usr/lib/yakimo/stage3-build-info`.

Only after that validation should the release archive, checksum, installer
payload pin, and release documentation be updated together.

## 5. Physical-machine continuation

The detailed procedure and diagnostic notes are in
`docs/test-device-bootstrap.md`, especially section 13. The established hardware
facts are:

For package builds from another distribution's live environment, plain `chroot`
broke Bubblewrap. The tested target-entry route was:

```sh
unshare -m /bin/bash
mount --make-rprivate /
cd /mnt/yakimo
mkdir -p mnt/host
pivot_root . mnt/host
cd /
unset PKG_ROOT STAGE3 TARGET_ROOT
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
exec /usr/bin/bash --login
```

Use this only after the target partitions and stage3 installation have been
prepared according to the main runbook. It is not a substitute for those steps.

The next physical success criterion is a booted system with automatically
started D-Bus, NetworkManager, and wpa_supplicant services; working Wi-Fi scanning
and connection; a successful package installation and undo; and clean `pkg db
check` and `pkg check` results.

## 6. Recipe work for a second agent

A second agent can work independently in a separate Git worktree or branch.
Prioritize:

1. Intel graphics firmware for the missing Meteor Lake `i915` files.
2. `slang` and `newt`, followed by `nmtui` integration.
3. Further base-system and desktop recipes only after those blockers are
   addressed.

Keep generated archives, caches, credentials, and test roots out of commits.
The main development session should review and integrate recipe changes and own
bootstrap troubleshooting to avoid two agents modifying the same state.

## 7. Installer status

A substantial experimental installer already exists in `live/`, and a 1.7 GiB
ISO was built successfully. Its recorded QEMU test booted the ISO, partitioned
the virtual disk, extracted stage3, and passed the package database check, but
stopped when Bubblewrap could not create a user/mount namespace through plain
`chroot`.

The installer is therefore **not yet an end-to-end-passed installer**. Before it
can be validated, it needs the proven namespace-entry route, `depmod -b /usr`,
and a boot configuration that works without an initramfs. Its embedded stage3
and checksum must then be updated to the newly validated archive. The full test
is:

```sh
sh ../soupos-installer/build-installer.sh
sh ../soupos-installer/verify-installer.sh
```

Success requires `YAKIMO_INSTALLER_E2E_OK`, including installed-system reboot,
networking, package installation, and undo. Building the ISO alone is not
sufficient.

Keep the installer deferred until the freshly built stage3 and the installed
physical system are stable. Its first supported target remains x86_64 UEFI with
an ext4 root. Automatic whole-disk partitioning, production account setup,
Secure Boot, initramfs generation, and early microcode setup are later work.

## 8. Recommended order of work

1. Confirm repository revisions and run the workspace tests on the new host.
2. Provision the static release binary, Docker image, and source/artifact caches.
3. Build and test a completely fresh stage3 archive.
4. Finish physical networking, early-boot runtime setup, firmware, and physical
   package install/undo validation.
5. Update the published stage3 and its documentation only after validation.
6. Repair the experimental installer and pass its full QEMU install-and-reboot
   test.
7. Continue broader desktop, development, server, and gaming recipe coverage.

This order keeps one verified base image as the common foundation for physical
installs, VM images, and installation media.
