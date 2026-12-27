use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pkg_core::{
    GroupHook, HookItem, HookOperation, OpenrcServiceHook, PackageManifest, PkgError, PkgResult,
    UserHook,
};
use pkg_db::queries;
use pkg_sandbox::run_target_root_command;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::cache::RECIPE_MANIFEST_NAME;

fn run_one_at(conn: &Connection, root: &Path, operation: HookOperation) -> PkgResult<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let relative_log = PathBuf::from(format!("var/log/pkg/hook-{operation}.log"));
    let log_path = root.join(&relative_log);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent).map_err(PkgError::Io)?;
    }
    let scratch = root.join("var/lib/pkg/hooks/scratch");
    fs::create_dir_all(&scratch).map_err(PkgError::Io)?;
    for mount_point in ["proc", "dev", "tmp"] {
        fs::create_dir_all(root.join(mount_point)).map_err(PkgError::Io)?;
    }

    let (commands, writable) = operation_plan(root, operation)?;
    for path in &writable {
        fs::create_dir_all(root.join(path)).map_err(PkgError::Io)?;
    }
    let mut output = format!("operation: {operation}\nstarted-at: {now}\n");
    let mut failure = None;
    if commands.is_empty() {
        output.push_str("no applicable input directories; nothing to do\n");
    }
    for command in commands {
        if !root.join(command[0].trim_start_matches('/')).is_file() {
            failure = Some(format!(
                "required executable {} is not installed",
                command[0]
            ));
            output.push_str(&format!(
                "error: {}\n",
                failure.as_deref().unwrap_or_default()
            ));
            break;
        }
        match run_target_root_command(root, &scratch, &writable, &command) {
            Ok(outcome) => {
                output.push_str(&format!("command: {}\n", command.join(" ")));
                output.push_str(&outcome.stdout);
                output.push_str(&outcome.stderr);
                if !outcome.status.success() {
                    failure = Some(format!(
                        "{} exited with {}; {}",
                        command[0], outcome.status, outcome.stderr
                    ));
                    break;
                }
            }
            Err(error) => {
                failure = Some(error.to_string());
                output.push_str(&format!("error: {error}\n"));
                break;
            }
        }
    }
    fs::write(&log_path, output).map_err(PkgError::Io)?;
    let root_relative_log = format!("/{}", relative_log.display());
    match failure {
        None => {
            queries::clear_hook_failure(conn, operation)?;
            eprintln!("pkg: hook {operation}: done");
        }
        Some(error) => {
            let summary = bounded_summary(&error, 4000);
            queries::upsert_hook_failure(conn, operation, now, &root_relative_log, &summary)?;
            eprintln!(
                "pkg: warning: hook {operation} failed after activation: {summary}\n\
                 The package state remains committed. Log: {root_relative_log}; retry: pkg hooks retry"
            );
        }
    }
    Ok(())
}

