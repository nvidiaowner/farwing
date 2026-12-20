//! File upload/download tasks over the ordered BULK channel.
#![allow(dead_code)]

use super::{
    multipath::{Lane, Lanes, Paths},
    storage::{self, FileInfo, PartialFile, MAX_FILES},
    wire::{self, Body, Failure, code},
};
use super::{Event, Output, Packet, Run, manage::Store};
use anyhow::{Context, Result, ensure};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub const KIND_FILE: i32 = 1;
pub const CHANNEL_BULK: i32 = 1;
pub const CHUNK: usize = 64 * 1024 - 64;
pub const INITIAL_WINDOW: u64 = 4 * 1024 * 1024;
pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, prost::Message)]
pub struct Chunk {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(int32, tag = "2")]
    pub kind: i32,
    #[prost(uint64, tag = "3")]
    pub offset: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub data: Vec<u8>,
    #[prost(bool, tag = "5")]
    pub last: bool,
    #[prost(uint32, tag = "6")]
    pub entry: u32,
    #[prost(uint64, tag = "7")]
    pub sequence: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Flow {
    #[prost(int32, tag = "1")]
    pub channel: i32,
    #[prost(uint32, tag = "2")]
    pub stream: u32,
    #[prost(uint64, tag = "3")]
    pub credit: u64,
    #[prost(int32, tag = "4")]
    pub kind: i32,
}

#[derive(Debug)]
pub struct Credit {
    sent: u64,
    granted: u64,
}

impl Credit {
    pub fn new(granted: u64) -> Self {
        Self { sent: 0, granted }
    }
    pub fn available(&self) -> u64 {
        self.granted.saturating_sub(self.sent)
    }
    pub fn grant(&mut self, credit: u64) -> bool {
        if credit > self.granted {
            self.granted = credit;
            true
        } else {
            false
        }
    }
    pub fn spend(&mut self, len: usize) -> Result<()> {
        let end = self.sent.checked_add(len as u64).context("credit overflow")?;
        ensure!(end <= self.granted, "sender exceeded credit");
        self.sent = end;
        Ok(())
    }
}

/// Upload receive credit: cumulative bytes allowed from the controller.
pub struct ReceiveWindow {
    granted: u64,
    received: u64,
    delivered: u64,
    window: u64,
}

impl Default for ReceiveWindow {
    fn default() -> Self {
        Self {
            granted: INITIAL_WINDOW,
            received: 0,
            delivered: 0,
            window: INITIAL_WINDOW,
        }
    }
}

impl ReceiveWindow {
    pub fn receive(&mut self, len: usize) -> Result<()> {
        let end = self.received + len as u64;
        ensure!(end <= self.granted, "controller exceeded receive window");
        self.received = end;
        Ok(())
    }
    pub fn deliver(&mut self, len: usize) -> Option<u64> {
        self.delivered = (self.delivered + len as u64).min(self.received);
        let target = self.delivered + self.window;
        (target >= self.granted + self.window / 4).then(|| {
            self.granted = target;
            target
        })
    }
}

/// The transfer was stopped by a `Cancel`, a fault or the engine closing.
#[derive(Debug)]
pub struct Stopped;
impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file transfer stopped")
    }
}
impl std::error::Error for Stopped {}

impl Run {
    async fn next(&mut self) -> Result<Event> {
        tokio::select! {
            biased;
            _ = self.shared.stop.cancelled() => Err(Stopped.into()),
            event = tokio::time::timeout(TIMEOUT, self.events.recv()) => event
                .context("controller idle during file transfer")?
                .context("file transfer connection ended"),
        }
    }
    async fn credit(&self) -> Result<u64> {
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.shared.stop.is_cancelled() {
                return Err(Stopped.into());
            }
            let available = super::manage::lock(&self.shared.credit).available();
            if available > 0 {
                return Ok(available);
            }
            tokio::select! {
                _ = self.shared.stop.cancelled() => {},
                _ = changed => {},
                _ = tokio::time::sleep(TIMEOUT) => anyhow::bail!("controller is not receiving file data"),
            }
        }
    }
    fn at(&self, entry: usize) {
        self.entry.store(entry as u32, std::sync::atomic::Ordering::Release);
    }
}

pub enum Ending {
    Complete,
    Cancelled(u32, bool),
    Closed,
    Failed(Failure),
}

