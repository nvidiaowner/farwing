use super::*;
use crate::i18n::t;
use crate::account::client::AuthenticatedClient;
use crate::session::controller::ControllerConnection;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Weak},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use storage::Store;

pub(crate) use farwing_client_core::features::file_transfer::state::{
    Command, Direction, Record, Snapshot, TaskState, join_remote,
};
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::file_transfer::state::Listing;
#[cfg(feature = "desktop")]
pub(super) use storage::locations;

struct Service {
    state: Arc<Mutex<Snapshot>>,
    commands: mpsc::Sender<Command>,
    stop: CancellationToken,
    windows: tokio::sync::watch::Sender<usize>,
}

// Clones share one attachment; reopening creates a new attachment. An old
// window finishing destruction cannot detach a newly opened window.
#[derive(Clone)]
pub(crate) struct Handle {
    service: Arc<Service>,
    _window: Arc<WindowAttachment>,
}
struct WindowAttachment(tokio::sync::watch::Sender<usize>);
impl Drop for WindowAttachment {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}
impl Handle {
    fn attach(service: Arc<Service>) -> Self {
        service.windows.send_modify(|count| *count += 1);
        Self {
            _window: Arc::new(WindowAttachment(service.windows.clone())),
            service,
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.service.state).clone()
    }
    pub fn send(&self, c: Command) -> Result<()> {
        self.service
            .commands
            .try_send(c)
            .map_err(|_| anyhow::anyhow!("{}", t().features.transfer_command_queue_full))
    }
}
pub(super) struct Repository {
    store: Store,
    writer: Mutex<()>,
    view: Arc<Mutex<Snapshot>>,
}
impl Repository {
    /// Serialize writers, but keep the UI and progress updates responsive during disk I/O.
    /// Unchanged manifests are shared with the last published snapshot.
    fn edit(&self, change: impl FnOnce(&mut Vec<Arc<Record>>) -> Result<()>) -> Result<()> {
        let _writer = lock(&self.writer);
        let mut next = lock(&self.view).records.clone();
        change(&mut next)?;
        self.store.save(&next)?;
        let mut view = lock(&self.view);
        if next.len() < view.records.len() {
            view.progress.retain(|key, _| next.iter().any(|r| r.key == *key));
        }
        view.records = next;
        Ok(())
    }

    fn add(&self, batch: Vec<Record>) -> Result<()> {
        self.edit(|records| {
            ensure!(
                records.len() + batch.len() <= storage::MAX_RECORDS,
                "{}",
                t().features.transfer_records_full
            );
            for r in batch {
                ensure!(
                    matches!(r.policy, 1..=3)
                        && !r.source.is_empty()
                        && !r.destination.is_empty(),
                    "{}",
                    t().features.transfer_parameters_invalid
                );
                let duplicate = records.iter().any(|old| {
                    matches!(old.state, TaskState::Queued | TaskState::Running | TaskState::Paused)
                        && old.direction == r.direction
                        && old.source == r.source
                        && old.destination == r.destination
                });
                ensure!(!duplicate, "{}", t().features.transfer_duplicate_task);
                records.push(Arc::new(r));
            }
            Ok(())
        })
    }

    pub fn save(&self, record: &Record) -> Result<()> {
        let mut completed = false;
        self.edit(|records| {
            let current = records
                .iter_mut()
                .find(|r| r.key == record.key)
                .context(t().features.transfer_task_missing)?;
            completed = record.state == TaskState::Done && current.state != TaskState::Done;
            *current = Arc::new(record.clone());
            Ok(())
        })?;
        if completed {
            let mut view = lock(&self.view);
            view.mutation = view.mutation.wrapping_add(1);
        }
        Ok(())
    }

    fn pause_queued(&self) -> Result<()> {
        if !self.queued() {
            return Ok(());
        }
        self.edit(|records| {
            for r in records.iter_mut().filter(|r| r.state == TaskState::Queued) {
                Arc::make_mut(r).state = TaskState::Paused;
            }
            Ok(())
        })
    }

    fn queued(&self) -> bool {
        lock(&self.view).records.iter().any(|r| r.state == TaskState::Queued)
    }

