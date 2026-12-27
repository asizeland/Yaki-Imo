use pkg_core::{PkgError, PkgResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn default_mode() -> String {
    "0644".to_string()
}

fn default_root_name() -> String {
    "root".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFileSpec {
    pub path: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_root_name")]
    pub owner: String,
    #[serde(default = "default_root_name")]
    pub group: String,
    #[serde(default)]
    pub restart_services: Vec<String>,
    pub content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFileDoc {
    #[serde(default)]
    config_file: Vec<ConfigFileSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigApplyReport {
    pub applied_paths: Vec<String>,
    pub restarted_services: Vec<String>,
    pub failures: Vec<String>,
}

pub fn load_and_validate_config_specs(root: &Path) -> PkgResult<Vec<ConfigFileSpec>> {
    let specs = load_config_specs_unvalidated(root)?;
    validate_config_specs(root, &specs)?;
    Ok(specs)
}

pub fn import_config_paths(root: &Path) -> PkgResult<BTreeSet<String>> {
    Ok(load_config_specs_unvalidated(root)?
        .into_iter()
        .map(|spec| spec.path)
        .collect())
}

fn load_config_specs_unvalidated(root: &Path) -> PkgResult<Vec<ConfigFileSpec>> {
    let dir = root.join("etc/pkg/config.d");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    let mut files: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension() == Some(OsStr::new("toml")) {
            files.push((entry.file_name(), entry.path()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut specs = Vec::new();
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for (_, file_path) in files {
        let text = fs::read_to_string(&file_path)?;
        let doc: ConfigFileDoc = toml::from_str(&text)
            .map_err(|e| PkgError::Parse(format!("config file {}: {e}", file_path.display())))?;
        for spec in doc.config_file {
            if let Some(prev) = seen.get(&spec.path) {
                return Err(PkgError::Parse(format!(
                    "duplicate config_file path {} in {} and {}",
                    spec.path,
                    prev.display(),
                    file_path.display()
                )));
            }
            seen.insert(spec.path.clone(), file_path.clone());
            specs.push(spec);
        }
    }

    Ok(specs)
}

pub fn validate_config_specs(root: &Path, specs: &[ConfigFileSpec]) -> PkgResult<()> {
    for spec in specs {
        validate_path(root, &spec.path)?;
        if !valid_mode(&spec.mode) {
            return Err(PkgError::Parse(format!(
                "config {} has invalid mode {:?}: expected 0[0-7]{{3}}",
                spec.path, spec.mode
            )));
        }
        resolve_uid(root, &spec.owner).map_err(|e| {
            PkgError::Parse(format!(
                "config {} invalid owner {:?}: {e}",
                spec.path, spec.owner
            ))
        })?;
        resolve_gid(root, &spec.group).map_err(|e| {
            PkgError::Parse(format!(
                "config {} invalid group {:?}: {e}",
                spec.path, spec.group
            ))
        })?;
        for service in &spec.restart_services {
            if !valid_service_name(service) {
                return Err(PkgError::Parse(format!(
                    "config {} has invalid restart service {:?}",
                    spec.path, service
                )));
            }
        }
    }
    Ok(())
}

fn valid_service_name(service: &str) -> bool {
    !service.is_empty()
        && service
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
}

fn valid_mode(mode: &str) -> bool {
    let bytes = mode.as_bytes();
    bytes.len() == 4 && bytes[0] == b'0' && bytes[1..].iter().all(|b| (b'0'..=b'7').contains(b))
}

fn parse_mode(mode: &str) -> PkgResult<u32> {
    if !valid_mode(mode) {
        return Err(PkgError::Parse(format!("invalid mode {mode:?}")));
    }
    u32::from_str_radix(&mode[1..], 8)
        .map_err(|e| PkgError::Parse(format!("invalid mode {mode:?}: {e}")))
}

fn validate_path(root: &Path, path: &str) -> PkgResult<()> {
    if !path.starts_with("/etc/")
        || path == "/etc"
        || path.ends_with('/')
        || path.contains('\0')
        || Path::new(path)
            .components()
            .any(|c| c == Component::ParentDir)
        || path.split('/').any(|seg| seg == "..")
    {
        return Err(PkgError::Parse(format!("invalid config path {path:?}")));
    }

    let etc_dir = root.join("etc");
    let canonical_base = match fs::canonicalize(&etc_dir) {
        Ok(canon) => canon,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::canonicalize(root)?.join("etc"),
        Err(e) => return Err(e.into()),
    };

    let mut current = etc_dir;
    let rel = &path["/etc/".len()..];
    let mut parts: Vec<&str> = rel.split('/').collect();
    parts.pop();

    for part in parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(_) => {
                let resolved = fs::canonicalize(&current).map_err(|e| {
                    PkgError::Parse(format!(
                        "config {path}: cannot resolve intermediate {}: {e}",
                        current.display()
                    ))
                })?;
                if !resolved.starts_with(&canonical_base) {
                    return Err(PkgError::Parse(format!(
                        "config {path}: intermediate {} escapes target /etc",
                        current.display()
                    )));
                }
                if !resolved.is_dir() {
                    return Err(PkgError::Parse(format!(
                        "config {path}: intermediate {} is not a directory",
                        current.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn resolve_named_id(file: &Path, name: &str, kind: &str) -> PkgResult<u32> {
    let text = fs::read_to_string(file).map_err(|e| {
        PkgError::Parse(format!(
            "cannot read {} to resolve {kind} {name:?}: {e}",
            file.display()
        ))
    })?;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 3 && fields[0] == name {
            if let Ok(id) = fields[2].parse::<u32>() {
                return Ok(id);
            }
        }
    }
    Err(PkgError::Parse(format!(
        "unresolvable {kind} {name:?} in {}",
        file.display()
    )))
}

fn resolve_uid(root: &Path, owner: &str) -> PkgResult<u32> {
    if let Ok(uid) = owner.parse::<u32>() {
        return Ok(uid);
    }
    resolve_named_id(&root.join("etc/passwd"), owner, "owner")
}

fn resolve_gid(root: &Path, group: &str) -> PkgResult<u32> {
    if let Ok(gid) = group.parse::<u32>() {
        return Ok(gid);
    }
    resolve_named_id(&root.join("etc/group"), group, "group")
}

fn next_temp_path(parent: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".pkg-config-tmp-{}-{n}", std::process::id()))
}

fn write_temp_file(parent: &Path, bytes: &[u8], mode: u32) -> Result<PathBuf, String> {
    let mut chosen = None;
    for _ in 0..64 {
        let tmp = next_temp_path(parent);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => {
                chosen = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create temp file in {}: {e}",
                    parent.display()
                ))
            }
        }
    }
    let (tmp, mut file) = chosen.ok_or_else(|| {
        format!(
            "failed to allocate unique temp file in {} after 64 attempts",
            parent.display()
        )
    })?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write temp file {}: {e}", tmp.display()));
    }
    Ok(tmp)
}

fn chown_path(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| format!("invalid path {} for chown: {e}", path.display()))?;
    let rc = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("chown {} failed: {err}", path.display()));
    }
    Ok(())
}

fn pkg_prev_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".pkg-prev");
    PathBuf::from(name)
}

fn chroot_or_rc_argv(root: &Path, container_rc: &str, service: &str) -> Vec<String> {
    if root == Path::new("/") {
        vec![
            container_rc.to_string(),
            service.to_string(),
            "restart".to_string(),
        ]
    } else {
        vec![
            "chroot".to_string(),
            root.to_string_lossy().into_owned(),
            container_rc.to_string(),
            service.to_string(),
            "restart".to_string(),
        ]
    }
}

fn restart_argv_for(root: &Path, service: &str) -> PkgResult<Vec<String>> {
    for rel in ["usr/sbin/rc-service", "sbin/rc-service"] {
        if fs::metadata(root.join(rel))
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            let container_rc = format!("/{rel}");
            return Ok(chroot_or_rc_argv(root, &container_rc, service));
        }
    }
    Err(PkgError::Parse(format!(
        "rc-service not found under target root {} for service {service}",
        root.display()
    )))
}

