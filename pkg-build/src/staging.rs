//! pkg-build/src/staging.rs — stage → activate (§7.5, v12 §3) and
//! transaction-level undo (design doc Issue 5).
//!
//! ## v1 changes
//!
//! - Initial implementation of the rename-based atomic core: stage a
//!   built `$PKGDIR` into `.stage/` under the store, verify its
//!   manifest, rename it into the store, then swap the FHS symlink tree
//!   link-by-link via `rename(2)` (create `<link>.pkg-new`, rename over
//!   the old link), and commit the DB **last**. Exactly one code path —
//!   [`activate_identities`] — serves normal transactions *and* undo
//!   (Issue 5 §5.2: "reusing §7.5's stage→activate machinery wholesale,
//!   with the generation table playing the role the resolver normally
//!   plays").
//! - `undo_to_generation` (Issue 5): derived symlink reconstruction
//!   (no separate symlink log — the package sets fully determine the
//!   links), strictly-sequential check (§5.3), pre-staging existence
//!   check that fails atomically listing missing store dirs (§5.5.3),
//!   glibc refusal pointing at `glibc-apply --rollback` (§5.1), schema
//!   version refusal (§5.8), and a post-undo pin re-check that warns
//!   without blocking (§5.6).
//!
//! ## v2
//!
//! - [FIX] `GenerationPackageRow`/`GenerationKind` live in
//!   `pkg_db::schema`; `pkg_db::queries` does not re-export them. The
//!   imports and the `GenerationKind::Upgrade` reference now use the
//!   schema path.
//!
//! ## v3
//!
//! - [MAJOR] Activation links are written with **relative** targets
//!   (`relative_target`): an absolute target bakes the `PKG_ROOT`
//!   prefix into the tree, so every link dangled the moment the root
//!   was entered via chroot or booted as `/`. Deactivation compares
//!   lexically-resolved targets (`resolve_link_target`) so links
//!   written by pre-v3 builds (absolute text) still deactivate cleanly.
//! - [FIX] Rebuild-in-place (same identity, changed recipe — e.g. a
//!   recipe edit via `pkg build`) previously replaced the store dir but
//!   never re-synced the FHS link tree: new files got no links, dropped
//!   files left stale ones. `activate_built_package` now detects the
//!   same-identity case and applies `plan_resync_ops`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use pkg_core::{Arch, Identity, PkgError, PkgResult, Track};
use pkg_db::queries;
use pkg_db::schema::{GenerationKind, GenerationPackageRow, GenerationRow, SCHEMA_VERSION};
use rusqlite::{Connection, OptionalExtension};

use crate::cache;
use crate::orchestrator::PlanNode;

/// Store-rooted staging area: packages are assembled under
/// `<store_root>/.stage/` before the atomic rename into
/// `<store_root>/<dir_name>` (§7.5 Phase A).
pub const STAGE_DIR_NAME: &str = ".stage";

// ---------------------------------------------------------------------
// Activation planning — the derived filesystem model (Issue 5 §5.2)
// ---------------------------------------------------------------------

/// One real-directory creation or symlink swap in the FHS tree. Normal,
/// undo, and named-environment activation all apply this shared operation
/// list; the DB commit follows it in system transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymlinkOp {
    /// Absolute physical FHS path of the directory or link.
    pub link_path: PathBuf,
    /// What the link pointed at before (`None` = link created), in the
    /// raw form `read_link` returned.
    pub old_target: Option<PathBuf>,
    /// What it points at after (`None` = link removed). New links are
    /// written with a *relative* target (see [`relative_target`]): an
    /// absolute target would bake the `PKG_ROOT` prefix into the tree,
    /// dangling every link the moment the root is entered via chroot or
    /// booted as `/`.
    pub new_target: Option<PathBuf>,
    /// Present for a real-directory entry; absent for a symlink swap.
    directory_mode: Option<u32>,
}

/// One package-owned real directory in the FHS tree, with the permission
/// bits (including sticky/set-id bits) from its store directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryOp {
    pub dir_path: PathBuf,
    pub mode: u32,
}

/// Computes the link text for a symlink at `link` pointing at `target`
/// (both absolute, sharing a filesystem root): `target` expressed
/// relative to the link's parent directory. Relative targets resolve
/// identically from outside the root, inside a chroot, and after the
/// target partition is booted as `/` — the chroot-safe activation
/// contract.
fn relative_target(link: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let parent = link.parent().unwrap_or(link);
    let mut p = parent.components().peekable();
    let mut t = target.components().peekable();
    while p.peek().is_some() && p.peek() == t.peek() {
        p.next();
        t.next();
    }
    let mut out = PathBuf::new();
    for c in p {
        // RootDir can't appear here (the common-prefix loop consumed
        // it); every remaining parent component is one level to climb.
        debug_assert!(matches!(c, Component::Normal(_) | Component::ParentDir));
        out.push("..");
    }
    for c in t {
        out.push(c.as_os_str());
    }
    out
}

/// The absolute path a symlink target stored at `link` resolves to,
/// computed lexically (no filesystem access). Comparisons against
/// planned targets go through this so links written by older pkg builds
/// (absolute targets) still match their relative-form plans.
fn resolve_link_target(link: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link.parent().unwrap_or(link).join(target)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The physical location a link planned at `link_path` will occupy:
/// `link_path` with its longest *existing* ancestor canonicalized and
/// the not-yet-existing tail appended. The kernel resolves a relative
/// symlink against the link's PHYSICAL parent directory, and on
/// usrmerge systems (`/lib64 -> /usr/lib64`, `/bin -> /usr/bin`, …) the
/// lexical and physical parents differ — a target computed against the
/// lexical path dangles (fatal when the link is the dynamic loader:
/// every exec fails ENOENT). Canonicalizing only the existing prefix
/// leaves store-introduced directories (which apply_symlink_ops creates
/// as real dirs) untouched.
fn physical_link_path(link_path: &Path, fhs_root: &Path) -> PkgResult<PathBuf> {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor: &Path = link_path;
    // Always strip at least the final component: the link itself may
    // already exist (re-point/upgrade), and canonicalizing IT would
    // follow it into the store — we want the link's physical LOCATION,
    // never its target.
    while let Some(name) = cursor.file_name() {
        tail.push(name);
        let Some(parent) = cursor.parent() else { break };
        cursor = parent;
        if cursor.exists() {
            break;
        }
    }
    let mut out = fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_path_buf());
    for name in tail.iter().rev() {
        out.push(name);
    }
    ensure_activation_contained(out, fhs_root)
}

fn ensure_activation_contained(path: PathBuf, fhs_root: &Path) -> PkgResult<PathBuf> {
    let canonical_root = fs::canonicalize(fhs_root).unwrap_or_else(|_| fhs_root.to_path_buf());
    if path.starts_with(&canonical_root) {
        Ok(path)
    } else {
        Err(PkgError::Build(format!(
            "activation destination {} escapes configured root {}; refusing to modify outside the target",
            path.display(),
            canonical_root.display()
        )))
    }
}

/// Extracts the sorted real-directory ops from the shared activation plan.
pub fn plan_directory_ops(store_dir: &Path, fhs_root: &Path) -> PkgResult<Vec<DirectoryOp>> {
    Ok(plan_activation_ops(store_dir, fhs_root)?
        .into_iter()
        .filter_map(|op| {
            op.directory_mode.map(|mode| DirectoryOp {
                dir_path: op.link_path,
                mode,
            })
        })
        .collect())
}

/// Computes the operations that make `identity`'s store dir live under
/// `fhs_root` (`/` for the system; an env root for `pkg env`). Every real
/// directory and every file/symlink has an entry, sorted by physical path.
pub fn plan_activation_ops(store_dir: &Path, fhs_root: &Path) -> PkgResult<Vec<SymlinkOp>> {
    plan_activation_ops_inner(store_dir, fhs_root, false)
}

fn plan_activation_ops_inner(
    store_dir: &Path,
    fhs_root: &Path,
    include_conffile_links: bool,
) -> PkgResult<Vec<SymlinkOp>> {
    let mut ops = Vec::new();
    let mut stack = vec![store_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(PkgError::Io)? {
            let entry = entry.map_err(PkgError::Io)?;
            let path = entry.path();
            let rel = path.strip_prefix(store_dir).map_err(|_| {
                PkgError::Build(format!(
                    "{} escapes store dir {}",
                    path.display(),
                    store_dir.display()
                ))
            })?;
            if rel.as_os_str() == cache::MANIFEST_NAME
                || rel.as_os_str() == cache::RECIPE_MANIFEST_NAME
            {
                continue; // store bookkeeping, not FHS content
            }
            let ftype = entry.file_type().map_err(PkgError::Io)?;
            if ftype.is_dir() {
                let mode = entry.metadata().map_err(PkgError::Io)?.permissions().mode() & 0o7777;
                let dir_path = physical_link_path(&fhs_root.join(rel), fhs_root)?;
                // An existing directory symlink (notably a usrmerge alias)
                // denotes its real target, not a collision to replace.
                let dir_path = fs::canonicalize(&dir_path).unwrap_or(dir_path);
                let dir_path = ensure_activation_contained(dir_path, fhs_root)?;
                ops.push(SymlinkOp {
                    link_path: dir_path,
                    old_target: None,
                    new_target: None,
                    directory_mode: Some(mode),
                });
                stack.push(path);
            } else {
                if !include_conffile_links
                    && ftype.is_file()
                    && (crate::conffile::is_conffile_store_rel(rel)
                        || crate::conffile::is_ld_so_cache_rel(rel))
                {
                    continue;
                }
                // Plan at the link's PHYSICAL location: the relative
                // target must resolve from the directory the kernel
                // actually sees (usrmerge symlinked parents), not the
                // lexical store-relative one. See physical_link_path.
                let link_path = physical_link_path(&fhs_root.join(rel), fhs_root)?;
                ops.push(SymlinkOp {
                    new_target: Some(relative_target(&link_path, &path)),
                    link_path,
                    old_target: None, // filled by `with_old_targets`
                    directory_mode: None,
                });
            }
        }
    }
    ops.sort_by(|a, b| a.link_path.cmp(&b.link_path));
    Ok(ops)
}

