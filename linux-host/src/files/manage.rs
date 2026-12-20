//! Host-side resume records, file reservations and management requests.
#![allow(dead_code)]

use super::storage::{self, FileInfo, PartialFile, MAX_FILES};
use super::wire::{self, Body, Failure, code};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

pub fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub remote_key: String,
    pub destination: PathBuf,
    pub root: PathBuf,
    pub folder: String,
    pub policy: i32,
    pub files: Vec<FileInfo>,
    pub partial: Vec<PartialFile>,
}

pub struct Store {
    directory: PathBuf,
    pub busy: Mutex<HashSet<String>>,
    temporary: Mutex<HashMap<String, Vec<PathBuf>>>,
}

impl Store {
    pub fn new(scope: &str) -> Result<Self> {
        ensure!(
            !scope.is_empty() && scope.len() <= 1024,
            "invalid session scope"
        );
        let directory = storage::data_dir()
            .join("file-receive")
            .join(format!("{:x}", Sha256::digest(scope.as_bytes())));
        Ok(Self::at(directory))
    }
    pub fn at(directory: PathBuf) -> Self {
        let store = Self {
            directory,
            busy: Mutex::default(),
            temporary: Mutex::default(),
        };
        if let Ok(records) = std::fs::read_dir(&store.directory) {
            for entry in records.take(256).flatten() {
                if entry.path().extension().is_none_or(|s| s != "json") {
                    continue;
                }
                let restore = (|| -> Result<()> {
                    let mut bytes = Vec::new();
                    File::open(entry.path())?
                        .take(32 * 1024 * 1024 + 1)
                        .read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= 32 * 1024 * 1024, "resume record too large");
                    let record: Record = serde_json::from_slice(&bytes)?;
                    ensure!(
                        store.path(&record.remote_key)? == entry.path(),
                        "resume record identity mismatch"
                    );
                    store.cache_temporary(&record)
                })();
                if let Err(error) = restore {
                    tracing::debug!(%error, "file listing resume metadata unavailable");
                }
            }
        }
        store
    }
    fn path(&self, key: &str) -> Result<PathBuf> {
        ensure!(
            !key.is_empty() && key.len() <= 1024 && !key.contains('\0'),
            "invalid resume key"
        );
        Ok(self
            .directory
            .join(format!("{:x}.json", Sha256::digest(key.as_bytes()))))
    }
    pub fn reserve_record(self: &Arc<Self>, key: &str) -> Result<Reservation> {
        Reservation::acquire(self.clone(), &self.path(key)?)
    }
    pub fn load(&self, key: &str) -> Result<Option<Record>> {
        let f = match File::open(self.path(key)?) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        f.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 32 * 1024 * 1024, "resume record too large");
        let record: Record = serde_json::from_slice(&bytes)?;
        ensure!(
            record.remote_key == key && uuid::Uuid::parse_str(&record.key).is_ok(),
            "resume record identity mismatch"
        );
        storage::validate_manifest(&record.files)?;
        let root = storage::local_path(&record.root.to_string_lossy())?;
        ensure!(
            root == record.root && record.partial.len() <= MAX_FILES,
            "resume record path invalid"
        );
        for p in &record.partial {
            storage::safe_relative(&p.target)?;
            storage::safe_relative(&p.info.rel_path)?;
        }
        Ok(Some(record))
    }
    pub fn save(&self, r: &Record) -> Result<()> {
        let bytes = serde_json::to_vec(r)?;
        ensure!(bytes.len() <= 32 * 1024 * 1024, "resume record too large");
        std::fs::create_dir_all(&self.directory)?;
        let final_path = self.path(&r.remote_key)?;
        if !final_path.exists() {
            ensure!(
                std::fs::read_dir(&self.directory)?.take(257).count() < 256,
                "too many pending receives"
            );
        }
        let temp = final_path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&temp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&temp, &final_path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result?;
        self.cache_temporary(r)
    }
    fn cache_temporary(&self, r: &Record) -> Result<()> {
        uuid::Uuid::parse_str(&r.key)?;
        ensure!(r.root.is_absolute(), "resume root is not absolute");
        let mut entries = Vec::new();
        for p in r
            .partial
            .iter()
            .filter(|p| !p.done && !p.skipped && !p.info.directory)
        {
            let relative = storage::safe_relative(&p.target)?;
            entries.push(storage::temp_path(&r.root, &relative, &r.key));
        }
        lock(&self.temporary).insert(r.remote_key.clone(), entries);
        Ok(())
    }
    pub fn clear(&self, key: &str) -> Result<()> {
        if let Some(r) = self.load(key)? {
            storage::cleanup(&r.root, &r.key, &r.partial)?;
            std::fs::remove_file(self.path(key)?)?;
        }
        lock(&self.temporary).remove(key);
        Ok(())
    }
    pub fn finish(&self, key: &str) -> Result<()> {
        match std::fs::remove_file(self.path(key)?) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        lock(&self.temporary).remove(key);
        Ok(())
    }
}

pub fn directory(value: &str) -> Result<PathBuf> {
    storage::canonical_dir(&storage::local_path(value)?)
}