fn ending(run: Run, result: Result<()>) -> (Ending, u32) {
    let Run {
        events,
        shared,
        entry,
        ..
    } = run;
    drop(events);
    let entry = entry.load(std::sync::atomic::Ordering::Acquire);
    let cancel = super::manage::lock(&shared.cancel).take();
    let ending = match (result, cancel) {
        (_, Some((id, discard))) => Ending::Cancelled(id, discard),
        (Ok(()), None) => Ending::Complete,
        (Err(error), None) => match super::manage::lock(&shared.fault).clone() {
            Some(fault) => Ending::Failed(Failure::new(code::PROTOCOL, fault)),
            None if shared.stop.is_cancelled() || error.is::<Stopped>() => Ending::Closed,
            None => Ending::Failed(crate::files::failure(&error)),
        },
    };
    (ending, entry)
}

async fn conclude(
    id: u32,
    ending: Ending,
    entry: u32,
    output: &Output,
    succeeded: bool,
) {
    let sent = match ending {
        Ending::Failed(failure) => {
            tracing::warn!(transfer = id, entry, error = %failure, "host file transfer failed");
            output
                .send(Packet::session(wire::item_done(wire::ItemDone::new(
                    id, entry, failure.code,
                ))))
                .await
        }
        Ending::Cancelled(request, _) if !succeeded => {
            output.respond(request, Body::Done(wire::Done::default())).await
        }
        Ending::Cancelled(request, _) => {
            output.respond(request, Body::Done(wire::Done::default())).await
        }
        Ending::Complete | Ending::Closed => Ok(()),
    };
    if let Err(error) = sent {
        tracing::debug!(%error, "host file transfer ending not sent");
    }
}

fn upsert(r: &mut Record, p: PartialFile) {
    if let Some(old) = r
        .partial
        .iter_mut()
        .find(|v| v.info.rel_path == p.info.rel_path)
    {
        *old = p;
    } else {
        r.partial.push(p);
    }
}

use super::manage::Record;

async fn persist(store: &Arc<Store>, record: &Record) -> Result<()> {
    let store = store.clone();
    let record = record.clone();
    tokio::task::spawn_blocking(move || store.save(&record)).await?
}

struct Prepared {
    record: Record,
    items: Vec<FileInfo>,
    holdings: Vec<storage::Holding>,
    _reservations: Vec<super::manage::Reservation>,
    _record: super::manage::Reservation,
}

fn prepare_upload(store: &Arc<Store>, upload: &wire::Upload) -> Result<Prepared> {
    ensure!(
        matches!(upload.conflict, 1..=3),
        Failure::new(code::PROTOCOL, "unknown conflict policy")
    );
    let items = upload.items.iter().map(FileInfo::from).collect::<Vec<_>>();
    storage::validate_manifest(&items)?;
    let record_lock = store.reserve_record(&upload.key)?;
    let destination = super::manage::directory(&upload.dir)?;
    let mut record = match store.load(&upload.key)? {
        Some(old) => {
            ensure!(
                old.destination == destination && old.folder == upload.folder,
                Failure::new(code::CHANGED, "resume target changed")
            );
            Record {
                policy: upload.conflict,
                ..old
            }
        }
        None => Record {
            key: uuid::Uuid::new_v4().to_string(),
            remote_key: upload.key.clone(),
            root: super::manage::receiving_root(&destination, &upload.folder, upload.conflict)?,
            destination,
            folder: upload.folder.clone(),
            policy: upload.conflict,
            files: Vec::new(),
            partial: Vec::new(),
        },
    };
    for item in &items {
        match record.files.iter().find(|f| f.rel_path == item.rel_path) {
            Some(known) => ensure!(
                known.same(item),
                Failure::new(code::CHANGED, "source file changed")
            ),
            None => record.files.push(item.clone()),
        }
    }
    let holdings = items
        .iter()
        .map(|item| {
            let old = record.partial.iter().find(|p| p.info.rel_path == item.rel_path);
            storage::plan(&record.root, &record.key, item, record.policy, old)
        })
        .collect::<Result<Vec<_>>>()?;
    for holding in &holdings {
        upsert(&mut record, holding.partial.clone());
    }
    let targets = if !record.folder.is_empty() || items.is_empty() {
        vec![record.root.clone()]
    } else {
        items.iter().map(|f| record.root.join(&f.rel_path)).collect()
    };
    let reservations = targets
        .iter()
        .map(|p| super::manage::Reservation::acquire(store.clone(), p))
        .collect::<Result<Vec<_>>>()?;
    store.save(&record)?;
    Ok(Prepared {
        record,
        items,
        holdings,
        _reservations: reservations,
        _record: record_lock,
    })
}