fn operation_plan(
    root: &Path,
    operation: HookOperation,
) -> PkgResult<(Vec<Vec<String>>, Vec<PathBuf>)> {
    match operation {
        HookOperation::Ldconfig => Ok((
            vec![vec!["/sbin/ldconfig".into()]],
            vec![PathBuf::from("etc")],
        )),
        HookOperation::FontCache => Ok((
            vec![vec!["/usr/bin/fc-cache".into(), "-f".into()]],
            vec![PathBuf::from("var/cache/fontconfig")],
        )),
        HookOperation::MimeCache => Ok((
            vec![vec![
                "/usr/bin/update-mime-database".into(),
                "/usr/share/mime".into(),
            ]],
            vec![PathBuf::from("usr/share/mime")],
        )),
        HookOperation::DesktopDatabase => Ok((
            vec![vec![
                "/usr/bin/update-desktop-database".into(),
                "/usr/share/applications".into(),
            ]],
            vec![PathBuf::from("usr/share/applications")],
        )),
        HookOperation::GlibSchemas => Ok((
            vec![vec![
                "/usr/bin/glib-compile-schemas".into(),
                "/usr/share/glib-2.0/schemas".into(),
            ]],
            vec![PathBuf::from("usr/share/glib-2.0/schemas")],
        )),
        HookOperation::IconCache => {
            let icons = root.join("usr/share/icons");
            let mut themes = Vec::new();
            if icons.is_dir() {
                for entry in fs::read_dir(icons).map_err(PkgError::Io)? {
                    let entry = entry.map_err(PkgError::Io)?;
                    if entry.path().join("index.theme").is_file() {
                        themes.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            themes.sort();
            let commands = themes
                .iter()
                .map(|theme| {
                    vec![
                        "/usr/bin/gtk-update-icon-cache".into(),
                        "-f".into(),
                        "-t".into(),
                        format!("/usr/share/icons/{theme}"),
                    ]
                })
                .collect();
            let writable = themes
                .into_iter()
                .map(|theme| PathBuf::from("usr/share/icons").join(theme))
                .collect();
            Ok((commands, writable))
        }
    }
}

fn bounded_summary(message: &str, cap: usize) -> String {
    if message.len() <= cap {
        return message.to_string();
    }
    let start = message.len() - cap;
    let boundary = message
        .char_indices()
        .map(|(index, _)| index)
        .find(|index| *index >= start)
        .unwrap_or(message.len());
    message[boundary..].to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookPlan {
    pub operations: BTreeSet<HookOperation>,
    pub items: BTreeSet<HookItem>,
    pub remove_openrc_links: BTreeSet<(String, String)>,
    pub origins: BTreeMap<String, BTreeSet<String>>,
}

impl HookPlan {
    pub fn extend(&mut self, other: &HookPlan) {
        self.operations.extend(other.operations.iter().copied());
        self.items.extend(other.items.iter().cloned());
        self.remove_openrc_links
            .extend(other.remove_openrc_links.iter().cloned());
        for (key, packages) in &other.origins {
            self.origins
                .entry(key.clone())
                .or_default()
                .extend(packages.iter().cloned());
        }
    }

    pub fn insert_item_with_origin(&mut self, item: HookItem, package: &str) {
        self.origins
            .entry(item.key())
            .or_default()
            .insert(package.to_string());
        self.items.insert(item);
    }

    pub fn from_manifest(m: &PackageManifest) -> HookPlan {
        let mut plan = HookPlan {
            operations: m.hooks.iter().copied().collect(),
            items: BTreeSet::new(),
            remove_openrc_links: BTreeSet::new(),
            origins: BTreeMap::new(),
        };
        for item in m.state_hook_items() {
            plan.insert_item_with_origin(item, &m.name);
        }
        plan
    }

    pub fn from_items_and_ops(
        items: impl IntoIterator<Item = HookItem>,
        operations: impl IntoIterator<Item = HookOperation>,
    ) -> HookPlan {
        HookPlan {
            operations: operations.into_iter().collect(),
            items: items.into_iter().collect(),
            remove_openrc_links: BTreeSet::new(),
            origins: BTreeMap::new(),
        }
    }

    pub fn hook_plan_in_store(store_dir: &Path) -> PkgResult<HookPlan> {
        let path = store_dir.join(RECIPE_MANIFEST_NAME);
        if !path.is_file() {
            return Ok(HookPlan::default());
        }
        let text = fs::read_to_string(&path).map_err(PkgError::Io)?;
        hook_plan_from_toml(&text)
    }
}

pub fn hook_plan_from_toml(text: &str) -> PkgResult<HookPlan> {
    let manifest = PackageManifest::from_toml_str(text)?;
    Ok(HookPlan::from_manifest(&manifest))
}

pub fn hook_plan_in_store(store_dir: &Path) -> PkgResult<HookPlan> {
    HookPlan::hook_plan_in_store(store_dir)
}

fn target_path(fhs_root: &Path, abs: &str) -> PkgResult<PathBuf> {
    if abs.contains('\0')
        || abs.split('/').any(|part| part == "..")
        || Path::new(abs)
            .components()
            .any(|c| c == Component::ParentDir)
    {
        return Err(PkgError::Build(format!("unsafe hook path {abs:?}")));
    }
    Ok(fhs_root.join(abs.trim_start_matches('/')))
}

fn write_text_atomic(path: &Path, content: &str, default_mode: u32) -> PkgResult<()> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mode = fs::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o777)
        .unwrap_or(default_mode);
    let parent = path
        .parent()
        .ok_or_else(|| PkgError::Build(format!("hook target has no parent: {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let mut chosen = None;
    for _ in 0..64 {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".pkg-hook-tmp-{}-{n}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => {
                chosen = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(PkgError::Io(err)),
        }
    }
    let (tmp, mut file) = chosen.ok_or_else(|| {
        PkgError::Build(format!(
            "could not create unique hook temp file in {}",
            parent.display()
        ))
    })?;
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(PkgError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(PkgError::Io(err));
    }
    Ok(())
}

fn read_lines_if_exists(path: &Path) -> PkgResult<(Vec<String>, bool)> {
    match fs::read_to_string(path) {
        Ok(text) => Ok((
            text.split_terminator('\n')
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
            true,
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false)),
        Err(err) => Err(PkgError::Io(err)),
    }
}

fn format_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

fn existing_group_id(lines: &[String], name: &str) -> Option<u32> {
    lines.iter().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 4 && fields[0] == name {
            fields[2].parse::<u32>().ok()
        } else {
            None
        }
    })
}

fn used_group_ids(lines: &[String]) -> BTreeMap<u32, String> {
    let mut used = BTreeMap::new();
    for line in lines {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 4 {
            if let Ok(gid) = fields[2].parse::<u32>() {
                used.entry(gid).or_insert_with(|| fields[0].to_string());
            }
        }
    }
    used
}

fn lowest_unused_id<'a>(used: impl Iterator<Item = &'a u32>) -> PkgResult<u32> {
    let set: BTreeSet<u32> = used.copied().collect();
    (100u32..)
        .find(|candidate| !set.contains(candidate))
        .ok_or_else(|| PkgError::Build("no free system id >= 100".to_string()))
}

pub fn apply_group_hook(fhs_root: &Path, hook: &GroupHook) -> PkgResult<()> {
    let group_path = target_path(fhs_root, "/etc/group")?;
    let (mut lines, _) = read_lines_if_exists(&group_path)?;
    if let Some(existing_gid) = existing_group_id(&lines, &hook.name) {
        if let Some(requested) = hook.gid {
            if requested != existing_gid {
                return Err(PkgError::Build(format!(
                    "group {} already exists with gid {existing_gid}, requested {requested}",
                    hook.name
                )));
            }
        }
        return Ok(());
    }

    let used = used_group_ids(&lines);
    let gid = match hook.gid {
        Some(gid) => {
            if let Some(other) = used.get(&gid) {
                return Err(PkgError::Build(format!(
                    "gid {gid} already used by group {other}; cannot create group {}",
                    hook.name
                )));
            }
            gid
        }
        None => lowest_unused_id(used.keys())?,
    };

    lines.push(format!("{}:x:{}:", hook.name, gid));
    write_text_atomic(&group_path, &format_lines(&lines), 0o644)?;

    let gshadow_path = target_path(fhs_root, "/etc/gshadow")?;
    if fs::metadata(&gshadow_path).is_ok() {
        let (mut gshadow_lines, _) = read_lines_if_exists(&gshadow_path)?;
        if !gshadow_lines
            .iter()
            .any(|line| line.split(':').next() == Some(hook.name.as_str()))
        {
            gshadow_lines.push(format!("{}:!:{}:", hook.name, gid));
            write_text_atomic(&gshadow_path, &format_lines(&gshadow_lines), 0o600)?;
        }
    }
    Ok(())
}

pub fn apply_user_hook(fhs_root: &Path, hook: &UserHook) -> PkgResult<()> {
    let group_path = target_path(fhs_root, "/etc/group")?;
    let (mut group_lines, _) = read_lines_if_exists(&group_path)?;
    let group_gid = match existing_group_id(&group_lines, &hook.group) {
        Some(gid) => gid,
        None => {
            let used = used_group_ids(&group_lines);
            let gid = hook
                .uid
                .filter(|uid| *uid >= 100 && !used.contains_key(uid))
                .map(Ok)
                .unwrap_or_else(|| lowest_unused_id(used.keys()))?;
            group_lines.push(format!("{}:x:{}:", hook.group, gid));
            write_text_atomic(&group_path, &format_lines(&group_lines), 0o644)?;
            let gshadow_path = target_path(fhs_root, "/etc/gshadow")?;
            if fs::metadata(&gshadow_path).is_ok() {
                let (mut gshadow_lines, _) = read_lines_if_exists(&gshadow_path)?;
                gshadow_lines.push(format!("{}:!:{}:", hook.group, gid));
                write_text_atomic(&gshadow_path, &format_lines(&gshadow_lines), 0o644)?;
            }
            gid
        }
    };

    let passwd_path = target_path(fhs_root, "/etc/passwd")?;
    let (mut passwd_lines, _) = read_lines_if_exists(&passwd_path)?;
    for index in 0..passwd_lines.len() {
        let fields: Vec<&str> = passwd_lines[index].split(':').collect();
        if fields.len() >= 7 && fields[0] == hook.name {
            let existing_uid: u32 = fields[2].parse().map_err(|_| {
                PkgError::Build(format!("invalid uid for user {} in /etc/passwd", hook.name))
            })?;
            if let Some(requested) = hook.uid {
                if requested != existing_uid {
                    return Err(PkgError::Build(format!(
                        "user {} already exists with uid {existing_uid}, requested {requested}",
                        hook.name
                    )));
                }
            }
            if fields[5] != hook.home || fields[6] != hook.shell {
                let mut rebuilt = format!(
                    "{}:{}:{}:{}:{}:{}:{}",
                    fields[0], fields[1], fields[2], fields[3], fields[4], hook.home, hook.shell
                );
                for extra in &fields[7..] {
                    rebuilt.push(':');
                    rebuilt.push_str(extra);
                }
                passwd_lines[index] = rebuilt;
                write_text_atomic(&passwd_path, &format_lines(&passwd_lines), 0o644)?;
            }
            return Ok(());
        }
    }

    let mut used_uids = BTreeSet::new();
    for line in &passwd_lines {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 4 {
            if let Ok(uid) = fields[2].parse::<u32>() {
                used_uids.insert(uid);
            }
        }
    }
    let uid = match hook.uid {
        Some(uid) => {
            if used_uids.contains(&uid) {
                return Err(PkgError::Build(format!(
                    "uid {uid} already used by another user; cannot create user {}",
                    hook.name
                )));
            }
            uid
        }
        None => lowest_unused_id(used_uids.iter())?,
    };
    passwd_lines.push(format!(
        "{}:x:{}:{}:{}:{}:{}",
        hook.name, uid, group_gid, hook.name, hook.home, hook.shell
    ));
    write_text_atomic(&passwd_path, &format_lines(&passwd_lines), 0o644)?;

    let shadow_path = target_path(fhs_root, "/etc/shadow")?;
    if fs::metadata(&shadow_path).is_ok() {
        let (mut shadow_lines, _) = read_lines_if_exists(&shadow_path)?;
        shadow_lines.push(format!("{}:*:0:0:99999:7:::", hook.name));
        write_text_atomic(&shadow_path, &format_lines(&shadow_lines), 0o600)?;
    }
    Ok(())
}

fn valid_hook_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
        && !value.contains("..")
}