pub fn receiving_root(destination: &Path, folder: &str, policy: i32) -> Result<PathBuf> {
    if folder.is_empty() {
        return storage::canonical_dir(destination);
    }
    let rel = storage::safe_relative(folder)?;
    ensure!(rel.components().count() == 1, "invalid folder name");
    let mut path = destination.join(&rel);
    if policy == wire::conflict::RENAME {
        for i in 0..10000 {
            if i > 0 {
                path = destination.join(format!("{folder} ({i})"));
            }
            match std::fs::create_dir(&path) {
                Ok(()) => return storage::canonical_dir(&path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("receive folder unavailable")
    }
    if !path.exists() {
        std::fs::create_dir(&path)?;
    }
    storage::canonical_dir(&path)
}

pub struct Reservation {
    store: Arc<Store>,
    key: String,
}

impl Reservation {
    pub fn acquire(store: Arc<Store>, root: &Path) -> Result<Self> {
        let key = root.to_string_lossy().replace('\\', "/");
        let key = key.trim_end_matches('/').to_owned();
        let mut active = lock(&store.busy);
        let related = |a: &str, b: &str| {
            a == b
                || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
                || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
        };
        ensure!(
            !active.iter().any(|p| related(p, &key)),
            Failure::new(code::BUSY, "location is in use")
        );
        active.insert(key.clone());
        drop(active);
        Ok(Self { store, key })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        lock(&self.store.busy).remove(&self.key);
    }
}

fn single_name(name: &str) -> Result<PathBuf> {
    let relative = storage::safe_relative(name)?;
    ensure!(
        relative.components().count() == 1,
        Failure::new(code::PROTOCOL, "name must not contain a path")
    );
    Ok(relative)
}

fn ensure_not_root(path: &Path) -> Result<()> {
    ensure!(path != Path::new("/"), Failure::new(code::DENIED, "cannot modify filesystem root"));
    Ok(())
}

pub fn operation(body: Body, store: &Arc<Store>, stop: &CancellationToken) -> Result<Body> {
    ensure!(!stop.is_cancelled(), "file operation cancelled");
    Ok(match body {
        Body::List(v) => {
            let roots = v.path.is_empty();
            let (path, mut entries) = if roots {
                (String::new(), storage::local_list(":/")?)
            } else {
                let dir = directory(&v.path)?;
                let entries = storage::local_list(&dir.to_string_lossy())?;
                (dir.to_string_lossy().into_owned(), entries)
            };
            if !roots {
                // Hide hidden partial download files from listings.
                entries.retain(|e| !(e.hidden && e.name.ends_with(".downloading")));
            }
            Body::Listing(wire::Listing { path, entries })
        }
        Body::Exists(v) => {
            ensure!(v.names.len() <= MAX_FILES, "too many name checks");
            let root = directory(&v.dir)?;
            let mut existing = wire::Existing::default();
            for name in v.names {
                let p = root.join(single_name(&name)?);
                let key = p.to_string_lossy().replace('\\', "/");
                let busy = lock(&store.busy).iter().any(|s| {
                    s == &key
                        || key.strip_prefix(s.as_str()).is_some_and(|r| r.starts_with('/'))
                });
                if p.try_exists()? {
                    existing.present.push(name.clone());
                }
                if busy {
                    existing.writing.push(name);
                }
            }
            Body::Existing(existing)
        }
        Body::MakeDir(v) => {
            let parent = directory(&v.parent)?;
            let path = parent.join(single_name(&v.name)?);
            let _lock = Reservation::acquire(store.clone(), &path)?;
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(Failure::new(code::EXISTS, "name already exists").into());
                }
                Err(e) => return Err(e.into()),
            }
            Body::Done(wire::Done {
                path: path.to_string_lossy().into_owned(),
            })
        }
        Body::Rename(v) => {
            let from = storage::local_path(&v.path)?;
            ensure_not_root(&from)?;
            let parent = from
                .parent()
                .context("cannot rename filesystem root")?
                .to_owned();
            let to = parent.join(single_name(&v.name)?);
            ensure!(from.exists(), "source not found");
            let _from = Reservation::acquire(store.clone(), &from)?;
            if from == to {
                return Ok(Body::Done(wire::Done {
                    path: to.to_string_lossy().into_owned(),
                }));
            }
            let _to = Reservation::acquire(store.clone(), &to)?;
            ensure!(
                !to.try_exists()?,
                Failure::new(code::EXISTS, "name already exists")
            );
            std::fs::rename(&from, &to)?;
            Body::Done(wire::Done {
                path: to.to_string_lossy().into_owned(),
            })
        }
        Body::Remove(v) => {
            let p = storage::local_path(&v.path)?;
            ensure_not_root(&p)?;
            let _lock = Reservation::acquire(store.clone(), &p)?;
            let m = std::fs::symlink_metadata(&p)?;
            ensure!(
                !m.file_type().is_symlink(),
                Failure::new(code::DENIED, "cannot delete a symbolic link")
            );
            if m.is_dir() {
                if v.recursive {
                    remove_tree(&p, stop, 0)?;
                } else {
                    std::fs::remove_dir(&p)?;
                }
            } else {
                std::fs::remove_file(&p)?;
            }
            Body::Done(wire::Done { path: v.path })
        }
        other => anyhow::bail!("unsupported file request {}", other.name()),
    })
}

fn remove_tree(path: &Path, stop: &CancellationToken, depth: usize) -> Result<()> {
    ensure!(
        !stop.is_cancelled() && depth < 128,
        "delete cancelled or too deep"
    );
    let m = std::fs::symlink_metadata(path)?;
    ensure!(
        m.is_dir() && !m.file_type().is_symlink(),
        "delete target is not a directory"
    );
    for child in std::fs::read_dir(path)? {
        let p = child?.path();
        let m = std::fs::symlink_metadata(&p)?;
        ensure!(
            !m.file_type().is_symlink(),
            "cannot recursively delete a symbolic link"
        );
        if m.is_dir() {
            remove_tree(&p, stop, depth + 1)?;
        } else {
            ensure!(!stop.is_cancelled(), "delete cancelled");
            std::fs::remove_file(p)?;
        }
    }
    std::fs::remove_dir(path)?;
    Ok(())
}
