//! Unix storage, resume negotiation and listing for the Linux file host.
#![allow(dead_code)]

use super::wire::{self, Entry, ItemPlan, conflict};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio_util::sync::CancellationToken;

pub const MAX_FILES: usize = 100_000;
const TAIL: u64 = 1024 * 1024;

// ------------------------------------------------------------------ model

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub rel_path: String,
    pub size: u64,
    pub modified_ns: u64,
    pub directory: bool,
}

impl FileInfo {
    pub fn file(rel_path: String, size: u64, modified_ns: u64) -> Self {
        Self {
            rel_path,
            size,
            modified_ns,
            directory: false,
        }
    }
    pub fn directory(rel_path: String) -> Self {
        Self {
            rel_path,
            directory: true,
            ..Default::default()
        }
    }
    pub fn mtime_ns(&self) -> u64 {
        self.modified_ns
    }
    pub fn same_time(&self, ns: u64) -> bool {
        self.modified_ns == ns
    }
    pub fn same(&self, other: &Self) -> bool {
        self == other
    }
}

impl From<&FileInfo> for wire::Item {
    fn from(info: &FileInfo) -> Self {
        Self {
            path: info.rel_path.clone(),
            size: info.size,
            mtime_ns: info.mtime_ns(),
            dir: info.directory,
        }
    }
}

impl From<&wire::Item> for FileInfo {
    fn from(item: &wire::Item) -> Self {
        if item.dir {
            FileInfo::directory(item.path.clone())
        } else {
            FileInfo::file(item.path.clone(), item.size, item.mtime_ns)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PartialFile {
    pub info: FileInfo,
    pub target: String,
    pub done: bool,
    pub skipped: bool,
}

// --------------------------------------------------------------- helpers

fn home_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    ensure!(!home.is_empty(), "HOME is empty");
    Ok(PathBuf::from(home))
}

pub fn downloads_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join("Downloads"))
}

pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("farwing-linux-host");
    }
    home_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".config/farwing-linux-host")
}

pub fn data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("farwing-linux-host");
    }
    home_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".local/share/farwing-linux-host")
}

pub fn safe_relative(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && name.encode_utf16().count() < 30_000,
        "file name is empty or too long"
    );
    let mut result = PathBuf::new();
    for part in name.split(['\\', '/']) {
        ensure!(
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| c < ' ' || ":<>\"|?*".contains(c)),
            "unsafe file path"
        );
        let stem = part.split('.').next().unwrap_or("").to_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "CLOCK$"
                    | "CONIN$"
                    | "CONOUT$"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            ),
            "reserved file name"
        );
        result.push(part);
    }
    Ok(result)
}

pub fn validate_manifest(files: &[FileInfo]) -> Result<u64> {
    ensure!(files.len() <= MAX_FILES, "manifest has too many files");
    let mut names = std::collections::HashSet::new();
    let mut total = 0u64;
    for f in files {
        safe_relative(&f.rel_path)?;
        ensure!(
            names.insert(f.rel_path.replace('/', "\\").to_lowercase()),
            "manifest has duplicate paths"
        );
        ensure!(
            !f.directory || f.size == 0,
            "directory carries data"
        );
        total = total.checked_add(f.size).context("total size overflow")?;
        ensure!(f.size <= i64::MAX as u64, "file too large");
    }
    Ok(total)
}

pub fn modified_ns(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| u64::try_from(v.as_nanos()).unwrap_or(0))
}

fn not_link(p: &Path) -> Result<std::fs::Metadata> {
    let m = std::fs::symlink_metadata(p)?;
    ensure!(!m.file_type().is_symlink(), "symbolic links are not allowed");
    Ok(m)
}

fn resolve_path(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    resolved.extend(rest.into_iter().rev());
    resolved
}

fn protected(path: &Path) -> bool {
    let path = resolve_path(path);
    [config_dir(), data_dir()]
        .into_iter()
        .any(|root| path.starts_with(resolve_path(&root)))
}