pub async fn upload(
    request: u32,
    upload: wire::Upload,
    mut run: Run,
    output: Output,
    store: Arc<Store>,
) {
    let prepared = {
        let store = store.clone();
        tokio::task::spawn_blocking(move || prepare_upload(&store, &upload))
            .await
            .unwrap_or_else(|e| Err(e.into()))
    };
    let mut prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(transfer = run.id, error = %format!("{error:#}"), "host file upload refused");
            let _ = output.fail(request, &error).await;
            return;
        }
    };
    let plan = wire::Plan {
        transfer: run.id,
        items: prepared.holdings.iter().map(|h| h.plan.clone()).collect(),
    };
    let mut open = None;
    let result = match output.respond(request, Body::Plan(plan)).await {
        Ok(()) => receive_items(&mut run, &output, &store, &mut prepared, &mut open).await,
        Err(error) => Err(error),
    };
    if let Some(mut receiving) = open.take() {
        let kept = async {
            receiving.file.flush().await?;
            receiving.file.sync_all().await
        }
        .await;
        if let Err(error) = kept {
            tracing::warn!(%error, "host partial file not flushed");
        }
    }
    let succeeded = result.is_ok();
    let saved = if succeeded {
        let (store, key) = (store.clone(), prepared.record.remote_key.clone());
        tokio::task::spawn_blocking(move || store.finish(&key))
            .await
            .unwrap_or_else(|e| Err(e.into()))
    } else {
        persist(&store, &prepared.record).await
    };
    if let Err(error) = saved {
        tracing::warn!(%error, "host file receive record not saved");
    }
    let id = run.id;
    let (ending, entry) = ending(run, result);
    if let Ending::Cancelled(_, true) = ending {
        let (store, key) = (store.clone(), prepared.record.remote_key.clone());
        let cleared = tokio::task::spawn_blocking(move || store.clear(&key)).await;
        if !matches!(cleared, Ok(Ok(()))) {
            tracing::warn!(?cleared, "cancelled upload cleanup failed");
        }
    }
    drop(prepared);
    conclude(id, ending, entry, &output, succeeded).await;
}

async fn requested_paths(output: &Output, request: u32, raw: i32) -> Result<Paths> {
    match Paths::from_i32(raw) {
        Some(paths) => Ok(paths),
        None => {
            let error: anyhow::Error =
                Failure::new(code::PROTOCOL, "invalid file data path selection").into();
            output.fail(request, &error).await?;
            Err(error)
        }
    }
}

