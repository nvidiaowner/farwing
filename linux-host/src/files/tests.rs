use super::*;
use crate::files::storage;
use crate::files::transfer::{Chunk, Credit, CHUNK, INITIAL_WINDOW};
use crate::files::multipath::{Lane, Paths};
use crate::files::wire::{self, Body, Failure, code};
use farwing_protocol::peer::PeerError;
use prost::Message as _;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

enum Out {
    Response(u32, std::result::Result<Body, Failure>),
    Push(Body),
    Chunk(Chunk),
    Flow(u64),
}

struct Controller {
    engine: Engine,
    output: mpsc::UnboundedReceiver<Packet>,
    fragments: wire::Reassembly,
    requests: u32,
    last_route: (i32, i32),
}

impl Controller {
    fn new(store_dir: PathBuf) -> Self {
        let (tx, output) = mpsc::unbounded_channel();
        Self {
            engine: Engine::with_store(manage::Store::at(store_dir), tx),
            output,
            fragments: Default::default(),
            requests: 0,
            last_route: (0, 0),
        }
    }
    fn send(&mut self, frame: &[u8]) {
        self.engine.receive(frame).unwrap();
    }
    fn request(&mut self, body: Body) -> u32 {
        self.requests += 1;
        for frame in wire::request(self.requests, body) {
            self.send(&frame);
        }
        self.requests
    }
    async fn next_out(&mut self) -> Out {
        loop {
            let packet = tokio::time::timeout(Duration::from_secs(10), self.output.recv())
                .await
                .expect("engine output")
                .expect("engine open");
            self.last_route = (packet.paths, packet.lane);
            match wire::classify(&packet.data).unwrap().expect("file frame") {
                wire::Frame::Chunk(chunk) => return Out::Chunk(chunk),
                wire::Frame::Flow(flow) => return Out::Flow(flow.credit),
                wire::Frame::File(header, body) => {
                    let Some(whole) = self.fragments.push(&header, body).unwrap() else {
                        continue;
                    };
                    if header.is_error() {
                        let error = PeerError::decode(whole.as_slice()).unwrap();
                        return Out::Response(
                            header.request_id,
                            Err(Failure::new(code::of(&error.reason, &error.code), "")),
                        );
                    }
                    let message = wire::FileMessage::decode(whole.as_slice())
                        .unwrap()
                        .body
                        .unwrap();
                    if header.request_id == 0 {
                        return Out::Push(message);
                    }
                    return Out::Response(header.request_id, Ok(message));
                }
            }
        }
    }
    async fn answer(&mut self, id: u32) -> Body {
        loop {
            match self.next_out().await {
                Out::Response(request, result) if request == id => {
                    return result.unwrap_or_else(|error| panic!("request failed: {error}"));
                }
                _ => continue,
            }
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "farwing-linux-files-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_then_download_round_trip() {
    let base = scratch("round");
    let source = base.join("src/tree");
    std::fs::create_dir_all(source.join("sub/empty")).unwrap();
    std::fs::write(source.join("sub/small.txt"), b"hello").unwrap();
    std::fs::write(source.join("zero.bin"), b"").unwrap();
    let big: Vec<u8> = (0..(5 * 1024 * 1024 + 123usize))
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
        .collect();
    std::fs::write(source.join("big.bin"), &big).unwrap();
    let destination = base.join("dst");
    std::fs::create_dir_all(&destination).unwrap();

    let mut c = Controller::new(base.join("records"));
    let (_, folder, items) = storage::scan(&source, &CancellationToken::new()).unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let id = c.request(Body::Upload(wire::Upload {
        transfer: 1,
        dir: destination.to_string_lossy().into_owned(),
        folder: folder.clone(),
        items: items.iter().map(wire::Item::from).collect(),
        conflict: wire::conflict::RENAME,
        key: key.clone(),
    }));
    let Body::Plan(plan) = c.answer(id).await else {
        panic!("plan expected")
    };
    assert_eq!(plan.items.len(), items.len());
    assert!(plan.items.iter().all(|p| p.offset == 0 && !p.skip));

    let id = c.request(Body::UploadStart(wire::UploadStart {
        transfer: 1,
        offsets: vec![0; items.len()],
        paths: 0,
    }));
    assert!(matches!(c.answer(id).await, Body::Done(_)));

    let mut credit = Credit::new(INITIAL_WINDOW);
    let mut saved = 0usize;
    for (entry, item) in items.iter().enumerate() {
        let data = if item.directory {
            Vec::new()
        } else {
            std::fs::read(source.join(&item.rel_path)).unwrap()
        };
        let mut position = 0u64;
        loop {
            while credit.available() == 0 {
                match c.next_out().await {
                    Out::Flow(granted) => {
                        credit.grant(granted);
                    }
                    Out::Push(Body::ItemDone(done)) => {
                        assert_eq!(done.error, "");
                        saved += 1;
                    }
                    _ => panic!("unexpected output while waiting for credit"),
                }
            }
            let len = (data.len() - position as usize)
                .min(CHUNK)
                .min(credit.available() as usize);
            credit.spend(len).unwrap();
            let last = position as usize + len == data.len();
            c.send(&wire::chunk(&Chunk {
                sequence: 0,
                stream: 1,
                kind: transfer::KIND_FILE,
                offset: position,
                data: data[position as usize..position as usize + len].to_vec(),
                last,
                entry: entry as u32,
            }));
            position += len as u64;
            if last {
                break;
            }
        }
    }
    while saved < items.len() {
        match c.next_out().await {
            Out::Push(Body::ItemDone(done)) => {
                assert_eq!(done.error, "");
                saved += 1;
            }
            Out::Flow(_) => {}
            _ => panic!("unexpected output after upload"),
        }
    }
    let received = destination.join(&folder);
    assert_eq!(std::fs::read(received.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(received.join("sub/small.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::metadata(received.join("zero.bin")).unwrap().len(), 0);
    assert!(received.join("sub/empty").is_dir());
    let mtime = |p: &std::path::Path| storage::modified_ns(&std::fs::metadata(p).unwrap());
    assert_eq!(mtime(&received.join("big.bin")), mtime(&source.join("big.bin")));

    // ------------------------------------------------ download the folder back
    let key = uuid::Uuid::new_v4().to_string();
    let id = c.request(Body::Download(wire::Download {
        transfer: 2,
        paths: vec![received.to_string_lossy().into_owned()],
        key,
    }));
    let Body::Manifest(manifest) = c.answer(id).await else {
        panic!("manifest expected")
    };
    assert_eq!(manifest.folder, folder);
    assert_eq!(manifest.items.len(), items.len());
    let id = c.request(Body::DownloadStart(wire::DownloadStart {
        transfer: 2,
        dual_lane: false,
        paths: 0,
        items: manifest
            .items
            .iter()
            .map(|_| wire::ItemPlan::default())
            .collect(),
    }));
    let Body::Accepted(accepted) = c.answer(id).await else {
        panic!("accepted expected")
    };
    assert!(accepted.offsets.iter().all(|&offset| offset == 0));
    let mut files: Vec<Vec<u8>> = vec![Vec::new(); manifest.items.len()];
    let mut completed = 0usize;
    let mut total_received = 0u64;
    while completed < manifest.items.len() {
        match c.next_out().await {
            Out::Chunk(chunk) => {
                assert_eq!(chunk.stream, 2);
                let entry = chunk.entry as usize;
                assert_eq!(chunk.offset as usize, files[entry].len());
                files[entry].extend_from_slice(&chunk.data);
                total_received += chunk.data.len() as u64;
                // Grant generously as bytes are consumed, like a real receiver.
                c.send(&wire::flow(2, total_received + 64 * 1024 * 1024));
                if chunk.last {
                    completed += 1;
                }
            }
            Out::Push(_) => {}
            Out::Flow(_) => {}
            Out::Response(..) => panic!("unexpected response during download"),
        }
    }
    for (item, data) in manifest.items.iter().zip(&files) {
        let original = if item.dir { Vec::new() } else { std::fs::read(source.join(&item.path)).unwrap() };
        assert_eq!(data, &original, "downloaded {}", item.path);
    }
    c.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_lane_upload_reorders_and_download_sequences() {
    let base = scratch("dual");
    let upload_root = base.join("up/tree");
    std::fs::create_dir_all(&upload_root).unwrap();
    let upload_data: Vec<u8> = (0..(300 * 1024usize))
        .map(|i| (i as u8).wrapping_mul(13).wrapping_add(3))
        .collect();
    std::fs::write(upload_root.join("big.bin"), &upload_data).unwrap();
    let (_, folder, items) = storage::scan(&base.join("up/tree"), &CancellationToken::new()).unwrap();
    let destination = base.join("dst");
    std::fs::create_dir_all(&destination).unwrap();
    let mut c = Controller::new(base.join("records"));

    // Upload over the independent dual path: chunks arrive out of order with
    // one-based sequence numbers and must be reordered before writing.
    let id = c.request(Body::Upload(wire::Upload {
        transfer: 10,
        dir: destination.to_string_lossy().into_owned(),
        folder: folder.clone(),
        items: items.iter().map(wire::Item::from).collect(),
        conflict: wire::conflict::RENAME,
        key: uuid::Uuid::new_v4().to_string(),
    }));
    let Body::Plan(plan) = c.answer(id).await else { panic!("plan expected") };
    assert_eq!(plan.items.len(), items.len());
    let id = c.request(Body::UploadStart(wire::UploadStart {
        transfer: 10,
        offsets: vec![0; items.len()],
        paths: Paths::Both.as_i32(),
    }));
    assert!(matches!(c.answer(id).await, Body::Done(_)));
    let mut chunks = Vec::new();
    for (index, chunk_data) in upload_data.chunks(CHUNK).enumerate() {
        let offset = (index * CHUNK) as u64;
        chunks.push(Chunk {
            sequence: index as u64 + 1,
            stream: 10,
            kind: transfer::KIND_FILE,
            offset,
            data: chunk_data.to_vec(),
            last: offset as usize + chunk_data.len() == upload_data.len(),
            entry: 0,
        });
    }
    for chunk in chunks.into_iter().rev() {
        c.send(&wire::chunk(&chunk));
    }
    let mut saved = 0;
    while saved < items.len() {
        match c.next_out().await {
            Out::Push(Body::ItemDone(done)) => {
                assert_eq!(done.error, "");
                saved += 1;
            }
            Out::Flow(_) => {}
            _ => panic!("unexpected output during dual-lane upload"),
        }
    }
    assert_eq!(
        std::fs::read(destination.join(&folder).join("big.bin")).unwrap(),
        upload_data
    );

    // Download a >10 MiB file over Paths::Both: every chunk carries a
    // one-based sequence and alternates between PreferredDirect/Relay lanes.
    let download_path = base.join("download/large.bin");
    std::fs::create_dir_all(download_path.parent().unwrap()).unwrap();
    let large_data: Vec<u8> = (0..(10 * 1024 * 1024 + 257usize))
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(1))
        .collect();
    std::fs::write(&download_path, &large_data).unwrap();
    let id = c.request(Body::Download(wire::Download {
        transfer: 11,
        paths: vec![download_path.to_string_lossy().into_owned()],
        key: uuid::Uuid::new_v4().to_string(),
    }));
    let Body::Manifest(manifest) = c.answer(id).await else { panic!("manifest expected") };
    assert_eq!(manifest.items.len(), 1);
    let id = c.request(Body::DownloadStart(wire::DownloadStart {
        transfer: 11,
        dual_lane: false,
        paths: Paths::Both.as_i32(),
        items: vec![wire::ItemPlan::default()],
    }));
    let Body::Accepted(accepted) = c.answer(id).await else { panic!("accepted expected") };
    assert_eq!(accepted.offsets, vec![0]);
    let mut received = Vec::new();
    let mut expected_sequence = 1u64;
    let mut lanes_seen = HashSet::new();
    let mut completed = false;
    while !completed {
        match c.next_out().await {
            Out::Chunk(chunk) => {
                assert_eq!(chunk.stream, 11);
                assert_eq!(chunk.sequence, expected_sequence);
                expected_sequence += 1;
                assert_eq!(c.last_route.0, Paths::Both.as_i32());
                lanes_seen.insert(c.last_route.1);
                assert_eq!(chunk.offset as usize, received.len());
                received.extend_from_slice(&chunk.data);
                let granted = received.len() as u64 + 64 * 1024 * 1024;
                c.send(&wire::flow(11, granted));
                completed = chunk.last;
            }
            Out::Push(_) | Out::Flow(_) => {}
            Out::Response(..) => panic!("unexpected response during download"),
        }
    }
    assert_eq!(received, large_data);
    assert!(lanes_seen.contains(&Lane::PreferDirect.as_i32()));
    assert!(lanes_seen.contains(&Lane::PreferRelay.as_i32()));
    c.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn management_requests_round_trip() {
    let base = scratch("manage");
    let dir = base.join("home");
    std::fs::create_dir_all(&dir).unwrap();
    let mut c = Controller::new(base.join("records"));
    let dir_s = dir.to_string_lossy().into_owned();

    let id = c.request(Body::List(wire::List { path: String::new() }));
    let Body::Listing(roots) = c.answer(id).await else { panic!("roots") };
    assert_eq!(roots.path, "");
    assert!(roots.entries.iter().all(|e| !e.path.is_empty()));

    let id = c.request(Body::List(wire::List { path: dir_s.clone() }));
    let Body::Listing(listing) = c.answer(id).await else { panic!("listing") };
    assert_eq!(std::fs::canonicalize(&listing.path).unwrap(), std::fs::canonicalize(&dir).unwrap());
    assert!(listing.entries.is_empty());

    let id = c.request(Body::MakeDir(wire::MakeDir {
        parent: dir_s.clone(),
        name: "docs".into(),
    }));
    assert!(matches!(c.answer(id).await, Body::Done(_)));
    assert!(dir.join("docs").is_dir());

    let id = c.request(Body::Exists(wire::Exists {
        dir: dir_s.clone(),
        names: vec!["docs".into(), "missing".into()],
    }));
    let Body::Existing(existing) = c.answer(id).await else { panic!("existing") };
    assert_eq!(existing.present, vec!["docs".to_string()]);

    let id = c.request(Body::Rename(wire::Rename {
        path: dir.join("docs").to_string_lossy().into_owned(),
        name: "papers".into(),
    }));
    assert!(matches!(c.answer(id).await, Body::Done(_)));
    assert!(dir.join("papers").is_dir());

    std::fs::write(dir.join("papers/a.txt"), b"x").unwrap();
    let id = c.request(Body::Remove(wire::Remove {
        path: dir.join("papers").to_string_lossy().into_owned(),
        recursive: true,
    }));
    assert!(matches!(c.answer(id).await, Body::Done(_)));
    assert!(!dir.join("papers").exists());
    c.engine.close().await;
}