    pub fn report(&self, error: String) {
        lock(&self.view).error = Some(error);
    }
    pub fn transferred(&self, key: &str) -> u64 {
        lock(&self.view).progress.get(key).map_or(0, |p| p.bytes)
    }
    pub fn progress(&self, key: &str, bytes: u64, finished: bool) {
        lock(&self.view).update_progress(key, bytes, finished);
    }
    fn get(&self, key: &str) -> Option<Record> {
        lock(&self.view).records.iter().find(|r| r.key == key).map(|r| (**r).clone())
    }
}

/// A duplicate partway through a multiselection used to enqueue the earlier files.
#[test]
fn duplicate_aborts_the_whole_batch_on_disk_and_in_the_queue() -> Result<()> {
    let path = std::env::temp_dir().join(format!("farwing-queue-{}.json", uuid::Uuid::new_v4()));
    let repo = Repository {
        store: Store::test_file(path.clone()),
        writer: Mutex::default(),
        view: Arc::default(),
    };
    let upload = |name: &str| {
        Record::new(Direction::Upload, name.into(), "dest".into(), wire::conflict::RENAME)
    };
    repo.add(vec![upload("a")])?;
    assert!(repo.add(vec![upload("b"), upload("a")]).is_err());
    assert!(repo.add(vec![upload("")]).is_err());
    assert_eq!(lock(&repo.view).records.len(), 1);
    let stored = repo.store.load()?;
    std::fs::remove_file(path)?;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].source, "a");
    Ok(())
}
fn jobs() -> &'static Mutex<Vec<(CancellationToken, CancellationToken)>> {
    static V: std::sync::OnceLock<Mutex<Vec<(CancellationToken, CancellationToken)>>> =
        std::sync::OnceLock::new();
    V.get_or_init(Mutex::default)
}
fn service_gate(key: String) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: std::sync::OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    let mut gates = lock(GATES.get_or_init(Mutex::default));
    gates.retain(|_, v| v.strong_count() > 0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    gate
}
fn services() -> &'static Mutex<HashMap<String, Arc<Service>>> {
    static SERVICES: std::sync::OnceLock<Mutex<HashMap<String, Arc<Service>>>> =
        std::sync::OnceLock::new();
    SERVICES.get_or_init(Mutex::default)
}
pub(crate) fn is_transferring(controller: &str, target: &str) -> bool {
    let service = lock(services())
        .get(&format!("{controller}:{target}"))
        .cloned();
    let Some(service) = service else {
        return false;
    };
    if service.stop.is_cancelled() || service.commands.is_closed() {
        return false;
    }
    lock(&service.state)
        .records
        .iter()
        .any(|record| matches!(record.state, TaskState::Queued | TaskState::Running))
}

pub(crate) async fn shutdown_all() {
    let tasks = std::mem::take(&mut *lock(jobs()));
    for (stop, _) in &tasks {
        stop.cancel();
    }
    lock(services()).clear();
    for (_, done) in tasks {
        done.cancelled().await;
    }
}
pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    let mut services = lock(services());
    services.retain(|_, s| !s.stop.is_cancelled() && !s.commands.is_closed());
    let key = format!("{}:{}", client.device_id(), device.device_id);
    if let Some(service) = services.get(&key) {
        return Handle::attach(service.clone());
    }
    let state = Arc::new(Mutex::new(Snapshot::default()));
    let (stop, done) = (client.ended().child_token(), CancellationToken::new());
    let (commands, rx) = mpsc::channel(64);
    let (windows, window_rx) = tokio::sync::watch::channel(0);
    let service = Arc::new(Service {
        state: state.clone(),
        commands,
        stop: stop.clone(),
        windows,
    });
    let handle = Handle::attach(service.clone());
    services.insert(key.clone(), service.clone());
    lock(jobs()).retain(|(_, d)| !d.is_cancelled());
    lock(jobs()).push((stop.clone(), done.clone()));
    tokio::spawn(async move {
        let _done = done.drop_guard();
        if let Err(e) = run(
            client,
            device,
            options,
            state.clone(),
            rx,
            window_rx,
            stop.clone(),
        )
        .await
        {
            lock(&state).error = Some(format!("{e:#}"));
        }
        {
            let mut s = lock(&state);
            s.connected = false;
            s.connecting = false;
            s.operation_busy = false;
        }
        stop.cancel();
        let mut entries = lock(self::services());
        if entries
            .get(&key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &service))
        {
            entries.remove(&key);
        }
    });
    handle
}