pub fn local_path(value: &str) -> Result<PathBuf> {
    ensure!(!value.contains('\0'), "invalid file path");
    let path = if value == ":/Default" {
        let d = downloads_dir()?;
        ensure!(d.is_dir(), "downloads folder unavailable");
        d
    } else if value == ":/" || value == "/" {
        PathBuf::from("/")
    } else {
        ensure!(value.starts_with('/'), "absolute host path required");
        let tail = value.trim_matches('/');
        let mut p = PathBuf::from("/");
        if !tail.is_empty() {
            p.push(safe_relative(tail)?);
        }
        p
    };
    // Every existing ancestor must be a real directory, not a symlink.
    let mut current = PathBuf::from("/");
    if let Ok(rest) = path.strip_prefix("/") {
        for part in rest.components() {
            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(m) => ensure!(
                    !m.file_type().is_symlink(),
                    "symbolic links are not allowed"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
    }
    ensure!(!protected(&path), "protected host path");
    Ok(path)
}

pub fn canonical_dir(p: &Path) -> Result<PathBuf> {
    ensure!(p.is_absolute(), "directory path must be absolute");
    ensure!(not_link(p)?.is_dir(), "not a directory");
    Ok(std::fs::canonicalize(p)?)
}

pub fn local_list(path: &str) -> Result<Vec<Entry>> {
    if path.is_empty() || path == ":/" {
        return root_listing();
    }
    let root = canonical_dir(Path::new(path))?;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        let link = meta.file_type().is_symlink();
        let kind = match (meta.is_dir(), link) {
            (true, true) => wire::kind::SHORTCUT,
            (true, false) => wire::kind::DIR,
            (false, true) => wire::kind::SHORTCUT,
            (false, false) => wire::kind::FILE,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push(Entry {
            hidden: name.starts_with('.'),
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime_ns: modified_ns(&meta),
            kind,
            path: String::new(),
            icon: String::new(),
            name,
        });
        ensure!(entries.len() <= MAX_FILES, "directory has too many entries");
    }
    entries.sort_by_cached_key(|e| (e.kind != wire::kind::DIR, e.name.to_lowercase()));
    Ok(entries)
}

fn root_listing() -> Result<Vec<Entry>> {
    let mut entries = vec![Entry {
        name: "/".into(),
        kind: wire::kind::DRIVE,
        icon: "disk".into(),
        path: "/".into(),
        ..Default::default()
    }];
    let home = home_dir()?;
    let candidates = [
        (&home, "Home", "home"),
        (&home, "Downloads", "download"),
        (&home, "Desktop", "desktop"),
        (&home, "Documents", "document"),
        (&home, "Pictures", "picture"),
        (&home, "Videos", "video"),
        (&home, "Music", "music"),
    ];
    let mut seen = std::collections::HashSet::new();
    for (base, name, icon) in candidates {
        let p = if name == "Home" {
            base.clone()
        } else {
            base.join(name)
        };
        if p.is_dir() && seen.insert(p.clone()) {
            let meta = not_link(&p).ok();
            entries.push(Entry {
                name: name.into(),
                kind: wire::kind::DIR,
                mtime_ns: meta.as_ref().map(modified_ns).unwrap_or(0),
                path: p.to_string_lossy().into_owned(),
                icon: icon.into(),
                ..Default::default()
            });
        }
    }
    Ok(entries)
}

// ---------------------------------------------------------- scan / source

pub fn scan(
    source: &Path,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String, Vec<FileInfo>)> {
    let m = not_link(source)?;
    let source = std::fs::canonicalize(source)?;
    let folder = if m.is_dir() {
        source
            .file_name()
            .context("cannot transfer a filesystem root")?
            .to_str()
            .context("folder name is not UTF-8")?
            .to_owned()
    } else {
        String::new()
    };
    let root = if m.is_dir() {
        source.clone()
    } else {
        source
            .parent()
            .context("source has no parent folder")?
            .to_owned()
    };
    let relative = |path: &Path| -> Result<String> {
        Ok(path
            .strip_prefix(&root)?
            .to_str()
            .context("file name is not UTF-8")?
            .replace('\\', "/"))
    };
    let mut files = Vec::new();
    let mut pending = vec![source];
    let mut visited = 0usize;
    while let Some(path) = pending.pop() {
        ensure!(!cancel.is_cancelled(), "transfer cancelled");
        visited += 1;
        ensure!(visited <= MAX_FILES * 2, "folder has too many items");
        let m = not_link(&path)?;
        if m.is_dir() {
            let before = pending.len();
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
            if pending.len() == before && path != root {
                files.push(FileInfo::directory(relative(&path)?));
            }
        } else if m.is_file() {
            files.push(FileInfo::file(relative(&path)?, m.len(), modified_ns(&m)));
        }
        ensure!(files.len() <= MAX_FILES, "too many files");
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    validate_manifest(&files)?;
    Ok((root, folder, files))
}

pub fn open_source(root: &Path, item: &FileInfo) -> Result<File> {
    ensure!(!item.directory, "directory has no content");
    let path = root.join(safe_relative(&item.rel_path)?);
    let meta = not_link(&path)?;
    ensure!(meta.is_file(), "source is not a regular file");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let actual = std::fs::canonicalize(&path)?;
    ensure!(actual.starts_with(root), "source path left the transfer root");
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.len() == item.size && item.same_time(modified_ns(&m)),
        wire::Failure::new(wire::code::CHANGED, "source file changed")
    );
    Ok(file)
}

// ------------------------------------------------------ resume / planning

fn tail_sha256(file: &mut (impl Read + Seek), offset: u64) -> Result<Vec<u8>> {
    if offset == 0 {
        return Ok(Vec::new());
    }
    let start = offset - offset.min(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut remaining = offset - start;
    while remaining > 0 {
        let n = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hasher.update(&buffer[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finalize().to_vec())
}

pub fn confirm(item: &FileInfo, plan: &ItemPlan, root: &Path) -> Result<u64> {
    if plan.skip || plan.offset == 0 || item.directory {
        return Ok(0);
    }
    ensure!(plan.offset <= item.size, "resume offset beyond source");
    let mut file = open_source(root, item)?;
    Ok(if tail_sha256(&mut file, plan.offset)? == plan.tail_sha256 {
        plan.offset
    } else {
        0
    })
}

pub enum Existing {
    Missing,
    Partial(ItemPlan),
    Saved { size: u64, modified_ns: u64 },
}

impl Existing {
    pub fn partial(file: &mut (impl Read + Seek), offset: u64, size: u64) -> Result<Self> {
        if offset > size {
            return Ok(Self::Missing);
        }
        Ok(Self::Partial(ItemPlan {
            offset,
            tail_sha256: tail_sha256(file, offset)?,
            skip: false,
        }))
    }
}

pub struct Holding {
    pub plan: ItemPlan,
    pub partial: PartialFile,
}

pub enum Conflict {
    Overwrite,
    Skip,
    Rename(PathBuf),
}

pub fn on_conflict(
    relative: &Path,
    policy: i32,
    exists: impl Fn(&Path) -> bool,
) -> Result<Conflict> {
    match policy {
        conflict::OVERWRITE => return Ok(Conflict::Overwrite),
        conflict::SKIP => return Ok(Conflict::Skip),
        _ => {}
    }
    let stem = relative
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid file name")?
        .to_owned();
    let ext = relative
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut target = relative.to_path_buf();
    for n in 1..10000 {
        target.set_file_name(format!("{stem} ({n}){ext}"));
        if !exists(&target) {
            return Ok(Conflict::Rename(target));
        }
    }
    bail!("no free name available")
}

fn inspect_partial(root: &Path, key: &str, name: &str, size: u64) -> Result<Existing> {
    let target = safe_relative(name)?;
    let temp = temp_path(root, &target, key);
    match std::fs::symlink_metadata(&temp) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp)?;
            let offset = file.metadata()?.len();
            Existing::partial(&mut file, offset, size)
        }
        Ok(_) => bail!("partial file was replaced"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(root.join(&target)) {
                Ok(m) if m.is_file() && !m.file_type().is_symlink() => Ok(Existing::Saved {
                    size: m.len(),
                    modified_ns: modified_ns(&m),
                }),
                _ => Ok(Existing::Missing),
            }
        }
        Err(e) => Err(e.into()),
    }
}

pub fn plan(
    root: &Path,
    key: &str,
    item: &FileInfo,
    policy: i32,
    old: Option<&PartialFile>,
) -> Result<Holding> {
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "invalid resume task id");
    let relative = safe_relative(&item.rel_path)?;
    let mut plan = ItemPlan::default();
    let partial = if let Some(old) = old {
        ensure!(
            old.info.same(item),
            wire::Failure::new(wire::code::CHANGED, "source file changed")
        );
        let mut partial = old.clone();
        if !old.done && !old.skipped && !item.directory {
            match inspect_partial(root, key, &old.target, item.size)? {
                Existing::Partial(resume) => plan = resume,
                Existing::Saved { size, modified_ns } => {
                    partial.done = size == item.size && item.same_time(modified_ns);
                }
                Existing::Missing => {}
            }
        }
        partial
    } else {
        PartialFile {
            info: item.clone(),
            target: item.rel_path.clone(),
            done: false,
            skipped: !item.directory
                && policy == conflict::SKIP
                && root.join(&relative).exists(),
        }
    };
    plan.skip = partial.skipped || partial.done;
    Ok(Holding { plan, partial })
}

// ------------------------------------------------------------- receiving

pub struct Receiving {
    pub file: tokio::fs::File,
    pub partial: PartialFile,
    pub position: u64,
}

pub fn open(root: &Path, key: &str, partial: &PartialFile, offset: u64) -> Result<Receiving> {
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "invalid resume task id");
    ensure!(!partial.info.directory, "directory has no content");
    let target = safe_relative(&partial.target)?;
    ensure_dir_within(root, &target)?;
    let temp = temp_path(root, &target, key);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "partial file is not a regular file");
    let length = meta.len();
    ensure!(
        offset <= length && offset <= partial.info.size,
        wire::Failure::new(wire::code::CHANGED, "resume offset beyond received data")
    );
    if length != offset {
        file.set_len(offset)?;
    }
    file.seek(SeekFrom::Start(offset))?;
    Ok(Receiving {
        file: tokio::fs::File::from_std(file),
        partial: partial.clone(),
        position: offset,
    })
}