pub fn apply_config_specs(
    root: &Path,
    specs: &[ConfigFileSpec],
    apply_restarts: bool,
) -> ConfigApplyReport {
    let mut report = ConfigApplyReport::default();
    if let Err(e) = validate_config_specs(root, specs) {
        report.failures.push(e.to_string());
        return report;
    }

    for spec in specs {
        let dest = root.join(spec.path.trim_start_matches('/'));
        let Some(parent) = dest.parent() else {
            report
                .failures
                .push(format!("no parent directory for {}", spec.path));
            continue;
        };
        if let Err(e) = fs::create_dir_all(parent) {
            report.failures.push(format!(
                "cannot create parent {} for {}: {e}",
                parent.display(),
                spec.path
            ));
            continue;
        }

        let uid = match resolve_uid(root, &spec.owner) {
            Ok(uid) => uid,
            Err(e) => {
                report.failures.push(format!("{}: {e}", spec.path));
                continue;
            }
        };
        let gid = match resolve_gid(root, &spec.group) {
            Ok(gid) => gid,
            Err(e) => {
                report.failures.push(format!("{}: {e}", spec.path));
                continue;
            }
        };
        let mode = match parse_mode(&spec.mode) {
            Ok(mode) => mode,
            Err(e) => {
                report.failures.push(format!("{}: {e}", spec.path));
                continue;
            }
        };

        let live_meta = fs::symlink_metadata(&dest).ok();
        let is_regular = live_meta.as_ref().map(|m| m.is_file()).unwrap_or(false);
        let live_bytes = if is_regular {
            fs::read(&dest).ok()
        } else {
            None
        };
        let content_bytes = spec.content.as_bytes();

        if live_bytes.as_deref() != Some(content_bytes) {
            if is_regular {
                if let Some(old_bytes) = live_bytes.as_deref() {
                    let live_mode = live_meta
                        .as_ref()
                        .map(|m| m.permissions().mode() & 0o777)
                        .unwrap_or(0o644);
                    let prev = pkg_prev_path(&dest);
                    let prev_tmp = match write_temp_file(parent, old_bytes, live_mode) {
                        Ok(tmp) => tmp,
                        Err(e) => {
                            report.failures.push(format!("{} backup: {e}", spec.path));
                            continue;
                        }
                    };
                    if let Err(e) = fs::rename(&prev_tmp, &prev) {
                        let _ = fs::remove_file(&prev_tmp);
                        report.failures.push(format!(
                            "{} backup rename to {} failed: {e}",
                            spec.path,
                            prev.display()
                        ));
                        continue;
                    }
                }
            }

            let tmp = match write_temp_file(parent, content_bytes, mode) {
                Ok(tmp) => tmp,
                Err(e) => {
                    report.failures.push(format!("{}: {e}", spec.path));
                    continue;
                }
            };
            if let Err(e) = chown_path(&tmp, uid, gid) {
                let _ = fs::remove_file(&tmp);
                report.failures.push(format!("{}: {e}", spec.path));
                continue;
            }
            if let Err(e) = fs::rename(&tmp, &dest) {
                let _ = fs::remove_file(&tmp);
                report.failures.push(format!(
                    "rename {} to {} failed: {e}",
                    tmp.display(),
                    dest.display()
                ));
                continue;
            }
            report.applied_paths.push(spec.path.clone());
        } else if let Some(meta) = live_meta.as_ref() {
            let cur_mode = meta.mode() & 0o777;
            if cur_mode != mode || meta.uid() != uid || meta.gid() != gid {
                let applied = fs::set_permissions(&dest, Permissions::from_mode(mode))
                    .map_err(|e| format!("chmod {} failed: {e}", dest.display()))
                    .and_then(|()| chown_path(&dest, uid, gid));
                match applied {
                    Ok(()) => report.applied_paths.push(spec.path.clone()),
                    Err(e) => report.failures.push(format!("{}: {e}", spec.path)),
                }
            }
        }
    }

    if apply_restarts {
        let services: BTreeSet<&str> = specs
            .iter()
            .flat_map(|spec| spec.restart_services.iter().map(String::as_str))
            .collect();
        for service in services {
            let argv = match restart_argv_for(root, service) {
                Ok(argv) => argv,
                Err(e) => {
                    report.failures.push(format!("restart {service}: {e}"));
                    continue;
                }
            };
            match Command::new(&argv[0]).args(&argv[1..]).output() {
                Ok(out) if out.status.success() => {
                    report.restarted_services.push(service.to_string());
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let trimmed = stderr.trim();
                    let tail: String = trimmed
                        .chars()
                        .rev()
                        .take(400)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    report.failures.push(format!(
                        "restart {service} via {:?} exited with {}: {}",
                        argv, out.status, tail
                    ));
                }
                Err(e) => {
                    report.failures.push(format!(
                        "restart {service} via {:?} failed to spawn: {e}",
                        argv
                    ));
                }
            }
        }
    }

    report
}