async fn connect(
    client: &AuthenticatedClient,
    device: &crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    stop: &CancellationToken,
) -> Result<ControllerConnection> {
    let list = tokio::select! {biased;_=stop.cancelled()=>anyhow::bail!("{}", t().features.transfer_cancelled),v=client.list_devices()=>v?};
    let d = list.with_capability(&device.device_id, farwing_protocol::caps::FILES)?;
    ensure!(
        d.platform.is_desktop()
            && d.device_id != client.device_id()
            && d.is_connected()
            && d.controllable
            && d.controlled_support,
        "{}", t().features.transfer_device_not_available
    );
    let policy = client.feature_catalog().policy_for(d);
    ControllerConnection::connect_files(client, d, policy, options, stop).await
}
async fn run(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    state: Arc<Mutex<Snapshot>>,
    mut commands: mpsc::Receiver<Command>,
    mut windows: tokio::sync::watch::Receiver<usize>,
    stop: CancellationToken,
) -> Result<()> {
    let gate = service_gate(format!("{}:{}", client.device_id(), device.device_id));
    let _owner = tokio::select! {biased;_=stop.cancelled()=>return Ok(()),g=gate.lock()=>g};
    let store = client.file_transfer_store(&device.device_id)?;
    let mut records = store.load()?;
    for r in &mut records {
        if matches!(r.state, TaskState::Running | TaskState::Queued) {
            r.state = TaskState::Paused;
        }
    }
    lock(&state).records = records.into_iter().map(Arc::new).collect();
    let repo = Arc::new(Repository {
        store,
        writer: Mutex::new(()),
        view: state.clone(),
    });
    let mut wire: Option<Arc<Transport>> = None;
    let mut alive: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut end: Option<tokio::sync::oneshot::Sender<()>> = None;
    let mut running = HashMap::<String, (CancellationToken, tokio::task::JoinHandle<()>)>::new();
    let mut connecting = false;
    let mut had_window = false;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut queries = tokio::task::JoinSet::new();
    let mut remote_query = stop.child_token();
    let mut local_query = stop.child_token();
    loop {
        let visible = *windows.borrow_and_update() > 0;
        if visible && !had_window && wire.is_none() {
            connecting = true;
        }
        if !visible && had_window {
            remote_query.cancel();
            local_query.cancel();
            let mut s = lock(&state);
            s.local.busy = false;
            s.remote.busy = false;
        }
        had_window = visible;
        if !visible && running.is_empty() && !repo.queued() {
            connecting = false;
        }
        if connecting && !stop.is_cancelled() {
            {
                let mut s = lock(&state);
                s.connecting = true;
                s.error = None;
            }
            let attempt_stop = stop.child_token();
            let attempt_future = async {
                let c = connect(&client, &device, options, &attempt_stop).await?;
                let ready = tokio::select! {biased;_=attempt_stop.cancelled()=>Err(anyhow::anyhow!("{}", t().features.transfer_cancelled)),v=c.wait_port_mapping_ready()=>v};
                if let Err(e) = ready {
                    let _ = c.close().await;
                    return Err(e);
                }
                if !c.stream_control_handle().file_transfer().supported() {
                    let _ = c.close().await;
                    anyhow::bail!("{}", t().features.transfer_host_unsupported);
                }
                Ok(c)
            };
            tokio::pin!(attempt_future);
            let attempt = loop {
                tokio::select! {
                    result=&mut attempt_future=>break result,
                    changed=windows.changed()=>{
                        if changed.is_err() || *windows.borrow() == 0 {attempt_stop.cancel();}
                    }
                }
            };
            let cancelled = attempt_stop.is_cancelled();
            match attempt {
                Ok(c) => {
                    let w = c.stream_control_handle().file_transfer().clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    end = Some(tx);
                    alive = Some(tokio::spawn(c.keep_alive(rx)));
                    wire = Some(w);
                    let mut s = lock(&state);
                    s.connected = true;
                    s.connection_generation = s.connection_generation.wrapping_add(1);
                    s.error = None;
                }
                Err(e) if !cancelled => {
                    lock(&state).error = Some(format!("{e:#}"));
                }
                Err(_) => {}
            }
            lock(&state).connecting = false;
            connecting = cancelled && *windows.borrow() > 0 && !stop.is_cancelled();
        }
        let revoked = wire.as_ref().is_some_and(|w| !w.allowed());
        if let Some(task) = &mut alive
            && (revoked || task.is_finished())
        {
            wire = None;
            remote_query.cancel();
            for (token, _) in running.values() {
                token.cancel();
            }
            if let Some(tx) = end.take() {
                let _ = tx.send(());
            }
            let result = task.await;
            alive = None;
            let message = match result {
                _ if revoked => t().features.transfer_permission_off_paused.into(),
                Ok(Err(e)) => (t().features.transfer_connection_ended_with)(&e.to_string()),
                _ => t().features.transfer_connection_ended_paused.into(),
            };
            let paused = repo.pause_queued();
            let mut s = lock(&state);
            s.connected = false;
            s.remote.busy = false;
            s.error = Some(match paused {
                Ok(()) => message,
                Err(error) => format!("{message}: {error}"),
            });
        }
        let finished = running
            .iter()
            .filter(|(_, (_, t))| t.is_finished())
            .map(|(k, _)| k.clone())
            .collect::<Vec<_>>();
        for key in finished {
            if let Some((_, t)) = running.remove(&key) {
                if let Err(e) = t.await {
                    let message = (crate::i18n::t().features.transfer_worker_stopped)(&e.to_string());
                    if let Some(mut record) = repo.get(&key) {
                        record.state = TaskState::Failed;
                        record.error = Some(message.clone());
                        if let Err(error) = repo.save(&record) {
                            repo.report(error.to_string());
                        }
                    }
                    repo.report(message);
                }
            }
        }
        if stop.is_cancelled() {
            break;
        }
        if let Some(w) = &wire {
            // Files sharing a destination must choose duplicate names serially.
            // Separate destinations and uploads can still run concurrently.
            let records = lock(&state).records.clone();
            let mut destinations = records
                .iter()
                .filter(|r| r.direction == Direction::Download && running.contains_key(&r.key))
                .map(|r| r.destination.to_lowercase())
                .collect::<HashSet<_>>();
            let pending = records
                .iter()
                .filter(|r| r.state == TaskState::Queued && !running.contains_key(&r.key))
                .filter(|r| {
                    r.direction != Direction::Download
                        || destinations.insert(r.destination.to_lowercase())
                })
                .take(4usize.saturating_sub(running.len()))
                .collect::<Vec<_>>();
            for r in pending {
                let token = stop.child_token();
                let t = tokio::spawn(tasks::run(
                    w.clone(),
                    (**r).clone(),
                    repo.clone(),
                    token.clone(),
                ));
                running.insert(r.key.clone(), (token, t));
            }
        }
        let attached = *windows.borrow() > 0;
        if !attached && running.is_empty() && !repo.queued() && queries.is_empty() && commands.is_empty() {
            // Release only the file-transfer connection lease; viewing and port
            // forwarding keep their own leases on the shared device session.
            if let Some(tx) = end.take() {
                let _ = tx.send(());
            }
            if let Some(task) = alive.take() {
                let _ = task.await;
            }
            wire = None;
            let mut s = lock(&state);
            s.connected = false;
            s.connecting = false;
        }
        let ticking =
            attached || wire.is_some() || !running.is_empty() || !queries.is_empty() || connecting;
        let command = tokio::select! {
            biased;
            _=stop.cancelled()=>continue,
            _=windows.changed()=>continue,
            _=tick.tick(),if ticking=>continue,
            Some(result)=queries.join_next(),if !queries.is_empty()=>{if let Err(e)=result{repo.report(e.to_string());}continue;},
            v=commands.recv()=>match v{Some(c)=>c,None=>break}
        };
        if *windows.borrow() == 0 && matches!(command, Command::Browse(..) | Command::Connect) {
            continue;
        }

        let result: Result<()> = async {
            match command {
                Command::PauseAll => {
                    for (c, _) in running.values() {
                        c.cancel();
                    }
                    for (_, (_, task)) in running.drain() {
                        task.await?;
                    }
                    repo.pause_queued()?;
                }
                Command::ResumeAll => {
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
                    repo.edit(|records| {
                        for r in records {
                            if matches!(r.state, TaskState::Paused | TaskState::Failed)
                                && !running.contains_key(&r.key)
                            {
                                let r = Arc::make_mut(r);
                                r.state = TaskState::Queued;
                                r.error = None;
                            }
                        }
                        Ok(())
                    })?;
                }
                Command::ClearCompleted => repo.edit(|records| {
                    records.retain(|r| !r.state.finished());
                    Ok(())
                })?,
                Command::Connect => {
                    if wire.is_none() {
                        connecting = true;
                    }
                }
                Command::Browse(remote, path) => {
                    ensure!(!path.contains('\0') && path.len() < 65536, "{}", t().features.transfer_directory_path_invalid);
                    let query = if remote { &mut remote_query } else { &mut local_query };
                    query.cancel();
                    *query = stop.child_token();
                    let token = query.clone();
                    let rev = {
                        let mut s = lock(&state);
                        let l = if remote { &mut s.remote } else { &mut s.local };
                        l.revision += 1;
                        l.path = path.clone();
                        l.entries = Arc::default();
                        l.busy = true;
                        l.error = None;
                        l.revision
                    };
                    let state = state.clone();
                    let w = wire.clone();
                    queries.spawn(async move {
                        let result = if remote {
                            match w {
                                Some(w) => tasks::directory(w, path, token.clone()).await,
                                None => Err(anyhow::anyhow!("{}", t().features.transfer_connection_not_ready)),
                            }
                        } else {
                            tokio::task::spawn_blocking(move || storage::local_list(&path))
                                .await
                                .unwrap_or_else(|e| Err(e.into()))
                        };
                        if token.is_cancelled() {
                            return;
                        }
                        let mut s = lock(&state);
                        let l = if remote { &mut s.remote } else { &mut s.local };
                        if l.revision != rev {
                            return;
                        }
                        l.busy = false;
                        match result {
                            Ok(entries) => l.entries = Arc::new(entries),
                            Err(e) => l.error = Some(e.to_string()),
                        }
                    });
                }
                Command::Add(records) => {
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
                    repo.add(records)?;
                }
                Command::Pause(key) => {
                    if let Some((c, t)) = running.remove(&key) {
                        c.cancel();
                        t.await?;
                    } else if let Some(mut r) = repo.get(&key) {
                        if r.state == TaskState::Queued {
                            r.state = TaskState::Paused;
                            repo.save(&r)?;
                        }
                    }
                }
                Command::Resume(key) => {
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
                    ensure!(!running.contains_key(&key), "{}", t().features.transfer_task_stopping);
                    let mut r = repo.get(&key).context(t().features.transfer_task_missing)?;
                    ensure!(
                        matches!(r.state, TaskState::Paused | TaskState::Failed),
                        "{}", t().features.transfer_task_not_resumable
                    );
                    r.state = TaskState::Queued;
                    r.error = None;
                    repo.save(&r)?;
                }
                Command::Cancel(key) | Command::Remove(key) => {
                    if let Some((c, t)) = running.remove(&key) {
                        c.cancel();
                        t.await?;
                    }
                    let mut r = repo.get(&key).context(t().features.transfer_task_missing)?;
                    if !r.state.finished() {
                        let cleanup: Result<()> = async {
                            if r.direction == Direction::Download {
                                if let Some(root) = &r.local_root {
                                    storage::cleanup(root, &r.key, &r.partial)?;
                                }
                            } else if r.started {
                                let w = wire.as_ref().context(t().features.transfer_device_not_connected)?;
                                tasks::discard(w.clone(), r.key.clone(), stop.child_token())
                                    .await?;
                            }
                            Ok(())
                        }
                        .await;
                        r.state = TaskState::Cancelled;
                        r.error = cleanup
                            .err()
                            .map(|e| (t().features.transfer_cancelled_cleanup_failed)(&format!("{e:#}")));
                        repo.save(&r)?;
                    } else {
                        repo.edit(|records| {
                            records.retain(|v| v.key != key);
                            Ok(())
                        })?;
                    }
                }
                c @ (Command::Create(..) | Command::Rename(..) | Command::Delete(..)) => {
                    ensure!(!lock(&state).operation_busy, "{}", t().features.transfer_operation_busy);
                    lock(&state).operation_busy = true;
                    let repo = repo.clone();
                    let w = wire.clone();
                    let token = stop.child_token();
                    queries.spawn(async move {
                        let result = manage(c, w, token).await;
                        let mut s = lock(&repo.view);
                        s.operation_busy = false;
                        s.mutation = s.mutation.wrapping_add(1);
                        if let Err(e) = result {
                            s.error = Some(format!("{e:#}"));
                        } else {
                            s.error = None;
                            s.remote.revision += 1;
                            s.local.revision += 1;
                        }
                    });
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            repo.report(format!("{e:#}"));
        }
    }
    remote_query.cancel();
    local_query.cancel();
    if let Err(error) = repo.pause_queued() {
        repo.report(error.to_string());
    }
    for (c, _) in running.values() {
        c.cancel();
    }
    // Release this lease before joining workers. The final owner terminates
    // SCTP and wakes admissions; other viewing/forwarding owners stay alive.
    if let Some(tx) = end {
        let _ = tx.send(());
    }
    for (_, (_, t)) in running {
        let _ = t.await;
    }
    while queries.join_next().await.is_some() {}
    if let Some(t) = alive {
        let _ = t.await;
    }
    Ok(())
}

async fn manage(c: Command, wire: Option<Arc<Transport>>, stop: CancellationToken) -> Result<()> {
    let (remote, path, name, kind) = match c {
        Command::Create(r, p, n) => (r, p, n, 0),
        Command::Rename(r, p, n) => (r, p, n, 1),
        Command::Delete(r, p, d) => (r, p, String::new(), if d { 3 } else { 2 }),
        _ => unreachable!(),
    };
    if kind < 2 {
        let n = storage::safe_relative(&name)?;
        ensure!(n.components().count() == 1, "{}", t().features.transfer_name_has_path);
    }
    if kind != 0 {
        ensure!(
            !path.trim_end_matches(['\\', '/']).is_empty()
                && path.trim_end_matches(['\\', '/']) != ":"
                && !path.trim_end_matches(['\\', '/']).ends_with(':'),
            "{}", t().features.transfer_cannot_change_drive_root
        );
    }
    if remote {
        let wire = wire.context(t().features.transfer_connection_not_ready)?;
        return match kind {
            0 => tasks::make_dir(wire, path, name, stop).await.map(drop),
            1 => tasks::rename(wire, path, name, stop).await.map(drop),
            _ => tasks::remove(wire, path, kind == 3, stop).await,
        };
    }
    tokio::task::spawn_blocking(move || -> Result<()> {
        let p = PathBuf::from(path);
        let parent = storage::canonical_dir(if kind == 0 {
            &p
        } else {
            p.parent().context(t().features.transfer_cannot_use_drive_root)?
        })?;
        let relative = if kind == 0 {
            storage::safe_relative(&name)?
        } else {
            storage::safe_relative(
                p.file_name()
                    .and_then(|n| n.to_str())
                    .context(t().features.transfer_file_name_invalid)?,
            )?
        };
        let _locks = storage::parents(&parent, &relative, false)?;
        let target = parent.join(&relative);
        match kind {
            0 => std::fs::create_dir(target)?,
            1 => {
                ensure!(!parent.join(&name).exists(), "{}", t().features.transfer_name_exists);
                std::fs::rename(target, parent.join(name))?;
            }
            2 => std::fs::remove_file(target)?,
            _ => {
                let _ = storage::scan(&target, &stop)?;
                ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
                std::fs::remove_dir_all(target)?;
            }
        }
        Ok(())
    })
    .await?
}
