use pkg_core::{Identity, PkgError, PkgResult};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorConffile {
    pub owner: Identity,
    pub original_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConffileEntry {
    pub path: String,
    pub owner: Identity,
    pub original_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConffileApplyOutcome {
    pub entries: Vec<ConffileEntry>,
    pub notes: Vec<String>,
}

pub fn is_conffile_store_rel(rel: &Path) -> bool {
    if rel == Path::new("etc/ld.so.cache") {
        return false;
    }
    let mut components = rel.components();
    if !matches!(components.next(), Some(Component::Normal(name)) if name == "etc") {
        return false;
    }
    match components.next() {
        None => false,
        Some(Component::Normal(name)) if name == "init.d" => false,
        Some(_) => true,
    }
}

pub fn is_ld_so_cache_rel(rel: &Path) -> bool {
    rel == Path::new("etc/ld.so.cache")
}

pub fn conffile_rel_paths_in_store(store_dir: &Path) -> PkgResult<BTreeSet<PathBuf>> {
    let etc_dir = store_dir.join("etc");
    let mut result = BTreeSet::new();
    match fs::symlink_metadata(&etc_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(result),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(err) => return Err(err.into()),
    }
    let mut stack = vec![etc_dir];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let rel = path
                    .strip_prefix(store_dir)
                    .map_err(|err| PkgError::Build(format!("store path prefix mismatch: {err}")))?;
                if is_conffile_store_rel(rel) {
                    result.insert(rel.to_path_buf());
                }
            }
        }
    }
    Ok(result)
}