pub fn apply_imported_configs(root: &Path, apply_restarts: bool) -> PkgResult<ConfigApplyReport> {
    let specs = load_and_validate_config_specs(root)?;
    Ok(apply_config_specs(root, &specs, apply_restarts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn setup_root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("etc")).expect("etc");
        fs::write(
            root.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nborsch:x:1000:100:b:/home/b:/bin/sh\n",
        )
        .expect("passwd");
        fs::write(root.join("etc/group"), "root:x:0:\nusers:x:100:b\n").expect("group");
        (tmp, root)
    }

    fn self_ids() -> (String, String) {
        (
            unsafe { libc::getuid() }.to_string(),
            unsafe { libc::getgid() }.to_string(),
        )
    }

    fn spec_for(path: &str, content: &str) -> ConfigFileSpec {
        let (uid, gid) = self_ids();
        ConfigFileSpec {
            path: path.to_string(),
            mode: "0644".to_string(),
            owner: uid,
            group: gid,
            restart_services: Vec::new(),
            content: content.to_string(),
        }
    }

    #[test]
    fn load_sorted_toml_literal_strings_and_ignore_non_matching() {
        let (_tmp, root) = setup_root();
        let dir = root.join("etc/pkg/config.d");
        fs::create_dir_all(dir.join("sub.toml")).expect("subdir");
        fs::write(dir.join("ignored.txt"), "not valid [[[ toml").expect("txt");
        fs::write(
            dir.join("b.toml"),
            "[[config_file]]\npath = \"/etc/z.conf\"\ncontent = '''\nZ first\nZ second\n'''\n",
        )
        .expect("b.toml");
        fs::write(
            dir.join("a.toml"),
            "[[config_file]]\npath = \"/etc/a.conf\"\nmode = \"0600\"\ncontent = '''raw \\n \"quoted\" $HOME'''\n",
        )
        .expect("a.toml");

        let specs = load_and_validate_config_specs(&root).expect("load ok");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].path, "/etc/a.conf");
        assert_eq!(specs[0].mode, "0600");
        assert_eq!(specs[0].owner, "root");
        assert_eq!(specs[0].group, "root");
        assert_eq!(specs[0].content, "raw \\n \"quoted\" $HOME");
        assert_eq!(specs[1].path, "/etc/z.conf");
        assert_eq!(specs[1].mode, "0644");
        assert_eq!(specs[1].content, "Z first\nZ second\n");
    }

    #[test]
    fn missing_config_dir_is_empty() {
        let (_tmp, root) = setup_root();
        assert_eq!(load_and_validate_config_specs(&root).unwrap(), Vec::new());
    }

    #[test]
    fn rejects_unknown_fields_and_top_level_tables() {
        let (_tmp, root) = setup_root();
        let dir = root.join("etc/pkg/config.d");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("bad.toml"),
            "[[config_file]]\npath = \"/etc/a\"\ncontent = \"x\"\nextra = 1\n",
        )
        .unwrap();
        assert!(load_and_validate_config_specs(&root).is_err());

        fs::write(
            dir.join("bad.toml"),
            "[other]\nkey = 1\n[[config_file]]\npath = \"/etc/a\"\ncontent = \"x\"\n",
        )
        .unwrap();
        assert!(load_and_validate_config_specs(&root).is_err());

        fs::write(dir.join("bad.toml"), "top = \"nope\"\n").unwrap();
        assert!(load_and_validate_config_specs(&root).is_err());
    }

    #[test]
    fn duplicate_paths_rejected_and_nothing_written() {
        let (_tmp, root) = setup_root();
        let dir = root.join("etc/pkg/config.d");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("a.toml"),
            "[[config_file]]\npath = \"/etc/dup.conf\"\ncontent = \"one\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("b.toml"),
            "[[config_file]]\npath = \"/etc/dup.conf\"\ncontent = \"two\"\n",
        )
        .unwrap();
        let err = load_and_validate_config_specs(&root).unwrap_err();
        assert!(err.to_string().contains("/etc/dup.conf"));
        assert!(apply_imported_configs(&root, false).is_err());
        assert!(!root.join("etc/dup.conf").exists());

        fs::write(
            dir.join("b.toml"),
            "[[config_file]]\npath = \"/etc/dup2.conf\"\ncontent = \"a\"\n[[config_file]]\npath = \"/etc/dup2.conf\"\ncontent = \"b\"\n",
        )
        .unwrap();
        assert!(load_and_validate_config_specs(&root).is_err());
        assert!(!root.join("etc/dup2.conf").exists());
    }

    #[test]
    fn path_and_mode_validation_rules() {
        let (_tmp, root) = setup_root();
        for bad in [
            "/etc",
            "etc/foo",
            "/etc/../root/x",
            "/etc/sub/",
            "/etc/a\0b",
        ] {
            let s = spec_for(bad, "x");
            assert!(
                validate_config_specs(&root, &[s]).is_err(),
                "{bad:?} accepted"
            );
        }
        for bad in ["644", "07777", "0800", "064", ""] {
            let mut s = spec_for("/etc/ok.conf", "x");
            s.mode = bad.to_string();
            assert!(
                validate_config_specs(&root, &[s]).is_err(),
                "mode {bad:?} accepted"
            );
        }
        for good in ["0644", "0000", "0777"] {
            let mut s = spec_for("/etc/ok.conf", "x");
            s.mode = good.to_string();
            assert!(
                validate_config_specs(&root, &[s]).is_ok(),
                "mode {good:?} rejected"
            );
        }
    }

    #[test]
    fn intermediate_symlink_containment() {
        let (tmp, root) = setup_root();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("etc/link")).unwrap();
        let bad = spec_for("/etc/link/file", "x");
        let err = validate_config_specs(&root, &[bad]).unwrap_err();
        assert!(err.to_string().contains("/etc/link/file"));

        let real = root.join("etc/real");
        fs::create_dir_all(&real).unwrap();
        symlink(&real, root.join("etc/oklink")).unwrap();
        let good = spec_for("/etc/oklink/file", "x");
        assert!(validate_config_specs(&root, &[good]).is_ok());
    }

    #[test]
    fn owner_and_group_resolution() {
        let (_tmp, root) = setup_root();
        assert_eq!(resolve_uid(&root, "borsch").unwrap(), 1000);
        assert_eq!(resolve_gid(&root, "users").unwrap(), 100);
        assert_eq!(resolve_uid(&root, "0").unwrap(), 0);
        assert_eq!(resolve_gid(&root, "42").unwrap(), 42);

        let mut s = spec_for("/etc/owned.conf", "x");
        s.owner = "missing-user".to_string();
        let err = validate_config_specs(&root, &[s]).unwrap_err();
        assert!(err.to_string().contains("/etc/owned.conf"));
        assert!(err.to_string().contains("missing-user"));

        let mut s2 = spec_for("/etc/owned.conf", "x");
        s2.group = "missing-group".to_string();
        let err2 = validate_config_specs(&root, &[s2]).unwrap_err();
        assert!(err2.to_string().contains("missing-group"));
    }

    #[test]
    fn restart_services_field_validation() {
        let (_tmp, root) = setup_root();
        let mut bad = spec_for("/etc/r.conf", "x");
        bad.restart_services = vec!["".to_string()];
        assert!(validate_config_specs(&root, &[bad]).is_err());
        let mut bad2 = spec_for("/etc/r.conf", "x");
        bad2.restart_services = vec!["sshd;rm".to_string()];
        assert!(validate_config_specs(&root, &[bad2]).is_err());
        let mut ok = spec_for("/etc/r.conf", "x");
        ok.restart_services = vec!["sshd".to_string(), "foo@bar.service".to_string()];
        assert!(validate_config_specs(&root, &[ok]).is_ok());
    }

    #[test]
    fn apply_replaces_symlink_without_touching_store() {
        let (tmp, root) = setup_root();
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let store_file = store_dir.join("passwd");
        fs::write(&store_file, "old-store-content").unwrap();
        let dest = root.join("etc/passwd.test");
        symlink(&store_file, &dest).unwrap();

        let spec = spec_for("/etc/passwd.test", "new-config-content\n");
        let report = apply_config_specs(&root, &[spec], false);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.applied_paths, vec!["/etc/passwd.test"]);
        let meta = fs::symlink_metadata(&dest).unwrap();
        assert!(meta.is_file());
        assert!(!meta.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "new-config-content\n");
        assert_eq!(
            fs::read_to_string(&store_file).unwrap(),
            "old-store-content"
        );
        assert!(!fs::symlink_metadata(pkg_prev_path(&dest)).is_ok());
    }

    #[test]
    fn pkg_prev_backups_and_mode_only_updates() {
        let (_tmp, root) = setup_root();
        let dest = root.join("etc/foo.conf");
        fs::write(&dest, "A").unwrap();
        fs::set_permissions(&dest, Permissions::from_mode(0o640)).unwrap();

        let mut spec = spec_for("/etc/foo.conf", "B");
        let r1 = apply_config_specs(&root, std::slice::from_ref(&spec), false);
        assert!(r1.failures.is_empty());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "B");
        let prev = pkg_prev_path(&dest);
        assert_eq!(fs::read_to_string(&prev).unwrap(), "A");
        assert_eq!(fs::metadata(&prev).unwrap().mode() & 0o777, 0o640);

        let r2 = apply_config_specs(&root, std::slice::from_ref(&spec), false);
        assert!(r2.failures.is_empty());
        assert!(r2.applied_paths.is_empty());
        assert_eq!(fs::read_to_string(&prev).unwrap(), "A");

        spec.mode = "0600".to_string();
        let r3 = apply_config_specs(&root, std::slice::from_ref(&spec), false);
        assert!(r3.failures.is_empty());
        assert_eq!(r3.applied_paths, vec!["/etc/foo.conf"]);
        assert_eq!(fs::metadata(&dest).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&prev).unwrap(), "A");

        spec.mode = "0644".to_string();
        spec.content = "C".to_string();
        let r4 = apply_config_specs(&root, &[spec], false);
        assert!(r4.failures.is_empty());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "C");
        assert_eq!(fs::read_to_string(&prev).unwrap(), "B");
    }

    #[test]
    fn validation_failure_writes_zero_files() {
        let (_tmp, root) = setup_root();
        let good = spec_for("/etc/should-not-exist.conf", "data");
        let mut bad = spec_for("/etc/bad.conf", "data");
        bad.mode = "999".to_string();
        let report = apply_config_specs(&root, &[good, bad], false);
        assert!(report.applied_paths.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert!(!root.join("etc/should-not-exist.conf").exists());
        assert!(!root.join("etc/bad.conf").exists());
    }

    #[test]
    fn restart_argv_and_no_restart_when_disabled() {
        let (_tmp, root) = setup_root();
        let rc = root.join("usr/sbin/rc-service");
        fs::create_dir_all(rc.parent().unwrap()).unwrap();
        fs::write(&rc, "#!/bin/sh\ntouch \"$1.marker\"\nexit 0\n").unwrap();
        fs::set_permissions(&rc, Permissions::from_mode(0o755)).unwrap();

        let root_str = root.to_string_lossy().into_owned();
        assert_eq!(
            restart_argv_for(&root, "sshd").unwrap(),
            vec![
                "chroot",
                root_str.as_str(),
                "/usr/sbin/rc-service",
                "sshd",
                "restart"
            ]
        );

        let sbin_root = _tmp.path().join("sbin-root");
        fs::create_dir_all(sbin_root.join("sbin")).unwrap();
        fs::write(sbin_root.join("sbin/rc-service"), "").unwrap();
        let sbin_str = sbin_root.to_string_lossy().into_owned();
        assert_eq!(
            restart_argv_for(&sbin_root, "sshd").unwrap(),
            vec![
                "chroot",
                sbin_str.as_str(),
                "/sbin/rc-service",
                "sshd",
                "restart"
            ]
        );

        let empty_root = _tmp.path().join("empty-root");
        fs::create_dir_all(&empty_root).unwrap();
        let err = restart_argv_for(&empty_root, "sshd").unwrap_err();
        assert!(err.to_string().contains("rc-service"));

        assert_eq!(
            chroot_or_rc_argv(Path::new("/"), "/usr/sbin/rc-service", "sshd"),
            vec!["/usr/sbin/rc-service", "sshd", "restart"]
        );

        let mut spec = spec_for("/etc/r.conf", "content");
        spec.restart_services = vec!["sshd".to_string()];
        let report = apply_config_specs(&root, &[spec], false);
        assert!(report.failures.is_empty());
        assert!(report.restarted_services.is_empty());
        assert!(!root.join("sshd.marker").exists());
        assert!(!std::path::Path::new("sshd.marker").exists());

        let missing_report = apply_config_specs(&empty_root, &[], true);
        assert!(missing_report.failures.is_empty());
        let mut s = spec_for("/etc/x.conf", "y");
        s.restart_services = vec!["zsh".to_string()];
        let r = apply_config_specs(&empty_root, &[s], true);
        assert_eq!(r.failures.len(), 1);
    }

    #[test]
    fn import_config_paths_skips_owner_validation_but_checks_duplicates() {
        let (_tmp, root) = setup_root();
        let dir = root.join("etc/pkg/config.d");
        fs::create_dir_all(dir.join("ignored.toml")).unwrap();
        fs::write(dir.join("a.toml"), "[[config_file]]\npath = \"/etc/a.conf\"\nowner = \"no-such-user-yet\"\ncontent = \"a\"\n").unwrap();
        fs::write(
            dir.join("b.toml"),
            "[[config_file]]\npath = \"/etc/b.conf\"\ncontent = \"b\"\n",
        )
        .unwrap();

        let paths = import_config_paths(&root).unwrap();
        assert_eq!(
            paths,
            ["/etc/a.conf".to_string(), "/etc/b.conf".to_string()]
                .into_iter()
                .collect()
        );

        fs::write(
            dir.join("c.toml"),
            "[[config_file]]\npath = \"/etc/a.conf\"\ncontent = \"c\"\n",
        )
        .unwrap();
        assert!(matches!(
            import_config_paths(&root),
            Err(PkgError::Parse(_))
        ));
    }

    #[test]
    fn import_config_paths_rejects_unknown_fields() {
        let (_tmp, root) = setup_root();
        assert_eq!(import_config_paths(&root).unwrap(), BTreeSet::new());
        let dir = root.join("etc/pkg/config.d");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("bad.toml"),
            "[[config_file]]\npath = \"/etc/a\"\ncontent = \"x\"\nextra = true\n",
        )
        .unwrap();
        assert!(matches!(
            import_config_paths(&root),
            Err(PkgError::Parse(_))
        ));
    }
}