fn contained_runlevel_dir(fhs_root: &Path, runlevel: &str) -> PkgResult<PathBuf> {
    let canonical_root = fs::canonicalize(fhs_root)?;
    let dir = fhs_root.join("etc/runlevels").join(runlevel);
    let mut cursor = dir.as_path();
    while fs::symlink_metadata(cursor).is_err() {
        cursor = cursor.parent().ok_or_else(|| {
            PkgError::Build(format!(
                "runlevel directory has no existing ancestor: {}",
                dir.display()
            ))
        })?;
    }
    let resolved_ancestor = fs::canonicalize(cursor)?;
    if !resolved_ancestor.starts_with(&canonical_root) {
        return Err(PkgError::Build(format!(
            "runlevel directory escapes target root: {}",
            dir.display()
        )));
    }
    fs::create_dir_all(&dir)?;
    if !fs::canonicalize(&dir)?.starts_with(&canonical_root) {
        return Err(PkgError::Build(format!(
            "runlevel directory escapes target root: {}",
            dir.display()
        )));
    }
    Ok(dir)
}

pub fn apply_openrc_link(
    fhs_root: &Path,
    name: &str,
    runlevel: &str,
    enable: bool,
) -> PkgResult<()> {
    if !valid_hook_identifier(name) || !valid_hook_identifier(runlevel) {
        return Err(PkgError::Build(format!(
            "invalid openrc service or runlevel identifier: {name:?}, {runlevel:?}"
        )));
    }
    let link_path = target_path(fhs_root, &format!("/etc/runlevels/{runlevel}/{name}"))?;
    if enable {
        let init_script = target_path(fhs_root, &format!("/etc/init.d/{name}"))?;
        if !fs::metadata(&init_script)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err(PkgError::Build(format!(
                "openrc service script /etc/init.d/{name} does not exist on target root"
            )));
        }
        let dir = contained_runlevel_dir(fhs_root, runlevel)?;
        let expected_target = format!("../../init.d/{name}");
        if let Ok(existing) = fs::read_link(&link_path) {
            if existing.as_os_str() == expected_target.as_str() {
                return Ok(());
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&link_path) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                return Err(PkgError::Build(format!(
                    "runlevel link path is a directory, refusing to replace: {}",
                    link_path.display()
                )));
            }
        }
        static LINK_COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = LINK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".pkg-link-{}-{n}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let desired = format!("../../init.d/{name}");
        symlink(&desired, &tmp)?;
        if let Err(err) = fs::rename(&tmp, &link_path) {
            let _ = fs::remove_file(&tmp);
            return Err(PkgError::Io(err));
        }
        Ok(())
    } else {
        match fs::symlink_metadata(&link_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&link_path)?;
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(PkgError::Io(err)),
        }
    }
}