async fn receive_items(
    run: &mut Run,
    output: &Output,
    store: &Arc<Store>,
    prepared: &mut Prepared,
    open: &mut Option<storage::Receiving>,
) -> Result<()> {
    let (start, request) = match run.next().await? {
        Event::Start(id, Body::UploadStart(start)) => (id, start),
        Event::Start(id, _) => {
            let error = Failure::new(code::PROTOCOL, "expected UploadStart").into();
            output.fail(id, &error).await?;
            return Err(error);
        }
        Event::Chunk(_) => {
            return Err(Failure::new(code::PROTOCOL, "data before UploadStart").into());
        }
    };
    let paths = requested_paths(output, start, request.paths).await?;
    let offsets = request.offsets;
    let holdings = &prepared.holdings;
    if offsets.len() != holdings.len()
        || holdings
            .iter()
            .zip(&offsets)
            .any(|(h, &offset)| !h.plan.skip && offset != 0 && offset != h.plan.offset)
    {
        let error = Failure::new(code::PROTOCOL, "upload offsets mismatch").into();
        output.fail(start, &error).await?;
        return Err(error);
    }
    output.respond(start, Body::Done(wire::Done::default())).await?;
    tracing::info!(
        transfer = run.id,
        items = holdings.len(),
        skipped = holdings.iter().filter(|h| h.plan.skip).count(),
        resumed = offsets.iter().sum::<u64>(),
        root = %prepared.record.root.display(),
        ?paths,
        "host file upload receiving"
    );
    let items = &prepared.items;
    let expected = (0..items.len())
        .filter(|&i| !holdings[i].plan.skip)
        .collect::<Vec<_>>();
    let mut saved = Instant::now();
    let mut next = 0;
    while next < expected.len() {
        let index = expected[next];
        run.at(index);
        let chunk = match run.next().await? {
            Event::Chunk(chunk) => chunk,
            Event::Start(id, _) => {
                let _ = output
                    .fail(
                        id,
                        &Failure::new(code::PROTOCOL, "transfer already started").into(),
                    )
                    .await;
                continue;
            }
        };
        ensure!(
            chunk.entry as usize == index,
            Failure::new(code::PROTOCOL, "file entry order mismatch")
        );
        let item = &items[index];
        let record = &mut prepared.record;
        if item.directory {
            ensure!(
                chunk.data.is_empty() && chunk.last,
                Failure::new(code::PROTOCOL, "directory entry carried data")
            );
            let (root, directory) = (record.root.clone(), item.clone());
            tokio::task::spawn_blocking(move || storage::make_directory(&root, &directory))
                .await??;
            upsert(
                record,
                PartialFile {
                    info: item.clone(),
                    target: item.rel_path.clone(),
                    done: true,
                    skipped: false,
                },
            );
        } else {
            if open.is_none() {
                let (root, key) = (record.root.clone(), record.key.clone());
                let (partial, offset) = (holdings[index].partial.clone(), offsets[index]);
                *open = Some(
                    tokio::task::spawn_blocking(move || storage::open(&root, &key, &partial, offset))
                        .await??,
                );
            }
            let receiving = open.as_mut().expect("opened above");
            ensure!(
                chunk.offset == receiving.position,
                Failure::new(code::PROTOCOL, "transfer data is not contiguous")
            );
            let len = chunk.data.len();
            let end = receiving
                .position
                .checked_add(len as u64)
                .filter(|end| *end <= item.size)
                .ok_or_else(|| Failure::new(code::PROTOCOL, "transfer data exceeds file size"))?;
            receiving.file.write_all(&chunk.data).await?;
            receiving.position = end;
            let credit = super::manage::lock(&run.shared.window).deliver(len);
            if let Some(credit) = credit {
                output
                    .send(Packet::bulk_routed(
                        wire::flow(run.id, credit),
                        paths,
                        if paths == Paths::Both {
                            Lane::PreferDirect
                        } else {
                            Lane::DirectOnly
                        },
                    ))
                    .await?;
            }
            if !chunk.last {
                continue;
            }
            let mut receiving = open.take().expect("opened above");
            receiving.file.flush().await?;
            let partial = storage::finish(receiving, &record.root, &record.key, record.policy).await?;
            upsert(record, partial);
        }
        if saved.elapsed() >= Duration::from_secs(1) {
            persist(store, record).await?;
            saved = Instant::now();
        }
        output
            .send(Packet::session(wire::item_done(wire::ItemDone::new(
                run.id,
                index as u32,
                code::OK,
            ))))
            .await?;
        next += 1;
    }
    Ok(())
}

fn scan_sources(paths: &[String], stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_FILES,
        Failure::new(code::PROTOCOL, "invalid download path")
    );
    if let [path] = paths {
        return storage::scan(&storage::local_path(path)?, stop);
    }
    let mut root: Option<PathBuf> = None;
    let mut files = Vec::new();
    for path in paths {
        let (base, folder, items) = storage::scan(&storage::local_path(path)?, stop)?;
        let parent = if folder.is_empty() {
            base
        } else {
            base.parent().context("cannot download filesystem root")?.to_owned()
        };
        ensure!(
            *root.get_or_insert_with(|| parent.clone()) == parent,
            Failure::new(code::PROTOCOL, "download items must share one folder")
        );
        if folder.is_empty() {
            files.extend(items);
        } else if items.is_empty() {
            files.push(FileInfo::directory(folder));
        } else {
            files.extend(items.into_iter().map(|mut item| {
                item.rel_path = format!("{folder}/{}", item.rel_path);
                item
            }));
        }
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    storage::validate_manifest(&files)?;
    Ok((root.context("invalid download path")?, String::new(), files))
}