/// Ensure the parent directories of `relative` exist under `root` and none
/// of them is a symlink.
pub fn ensure_dir_within(root: &Path, relative: &Path) -> Result<()> {
    ensure!(not_link(root)?.is_dir(), "transfer root is not a directory");
    let mut p = root.to_path_buf();
    if let Some(parent) = relative.parent() {
        for c in parent.components() {
            let Component::Normal(part) = c else {
                bail!("invalid relative path");
            };
            p.push(part);
            match std::fs::symlink_metadata(&p) {
                Ok(m) => ensure!(m.is_dir() && !m.file_type().is_symlink(), "target parent is not a directory"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&p)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

pub fn make_directory(root: &Path, item: &FileInfo) -> Result<()> {
    let relative = safe_relative(&item.rel_path)?;
    ensure_dir_within(root, &relative)?;
    let path = root.join(&relative);
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(not_link(&path)?.is_dir(), "target is not a directory");
    Ok(())
}

pub fn temp_path(root: &Path, relative: &Path, key: &str) -> PathBuf {
    let mut p = root.join(relative);
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    p.set_file_name(format!(".{name}.{key}.downloading"));
    p
}

fn seal(file: &File, mtime_ns: u64) -> Result<()> {
    if mtime_ns == 0 {
        return Ok(());
    }
    use std::os::fd::AsRawFd;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: (mtime_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (mtime_ns % 1_000_000_000) as libc::c_long,
        },
    ];
    let rc = unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("set modification time failed");
    }
    Ok(())
}

pub async fn finish(
    v: Receiving,
    root: &Path,
    key: &str,
    policy: i32,
) -> Result<PartialFile> {
    ensure!(
        v.position == v.partial.info.size,
        "received size does not match manifest"
    );
    let Receiving {
        file,
        mut partial,
        ..
    } = v;
    file.sync_all().await?;
    let file = file.into_std().await;
    let root = root.to_owned();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || -> Result<PartialFile> {
        seal(&file, partial.info.mtime_ns())?;
        drop(file);
        let relative = safe_relative(&partial.target)?;
        let source = temp_path(&root, &relative, &key);
        let mut target = relative.clone();
        let mut replace = false;
        if let Ok(m) = std::fs::symlink_metadata(root.join(&target)) {
            ensure!(m.is_file() && !m.file_type().is_symlink(), "target is not a regular file");
            match on_conflict(&relative, policy, |name| {
                std::fs::symlink_metadata(root.join(name)).is_ok()
            })? {
                Conflict::Overwrite => replace = true,
                Conflict::Skip => {
                    std::fs::remove_file(&source)?;
                    partial.skipped = true;
                    return Ok(partial);
                }
                Conflict::Rename(name) => target = name,
            }
        }
        let dest = root.join(&target);
        if replace {
            std::fs::rename(&source, &dest).context("save file failed")?;
        } else {
            // Refuse to overwrite a file that appeared after the check.
            match std::fs::hard_link(&source, &dest) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&source);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(wire::Failure::new(wire::code::EXISTS, "target already exists").into());
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e).context("save file failed"));
                }
            }
        }
        partial.target = target
            .to_str()
            .context("target name is not UTF-8")?
            .replace('\\', "/");
        partial.done = true;
        Ok(partial)
    })
    .await?
}

pub fn cleanup(root: &Path, key: &str, items: &[PartialFile]) -> Result<()> {
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "invalid resume task id");
    for item in items
        .iter()
        .filter(|i| !i.done && !i.skipped && !i.info.directory)
    {
        let rel = safe_relative(&item.target)?;
        let p = temp_path(root, &rel, key);
        match std::fs::symlink_metadata(&p) {
            Ok(m) => {
                ensure!(m.is_file() && !m.file_type().is_symlink(), "partial file was replaced");
                std::fs::remove_file(p)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