struct ResolvedItems {
    executable: Vec<HookItem>,
    conflicts: Vec<(String, String, String)>,
}

fn resolve_state_items(plan: &HookPlan) -> ResolvedItems {
    let mut by_key: BTreeMap<String, BTreeSet<HookItem>> = BTreeMap::new();
    for item in &plan.items {
        by_key.entry(item.key()).or_default().insert(item.clone());
    }
    let mut executable = Vec::new();
    let mut conflicts = Vec::new();
    for (key, group) in by_key {
        if group.len() == 1 {
            if let Some(item) = group.into_iter().next() {
                executable.push(item);
            }
        } else {
            let declarations: Vec<String> = group
                .iter()
                .map(|item| {
                    item.to_declaration_toml()
                        .map_err(|e| PkgError::Build(format!("serialize hook declaration: {e}")))
                })
                .collect::<PkgResult<Vec<_>>>()
                .unwrap_or_else(|err| vec![err.to_string()]);
            let summary = match plan.origins.get(&key).filter(|pkgs| !pkgs.is_empty()) {
                Some(packages) => {
                    let names: Vec<&str> = packages.iter().map(String::as_str).collect();
                    format!(
                        "conflicting declarations for hook {key} requested by packages {}: {}",
                        names.join(", "),
                        declarations.join(" vs ")
                    )
                }
                None => format!(
                    "conflicting declarations for hook {key}: {}",
                    declarations.join(" vs ")
                ),
            };
            conflicts.push((key, summary, String::new()));
        }
    }
    executable.sort_by_key(|item| (item.order_rank(), item.key()));
    ResolvedItems {
        executable,
        conflicts,
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn write_hook_log(root: &Path, key: &str, content: &str) -> PkgResult<String> {
    let file_name = format!("hook-{}.log", key.replace(':', "_"));
    let relative = PathBuf::from("var/log/pkg").join(&file_name);
    let path = target_path(root, &format!("/{}", relative.display()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content)?;
    Ok(format!("/{}", relative.display()))
}

fn declaration_for(item: &HookItem) -> PkgResult<String> {
    item.to_declaration_toml()
        .map_err(|e| PkgError::Build(format!("serialize hook declaration: {e}")))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{:02x}", byte);
    }
    hex
}

pub fn run_hook_plan(
    conn: &Connection,
    plan: &HookPlan,
    apply_config: bool,
) -> PkgResult<Vec<String>> {
    run_hook_plan_at(conn, pkg_core::paths::root(), plan, apply_config, true)
}

pub fn run_hook_plan_at(
    conn: &Connection,
    root: &Path,
    plan: &HookPlan,
    apply_config: bool,
    run_cache_hooks: bool,
) -> PkgResult<Vec<String>> {
    let resolved = resolve_state_items(plan);
    let mut failed = BTreeSet::new();

    for (key, summary, _) in resolved.conflicts {
        let root_relative_log = write_hook_log(root, &key, &format!("{summary}\n"))?;
        let bounded = bounded_summary(&summary, 4000);
        queries::upsert_hook_failure_key(conn, &key, "", now_secs(), &root_relative_log, &bounded)?;
        failed.insert(key.clone());
        eprintln!(
            "pkg: warning: hook {key} conflict after activation: {bounded}\n\
             Package state remains committed. Log: {root_relative_log}; retry: pkg hooks retry"
        );
    }

    for item in &resolved.executable {
        let outcome = match item {
            HookItem::Group(hook) => apply_group_hook(root, hook),
            HookItem::User(hook) => apply_user_hook(root, hook),
            HookItem::OpenrcService(hook) if hook.enable => {
                apply_openrc_link(root, &hook.name, &hook.runlevel, true)
            }
            HookItem::OpenrcService(_) => continue,
        };
        let key = item.key();
        let declaration = declaration_for(item)?;
        record_item_outcome(conn, root, &key, &declaration, outcome, &mut failed)?;
    }

    let mut desired_enabled = BTreeSet::new();
    let mut to_remove = plan.remove_openrc_links.clone();
    for item in &resolved.executable {
        if let HookItem::OpenrcService(hook) = item {
            if hook.enable {
                desired_enabled.insert((hook.name.clone(), hook.runlevel.clone()));
            } else {
                to_remove.insert((hook.name.clone(), hook.runlevel.clone()));
            }
        }
    }
    to_remove.retain(|pair| !desired_enabled.contains(pair));
    for (name, runlevel) in to_remove {
        let key = format!("openrc-service:{name}:{runlevel}");
        let hook = OpenrcServiceHook {
            name: name.clone(),
            runlevel: runlevel.clone(),
            enable: false,
        };
        let declaration = declaration_for(&HookItem::OpenrcService(hook))?;
        let outcome = apply_openrc_link(root, &name, &runlevel, false);
        record_item_outcome(conn, root, &key, &declaration, outcome, &mut failed)?;
    }

    if apply_config {
        match crate::config_files::apply_imported_configs(root, false) {
            Ok(report) => {
                if !report.failures.is_empty() {
                    for failure in &report.failures {
                        eprintln!("pkg: warning: imported config failure: {failure}");
                    }
                    failed.insert("imported-config".to_string());
                }
                let specs = crate::config_files::load_and_validate_config_specs(root)?;
                for spec in &specs {
                    let path = target_path(root, &spec.path)?;
                    let matches_live = fs::read(&path)
                        .map(|bytes| bytes == spec.content.as_bytes())
                        .unwrap_or(false);
                    if matches_live {
                        conn.execute(
                            "UPDATE conffile_state SET original_hash = ?1 WHERE path = ?2",
                            rusqlite::params![sha256_hex(spec.content.as_bytes()), spec.path],
                        )
                        .map_err(|e| PkgError::Db(e.to_string()))?;
                    }
                }
            }
            Err(err) => {
                let summary = bounded_summary(&err.to_string(), 4000);
                eprintln!("pkg: warning: imported config validation failed: {summary}");
                failed.insert("imported-config".to_string());
            }
        }
    }

    if run_cache_hooks {
        for operation in HookOperation::ALL
            .into_iter()
            .filter(|operation| plan.operations.contains(operation))
        {
            run_one_at(conn, root, operation)?;
        }
        let failures = queries::list_hook_failures(conn)?;
        for operation in HookOperation::ALL
            .into_iter()
            .filter(|operation| plan.operations.contains(operation))
        {
            if failures.iter().any(|row| row.operation == operation) {
                failed.insert(operation.to_string());
            }
        }
    }

    Ok(failed.into_iter().collect())
}

fn record_item_outcome(
    conn: &Connection,
    root: &Path,
    key: &str,
    declaration: &str,
    outcome: PkgResult<()>,
    failed: &mut BTreeSet<String>,
) -> PkgResult<()> {
    match outcome {
        Ok(()) => {
            queries::clear_hook_failure_key(conn, key)?;
            write_hook_log(root, key, &format!("{key}: ok\n"))?;
            eprintln!("pkg: hook {key}: done");
        }
        Err(err) => {
            let message = err.to_string();
            let root_relative_log = write_hook_log(root, key, &format!("error: {message}\n"))?;
            let summary = bounded_summary(&message, 4000);
            queries::upsert_hook_failure_key(
                conn,
                key,
                declaration,
                now_secs(),
                &root_relative_log,
                &summary,
            )?;
            failed.insert(key.to_string());
            eprintln!(
                "pkg: warning: hook {key} failed after activation: {summary}\n\
                 Package state remains committed. Log: {root_relative_log}; retry: pkg hooks retry"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_order_is_fixed() {
        let requested = [
            HookOperation::GlibSchemas,
            HookOperation::IconCache,
            HookOperation::DesktopDatabase,
            HookOperation::FontCache,
        ]
        .into_iter()
        .collect::<BTreeSet<_>>();
        let ordered: Vec<_> = HookOperation::ALL
            .into_iter()
            .filter(|operation| requested.contains(operation))
            .collect();
        assert_eq!(
            ordered,
            [
                HookOperation::FontCache,
                HookOperation::IconCache,
                HookOperation::DesktopDatabase,
                HookOperation::GlibSchemas,
            ]
        );
    }

    #[test]
    fn desktop_and_schema_hooks_have_fixed_target_root_plans() {
        let (commands, writable) =
            operation_plan(Path::new("/target"), HookOperation::DesktopDatabase).unwrap();
        assert_eq!(
            commands,
            [vec![
                "/usr/bin/update-desktop-database".to_string(),
                "/usr/share/applications".to_string(),
            ]]
        );
        assert_eq!(writable, [PathBuf::from("usr/share/applications")]);

        let (commands, writable) =
            operation_plan(Path::new("/target"), HookOperation::GlibSchemas).unwrap();
        assert_eq!(
            commands,
            [vec![
                "/usr/bin/glib-compile-schemas".to_string(),
                "/usr/share/glib-2.0/schemas".to_string(),
            ]]
        );
        assert_eq!(writable, [PathBuf::from("usr/share/glib-2.0/schemas")]);
    }

    #[test]
    fn summaries_stay_bounded_at_utf8_boundaries() {
        assert_eq!(bounded_summary("short", 10), "short");
        let long = format!("{}tail", "é".repeat(2000));
        let summary = bounded_summary(&long, 100);
        assert!(summary.len() <= 102);
        assert!(summary.ends_with("tail"));
    }

    #[test]
    fn missing_icon_themes_are_a_noop() {
        let root = tempfile::tempdir().unwrap();
        let (commands, writable) = operation_plan(root.path(), HookOperation::IconCache).unwrap();
        assert!(commands.is_empty());
        assert!(writable.is_empty());
    }

    fn setup_etc(root: &Path) {
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\n").unwrap();
        fs::write(root.join("etc/group"), "root:x:0:\n").unwrap();
        let mut shadow = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(root.join("etc/shadow"))
            .unwrap();
        shadow.write_all(b"root:*:0:0:99999:7:::\n").unwrap();
        drop(shadow);
        fs::set_permissions(root.join("etc/shadow"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn openrc_hook(name: &str, runlevel: &str, enable: bool) -> HookItem {
        HookItem::OpenrcService(OpenrcServiceHook {
            name: name.to_string(),
            runlevel: runlevel.to_string(),
            enable,
        })
    }

    #[test]
    fn group_hook_allocates_conflicts_and_preserves_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        setup_etc(root);
        let gshadow = root.join("etc/gshadow");
        fs::write(&gshadow, "root:!:0:\n").unwrap();
        fs::set_permissions(&gshadow, fs::Permissions::from_mode(0o640)).unwrap();

        let explicit = GroupHook {
            name: "sshd".to_string(),
            gid: Some(22),
        };
        apply_group_hook(root, &explicit).unwrap();
        assert!(fs::read_to_string(root.join("etc/group"))
            .unwrap()
            .contains("sshd:x:22:\n"));
        assert!(fs::read_to_string(&gshadow)
            .unwrap()
            .contains("sshd:!:22:\n"));
        assert_eq!(mode_of(&gshadow), 0o640);

        let group_before = fs::read(root.join("etc/group")).unwrap();
        let gshadow_before = fs::read(&gshadow).unwrap();
        apply_group_hook(root, &explicit).unwrap();
        assert_eq!(fs::read(root.join("etc/group")).unwrap(), group_before);
        assert_eq!(fs::read(&gshadow).unwrap(), gshadow_before);

        let alloc = GroupHook {
            name: "svc".to_string(),
            gid: None,
        };
        apply_group_hook(root, &alloc).unwrap();
        let groups = fs::read_to_string(root.join("etc/group")).unwrap();
        assert!(groups.contains("svc:x:100:\n"), "{groups}");
        apply_group_hook(root, &alloc).unwrap();
        assert_eq!(fs::read_to_string(root.join("etc/group")).unwrap(), groups);

        let conflict_existing = GroupHook {
            name: "sshd".to_string(),
            gid: Some(99),
        };
        assert!(apply_group_hook(root, &conflict_existing).is_err());
        let collision_other = GroupHook {
            name: "other".to_string(),
            gid: Some(22),
        };
        let err = apply_group_hook(root, &collision_other).unwrap_err();
        assert!(err.to_string().contains("sshd"));
        assert!(!groups.contains("other:"));

        let no_gshadow = tempfile::tempdir().unwrap();
        setup_etc(no_gshadow.path());
        apply_group_hook(no_gshadow.path(), &alloc).unwrap();
        assert!(!no_gshadow.path().join("etc/gshadow").exists());
        fs::remove_file(no_gshadow.path().join("etc/shadow")).unwrap();
        apply_user_hook(
            no_gshadow.path(),
            &UserHook {
                name: "u".to_string(),
                group: "u".to_string(),
                uid: None,
                home: "/var/empty".to_string(),
                shell: "/bin/false".to_string(),
                system: true,
            },
        )
        .unwrap();
        assert!(!no_gshadow.path().join("etc/shadow").exists());
    }

    #[test]
    fn user_hook_formats_updates_preserves_hash_and_never_writes_store_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        setup_etc(&root);

        let hook = UserHook {
            name: "sshd".to_string(),
            group: "sshd".to_string(),
            uid: Some(22),
            home: "/var/empty".to_string(),
            shell: "/bin/false".to_string(),
            system: true,
        };
        apply_user_hook(&root, &hook).unwrap();
        assert!(fs::read_to_string(root.join("etc/group"))
            .unwrap()
            .contains("sshd:x:100:\n"));
        assert!(fs::read_to_string(root.join("etc/passwd"))
            .unwrap()
            .contains("sshd:x:22:100:sshd:/var/empty:/bin/false\n"));
        assert!(fs::read_to_string(root.join("etc/shadow"))
            .unwrap()
            .contains("sshd:*:0:0:99999:7:::\n"));
        assert_eq!(mode_of(&root.join("etc/shadow")), 0o600);

        let before = fs::read(root.join("etc/passwd")).unwrap();
        apply_user_hook(&root, &hook).unwrap();
        assert_eq!(fs::read(root.join("etc/passwd")).unwrap(), before);

        let updated_hash_line = "sshd:x:22:100:Custom gecos:/var/empty:/bin/false\n";
        let text = fs::read_to_string(root.join("etc/passwd")).unwrap();
        fs::write(
            root.join("etc/passwd"),
            text.replace(
                "sshd:x:22:100:sshd:/var/empty:/bin/false\n",
                updated_hash_line,
            ),
        )
        .unwrap();
        let updated = UserHook {
            home: "/home/sshd".to_string(),
            shell: "/bin/sh".to_string(),
            ..hook.clone()
        };
        apply_user_hook(&root, &updated).unwrap();
        assert!(fs::read_to_string(root.join("etc/passwd"))
            .unwrap()
            .contains("sshd:x:22:100:Custom gecos:/home/sshd:/bin/sh\n"));

        let after_update = fs::read(root.join("etc/passwd")).unwrap();
        let bad_uid = UserHook {
            uid: Some(23),
            ..updated.clone()
        };
        assert!(apply_user_hook(&root, &bad_uid).is_err());
        assert_eq!(fs::read(root.join("etc/passwd")).unwrap(), after_update);

        let store_dir = tempfile::tempdir().unwrap();
        let store_group = store_dir.path().join("group");
        fs::write(&store_group, "root:x:0:\nstoreonly:x:999:\n").unwrap();
        let link_root = tempfile::tempdir().unwrap();
        fs::create_dir_all(link_root.path().join("etc")).unwrap();
        symlink(&store_group, link_root.path().join("etc/group")).unwrap();
        apply_group_hook(
            link_root.path(),
            &GroupHook {
                name: "fresh".to_string(),
                gid: None,
            },
        )
        .unwrap();
        assert!(fs::symlink_metadata(link_root.path().join("etc/group"))
            .unwrap()
            .file_type()
            .is_file());
        let linked_content = fs::read_to_string(link_root.path().join("etc/group")).unwrap();
        assert!(linked_content.contains("storeonly:x:999:\n"));
        assert!(linked_content.contains("fresh:x:100:\n"));
        assert_eq!(
            fs::read_to_string(&store_group).unwrap(),
            "root:x:0:\nstoreonly:x:999:\n"
        );
    }

    #[test]
    fn openrc_link_enable_disable_and_safety() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("etc/init.d")).unwrap();

        assert!(apply_openrc_link(root, "sshd", "default", true).is_err());
        assert!(!root.join("etc/runlevels/default/sshd").exists());

        fs::write(root.join("etc/init.d/sshd"), "#!/bin/sh\n").unwrap();
        apply_openrc_link(root, "sshd", "default", true).unwrap();
        let link = root.join("etc/runlevels/default/sshd");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("../../init.d/sshd")
        );
        apply_openrc_link(root, "sshd", "default", true).unwrap();

        apply_openrc_link(root, "sshd", "default", false).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(root.join("etc/init.d/sshd").exists());

        fs::write(&link, "not a symlink").unwrap();
        apply_openrc_link(root, "sshd", "default", false).unwrap();
        assert!(link.exists());
        assert!(apply_openrc_link(root, "../bad", "default", true).is_err());
    }

    #[test]
    fn resolve_state_items_dedups_orders_and_detects_conflicts() {
        let mut plan = HookPlan::default();
        plan.items.insert(openrc_hook("sshd", "default", true));
        plan.insert_item_with_origin(
            HookItem::User(UserHook {
                name: "svc".to_string(),
                group: "svc".to_string(),
                uid: Some(500),
                home: "/var/empty".to_string(),
                shell: "/bin/false".to_string(),
                system: true,
            }),
            "pkg-a",
        );
        plan.items.insert(HookItem::Group(GroupHook {
            name: "grp".to_string(),
            gid: None,
        }));
        plan.items.insert(HookItem::Group(GroupHook {
            name: "grp".to_string(),
            gid: None,
        }));
        let resolved = resolve_state_items(&plan);
        assert!(resolved.conflicts.is_empty());
        assert_eq!(
            resolved
                .executable
                .iter()
                .map(HookItem::key)
                .collect::<Vec<_>>(),
            vec!["group:grp", "user:svc", "openrc-service:sshd:default"]
        );

        plan.insert_item_with_origin(
            HookItem::User(UserHook {
                name: "svc".to_string(),
                group: "svc".to_string(),
                uid: Some(600),
                home: "/var/empty".to_string(),
                shell: "/bin/false".to_string(),
                system: true,
            }),
            "pkg-b",
        );
        let resolved = resolve_state_items(&plan);
        assert_eq!(resolved.conflicts.len(), 1);
        assert_eq!(resolved.conflicts[0].0, "user:svc");
        assert!(resolved.conflicts[0].1.contains("500"));
        assert!(resolved.conflicts[0].1.contains("600"));
        assert!(resolved.conflicts[0].1.contains("pkg-a"));
        assert!(resolved.conflicts[0].1.contains("pkg-b"));
        assert!(!resolved.executable.iter().any(|i| i.key() == "user:svc"));
        assert!(resolved.conflicts[0].2.is_empty());
    }

    #[test]
    fn hook_plan_in_store_reads_sidecar_and_defaults_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            HookPlan::hook_plan_in_store(tmp.path()).unwrap(),
            HookPlan::default()
        );
        let toml_text = r#"
name = "demo"
version = "1.2"
category = "app-misc"

[hooks]
operations = ["font-cache", "ldconfig"]

[[hooks.groups]]
name = "svc"
gid = 44

[[hooks.users]]
name = "svc"

[[hooks.openrc_services]]
name = "svc"
"#;
        fs::write(tmp.path().join(RECIPE_MANIFEST_NAME), toml_text).unwrap();
        let plan = HookPlan::hook_plan_in_store(tmp.path()).unwrap();
        assert_eq!(
            plan.origins.get("group:svc"),
            Some(&BTreeSet::from(["demo".to_string()]))
        );
        assert_eq!(plan.operations.len(), 2);
        assert!(plan.operations.contains(&HookOperation::Ldconfig));
        assert!(plan.operations.contains(&HookOperation::FontCache));
        assert_eq!(plan.items.len(), 3);
        assert!(plan.remove_openrc_links.is_empty());
        assert_eq!(hook_plan_from_toml(toml_text).unwrap(), plan);

        let mut extended = HookPlan::default();
        extended.extend(&plan);
        extended.extend(&HookPlan::from_items_and_ops(
            [openrc_hook("other", "boot", false)],
            [HookOperation::MimeCache],
        ));
        let other_pkg = HookPlan::from_manifest(
            &PackageManifest::from_toml_str(
                "name = \"other-demo\"\nversion = \"1\"\ncategory = \"app-misc\"\n[[hooks.groups]]\nname = \"svc\"\ngid = 44\n",
            )
            .unwrap(),
        );
        extended.extend(&other_pkg);
        assert_eq!(extended.items.len(), 4);
        assert_eq!(extended.operations.len(), 3);
        assert_eq!(
            extended.origins.get("group:svc"),
            Some(&BTreeSet::from([
                "demo".to_string(),
                "other-demo".to_string()
            ]))
        );
    }

    #[test]
    fn run_hook_plan_at_records_clears_failures_and_applies_config_and_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        setup_etc(root);
        fs::create_dir_all(root.join("etc/init.d")).unwrap();
        fs::write(root.join("etc/init.d/svc"), "#!/bin/sh\n").unwrap();
        fs::write(root.join("etc/group"), "root:x:0:\nfixed:x:1555:\n").unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        pkg_db::schema::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO packages (name, version, abi_tag, opt_tag, arch, track, installed_at)
             VALUES ('p', '1', 'abi', '', 'amd64', 'source', 0)",
            [],
        )
        .unwrap();
        let pkg_id = conn.last_insert_rowid();
        queries::upsert_conffile_state(&conn, "/etc/svc.conf", pkg_id, "stale-hash").unwrap();

        let bad_group = HookItem::Group(GroupHook {
            name: "fixed".to_string(),
            gid: Some(1666),
        });
        let mut items = BTreeSet::new();
        items.insert(bad_group.clone());
        items.insert(HookItem::User(UserHook {
            name: "svcuser".to_string(),
            group: "svcuser".to_string(),
            uid: Some(1200),
            home: "/var/empty".to_string(),
            shell: "/bin/false".to_string(),
            system: true,
        }));
        items.insert(openrc_hook("svc", "default", true));
        items.insert(openrc_hook("svc", "boot", false));

        let (self_uid, self_gid) = unsafe { (libc::getuid(), libc::getgid()) };
        fs::create_dir_all(root.join("etc/pkg/config.d")).unwrap();
        fs::write(
            root.join("etc/pkg/config.d/svc.toml"),
            format!(
                "[[config_file]]\npath = \"/etc/svc.conf\"\nowner = \"{self_uid}\"\ngroup = \"{self_gid}\"\nrestart_services = [\"svc\"]\ncontent = '''\nconfigured-by-import\n'''\n"
            ),
        )
        .unwrap();

        let plan = HookPlan::from_items_and_ops(items, [HookOperation::FontCache]);
        let failed = run_hook_plan_at(&conn, root, &plan, true, false).unwrap();
        assert_eq!(failed, vec!["group:fixed".to_string()]);

        let rows = queries::list_hook_failure_rows(&conn).unwrap();
        let row = rows.iter().find(|r| r.key == "group:fixed").unwrap();
        assert_eq!(row.declaration, declaration_for(&bad_group).unwrap());
        assert!(row.error_summary.contains("1555"));
        assert!(root.join("var/log/pkg/hook-group_fixed.log").is_file());
        let parsed = HookItem::from_declaration_toml(&row.declaration).unwrap();
        assert_eq!(parsed, bad_group);

        assert!(fs::read_to_string(root.join("etc/passwd"))
            .unwrap()
            .contains("svcuser:x:1200:1200:svcuser:/var/empty:/bin/false\n"));
        assert!(root.join("etc/runlevels/default/svc").exists());
        assert!(!root.join("etc/runlevels/boot/svc").exists());
        assert_eq!(
            fs::read_to_string(root.join("etc/svc.conf")).unwrap(),
            "configured-by-import\n"
        );
        let expected_hash = sha256_hex(b"configured-by-import\n");
        let state = queries::list_conffile_state(&conn).unwrap();
        assert_eq!(state[0].original_hash, expected_hash);
        assert!(queries::list_hook_failures(&conn).unwrap().is_empty());

        let mut good_items = plan.items.clone();
        good_items.remove(&bad_group);
        good_items.insert(HookItem::Group(GroupHook {
            name: "fixed".to_string(),
            gid: None,
        }));
        let retry_plan = HookPlan::from_items_and_ops(good_items, []);
        let failed_retry = run_hook_plan_at(&conn, root, &retry_plan, true, false).unwrap();
        assert!(failed_retry.is_empty());
        assert!(queries::list_hook_failure_rows(&conn).unwrap().is_empty());

        let mut conflicting = retry_plan.items.clone();
        conflicting.insert(HookItem::Group(GroupHook {
            name: "other".to_string(),
            gid: None,
        }));
        conflicting.insert(HookItem::Group(GroupHook {
            name: "other".to_string(),
            gid: Some(1700),
        }));
        let conflict_plan = HookPlan::from_items_and_ops(conflicting, []);
        let failed_conflict = run_hook_plan_at(&conn, root, &conflict_plan, false, false).unwrap();
        assert_eq!(failed_conflict, vec!["group:other".to_string()]);
        assert!(queries::list_hook_failure_rows(&conn)
            .unwrap()
            .iter()
            .any(|r| r.key == "group:other" && r.declaration.is_empty()));
    }
}