pub async fn download(
    request: u32,
    download: wire::Download,
    mut run: Run,
    output: Output,
) {
    let stop = run.shared.stop.clone();
    let scanned = tokio::task::spawn_blocking(move || scan_sources(&download.paths, &stop))
        .await
        .unwrap_or_else(|e| Err(e.into()));
    let (root, folder, items) = match scanned {
        Ok(scanned) => scanned,
        Err(error) => {
            tracing::warn!(transfer = run.id, error = %format!("{error:#}"), "host file download refused");
            let _ = output.fail(request, &error).await;
            return;
        }
    };
    let manifest = wire::Manifest {
        transfer: run.id,
        folder,
        items: items.iter().map(wire::Item::from).collect(),
    };
    let result = match output.respond(request, Body::Manifest(manifest)).await {
        Ok(()) => send_items(&mut run, &output, &root, &items).await,
        Err(error) => Err(error),
    };
    let succeeded = result.is_ok();
    let id = run.id;
    let (ending, entry) = ending(run, result);
    conclude(id, ending, entry, &output, succeeded).await;
}

async fn send_items(
    run: &mut Run,
    output: &Output,
    root: &std::path::Path,
    items: &[FileInfo],
) -> Result<()> {
    let (start, request) = match run.next().await? {
        Event::Start(id, Body::DownloadStart(start)) => (id, start),
        Event::Start(id, _) => {
            let error = Failure::new(code::PROTOCOL, "expected DownloadStart").into();
            output.fail(id, &error).await?;
            return Err(error);
        }
        Event::Chunk(_) => {
            return Err(Failure::new(code::PROTOCOL, "download received file data").into());
        }
    };
    let paths = requested_paths(output, start, request.paths).await?;
    let plans = request.items;
    let offsets = if plans.len() == items.len() {
        let (root, items, plans) = (root.to_owned(), items.to_vec(), plans.clone());
        tokio::task::spawn_blocking(move || {
            items
                .iter()
                .zip(&plans)
                .map(|(item, plan)| storage::confirm(item, plan, &root))
                .collect::<Result<Vec<_>>>()
        })
        .await
        .unwrap_or_else(|e| Err(e.into()))
    } else {
        Err(Failure::new(code::PROTOCOL, "download plan mismatch").into())
    };
    let offsets = match offsets {
        Ok(offsets) => offsets,
        Err(error) => {
            output.fail(start, &error).await?;
            return Err(error);
        }
    };
    output
        .respond(
            start,
            Body::Accepted(wire::Accepted {
                offsets: offsets.clone(),
            }),
        )
        .await?;
    tracing::info!(
        transfer = run.id,
        items = items.len(),
        skipped = plans.iter().filter(|p| p.skip).count(),
        resumed = offsets.iter().sum::<u64>(),
        ?paths,
        dual_lane = request.dual_lane,
        "host file download sending"
    );
    let mut lanes = Lanes::new(paths == Paths::Both || (request.dual_lane && paths == Paths::Desktop));
    for (index, item) in items.iter().enumerate() {
        if plans[index].skip {
            continue;
        }
        run.at(index);
        let entry = index as u32;
        let mut file = if item.directory {
            None
        } else {
            let (root_owned, source) = (root.to_owned(), item.clone());
            let file = tokio::task::spawn_blocking(move || storage::open_source(&root_owned, &source))
                .await??;
            let mut file = tokio::fs::File::from_std(file);
            file.seek(std::io::SeekFrom::Start(offsets[index])).await?;
            Some(file)
        };
        let mut position = offsets[index];
        loop {
            let remaining = item.size - position;
            let len = if remaining == 0 {
                0
            } else {
                run.credit().await?.min(remaining).min(CHUNK as u64) as usize
            };
            let mut data = vec![0; len];
            if let Some(file) = &mut file {
                tokio::select! {
                    biased;
                    _ = run.shared.stop.cancelled() => return Err(Stopped.into()),
                    read = file.read_exact(&mut data) => { read.context("source read failed")?; }
                }
            }
            let last = position + len as u64 == item.size;
            super::manage::lock(&run.shared.credit).spend(len)?;
            let mut chunk = Chunk {
                sequence: 0,
                stream: run.id,
                kind: KIND_FILE,
                offset: position,
                data,
                last,
                entry,
            };
            let lane = lanes.route(&mut chunk, item.size);
            let packet = Packet::bulk_routed(wire::chunk(&chunk), paths, lane);
            tokio::select! {
                biased;
                _ = run.shared.stop.cancelled() => return Err(Stopped.into()),
                sent = output.send(packet) => sent?,
            }
            position += len as u64;
            if last {
                break;
            }
        }
    }
    Ok(())
}