fn root_join(fhs_root: &Path, path: &Path) -> PkgResult<PathBuf> {
    let mut out = fhs_root.to_path_buf();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(PkgError::Build(format!(
                    "unsafe conffile path outside root: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(out)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = match path.file_name() {
        Some(name) => name.to_os_string(),
        None => OsString::new(),
    };
    name.push(suffix);
    path.with_file_name(name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{:02x}", byte);
    }
    hex
}

fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> PkgResult<()> {
    let parent = path.parent().ok_or_else(|| {
        PkgError::Build(format!("conffile path has no parent: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let mut chosen = None;
    for _ in 0..64 {
        let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".pkg-conf-tmp-{}-{}", std::process::id(), counter));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => {
                chosen = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let (tmp, mut file) = chosen.ok_or_else(|| {
        PkgError::Build(format!(
            "could not create unique conffile temp file in {}",
            parent.display()
        ))
    })?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn store_file_mode(path: &Path) -> PkgResult<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

pub fn apply_conffiles_for_set(
    fhs_root: &Path,
    active_trees: &[(Identity, PathBuf)],
    prior: &BTreeMap<String, PriorConffile>,
    imported_paths: &BTreeSet<String>,
) -> PkgResult<ConffileApplyOutcome> {
    let mut sorted_trees: Vec<&(Identity, PathBuf)> = active_trees.iter().collect();
    sorted_trees.sort_by_key(|(identity, _)| identity.store_dir_name());

    if !imported_paths.contains("/etc/ld.so.cache") {
        for (_, store_dir) in &sorted_trees {
            let store_cache = store_dir.join("etc/ld.so.cache");
            let meta = match fs::symlink_metadata(&store_cache) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let target = root_join(fhs_root, Path::new("etc/ld.so.cache"))?;
            let needs_write = match fs::symlink_metadata(&target) {
                Ok(existing) if existing.file_type().is_file() => {
                    fs::read(&target)? != fs::read(&store_cache)?
                }
                Ok(existing) if existing.file_type().is_symlink() => true,
                Ok(_) => {
                    return Err(PkgError::Build(format!(
                        "ld.so.cache target is not a regular file: {}",
                        target.display()
                    )));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => true,
                Err(err) => return Err(err.into()),
            };
            if needs_write {
                let bytes = fs::read(&store_cache)?;
                let mode = store_file_mode(&store_cache)?;
                atomic_write(&target, &bytes, mode)?;
            }
        }
    }

    let mut shipped: BTreeMap<String, (Identity, PathBuf)> = BTreeMap::new();
    let mut collision_notes: BTreeSet<String> = BTreeSet::new();
    let mut notes = Vec::new();
    for (identity, store_dir) in &sorted_trees {
        for rel in conffile_rel_paths_in_store(store_dir)? {
            let rootfs_path = format!("/{}", rel.to_string_lossy());
            if let Some((chosen_owner, _)) = shipped.get(&rootfs_path) {
                if chosen_owner != identity && collision_notes.insert(rootfs_path.clone()) {
                    notes.push(format!(
                        "conffile collision at {}: keeping {} over {}",
                        rootfs_path,
                        chosen_owner.store_dir_name(),
                        identity.store_dir_name()
                    ));
                }
                continue;
            }
            shipped.insert(rootfs_path, (identity.clone(), store_dir.join(&rel)));
        }
    }

    let mut entries = Vec::new();
    for (p, (owner, store_path)) in &shipped {
        if imported_paths.contains(p) {
            continue;
        }
        let root_path = root_join(fhs_root, Path::new(p))?;
        let pristine_bytes = fs::read(store_path)?;
        let new_hash = sha256_hex(&pristine_bytes);
        let mode = store_file_mode(store_path)?;
        let live_meta = match fs::symlink_metadata(&root_path) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };

        match live_meta {
            None => {
                atomic_write(&root_path, &pristine_bytes, mode)?;
                entries.push(ConffileEntry {
                    path: p.clone(),
                    owner: owner.clone(),
                    original_hash: new_hash,
                });
            }
            Some(meta) if meta.file_type().is_symlink() => {
                atomic_write(&root_path, &pristine_bytes, mode)?;
                entries.push(ConffileEntry {
                    path: p.clone(),
                    owner: owner.clone(),
                    original_hash: new_hash,
                });
            }
            Some(meta) if meta.file_type().is_file() => {
                if let Some(row) = prior.get(p).filter(|row| row.owner == *owner) {
                    let live_hash = sha256_hex(&fs::read(&root_path)?);
                    if live_hash == row.original_hash {
                        if live_hash != new_hash {
                            atomic_write(&root_path, &pristine_bytes, mode)?;
                        }
                    } else if new_hash != row.original_hash {
                        let pkg_new = append_suffix(&root_path, ".pkg-new");
                        atomic_write(&pkg_new, &pristine_bytes, mode)?;
                        notes.push(format!("{}.pkg-new written: local changes kept", p));
                    }
                    entries.push(ConffileEntry {
                        path: p.clone(),
                        owner: owner.clone(),
                        original_hash: new_hash,
                    });
                } else {
                    let live_hash = sha256_hex(&fs::read(&root_path)?);
                    let unmodified = match prior.get(p) {
                        Some(row) => live_hash == row.original_hash,
                        None => live_hash == new_hash,
                    };
                    if unmodified {
                        atomic_write(&root_path, &pristine_bytes, mode)?;
                    } else if live_hash != new_hash {
                        let pkg_new = append_suffix(&root_path, ".pkg-new");
                        atomic_write(&pkg_new, &pristine_bytes, mode)?;
                        notes.push(format!("{}.pkg-new written: local changes kept", p));
                    }
                    entries.push(ConffileEntry {
                        path: p.clone(),
                        owner: owner.clone(),
                        original_hash: new_hash,
                    });
                }
            }
            Some(_) => {
                return Err(PkgError::Build(format!(
                    "conffile target exists and is not a regular file or symlink: {}",
                    root_path.display()
                )));
            }
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ConffileApplyOutcome { entries, notes })
}

pub fn remove_unmodified_orphan_conffiles(
    fhs_root: &Path,
    still_active_paths: &BTreeSet<String>,
    prior: &BTreeMap<String, PriorConffile>,
) -> PkgResult<Vec<String>> {
    let mut removed = Vec::new();
    for (p, row) in prior {
        if still_active_paths.contains(p) {
            continue;
        }
        let root_path = root_join(fhs_root, Path::new(p))?;
        if let Ok(meta) = fs::symlink_metadata(&root_path) {
            if meta.file_type().is_file() {
                let live_hash = sha256_hex(&fs::read(&root_path)?);
                if live_hash == row.original_hash {
                    fs::remove_file(&root_path)?;
                    removed.push(p.clone());
                }
            }
        }
        let pkg_new = append_suffix(&root_path, ".pkg-new");
        match fs::remove_file(&pkg_new) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pkg_core::{AbiTag, Arch, OptTag};
    use std::os::unix::fs::symlink;
    use tempfile::{tempdir, TempDir};

    fn identity(name: &str, version: &str, abi: u32) -> Identity {
        Identity {
            name: name.to_string(),
            version: version.parse().unwrap(),
            abi_tag: AbiTag(abi),
            opt_tag: OptTag::none(),
            arch: Arch::Amd64,
        }
    }

    fn write_store_file(store_dir: &Path, rel: &str, bytes: &[u8], mode: u32) {
        let path = store_dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn sha256_of(path: &Path) -> String {
        sha256_hex(&fs::read(path).unwrap())
    }

    struct Fixture {
        _tmp: TempDir,
        fhs_root: PathBuf,
        store_root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempdir().unwrap();
            let fhs_root = tmp.path().join("root");
            let store_root = tmp.path().join("store");
            fs::create_dir_all(&fhs_root).unwrap();
            fs::create_dir_all(&store_root).unwrap();
            Self {
                _tmp: tmp,
                fhs_root,
                store_root,
            }
        }

        fn store(&self, id: &Identity) -> PathBuf {
            let dir = self.store_root.join(id.store_dir_name());
            fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    #[test]
    fn classification_helpers_match_spec() {
        assert!(is_conffile_store_rel(Path::new("etc/passwd")));
        assert!(!is_conffile_store_rel(Path::new("etc/init.d/sshd")));
        assert!(!is_conffile_store_rel(Path::new("etc/ld.so.cache")));
        assert!(!is_conffile_store_rel(Path::new("usr/lib/x")));
        assert!(!is_conffile_store_rel(Path::new("etc")));
        assert!(is_ld_so_cache_rel(Path::new("etc/ld.so.cache")));
        assert!(!is_ld_so_cache_rel(Path::new("etc/passwd")));
    }

    #[test]
    fn store_walk_finds_regular_conffiles_only() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/passwd", b"root:x:0:0:\n", 0o644);
        write_store_file(&store, "etc/sub/x.conf", b"x=1\n", 0o644);
        write_store_file(&store, "etc/init.d/sshd", b"#!/sbin/openrc-run\n", 0o755);
        write_store_file(&store, "etc/ld.so.cache", b"cache", 0o644);
        fs::create_dir_all(store.join("etc/emptydir")).unwrap();
        symlink("passwd", store.join("etc/mtab")).unwrap();
        symlink("sub/x.conf", store.join("etc/linked.conf")).unwrap();

        let rels = conffile_rel_paths_in_store(&store).unwrap();
        let expected: BTreeSet<PathBuf> =
            [PathBuf::from("etc/passwd"), PathBuf::from("etc/sub/x.conf")]
                .into_iter()
                .collect();
        assert_eq!(rels, expected);
    }

    #[test]
    fn fresh_install_and_symlink_replacement_preserve_store() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/shadow", b"root:*:1::::::\n", 0o600);
        write_store_file(&store, "etc/ld.so.cache", b"cache-bytes", 0o644);

        let store_file = store.join("etc/shadow");
        let before_store_bytes = fs::read(&store_file).unwrap();

        let legacy_target = fx.fhs_root.join("etc/shadow");
        fs::create_dir_all(legacy_target.parent().unwrap()).unwrap();
        symlink(&store_file, &legacy_target).unwrap();

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(id.clone(), store.clone())],
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        let meta = fs::symlink_metadata(&legacy_target).unwrap();
        assert!(meta.file_type().is_file());
        assert!(!meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&legacy_target).unwrap(), before_store_bytes);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].path, "/etc/shadow");
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(&before_store_bytes)
        );

        let cache_meta = fs::symlink_metadata(fx.fhs_root.join("etc/ld.so.cache")).unwrap();
        assert!(cache_meta.file_type().is_file());
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(fs::read(&store_file).unwrap(), before_store_bytes);
    }

    #[test]
    fn same_identity_preserves_user_modifications() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/foo.conf", b"pristine-1\n", 0o644);

        let live = fx.fhs_root.join("etc/foo.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"user-edited\n").unwrap();

        let mut prior = BTreeMap::new();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: id.clone(),
                original_hash: sha256_hex(b"pristine-1\n"),
            },
        );

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(id.clone(), store.clone())],
            &prior,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"user-edited\n");
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(b"pristine-1\n")
        );
        assert!(!append_suffix(&live, ".pkg-new").exists());
    }

    #[test]
    fn atomic_write_sets_mode_and_cleans_temp_files() {
        let fx = Fixture::new();
        let target = fx.fhs_root.join("etc/shadow");
        atomic_write(&target, b"first\n", 0o600).unwrap();
        atomic_write(&target, b"second\n", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for entry in fs::read_dir(target.parent().unwrap()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with(".pkg-conf-tmp-"));
        }
    }

    #[test]
    fn same_identity_rebuild_unmodified_updates_live_file() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/foo.conf", b"pristine-v1\n", 0o644);

        let live = fx.fhs_root.join("etc/foo.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"pristine-v1\n").unwrap();

        let mut prior = BTreeMap::new();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: id.clone(),
                original_hash: sha256_hex(b"pristine-v1\n"),
            },
        );

        write_store_file(&store, "etc/foo.conf", b"pristine-v2\n", 0o640);
        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(id.clone(), store.clone())],
            &prior,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(fs::read(&live).unwrap(), b"pristine-v2\n");
        assert_eq!(
            fs::metadata(&live).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(b"pristine-v2\n")
        );
        assert!(!append_suffix(&live, ".pkg-new").exists());
    }

    #[test]
    fn same_identity_rebuild_modified_pkg_new_rules() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/foo.conf", b"pristine-v2\n", 0o644);

        let live = fx.fhs_root.join("etc/foo.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"user-edited\n").unwrap();

        let mut prior = BTreeMap::new();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: id.clone(),
                original_hash: sha256_hex(b"pristine-v1\n"),
            },
        );

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(id.clone(), store.clone())],
            &prior,
            &BTreeSet::new(),
        )
        .unwrap();
        let pkg_new = append_suffix(&live, ".pkg-new");
        assert_eq!(fs::read(&live).unwrap(), b"user-edited\n");
        assert_eq!(fs::read(&pkg_new).unwrap(), b"pristine-v2\n");
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(b"pristine-v2\n")
        );

        fs::remove_file(&pkg_new).unwrap();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: id.clone(),
                original_hash: sha256_hex(b"pristine-v2\n"),
            },
        );
        let relink =
            apply_conffiles_for_set(&fx.fhs_root, &[(id, store)], &prior, &BTreeSet::new())
                .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"user-edited\n");
        assert!(!pkg_new.exists());
        assert_eq!(
            relink.entries[0].original_hash,
            sha256_hex(b"pristine-v2\n")
        );
    }

    #[test]
    fn upgrade_unmodified_replaces_with_new_pristine() {
        let fx = Fixture::new();
        let old_id = identity("base", "1.0", 1);
        let new_id = identity("base", "2.0", 1);
        let old_store = fx.store(&old_id);
        let new_store = fx.store(&new_id);
        write_store_file(&old_store, "etc/foo.conf", b"old-pristine\n", 0o644);
        write_store_file(&new_store, "etc/foo.conf", b"new-pristine\n", 0o640);

        let live = fx.fhs_root.join("etc/foo.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"old-pristine\n").unwrap();

        let mut prior = BTreeMap::new();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: old_id,
                original_hash: sha256_hex(b"old-pristine\n"),
            },
        );

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(new_id.clone(), new_store)],
            &prior,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"new-pristine\n");
        assert_eq!(
            fs::metadata(&live).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(b"new-pristine\n")
        );
        assert_eq!(outcome.entries[0].owner, new_id);
        assert!(outcome.notes.is_empty());
    }

    #[test]
    fn upgrade_user_modified_writes_pkg_new_and_keeps_live() {
        let fx = Fixture::new();
        let old_id = identity("base", "1.0", 1);
        let new_id = identity("base", "2.0", 1);
        let new_store = fx.store(&new_id);
        write_store_file(&new_store, "etc/foo.conf", b"new-pristine\n", 0o640);

        let live = fx.fhs_root.join("etc/foo.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"user-custom\n").unwrap();

        let mut prior = BTreeMap::new();
        prior.insert(
            "/etc/foo.conf".to_string(),
            PriorConffile {
                owner: old_id,
                original_hash: sha256_hex(b"old-pristine\n"),
            },
        );

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(new_id.clone(), new_store)],
            &prior,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"user-custom\n");
        let pkg_new = fx.fhs_root.join("etc/foo.conf.pkg-new");
        let bad_pkg_new = fx.fhs_root.join("etc/foo.pkg-new");
        assert!(pkg_new.exists());
        assert!(!bad_pkg_new.exists());
        assert_eq!(fs::read(&pkg_new).unwrap(), b"new-pristine\n");
        assert_eq!(
            fs::metadata(&pkg_new).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            outcome.entries[0].original_hash,
            sha256_hex(b"new-pristine\n")
        );
        assert_eq!(outcome.notes.len(), 1);
        assert!(outcome.notes[0].contains("/etc/foo.conf.pkg-new"));
    }

    #[test]
    fn no_prior_row_handles_differing_and_equal_preexisting_files() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/diff.conf", b"pkg-diff\n", 0o644);
        write_store_file(&store, "etc/equal.conf", b"pkg-equal\n", 0o644);

        let diff_live = fx.fhs_root.join("etc/diff.conf");
        let equal_live = fx.fhs_root.join("etc/equal.conf");
        fs::create_dir_all(diff_live.parent().unwrap()).unwrap();
        fs::write(&diff_live, b"local-diff\n").unwrap();
        fs::write(&equal_live, b"pkg-equal\n").unwrap();

        let outcome = apply_conffiles_for_set(
            &fx.fhs_root,
            &[(id, store)],
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(fs::read(&diff_live).unwrap(), b"local-diff\n");
        assert_eq!(
            fs::read(fx.fhs_root.join("etc/diff.conf.pkg-new")).unwrap(),
            b"pkg-diff\n"
        );
        assert!(!fx.fhs_root.join("etc/equal.conf.pkg-new").exists());
        assert_eq!(outcome.entries.len(), 2);
    }

    #[test]
    fn imported_paths_are_skipped_completely() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let store = fx.store(&id);
        write_store_file(&store, "etc/imported.conf", b"pkg\n", 0o644);
        write_store_file(&store, "etc/ld.so.cache", b"cache", 0o644);

        let live = fx.fhs_root.join("etc/imported.conf");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"imported-content\n").unwrap();

        let imported: BTreeSet<String> = [
            "/etc/imported.conf".to_string(),
            "/etc/ld.so.cache".to_string(),
        ]
        .into_iter()
        .collect();
        let outcome =
            apply_conffiles_for_set(&fx.fhs_root, &[(id, store)], &BTreeMap::new(), &imported)
                .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"imported-content\n");
        assert!(!fx.fhs_root.join("etc/imported.conf.pkg-new").exists());
        assert!(!fx.fhs_root.join("etc/ld.so.cache").exists());
        assert!(outcome.entries.is_empty());
    }

    #[test]
    fn orphan_removal_removes_unmodified_and_pkg_new_keeps_modified() {
        let fx = Fixture::new();
        let id = identity("base", "1.0", 1);
        let clean = fx.fhs_root.join("etc/clean.conf");
        let modified = fx.fhs_root.join("etc/modified.conf");
        let link = fx.fhs_root.join("etc/link.conf");
        let kept = fx.fhs_root.join("etc/kept.conf");
        fs::create_dir_all(clean.parent().unwrap()).unwrap();
        fs::write(&clean, b"clean\n").unwrap();
        fs::write(&modified, b"changed\n").unwrap();
        fs::write(&kept, b"kept\n").unwrap();
        symlink("clean.conf", &link).unwrap();

        let store_target = fx.store_root.join("target-file");
        fs::write(&store_target, b"untouched\n").unwrap();
        let link_to_store = fx.fhs_root.join("etc/to-store.conf");
        symlink(&store_target, &link_to_store).unwrap();

        for p in [
            "clean.conf.pkg-new",
            "modified.conf.pkg-new",
            "kept.conf.pkg-new",
        ] {
            fs::write(fx.fhs_root.join("etc").join(p), b"staged\n").unwrap();
        }

        let mut prior = BTreeMap::new();
        for (path, hash) in [
            ("/etc/clean.conf", sha256_of(&clean)),
            ("/etc/modified.conf", sha256_hex(b"orig\n")),
            ("/etc/link.conf", sha256_hex(b"target\n")),
            ("/etc/to-store.conf", sha256_hex(b"untouched\n")),
            ("/etc/kept.conf", sha256_of(&kept)),
        ] {
            prior.insert(
                path.to_string(),
                PriorConffile {
                    owner: id.clone(),
                    original_hash: hash,
                },
            );
        }
        let still_active: BTreeSet<String> = ["/etc/kept.conf".to_string()].into_iter().collect();

        let removed =
            remove_unmodified_orphan_conffiles(&fx.fhs_root, &still_active, &prior).unwrap();
        assert_eq!(removed, vec!["/etc/clean.conf".to_string()]);
        assert!(!clean.exists());
        assert!(modified.exists());
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&link_to_store)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&store_target).unwrap(), b"untouched\n");
        assert!(kept.exists());
        assert!(!fx.fhs_root.join("etc/clean.conf.pkg-new").exists());
        assert!(!fx.fhs_root.join("etc/modified.conf.pkg-new").exists());
        assert!(fx.fhs_root.join("etc/kept.conf.pkg-new").exists());
    }

    #[test]
    fn collisions_resolve_deterministically_by_store_dir_name() {
        let fx = Fixture::new();
        let id_b = identity("alpha", "1.0", 1);
        let id_a = identity("beta", "1.0", 1);
        let store_b = fx.store(&id_b);
        let store_a = fx.store(&id_a);
        write_store_file(&store_b, "etc/foo", b"from-alpha\n", 0o644);
        write_store_file(&store_a, "etc/foo", b"from-beta\n", 0o644);

        assert!(id_b.store_dir_name() < id_a.store_dir_name());
        let trees = vec![(id_a.clone(), store_a), (id_b.clone(), store_b.clone())];
        let outcome =
            apply_conffiles_for_set(&fx.fhs_root, &trees, &BTreeMap::new(), &BTreeSet::new())
                .unwrap();
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].owner, id_b);
        assert_eq!(
            fs::read(fx.fhs_root.join("etc/foo")).unwrap(),
            b"from-alpha\n"
        );
        assert!(outcome.notes.iter().any(|n| n.contains("collision")));
    }
}