/// Fills `old_target` from the live filesystem so the swap list doubles
/// as an inspectable "what changes" report (and so undo's diff view is
/// data, not re-derivation).
pub fn with_old_targets(ops: &mut [SymlinkOp]) {
    for op in ops.iter_mut() {
        op.old_target = fs::read_link(&op.link_path).ok();
    }
}

/// Computes the deactivation ops for one store dir: every FHS link that
/// currently points *into* `store_dir` gets removed. Only links this
/// store dir could own are considered — we walk the store dir's own
/// file list, so a foreign package's link at the same path is left
/// alone (a same-path collision would have been rejected at install).
/// The current-vs-planned comparison resolves both sides lexically, so
/// links written with absolute targets (pre-relative-target pkg builds)
/// still deactivate cleanly.
pub fn plan_deactivation_ops(store_dir: &Path, fhs_root: &Path) -> PkgResult<Vec<SymlinkOp>> {
    let planned = plan_activation_ops_inner(store_dir, fhs_root, true)?;
    let mut ops = Vec::new();
    for mut op in planned {
        if op.directory_mode.is_some() {
            continue;
        }
        let current = fs::read_link(&op.link_path).ok();
        let owned = match (&current, &op.new_target) {
            (Some(cur), Some(new)) => {
                resolve_link_target(&op.link_path, cur) == resolve_link_target(&op.link_path, new)
            }
            _ => false,
        };
        if owned {
            // Keep the RAW current text as old_target: the removal guard
            // in apply_symlink_ops compares it against a fresh read_link,
            // and the two must share a representation.
            op.old_target = current;
            op.new_target = None; // becomes a removal
            ops.push(op);
        }
    }
    Ok(ops)
}

/// Creates package directories in path order. Existing real directories
/// are shared and left untouched; only newly created directories receive
/// the store mode. A file or symlink at the directory path is a collision.
pub fn apply_directory_ops(ops: &[DirectoryOp]) -> PkgResult<()> {
    let mut ops: Vec<&DirectoryOp> = ops.iter().collect();
    ops.sort_by(|a, b| a.dir_path.cmp(&b.dir_path));
    for op in ops {
        match fs::symlink_metadata(&op.dir_path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(PkgError::Build(format!(
                    "cannot activate directory {}: path exists and is not a directory",
                    op.dir_path.display()
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&op.dir_path).map_err(PkgError::Io)?;
                fs::set_permissions(&op.dir_path, fs::Permissions::from_mode(op.mode))
                    .map_err(PkgError::Io)?;
            }
            Err(e) => return Err(PkgError::Io(e)),
        }
    }
    Ok(())
}

/// Applies activation ops: all real directories are created first, then
/// each new link is created at `<path>.pkg-new` and `rename(2)`d over the
/// destination. Removals unlink only the expected link and never remove a
/// directory. This shared entry point also serves named environments.
///
/// Interruption leaves a *consistent* (if stale-link) tree: either the
/// old link or the new one, never a half-written one. Recovery is the
/// next transaction's staging, exactly like §7.5.
pub fn apply_symlink_ops(ops: &[SymlinkOp]) -> PkgResult<()> {
    let directories: Vec<DirectoryOp> = ops
        .iter()
        .filter_map(|op| {
            op.directory_mode.map(|mode| DirectoryOp {
                dir_path: op.link_path.clone(),
                mode,
            })
        })
        .collect();
    apply_directory_ops(&directories)?;
    for op in ops {
        if op.directory_mode.is_some() {
            continue;
        }
        match &op.new_target {
            Some(target) => {
                if let Some(parent) = op.link_path.parent() {
                    fs::create_dir_all(parent).map_err(PkgError::Io)?;
                }
                let tmp = op.link_path.with_extension("pkg-new");
                let _ = fs::remove_file(&tmp);
                std::os::unix::fs::symlink(target, &tmp).map_err(PkgError::Io)?;
                fs::rename(&tmp, &op.link_path).map_err(PkgError::Io)?;
            }
            None => {
                // Removal: only remove if it still points where we
                // expect — never unlink something a later transaction
                // already re-pointed.
                if fs::read_link(&op.link_path).ok().as_deref() == op.old_target.as_deref() {
                    let _ = fs::remove_file(&op.link_path);
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Store staging
// ---------------------------------------------------------------------

/// The store root for `arch` among `store_roots`: amd64 takes the
/// root *containing* `.store` directly; i686 takes a `lib32` tree when
/// one was provided (§6.1). With a single root (the common caller) it
/// serves both arches.
pub fn store_root_for(arch: Arch, store_roots: &[PathBuf]) -> PkgResult<PathBuf> {
    match store_roots {
        [] => Err(PkgError::Build("no store roots configured".into())),
        [only] => Ok(only.clone()),
        [primary, lib32, ..] => Ok(match arch {
            Arch::Amd64 => primary.clone(),
            Arch::I686 => lib32.clone(),
        }),
    }
}

/// Stages `pkgdir` into the store as `identity` and verifies the result:
/// assemble under `<store_root>/.stage/<dir_name>`, (re)write and verify
/// the store manifest, then rename into place. The rename is the
/// commit point for the *filesystem* half of the transaction; the DB
/// commit that follows is last (§7.5).
///
/// Returns the final store dir.
pub fn stage_into_store(
    pkgdir: &Path,
    identity: &Identity,
    store_root: &Path,
) -> PkgResult<PathBuf> {
    let dir_name = identity.store_dir_name();
    let final_dir = store_root.join(&dir_name);
    let stage_root = store_root.join(STAGE_DIR_NAME);
    fs::create_dir_all(&stage_root).map_err(PkgError::Io)?;
    let staged = stage_root.join(&dir_name);

    if staged.exists() {
        fs::remove_dir_all(&staged).map_err(PkgError::Io)?;
    }
    // Same-filesystem rename when possible (§7.5/§7.6's same-fs
    // discipline); copy+remove as the cross-fs fallback for test
    // environments with a tmpfs build root.
    if fs::rename(pkgdir, &staged).is_err() {
        copy_dir_recursive(pkgdir, &staged)?;
        fs::remove_dir_all(pkgdir).map_err(PkgError::Io)?;
    }

    // Verify before the rename into the store proper: a tree that
    // fails its own manifest never becomes addressable under its
    // canonical name.
    cache::write_manifest(&staged)?;
    cache::verify_manifest(&staged)?;

    if final_dir.exists() {
        fs::remove_dir_all(&final_dir).map_err(PkgError::Io)?;
    }
    fs::rename(&staged, &final_dir).map_err(PkgError::Io)?;
    Ok(final_dir)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> PkgResult<()> {
    let permissions = fs::metadata(src).map_err(PkgError::Io)?.permissions();
    fs::create_dir_all(dst).map_err(PkgError::Io)?;
    for entry in fs::read_dir(src).map_err(PkgError::Io)? {
        let entry = entry.map_err(PkgError::Io)?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        let ftype = entry.file_type().map_err(PkgError::Io)?;
        if ftype.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if ftype.is_symlink() {
            let link = fs::read_link(&path).map_err(PkgError::Io)?;
            let _ = fs::remove_file(&target);
            std::os::unix::fs::symlink(link, &target).map_err(PkgError::Io)?;
        } else {
            fs::copy(&path, &target).map_err(PkgError::Io)?;
        }
    }
    fs::set_permissions(dst, permissions).map_err(PkgError::Io)?;
    Ok(())
}

// ---------------------------------------------------------------------
// The ONE activation path (normal transactions AND undo)
// ---------------------------------------------------------------------

/// A package set expressed as identities + explicitness, the common
/// currency of normal transactions (from the resolver/plan) and undo
/// (from the generation table).
#[derive(Debug, Clone)]
pub struct ActivationSet {
    /// name+arch → (identity, installed_explicitly)
    pub members: BTreeMap<(String, Arch), (Identity, bool)>,
}

impl ActivationSet {
    /// The currently installed set, from the DB.
    pub fn current(conn: &Connection) -> PkgResult<Self> {
        let mut members = BTreeMap::new();
        for row in queries::list_installed_packages(conn)? {
            let identity = Identity {
                name: row.name.clone(),
                version: row.version.clone(),
                abi_tag: row.abi_tag,
                opt_tag: row
                    .opt_tag
                    .parse()
                    .map_err(|e| PkgError::Parse(format!("bad opt_tag in packages row: {e}")))?,
                arch: row.arch,
            };
            members.insert((row.name, row.arch), (identity, row.installed_explicitly));
        }
        Ok(ActivationSet { members })
    }

    /// A generation's pinned set (undo's target).
    pub fn from_generation(rows: Vec<GenerationPackageRow>) -> PkgResult<Self> {
        let mut members = BTreeMap::new();
        for row in rows {
            let identity = Identity {
                name: row.name.clone(),
                version: row.version,
                abi_tag: row.abi_tag,
                opt_tag: row
                    .opt_tag
                    .parse()
                    .map_err(|e| PkgError::Parse(format!("bad opt_tag in generation row: {e}")))?,
                arch: row.arch,
            };
            members.insert((row.name, row.arch), (identity, row.installed_explicitly));
        }
        Ok(ActivationSet { members })
    }

    /// The symmetric difference vs. `current`: identities to activate
    /// (in self, not current — or at a different identity) and to
    /// deactivate (in current, not self — or superseded).
    pub fn diff(&self, current: &ActivationSet) -> (Vec<Identity>, Vec<(Identity, bool)>) {
        let mut activate = Vec::new();
        let mut deactivate = Vec::new();
        for (key, (identity, _)) in &self.members {
            match current.members.get(key) {
                Some((cur, _)) if cur == identity => {}
                _ => activate.push(identity.clone()),
            }
        }
        for (key, (identity, explicit)) in &current.members {
            match self.members.get(key) {
                Some((target, _)) if target == identity => {}
                _ => deactivate.push((identity.clone(), *explicit)),
            }
        }
        (activate, deactivate)
    }

    /// Every store dir this set references, checked for existence
    /// against `store_roots`. Returns the missing dirs (empty = all
    /// present). This is the *pre-staging* existence check (Issue 5
    /// §5.5.3): it runs before any filesystem mutation, so a
    /// non-restorable target fails atomically with the full missing
    /// list.
    pub fn missing_store_dirs(&self, store_roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut missing = Vec::new();
        for (identity, _) in self.members.values() {
            let dir_name = identity.store_dir_name();
            let exists = store_roots.iter().any(|root| root.join(&dir_name).is_dir());
            if !exists {
                missing.push(PathBuf::from(dir_name));
            }
        }
        missing.sort();
        missing
    }
}

/// Re-sync ops for a *rebuild-in-place*: the store dir was just
/// replaced with new content under the same identity, so the
/// package-set diff is empty — but the new build may add files (new
/// links needed) or drop files (old links now stale). Returns:
///
/// 1. activation ops for every file in the fresh store dir (rename
///    swap re-points existing links harmlessly), and
/// 2. removal ops for every live FHS link that points into this store
///    dir but has no counterpart in the new file list.
///
/// The walk is bounded to the top-level directories the store dir
/// actually ships (usr, bin, sbin, …) — never the whole root.
pub fn plan_resync_ops(store_dir: &Path, fhs_root: &Path) -> PkgResult<Vec<SymlinkOp>> {
    let mut ops = plan_activation_ops(store_dir, fhs_root)?;
    let planned: std::collections::BTreeSet<PathBuf> =
        ops.iter().map(|o| o.link_path.clone()).collect();

    for entry in fs::read_dir(store_dir).map_err(PkgError::Io)? {
        let entry = entry.map_err(PkgError::Io)?;
        let top = entry.file_name();
        if top == cache::MANIFEST_NAME || top == cache::RECIPE_MANIFEST_NAME {
            continue;
        }
        let walk_root = fhs_root.join(&top);
        if !walk_root.is_dir() {
            continue;
        }
        let mut stack = vec![walk_root];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).map_err(PkgError::Io)?.flatten() {
                let path = entry.path();
                let Ok(ftype) = entry.file_type() else {
                    continue;
                };
                if ftype.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !ftype.is_symlink() || planned.contains(&path) {
                    continue;
                }
                let Ok(target) = fs::read_link(&path) else {
                    continue;
                };
                let resolved = resolve_link_target(&path, &target);
                // A live link pointing into this store dir with no file
                // in the new build: stale, remove it.
                if resolved.starts_with(store_dir) && !resolved.exists() {
                    ops.push(SymlinkOp {
                        link_path: path,
                        old_target: Some(target),
                        new_target: None,
                        directory_mode: None,
                    });
                }
            }
        }
    }
    ops.sort_by(|a, b| a.link_path.cmp(&b.link_path));
    Ok(ops)
}

/// Runs the root's ldconfig to regenerate /etc/ld.so.cache from the
/// live ld.so.conf after activation linked a package-shipped cache over
/// it (`ldconfig -r <root>` for non-`/ ` roots). Best-effort: failures
/// warn, never fail the transaction — the loader's compiled-in default
/// dirs cover yakimo-native layouts, and on a foreign host where the
/// packaged ldconfig cannot even exec (e.g. a NixOS dev box building
/// into a scratch root) the e2e roots are self-consistent anyway.
fn regenerate_ld_so_cache() {
    let root = pkg_core::paths::root();
    let ldconfig = root.join("sbin/ldconfig");
    if !ldconfig.exists() {
        return;
    }
    let mut cmd = std::process::Command::new(&ldconfig);
    if root != Path::new("/") {
        cmd.arg("-r").arg(root);
    }
    match cmd.status() {
        Ok(s) if s.success() => {}
        other => eprintln!("pkg: warning: ldconfig regeneration failed: {other:?}"),
    }
}

/// The one stage→activate→commit path. `target` is the complete
/// post-transaction set. Caller supplies the generation-recording
/// closure so the same path serves `record_generation` (normal) and
/// `record_undo_generation` (undo) without a second code path.
///
/// Order of operations, per §7.5:
/// 1. verify every to-activate store dir exists (atomic pre-fail),
/// 2. apply the symlink ops (rename-based swaps),
/// 3. DB transaction LAST: package rows + generation record, one commit.
pub fn activate_identities<F>(
    conn: &Connection,
    target: &ActivationSet,
    store_roots: &[PathBuf],
    record_generation: F,
) -> PkgResult<ActivationReport>
where
    F: FnOnce(&Connection) -> PkgResult<i64>,
{
    let current = ActivationSet::current(conn)?;
    let (activate, deactivate) = target.diff(&current);

    // (1) Existence check before ANY mutation (Issue 5 §5.5.3's
    // atomicity guarantee applies to normal transactions too).
    let mut missing = Vec::new();
    for identity in &activate {
        let dir_name = identity.store_dir_name();
        if !store_roots.iter().any(|r| r.join(&dir_name).is_dir()) {
            missing.push(PathBuf::from(dir_name));
        }
    }
    if !missing.is_empty() {
        return Err(PkgError::NotFound(format!(
            "cannot activate: store dirs missing (pruned?):\n  {}",
            missing
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n  ")
        )));
    }

    let fhs_root = pkg_core::paths::root().to_path_buf();
    let mut hooks = crate::hooks::HookPlan::default();
    for identity in activate
        .iter()
        .chain(deactivate.iter().map(|(identity, _)| identity))
    {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        if store_dir.is_dir() {
            let plan = crate::hooks::hook_plan_in_store(&store_dir)?;
            hooks.operations.extend(plan.operations);
        }
    }
    for (identity, _) in target.members.values() {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        if store_dir.is_dir() {
            let plan = crate::hooks::hook_plan_in_store(&store_dir)?;
            for item in plan.items {
                hooks.insert_item_with_origin(item, &identity.name);
            }
        }
    }
    for (identity, _) in &deactivate {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        if store_dir.is_dir() {
            let outgoing = crate::hooks::hook_plan_in_store(&store_dir)?;
            hooks
                .remove_openrc_links
                .extend(collect_enabled_openrc_links(&outgoing.items));
        }
    }

    // (2) Real directories first, then symlink swaps. Deactivation is
    // link-only: package directories remain available to other packages.
    let mut ops = Vec::new();
    for identity in &activate {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        ops.extend(plan_activation_ops(&store_dir, &fhs_root)?);
    }
    for (identity, _) in &deactivate {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        if store_dir.is_dir() {
            ops.extend(plan_deactivation_ops(&store_dir, &fhs_root)?);
        }
    }
    with_old_targets(&mut ops);
    apply_symlink_ops(&ops)?;

    let mut active_trees = Vec::new();
    for (identity, _) in target.members.values() {
        let root = store_root_for(identity.arch, store_roots)?;
        let store_dir = root.join(identity.store_dir_name());
        if store_dir.is_dir() {
            active_trees.push((identity.clone(), store_dir));
        }
    }
    let active_conffile_files = conffile_file_map_for_trees(&active_trees)?;
    let imported_paths = crate::config_files::import_config_paths(&fhs_root).unwrap_or_default();
    reconcile_imported_conffile_tracking(conn, &active_conffile_files, &imported_paths)?;

    let mut package_identities = BTreeMap::new();
    for row in queries::list_installed_packages(conn)? {
        let opt_tag = row
            .opt_tag
            .parse::<pkg_core::OptTag>()
            .map_err(|e| PkgError::Db(format!("invalid opt_tag for package {}: {e}", row.id)))?;
        package_identities.insert(
            row.id,
            Identity {
                name: row.name,
                version: row.version,
                abi_tag: row.abi_tag,
                opt_tag,
                arch: row.arch,
            },
        );
    }
    let mut prior = BTreeMap::new();
    for row in queries::list_conffile_state(conn)? {
        if let Some(owner) = package_identities.get(&row.package_id) {
            prior.insert(
                row.path,
                crate::conffile::PriorConffile {
                    owner: owner.clone(),
                    original_hash: row.original_hash,
                },
            );
        }
    }
    let outcome = crate::conffile::apply_conffiles_for_set(
        &fhs_root,
        &active_trees,
        &prior,
        &imported_paths,
    )?;
    let crate::conffile::ConffileApplyOutcome {
        entries: outcome_entries,
        notes: outcome_notes,
    } = outcome;
    let mut still_active_paths: BTreeSet<String> = outcome_entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    still_active_paths.extend(imported_paths.iter().cloned());
    crate::conffile::remove_unmodified_orphan_conffiles(&fhs_root, &still_active_paths, &prior)?;

    let imported_owners = &active_conffile_files;
    let mut entries_by_path: BTreeMap<String, crate::conffile::ConffileEntry> = outcome_entries
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    for path in &imported_paths {
        if let Some((owner, store_file)) = imported_owners.get(path) {
            let original_hash = match prior.get(path) {
                Some(row) => row.original_hash.clone(),
                None => sha256_hex(&fs::read(store_file)?),
            };
            entries_by_path.insert(
                path.clone(),
                crate::conffile::ConffileEntry {
                    path: path.clone(),
                    owner: owner.clone(),
                    original_hash,
                },
            );
        }
    }
    let all_entries: Vec<crate::conffile::ConffileEntry> = entries_by_path.into_values().collect();
    for note in &outcome_notes {
        eprintln!("pkg: note: {note}");
    }

    // A just-activated package shipping sbin/ldconfig (glibc) means the
    // loader world changed: regenerate the live ld.so.cache from the
    // live ld.so.conf NOW, mid-transaction — subsequent builds in this
    // same transaction spawn tools against this root. (The glibc recipe
    // no longer ships a cache file at all: it is a generated host
    // artifact, and its build-sandbox contents would hide every other
    // directory the live config knew. The recipe does ship an
    // ld.so.conf.d drop-in putting its libdir first, so a foreign
    // root's older libc loses the soname race and loader/libc stay a
    // consistent pair.)
    if activate.iter().any(|id| {
        store_root_for(id.arch, store_roots)
            .map(|r| r.join(id.store_dir_name()).join("sbin/ldconfig").exists())
            .unwrap_or(false)
    }) {
        regenerate_ld_so_cache();
    }

    // (3) DB commit LAST: the whole package-set change and its
    // generation record commit atomically together (Issue 2 §2 /
    // Issue 5 §5.8).
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| PkgError::Db(e.to_string()))?;
    let tx_result = (|| -> PkgResult<i64> {
        conn.execute("DELETE FROM conffile_state", [])
            .map_err(|e| PkgError::Db(e.to_string()))?;
        for (identity, _) in &deactivate {
            // `dependencies` references package ids through plain
            // (non-cascading) foreign keys, so both edge directions
            // must go before the row itself — otherwise the FK check
            // rejects the delete.
            let dep_id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM packages
                     WHERE name = ?1 AND version = ?2 AND abi_tag = ?3 AND opt_tag = ?4 AND arch = ?5",
                    rusqlite::params![
                        identity.name,
                        identity.version.to_string(),
                        identity.abi_tag.to_string(),
                        identity.opt_tag.to_string(),
                        identity.arch.to_string(),
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| PkgError::Db(e.to_string()))?;
            if let Some(id) = dep_id {
                conn.execute(
                    "DELETE FROM dependencies WHERE package_id = ?1 OR depends_on_id = ?1",
                    rusqlite::params![id],
                )
                .map_err(|e| PkgError::Db(e.to_string()))?;
            }
            conn.execute(
                "DELETE FROM packages
                 WHERE name = ?1 AND version = ?2 AND abi_tag = ?3 AND opt_tag = ?4 AND arch = ?5",
                rusqlite::params![
                    identity.name,
                    identity.version.to_string(),
                    identity.abi_tag.to_string(),
                    identity.opt_tag.to_string(),
                    identity.arch.to_string(),
                ],
            )
            .map_err(|e| PkgError::Db(e.to_string()))?;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for identity in &activate {
            let explicit = target
                .members
                .get(&(identity.name.clone(), identity.arch))
                .map(|(_, e)| *e)
                .unwrap_or(false);
            let pid = pkg_core::PackageId {
                name: identity.name.clone(),
                version: identity.version.clone(),
                abi_tag: identity.abi_tag,
                arch: identity.arch,
            };
            queries::insert_package_with_opt_tag(
                conn,
                &pid,
                &identity.opt_tag.to_string(),
                Track::Source,
                now,
                explicit,
            )?;
        }
        upsert_conffile_entries(conn, &all_entries)?;
        record_generation(conn)
    })();
    match tx_result {
        Ok(gen_id) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| PkgError::Db(e.to_string()))?;
            Ok(ActivationReport {
                activated: activate.iter().map(|i| i.store_dir_name()).collect(),
                deactivated: deactivate.iter().map(|(i, _)| i.store_dir_name()).collect(),
                symlink_ops: ops.iter().filter(|op| op.directory_mode.is_none()).count(),
                generation_id: gen_id,
                hooks,
            })
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActivationReport {
    pub activated: Vec<String>,
    pub deactivated: Vec<String>,
    pub symlink_ops: usize,
    pub generation_id: i64,
    pub hooks: crate::hooks::HookPlan,
}

/// Per-package activation used by the orchestrator for a freshly built
/// node (Issue 4.2.5: a cascade is N of these transactions, one per
/// package, sharing a `cascade_id`).
pub fn activate_built_package(
    conn: &Connection,
    pkgdir: &Path,
    node: &PlanNode,
    store_roots: &[PathBuf],
    command: &str,
    cascade_id: Option<&str>,
) -> PkgResult<ActivationReport> {
    let identity = Identity {
        name: node.name.clone(),
        version: node.version.clone(),
        abi_tag: node.abi_tag,
        opt_tag: node.opt_tag.clone(),
        arch: node.arch,
    };
    let root = store_root_for(node.arch, store_roots)?;
    let recipe_manifest = node.recipe.dir.join("pkg-meta.toml");
    if recipe_manifest.is_file() {
        fs::copy(recipe_manifest, pkgdir.join(cache::RECIPE_MANIFEST_NAME))
            .map_err(PkgError::Io)?;
    }

    // A rebuild-in-place (same identity, recipe changed) produces an
    // empty package-set diff below — without help, the fresh store
    // dir's *new* files would never get FHS links and dropped files
    // would leave stale ones. Detect it BEFORE staging and re-sync the
    // link tree against the new content after it.
    let rebuild_in_place = ActivationSet::current(conn)?
        .members
        .get(&(identity.name.clone(), identity.arch))
        .is_some_and(|(cur, _)| cur == &identity);
    let previous_plan = if rebuild_in_place {
        crate::hooks::hook_plan_in_store(&root.join(identity.store_dir_name()))?
    } else {
        crate::hooks::HookPlan::default()
    };

    stage_into_store(pkgdir, &identity, &root)?;
    if rebuild_in_place {
        let store_dir = root.join(identity.store_dir_name());
        apply_symlink_ops(&plan_resync_ops(&store_dir, pkg_core::paths::root())?)?;
    }

    // The target set = current set with this identity swapped in.
    // Explicitness: an existing row's flag is preserved; a first
    // install takes the node's `requested` flag (cascade rebuilds of
    // dependencies stay non-explicit, §16.6).
    let mut target = ActivationSet::current(conn)?;
    let explicit = target
        .members
        .get(&(identity.name.clone(), identity.arch))
        .map(|(_, e)| *e)
        .unwrap_or(node.requested);
    target
        .members
        .insert((identity.name.clone(), identity.arch), (identity, explicit));
    let command = command.to_string();
    let cascade = cascade_id.map(str::to_string);
    let command_for_gen = command.clone();
    // Dependency edges (§9) are part of the same commit as the package
    // row: removal protection, autoremove, and `pkg why` all read them.
    let edges = node.recipe.manifest.dependency_edges();
    let name_for_edges = node.name.clone();
    let arch_for_edges = node.arch;
    let mut report = activate_identities(conn, &target, store_roots, move |c| {
        let gen = queries::record_generation(
            c,
            &command_for_gen,
            GenerationKind::Upgrade,
            cascade.as_deref(),
        )?;
        queries::record_dependency_edges(c, &name_for_edges, arch_for_edges, &edges)?;
        Ok(gen)
    })?;
    report.hooks.operations.extend(previous_plan.operations);
    report
        .hooks
        .operations
        .extend(node.recipe.manifest.hooks.iter().copied());
    report
        .hooks
        .remove_openrc_links
        .extend(collect_enabled_openrc_links(&previous_plan.items));
    Ok(report)
}

fn collect_enabled_openrc_links(
    items: &BTreeSet<pkg_core::HookItem>,
) -> BTreeSet<(String, String)> {
    let mut links = BTreeSet::new();
    for item in items {
        if let pkg_core::HookItem::OpenrcService(svc) = item {
            if svc.enable {
                links.insert((svc.name.clone(), svc.runlevel.clone()));
            }
        }
    }
    links
}

fn package_row_id(conn: &Connection, identity: &Identity) -> PkgResult<Option<i64>> {
    conn.query_row(
        "SELECT id FROM packages
         WHERE name = ?1 AND version = ?2 AND abi_tag = ?3 AND opt_tag = ?4 AND arch = ?5",
        rusqlite::params![
            identity.name,
            identity.version.to_string(),
            identity.abi_tag.to_string(),
            identity.opt_tag.to_string(),
            identity.arch.to_string(),
        ],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| PkgError::Db(e.to_string()))
}

pub fn active_conffile_file_map(
    conn: &Connection,
    store_roots: &[PathBuf],
) -> PkgResult<BTreeMap<String, (Identity, PathBuf)>> {
    let mut trees = Vec::new();
    for (identity, _) in ActivationSet::current(conn)?.members.values() {
        let store_dir = store_root_for(identity.arch, store_roots)?.join(identity.store_dir_name());
        if store_dir.is_dir() {
            trees.push((identity.clone(), store_dir));
        }
    }
    conffile_file_map_for_trees(&trees)
}

fn conffile_file_map_for_trees(
    trees: &[(Identity, PathBuf)],
) -> PkgResult<BTreeMap<String, (Identity, PathBuf)>> {
    let mut sorted_trees = trees.to_vec();
    sorted_trees.sort_by_key(|(identity, _)| identity.store_dir_name());
    let mut files = BTreeMap::new();
    for (identity, store_dir) in &sorted_trees {
        for rel in crate::conffile::conffile_rel_paths_in_store(store_dir)? {
            files
                .entry(format!("/{}", rel.display()))
                .or_insert_with(|| (identity.clone(), store_dir.join(&rel)));
        }
    }
    Ok(files)
}

pub fn reconcile_imported_conffile_tracking(
    conn: &Connection,
    active_conffile_files: &BTreeMap<String, (Identity, PathBuf)>,
    current_import_paths: &BTreeSet<String>,
) -> PkgResult<()> {
    let tracked = queries::list_imported_config_paths(conn)?;
    let existing: BTreeMap<String, String> = queries::list_conffile_state(conn)?
        .into_iter()
        .map(|row| (row.path, row.original_hash))
        .collect();

    for path in tracked {
        if current_import_paths.contains(&path) {
            continue;
        }
        queries::delete_imported_config_path(conn, &path)?;
        if let Some((owner, store_file)) = active_conffile_files.get(&path) {
            let pristine_hash = sha256_hex(&fs::read(store_file)?);
            if existing.contains_key(&path) {
                conn.execute(
                    "UPDATE conffile_state SET original_hash = ?1 WHERE path = ?2",
                    rusqlite::params![pristine_hash, path],
                )
                .map_err(|e| PkgError::Db(e.to_string()))?;
            } else if let Some(package_id) = package_row_id(conn, owner)? {
                queries::upsert_conffile_state(conn, &path, package_id, &pristine_hash)?;
            }
        }
    }

    for path in current_import_paths {
        let Some((owner, store_file)) = active_conffile_files.get(path) else {
            continue;
        };
        queries::insert_imported_config_path(conn, path)?;
        if !existing.contains_key(path) {
            if let Some(package_id) = package_row_id(conn, owner)? {
                let pristine_hash = sha256_hex(&fs::read(store_file)?);
                queries::upsert_conffile_state(conn, path, package_id, &pristine_hash)?;
            }
        }
    }
    Ok(())
}

fn upsert_conffile_entries(
    conn: &Connection,
    entries: &[crate::conffile::ConffileEntry],
) -> PkgResult<()> {
    for entry in entries {
        if let Some(package_id) = package_row_id(conn, &entry.owner)? {
            queries::upsert_conffile_state(conn, &entry.path, package_id, &entry.original_hash)?;
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

// ---------------------------------------------------------------------
// Undo (Issue 5)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct UndoReport {
    pub reactivated: Vec<String>,
    pub deactivated: Vec<String>,
    pub generation_id: i64,
    pub hooks: crate::hooks::HookPlan,
    /// Pin re-check warnings (§5.6: warn, never block).
    pub pin_warnings: Vec<String>,
    /// Stated-every-time limitations (§5.1: /etc is not reverted).
    pub notes: Vec<String>,
}

/// The generation id whose package set is currently live: for a normal
/// latest generation, itself; after an undo, the pre-transaction state
/// the undo restored. Undo rows must NOT count as the live transaction
/// themselves — otherwise a second `pkg undo` could only ever re-apply
/// what the first one reverted (toggle), never step further back the
/// way §5.3's sequential chain requires.
pub fn live_state_gen(gens: &[GenerationRow]) -> PkgResult<i64> {
    let latest = gens
        .last()
        .ok_or_else(|| PkgError::NotFound("no generations recorded; nothing to undo".into()))?;
    Ok(match (latest.kind, latest.undoes) {
        (GenerationKind::Undo, Some(undone)) => pre_transaction_gen(gens, undone),
        _ => latest.id,
    })
}

/// First generation of the cascade transaction `t` belongs to — `t`
/// itself when it has no `cascade_id`. A rebuild cascade is N
/// per-package transactions sharing one `cascade_id` (§4.2.5); undo
/// treats them as a single unit.
fn cascade_first(gens: &[GenerationRow], t: i64) -> i64 {
    gens.iter()
        .find(|g| g.id == t)
        .and_then(|g| g.cascade_id.clone())
        .map(|c| {
            gens.iter()
                .filter(|g| g.cascade_id.as_deref() == Some(c.as_str()))
                .map(|g| g.id)
                .min()
                .unwrap_or(t)
        })
        .unwrap_or(t)
}

/// The generation whose package set was live before transaction `t`
/// ran — counting `t`'s whole cascade as one transaction. `pkg undo n`
/// restores exactly this state.
pub fn pre_transaction_gen(gens: &[GenerationRow], t: i64) -> i64 {
    cascade_first(gens, t) - 1
}

/// Restores the package set of generation `gen_id` (`pkg undo`,
/// Issue 5).
///
/// Hard rules enforced here, in order:
///
/// 1. **Sequential-only (§5.3):** `gen_id` must be the state
///    immediately preceding the live one (the live state is computed
///    through [`live_state_gen`], so undo rows don't toggle). Anything
///    older is refused with an explanation and the sequential path
///    (`pkg undo` × k) named.
/// 2. **Schema version (§5.8):** package-set semantics must be compatible;
///    the additive v3→v4 hook-state migration explicitly preserves undo.
/// 3. **glibc:** refuse undo only while a glibc stage is pending (`exception-reviewed:` safety gate).
/// 4. **Existence (§5.5.3):** every store dir the target needs must
///    exist *before staging*; any missing → atomic failure listing all
///    of them.
///
/// Pins are re-checked after the swap and violations are *warnings*
/// (§5.6: undo is not a resolution).
fn glibc_pending_state(conn: &Connection, flag_path: &Path) -> PkgResult<bool> {
    Ok(flag_path.exists() || queries::pending_glibc(conn)?.is_some())
}

pub fn undo_to_generation(
    conn: &Connection,
    gen_id: i64,
    store_roots: &[PathBuf],
) -> PkgResult<UndoReport> {
    let gens = queries::list_generations(conn)?;
    let latest = gens
        .last()
        .ok_or_else(|| PkgError::NotFound("no generations recorded; nothing to undo".into()))?;
    let target = queries::get_generation(conn, gen_id)?
        .ok_or_else(|| PkgError::NotFound(format!("no generation with id {gen_id}")))?;

    // (1) Sequential-only.
    let live = live_state_gen(&gens)?;
    let expected = pre_transaction_gen(&gens, live);
    if gen_id != expected {
        return Err(PkgError::Resolution(format!(
            "undo is strictly sequential: generation {gen_id} is not the state \
             immediately preceding the current one (generation {live}).\n\
             Out-of-order undo would require re-solving against historical \
             constraints the system no longer has; sequential undo steps \
             through states the system provably occupied.\n\
             To go back further: run `pkg undo` repeatedly."
        )));
    }

    // v4 only adds hook failure state; v3 and v4 generation package sets
    // have identical semantics and remain safe to restore.
    if !(3..=SCHEMA_VERSION).contains(&target.schema_ver) {
        return Err(PkgError::Db(format!(
            "generation {gen_id} was recorded under incompatible schema v{} \
             (current: v{SCHEMA_VERSION})",
            target.schema_ver
        )));
    }

    let target_set =
        ActivationSet::from_generation(queries::generation_package_set(conn, gen_id)?)?;
    let current_set = ActivationSet::current(conn)?;
    let glibc_of = |set: &ActivationSet| {
        set.members
            .iter()
            .find(|((name, _), _)| name == "glibc")
            .map(|(_, (id, _))| id.store_dir_name())
    };
    let glibc_pending =
        glibc_pending_state(conn, &pkg_core::paths::at(crate::glibc::PENDING_FLAG))?;
    match (glibc_of(&target_set), glibc_of(&current_set)) {
        (Some(t), Some(c)) if t != c && glibc_pending => {
            return Err(PkgError::Gate(format!(
                "generation {gen_id} carries a different glibc ({t} vs current {c}) while a staged glibc update is pending.\n\
                 Allow the pending glibc-apply swap to complete or roll it back via \
                 `glibc-apply --rollback` from the recovery path instead of symlink undo."
            )));
        }
        _ => {}
    }

    // (4) Pre-staging existence check — atomic failure, full list.
    let missing = target_set.missing_store_dirs(store_roots);
    if !missing.is_empty() {
        return Err(PkgError::NotFound(format!(
            "generation {gen_id} is no longer restorable: required store dirs \
             were pruned (check `pkg history`; a past `pkg clean` released \
             them):\n  {}",
            missing
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n  ")
        )));
    }

    // The swap itself: the SAME stage→activate machinery as any
    // transaction, with the generation table playing the resolver's
    // role (Issue 5 §5.2).
    let command = format!("pkg undo {gen_id}");
    let undone_id = latest.id;
    let command_for_gen = command.clone();
    let report = activate_identities(conn, &target_set, store_roots, move |c| {
        queries::record_undo_generation(c, &command_for_gen, undone_id, None)
    })?;

    // Post-undo pin re-check (§5.6): warn, never block.
    let pin_warnings = recheck_pins(conn);

    let notes = vec![
        "undo restores the package set and symlink tree only; /etc config \
         files are NOT reverted (conffile state may have been migrated \
         forward by the newer software — reconcile via the package's hooks)"
            .to_string(),
        "processes started since the undone transaction may still hold \
         deleted inodes of the newer library versions; run `pkg audit` and \
         `pkg apply-pending-restarts` to restart affected services"
            .to_string(),
    ];

    Ok(UndoReport {
        reactivated: report.activated,
        deactivated: report.deactivated,
        generation_id: report.generation_id,
        hooks: report.hooks,
        pin_warnings,
        notes,
    })
}

/// Warns when the restored set violates a pin (Issue 5 §5.6). Pins are
/// deliberately NOT modified — they constrain future resolutions, and
/// undo is not a resolution.
fn recheck_pins(conn: &Connection) -> Vec<String> {
    let mut warnings = Vec::new();
    let pins_path = pkg_core::paths::at("/var/lib/pkg/config/pins.toml");
    let Ok(text) = fs::read_to_string(&pins_path) else {
        return warnings; // no pins file → nothing to check
    };
    let Ok(pins) = pkg_resolver::PinSet::from_toml_str(&text) else {
        return warnings; // unparseable pins are install-time's problem
    };
    let Ok(installed) = queries::list_installed_packages(conn) else {
        return warnings;
    };
    for row in installed {
        if let Some(pin) = pins.get(&row.name) {
            if !pin.allows(&row.version, Some(&row.abi_tag)) {
                warnings.push(format!(
                    "warning: restored {} {} violates an existing pin; \
                     consider `pkg unpin {0}` or re-upgrading (undo does not \
                     modify pins — they constrain future resolutions only)",
                    row.name, row.version
                ));
            }
        }
    }
    warnings
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pkg_core::{AbiTag, OptTag};

    fn identity(name: &str, version: &str, abi: u32) -> Identity {
        Identity {
            name: name.to_string(),
            version: version.parse().unwrap(),
            abi_tag: AbiTag(abi),
            opt_tag: OptTag::none(),
            arch: Arch::Amd64,
        }
    }

    fn set(pairs: Vec<(Identity, bool)>) -> ActivationSet {
        ActivationSet {
            members: pairs
                .into_iter()
                .map(|(id, e)| ((id.name.clone(), id.arch), (id, e)))
                .collect(),
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn diff_reports_both_directions() {
        let current = set(vec![
            (identity("openssl", "3.0.13", 1), false),
            (identity("curl", "8.0", 2), true),
        ]);
        let target = set(vec![
            (identity("openssl", "3.0.14", 1), false), // version changed
            (identity("git", "2.44", 1), true),        // new
        ]);
        let (activate, deactivate) = target.diff(&current);
        let act: Vec<&str> = activate.iter().map(|i| i.name.as_str()).collect();
        let deact: Vec<&str> = deactivate.iter().map(|(i, _)| i.name.as_str()).collect();
        assert!(act.contains(&"openssl") && act.contains(&"git"));
        assert!(deact.contains(&"openssl") && deact.contains(&"curl"));
    }

    #[test]
    fn diff_noop_when_identical() {
        let a = set(vec![(identity("zlib", "1.3", 4), true)]);
        let (act, deact) = a.diff(&a.clone());
        assert!(act.is_empty() && deact.is_empty());
    }

    #[test]
    fn missing_dirs_lists_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        // Only zlib's store dir exists.
        fs::create_dir_all(root.join(identity("zlib", "1.3", 4).store_dir_name())).unwrap();
        let target = set(vec![
            (identity("zlib", "1.3", 4), true),
            (identity("openssl", "3.0.14", 1), false),
            (identity("curl", "8.0", 2), true),
        ]);
        let missing = target.missing_store_dirs(&[root]);
        assert_eq!(missing.len(), 2);
        assert!(missing
            .iter()
            .any(|p| p.to_string_lossy().contains("openssl")));
        assert!(missing.iter().any(|p| p.to_string_lossy().contains("curl")));
    }

    #[test]
    fn symlink_swap_roundtrip() {
        // Store dir with a lib; activate into a fake FHS root.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/foo-1.0+ab1");
        fs::create_dir_all(store.join("usr/lib")).unwrap();
        fs::write(store.join("usr/lib/libfoo.so.1"), b"elf").unwrap();
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(&fhs).unwrap();

        let mut ops = plan_activation_ops(&store, &fhs).unwrap();
        with_old_targets(&mut ops);
        apply_symlink_ops(&ops).unwrap();
        let link = fhs.join("usr/lib/libfoo.so.1");
        // The link text is relative (chroot-safe) and resolves to the
        // store file.
        let text = fs::read_link(&link).unwrap();
        assert!(text.is_relative(), "link text must be relative: {text:?}");
        assert_eq!(
            resolve_link_target(&link, &text),
            store.join("usr/lib/libfoo.so.1")
        );

        // Re-point the same link at a new store dir: rename swap, and
        // old_target recorded.
        let store2 = tmp.path().join("store/foo-1.1+ab1");
        fs::create_dir_all(store2.join("usr/lib")).unwrap();
        fs::write(store2.join("usr/lib/libfoo.so.1"), b"elf2").unwrap();
        let mut ops2 = plan_activation_ops(&store2, &fhs).unwrap();
        with_old_targets(&mut ops2);
        let file_op = ops2.iter().find(|op| op.link_path == link).unwrap();
        assert_eq!(file_op.old_target.as_deref(), Some(text.as_path()));
        apply_symlink_ops(&ops2).unwrap();
        let text2 = fs::read_link(&link).unwrap();
        assert_eq!(
            resolve_link_target(&link, &text2),
            store2.join("usr/lib/libfoo.so.1")
        );

        // Deactivation removes only links still pointing into store2.
        let rm = plan_deactivation_ops(&store2, &fhs).unwrap();
        assert_eq!(rm.len(), 1);
        assert!(rm[0].new_target.is_none());
        apply_symlink_ops(&rm).unwrap();
        assert!(!link.exists() && !link.is_symlink());
    }

    #[test]
    fn activation_through_usrmerge_symlinked_parent_resolves() {
        // usrmerge layout: <fhs>/lib64 is a SYMLINK to usr/lib64. The
        // kernel resolves a relative link target from the physical
        // parent (/usr/lib64), so planning at the lexical path
        // (/lib64/…) would dangle the loader link and kill every exec.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/glibc-2.42+ab1");
        fs::create_dir_all(store.join("lib64/empty")).unwrap();
        fs::set_permissions(store.join("lib64/empty"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(store.join("lib64/ld-linux-x86-64.so.2"), b"elf").unwrap();
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(fhs.join("usr/lib64")).unwrap();
        std::os::unix::fs::symlink("usr/lib64", fhs.join("lib64")).unwrap();

        let mut ops = plan_activation_ops(&store, &fhs).unwrap();
        let link_path = fhs.join("usr/lib64/ld-linux-x86-64.so.2");
        assert!(ops.iter().any(|op| op.link_path == link_path));
        assert!(ops
            .iter()
            .any(|op| op.link_path == fhs.join("usr/lib64/empty")));
        with_old_targets(&mut ops);
        apply_symlink_ops(&ops).unwrap();

        // The link resolves through the usrmerge alias to the store
        // file under KERNEL semantics (canonicalize follows everything).
        let via_alias = fhs.join("lib64/ld-linux-x86-64.so.2");
        assert_eq!(
            fs::canonicalize(&via_alias).unwrap(),
            fs::canonicalize(store.join("lib64/ld-linux-x86-64.so.2")).unwrap()
        );
        assert_eq!(mode(&fhs.join("lib64/empty")), 0o700);
    }

    #[test]
    fn activation_rejects_absolute_symlinked_parent_outside_root() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/glibc-2.43+ab1");
        fs::create_dir_all(store.join("lib64/empty")).unwrap();
        fs::write(store.join("lib64/ld-linux-x86-64.so.2"), b"elf").unwrap();
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(&fhs).unwrap();
        let outside = tmp.path().join("outside/usr/lib64");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fhs.join("lib64")).unwrap();

        let error = plan_activation_ops(&store, &fhs).unwrap_err();
        assert!(error.to_string().contains("escapes configured root"));
        assert!(!outside.join("ld-linux-x86-64.so.2").exists());
        assert!(!outside.join("empty").exists());
    }

    #[test]
    fn deactivation_matches_legacy_absolute_targets() {
        // A link written by a pre-relative-target build (absolute text)
        // must still deactivate: the comparison resolves both sides.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/foo-1.0+ab1");
        fs::create_dir_all(store.join("usr/lib")).unwrap();
        fs::write(store.join("usr/lib/libfoo.so.1"), b"elf").unwrap();
        let fhs = tmp.path().join("fhs");
        let link = fhs.join("usr/lib/libfoo.so.1");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(store.join("usr/lib/libfoo.so.1"), &link).unwrap();

        let rm = plan_deactivation_ops(&store, &fhs).unwrap();
        assert_eq!(rm.len(), 1, "absolute-target link must be recognized");
        apply_symlink_ops(&rm).unwrap();
        assert!(!link.exists() && !link.is_symlink());
    }

    #[test]
    fn relative_target_climbs_from_link_parent() {
        let link = Path::new("/usr/bin/sqlite3");
        let target = Path::new("/usr/lib/pkg/.store/sqlite-3.45.3+ab1/usr/bin/sqlite3");
        assert_eq!(
            relative_target(link, target),
            PathBuf::from("../lib/pkg/.store/sqlite-3.45.3+ab1/usr/bin/sqlite3")
        );
        // Round-trip through the lexical resolver.
        assert_eq!(
            resolve_link_target(link, &relative_target(link, target)),
            target
        );
    }

    #[test]
    fn empty_directories_activate_with_store_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/empty-1.0+ab1");
        for (rel, dir_mode) in [("usr/lib/private", 0o700), ("var/tmp/sticky", 0o1777)] {
            let path = store.join(rel);
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(dir_mode)).unwrap();
        }
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(&fhs).unwrap();

        let directory_ops = plan_directory_ops(&store, &fhs).unwrap();
        assert!(directory_ops
            .windows(2)
            .all(|pair| pair[0].dir_path < pair[1].dir_path));
        apply_symlink_ops(&plan_activation_ops(&store, &fhs).unwrap()).unwrap();

        assert!(fhs.join("usr/lib/private").is_dir());
        assert_eq!(mode(&fhs.join("usr/lib/private")), 0o700);
        assert!(fhs.join("var/tmp/sticky").is_dir());
        assert_eq!(mode(&fhs.join("var/tmp/sticky")), 0o1777);
    }

    #[test]
    fn activation_preserves_existing_directory_modes_and_content() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/dirs-1.0+ab1");
        fs::create_dir_all(store.join("usr/lib/existing")).unwrap();
        fs::create_dir_all(store.join("usr/lib/new")).unwrap();
        fs::set_permissions(
            store.join("usr/lib/existing"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(
            store.join("usr/lib/new"),
            fs::Permissions::from_mode(0o1777),
        )
        .unwrap();
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(fhs.join("usr/lib/existing")).unwrap();
        fs::set_permissions(
            fhs.join("usr/lib/existing"),
            fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        fs::write(fhs.join("usr/lib/existing/keep"), b"local").unwrap();

        apply_symlink_ops(&plan_activation_ops(&store, &fhs).unwrap()).unwrap();

        assert_eq!(mode(&fhs.join("usr/lib/existing")), 0o751);
        assert_eq!(
            fs::read(fhs.join("usr/lib/existing/keep")).unwrap(),
            b"local"
        );
        assert_eq!(mode(&fhs.join("usr/lib/new")), 0o1777);
    }

    #[test]
    fn activation_rejects_non_directory_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("usr/lib");
        fs::create_dir_all(&parent).unwrap();
        let file = parent.join("file-collision");
        fs::write(&file, b"keep").unwrap();
        let symlink = parent.join("symlink-collision");
        std::os::unix::fs::symlink("missing-target", &symlink).unwrap();

        for path in [&file, &symlink] {
            let err = apply_directory_ops(&[DirectoryOp {
                dir_path: path.clone(),
                mode: 0o700,
            }])
            .unwrap_err();
            assert!(err.to_string().contains("not a directory"));
        }
        assert_eq!(fs::read(file).unwrap(), b"keep");
        assert_eq!(fs::read_link(symlink).unwrap(), Path::new("missing-target"));
    }

    #[test]
    fn resync_adds_empty_dirs_and_deactivation_leaves_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store/foo-1.0+ab1");
        fs::create_dir_all(store.join("usr/bin")).unwrap();
        fs::create_dir_all(store.join("usr/share/old-empty")).unwrap();
        fs::write(store.join("usr/bin/keep"), b"k").unwrap();
        fs::write(store.join("usr/bin/dropped"), b"d").unwrap();
        let fhs = tmp.path().join("fhs");
        fs::create_dir_all(&fhs).unwrap();
        apply_symlink_ops(&plan_activation_ops(&store, &fhs).unwrap()).unwrap();
        assert!(fhs.join("usr/bin/dropped").is_symlink());

        fs::remove_dir_all(&store).unwrap();
        fs::create_dir_all(store.join("usr/bin")).unwrap();
        fs::create_dir_all(store.join("usr/share/new-private")).unwrap();
        fs::create_dir_all(store.join("usr/share/new-sticky")).unwrap();
        fs::set_permissions(
            store.join("usr/share/new-private"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(
            store.join("usr/share/new-sticky"),
            fs::Permissions::from_mode(0o1777),
        )
        .unwrap();
        fs::write(store.join("usr/bin/keep"), b"k2").unwrap();
        fs::write(store.join("usr/bin/added"), b"a").unwrap();

        apply_symlink_ops(&plan_resync_ops(&store, &fhs).unwrap()).unwrap();
        assert!(fhs.join("usr/bin/added").is_symlink());
        assert!(!fhs.join("usr/bin/dropped").is_symlink());
        assert_eq!(mode(&fhs.join("usr/share/new-private")), 0o700);
        assert_eq!(mode(&fhs.join("usr/share/new-sticky")), 0o1777);
        assert!(fhs.join("usr/share/old-empty").is_dir());
        assert_eq!(
            resolve_link_target(
                &fhs.join("usr/bin/keep"),
                &fs::read_link(fhs.join("usr/bin/keep")).unwrap()
            ),
            store.join("usr/bin/keep")
        );

        apply_symlink_ops(&plan_deactivation_ops(&store, &fhs).unwrap()).unwrap();
        assert!(!fhs.join("usr/bin/keep").is_symlink());
        assert!(!fhs.join("usr/bin/added").is_symlink());
        assert!(fhs.join("usr/share/old-empty").is_dir());
        assert!(fhs.join("usr/share/new-private").is_dir());
        assert!(fhs.join("usr/share/new-sticky").is_dir());
    }

    #[test]
    fn staging_copy_preserves_empty_directory_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("usr/lib/private")).unwrap();
        fs::create_dir_all(src.join("var/tmp/sticky")).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        fs::set_permissions(
            src.join("usr/lib/private"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(
            src.join("var/tmp/sticky"),
            fs::Permissions::from_mode(0o1777),
        )
        .unwrap();
        let dst = tmp.path().join("dst");

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(mode(&dst), 0o750);
        assert_eq!(mode(&dst.join("usr/lib/private")), 0o700);
        assert_eq!(mode(&dst.join("var/tmp/sticky")), 0o1777);
    }

    #[test]
    fn glibc_pending_state_detects_flag_file_or_db_row() {
        let tmp = tempfile::tempdir().unwrap();
        let flag = tmp.path().join("glibc-pending");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        pkg_db::schema::init_schema(&conn).unwrap();

        assert!(!glibc_pending_state(&conn, &flag).unwrap());

        fs::write(&flag, b"protocol = 1\n").unwrap();
        assert!(glibc_pending_state(&conn, &flag).unwrap());
        fs::remove_file(&flag).unwrap();
        assert!(!glibc_pending_state(&conn, &flag).unwrap());

        let pending = queries::PendingGlibc {
            protocol: queries::GLIBC_PENDING_PROTOCOL,
            target_version: "2.44".parse().unwrap(),
            staged_sha256: "a".repeat(64),
            glibc_apply_sha256: "b".repeat(64),
            created_at: 1_700_000_000,
        };
        queries::set_pending_glibc(&conn, &pending).unwrap();
        assert!(glibc_pending_state(&conn, &flag).unwrap());
        queries::clear_pending_glibc(&conn).unwrap();
        assert!(!glibc_pending_state(&conn, &flag).unwrap());
    }

    #[test]
    fn activation_plan_skips_conffile_symlinks_only_for_activation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let fhs = tmp.path().join("root");
        fs::create_dir_all(store.join("etc/init.d")).unwrap();
        fs::create_dir_all(fhs.join("etc")).unwrap();
        fs::write(store.join("etc/base.conf"), b"base\n").unwrap();
        fs::write(store.join("etc/init.d/testd"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("base.conf", store.join("etc/mtab")).unwrap();
        std::os::unix::fs::symlink(store.join("etc/base.conf"), fhs.join("etc/base.conf")).unwrap();

        let activation = plan_activation_ops(&store, &fhs).unwrap();
        let non_dir_paths: BTreeSet<PathBuf> = activation
            .iter()
            .filter(|op| op.directory_mode.is_none())
            .map(|op| op.link_path.clone())
            .collect();
        assert!(non_dir_paths.contains(&fhs.join("etc/init.d/testd")));
        assert!(non_dir_paths.contains(&fhs.join("etc/mtab")));
        assert!(!non_dir_paths.contains(&fhs.join("etc/base.conf")));
        assert!(activation
            .iter()
            .any(|op| op.link_path == fhs.join("etc") && op.directory_mode.is_some()));

        let deactivation = plan_deactivation_ops(&store, &fhs).unwrap();
        assert!(deactivation
            .iter()
            .any(|op| op.link_path == fhs.join("etc/base.conf") && op.new_target.is_none()));
    }

    #[test]
    fn conffile_db_state_survives_package_row_replacement() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        pkg_db::schema::init_schema(&conn).unwrap();

        let insert_pkg = |id: &Identity| -> i64 {
            queries::insert_package_with_opt_tag(
                &conn,
                &pkg_core::PackageId {
                    name: id.name.clone(),
                    version: id.version.clone(),
                    abi_tag: id.abi_tag,
                    arch: id.arch,
                },
                &id.opt_tag.to_string(),
                Track::Source,
                0,
                true,
            )
            .unwrap()
        };
        let old_a = identity("a", "1.0", 1);
        let other_b = identity("b", "1.0", 1);
        let pid_old_a = insert_pkg(&old_a);
        let pid_b = insert_pkg(&other_b);

        queries::upsert_conffile_state(&conn, "/etc/a.conf", pid_old_a, "hash-a-old").unwrap();
        queries::upsert_conffile_state(&conn, "/etc/gone.conf", pid_old_a, "hash-gone").unwrap();
        queries::upsert_conffile_state(&conn, "/etc/b.conf", pid_b, "hash-b-old").unwrap();
        queries::upsert_conffile_state(&conn, "/etc/stale-on-b.conf", pid_b, "hash-stale").unwrap();

        let new_a = identity("a", "2.0", 1);
        let entries = vec![
            crate::conffile::ConffileEntry {
                path: "/etc/a.conf".to_string(),
                owner: new_a.clone(),
                original_hash: "hash-a-new".to_string(),
            },
            crate::conffile::ConffileEntry {
                path: "/etc/b.conf".to_string(),
                owner: other_b,
                original_hash: "hash-b-new".to_string(),
            },
        ];

        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.execute("DELETE FROM conffile_state", []).unwrap();
        conn.execute(
            "DELETE FROM packages WHERE id = ?1",
            rusqlite::params![pid_old_a],
        )
        .unwrap();
        let pid_new_a = insert_pkg(&new_a);
        upsert_conffile_entries(&conn, &entries).unwrap();
        conn.execute_batch("COMMIT").unwrap();

        let fk_violations: Vec<rusqlite::Result<()>> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .collect();
        assert!(fk_violations.is_empty());

        let rows = queries::list_conffile_state(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, "/etc/a.conf");
        assert_eq!(rows[0].package_id, pid_new_a);
        assert_ne!(rows[0].package_id, pid_old_a);
        assert_eq!(rows[0].original_hash, "hash-a-new");
        assert_eq!(rows[1].path, "/etc/b.conf");
        assert_eq!(rows[1].package_id, pid_b);
        assert_eq!(rows[1].original_hash, "hash-b-new");
    }

    #[test]
    fn collect_enabled_openrc_links_selects_only_enable_true() {
        let mut items = BTreeSet::new();
        items.insert(pkg_core::HookItem::OpenrcService(
            pkg_core::OpenrcServiceHook {
                name: "testd".into(),
                runlevel: "default".into(),
                enable: true,
            },
        ));
        items.insert(pkg_core::HookItem::OpenrcService(
            pkg_core::OpenrcServiceHook {
                name: "offd".into(),
                runlevel: "boot".into(),
                enable: false,
            },
        ));
        let links = collect_enabled_openrc_links(&items);
        assert_eq!(
            links,
            BTreeSet::from([("testd".to_string(), "default".to_string())])
        );
    }

    #[test]
    fn reconcile_imported_tracking_resets_only_dropped_imports() {
        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        let a_id = identity("a", "1.0", 1);
        let b_id = identity("b", "1.0", 1);
        let a_store = store_root.join(a_id.store_dir_name());
        let b_store = store_root.join(b_id.store_dir_name());
        fs::create_dir_all(a_store.join("etc")).unwrap();
        fs::create_dir_all(b_store.join("etc")).unwrap();
        fs::write(a_store.join("etc/a.conf"), b"pkg-a-pristine\n").unwrap();
        fs::write(b_store.join("etc/b.conf"), b"pkg-b-pristine\n").unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        pkg_db::schema::init_schema(&conn).unwrap();
        for id in [&a_id, &b_id] {
            queries::insert_package_with_opt_tag(
                &conn,
                &pkg_core::PackageId {
                    name: id.name.clone(),
                    version: id.version.clone(),
                    abi_tag: id.abi_tag,
                    arch: id.arch,
                },
                &id.opt_tag.to_string(),
                Track::Source,
                0,
                true,
            )
            .unwrap();
        }
        let pid_a = package_row_id(&conn, &a_id).unwrap().unwrap();
        let pid_b = package_row_id(&conn, &b_id).unwrap().unwrap();
        queries::upsert_conffile_state(&conn, "/etc/a.conf", pid_a, "imported-hash-a").unwrap();
        queries::upsert_conffile_state(&conn, "/etc/b.conf", pid_b, "existing-b-hash").unwrap();
        queries::insert_imported_config_path(&conn, "/etc/a.conf").unwrap();

        let mut files = BTreeMap::new();
        files.insert(
            "/etc/a.conf".to_string(),
            (a_id, a_store.join("etc/a.conf")),
        );
        files.insert(
            "/etc/b.conf".to_string(),
            (b_id, b_store.join("etc/b.conf")),
        );

        let both: BTreeSet<String> = ["/etc/a.conf".to_string(), "/etc/b.conf".to_string()]
            .into_iter()
            .collect();
        reconcile_imported_conffile_tracking(&conn, &files, &both).unwrap();
        assert_eq!(
            queries::list_imported_config_paths(&conn).unwrap(),
            vec!["/etc/a.conf".to_string(), "/etc/b.conf".to_string()]
        );
        let rows = queries::list_conffile_state(&conn).unwrap();
        assert_eq!(rows[1].original_hash, "existing-b-hash");

        let live_root = tmp.path().join("root");
        fs::create_dir_all(live_root.join("etc")).unwrap();
        fs::write(live_root.join("etc/a.conf"), b"imported-content\n").unwrap();

        let only_b: BTreeSet<String> = ["/etc/b.conf".to_string()].into_iter().collect();
        reconcile_imported_conffile_tracking(&conn, &files, &only_b).unwrap();
        assert_eq!(
            queries::list_imported_config_paths(&conn).unwrap(),
            vec!["/etc/b.conf".to_string()]
        );
        let rows = queries::list_conffile_state(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].original_hash, sha256_hex(b"pkg-a-pristine\n"));
        assert_eq!(rows[1].original_hash, "existing-b-hash");
        assert_eq!(
            fs::read(live_root.join("etc/a.conf")).unwrap(),
            b"imported-content\n"
        );

        queries::delete_conffile_state(&conn, "/etc/b.conf").unwrap();
        reconcile_imported_conffile_tracking(&conn, &files, &only_b).unwrap();
        let rows = queries::list_conffile_state(&conn).unwrap();
        let b_row = rows.iter().find(|r| r.path == "/etc/b.conf").unwrap();
        assert_eq!(b_row.package_id, pid_b);
    }
}
