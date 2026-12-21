//! Source OLE objects stay on one STA; remote providers are thread-safe COM objects.
//! COM callbacks may pump the calling thread's messages;
//! no RefCell borrow or application mutex is held across a call into OLE/network.
use super::formats::{self, Format};
use farwing_client_core::features::clipboard::exchange::safe_name;
use super::*;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Seek, SeekFrom},
    mem::ManuallyDrop,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HRESULT, Interface, Ref, implement},
};
#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "OleIsCurrentClipboard"]
    fn ole_is_current(object: *mut std::ffi::c_void) -> HRESULT;
}
fn is_current(object: &IDataObject) -> bool {
    unsafe { ole_is_current(object.as_raw()) == S_OK }
}
const RETRY_BACKOFF_MS: &[u64] = &[10, 15, 20, 25, 35, 45, 60, 80, 100];
const TIMER_DEBOUNCE: usize = 1;
const TIMER_RETRY_OFFER: usize = 2;
const DEBOUNCE_MS: u32 = 40;
const RETRY_OFFER_MS: u32 = 200;
const MAX_DEFERRED_OFFER_RETRIES: u8 = 3;
const INBOUND_ECHO_TTL: Duration = Duration::from_secs(4);
const MAX_TEXT_FINGERPRINT_BYTES: usize = 1024 * 1024;
const MAX_DIB_FINGERPRINT_PREFIX: usize = 64 * 1024;

fn is_transient_hresult(code: HRESULT) -> bool {
    matches!(
        code.0 as u32,
        0x8004_01D0 // CLIPBRD_E_CANT_OPEN
            | 0x8004_01D1 // CLIPBRD_E_CANT_EMPTY
            | 0x8004_01D2 // CLIPBRD_E_CANT_SET
            | 0x8007_000E // E_OUTOFMEMORY (transient OLE/clipboard proxy error)
            | 0x8001_0001 // RPC_E_CALL_REJECTED
            | 0x8001_010A // RPC_E_SERVERCALL_RETRYLATER
    )
}

fn clipboard_retry<T>(
    mut action: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for &delay_ms in RETRY_BACKOFF_MS {
        match action() {
            Err(error) if is_transient_hresult(error.code()) => {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    action()
}

struct ClipboardLock;
impl Drop for ClipboardLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn open_clipboard_retry(hwnd: Option<HWND>) -> Result<ClipboardLock> {
    for &delay_ms in RETRY_BACKOFF_MS {
        if unsafe { OpenClipboard(hwnd) }.is_ok() {
            return Ok(ClipboardLock);
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    match unsafe { OpenClipboard(hwnd) } {
        Ok(()) => Ok(ClipboardLock),
        Err(error) => Err(anyhow!("剪贴板正在被其他程序占用：{error}")),
    }
}

#[derive(Clone, Copy)]
struct ContentFingerprint {
    format_id: u32,
    len: usize,
    hash: u64,
    recorded: std::time::Instant,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn fingerprint_bytes(format_id: u32, bytes: &[u8]) -> Option<ContentFingerprint> {
    match format_id {
        13 => {
            if bytes.is_empty() || bytes.len() > MAX_TEXT_FINGERPRINT_BYTES {
                return None;
            }
            let mut end = bytes.len() & !1;
            while end >= 2 && bytes[end - 2] == 0 && bytes[end - 1] == 0 {
                end -= 2;
            }
            if end == 0 {
                return None;
            }
            Some(ContentFingerprint {
                format_id,
                len: end,
                hash: fnv1a64(&bytes[..end]),
                recorded: std::time::Instant::now(),
            })
        }
        8 | 17 => {
            if bytes.is_empty() {
                return None;
            }
            let prefix = &bytes[..bytes.len().min(MAX_DIB_FINGERPRINT_PREFIX)];
            Some(ContentFingerprint {
                format_id,
                len: bytes.len(),
                hash: fnv1a64(prefix),
                recorded: std::time::Instant::now(),
            })
        }
        _ => None,
    }
}

static LAST_INBOUND_ECHO: OnceLock<Mutex<Option<ContentFingerprint>>> = OnceLock::new();

fn record_inbound_echo(format_id: u32, bytes: &[u8]) {
    if let Some(fingerprint) = fingerprint_bytes(format_id, bytes) {
        *lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None))) = Some(fingerprint);
    }
}

fn clear_inbound_echo() {
    *lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None))) = None;
}

fn current_inbound_echo() -> Option<ContentFingerprint> {
    let mut slot = lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None)));
    if slot
        .as_ref()
        .is_some_and(|fingerprint| fingerprint.recorded.elapsed() <= INBOUND_ECHO_TTL)
    {
        *slot
    } else {
        *slot = None;
        None
    }
}

struct BurstGuard {
    window_start: std::time::Instant,
    count: u32,
    cooldown_until: Option<std::time::Instant>,
}

impl BurstGuard {
    fn new() -> Self {
        Self {
            window_start: std::time::Instant::now(),
            count: 0,
            cooldown_until: None,
        }
    }
    fn allow(&mut self, limit: u32, window: Duration, cooldown: Duration) -> bool {
        let now = std::time::Instant::now();
        if self.cooldown_until.is_some_and(|until| now < until) {
            return false;
        }
        self.cooldown_until = None;
        if now.duration_since(self.window_start) > window {
            self.window_start = now;
            self.count = 0;
        }
        self.count += 1;
        if self.count > limit {
            self.cooldown_until = Some(now + cooldown);
            self.count = 0;
            return false;
        }
        true
    }
}

// Shared by all profiles: no instance may echo another one's remote copy.
const REMOTE_MARKER: &str = "Farwing.Clipboard.Remote";
/// Marker placed on inbound clipboard data by NetEase UU Remote 4.51+.
const OFFICIAL_INBOUND_MARKER: &str = "UURemote.InboundClipboard.v1";
const OFFICIAL_INBOUND_PAYLOAD: &[u8] = b"uuyc-inbound-v1\0";
const WAKE: u32 = WM_APP + 73;
pub(super) enum Command {
    Activate(Weak<Inner>),
    Remove(u64),
    /// The peer's offer: epoch, offer number, formats, and whether it
    /// answers our `Pull` (applied even without automatic sync).
    Offer(Weak<Inner>, u64, u32, Vec<wire::Format>, bool),
    /// A peer request: epoch, request ID, body.
    Request(Weak<Inner>, u64, u32, Body),
    /// The peer stopped reading the files of our offer (session, offer).
    Release(u64, u32),
    PublishFiles(
        Weak<Inner>,
        u64,
        PreparedFiles,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
}
struct Worker {
    sender: SyncSender<Command>,
    hwnd: isize,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
static WORKER: OnceLock<std::result::Result<Worker, String>> = OnceLock::new();
thread_local! {static STATE:RefCell<Option<State>>=const{RefCell::new(None)};static WRITING:Cell<bool>=const{Cell::new(false)};}
thread_local! {
    static RENDER_DEPTH: Cell<usize> = const { Cell::new(0) };
    static DEFERRED_CHANGE: Cell<bool> = const { Cell::new(false) };
    static DEFERRED_RETRY_OFFER: Cell<bool> = const { Cell::new(false) };
    static DEFERRED_WAKE: Cell<bool> = const { Cell::new(false) };
}

struct RenderGuard;
impl RenderGuard {
    fn new() -> Self {
        RENDER_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}
impl Drop for RenderGuard {
    fn drop(&mut self) {
        let remaining = RENDER_DEPTH.with(|depth| {
            let next = depth.get().saturating_sub(1);
            depth.set(next);
            next
        });
        if remaining == 0
            && let Some(hwnd) = worker_hwnd()
        {
            if DEFERRED_WAKE.with(|flag| flag.replace(false)) {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
                }
            }
            if DEFERRED_CHANGE.with(|flag| flag.replace(false)) {
                arm_timer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS);
            }
            if DEFERRED_RETRY_OFFER.with(|flag| flag.replace(false)) {
                arm_timer(hwnd, TIMER_RETRY_OFFER, RETRY_OFFER_MS);
            }
        }
    }
}

fn worker_hwnd() -> Option<HWND> {
    WORKER
        .get()
        .and_then(|worker| worker.as_ref().ok())
        .map(|worker| HWND(worker.hwnd as _))
}

fn arm_timer(hwnd: HWND, id: usize, ms: u32) {
    unsafe {
        let _ = SetTimer(Some(hwnd), id, ms, None);
    }
}

fn disarm_timer(hwnd: HWND, id: usize) {
    unsafe {
        let _ = KillTimer(Some(hwnd), id);
    }
}
struct Writing(bool);
impl Writing {
    fn new() -> Self {
        Self(WRITING.with(|w| w.replace(true)))
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        WRITING.with(|w| w.set(self.0));
    }
}
struct State {
    receiver: Receiver<Command>,
    sessions: HashMap<u64, Weak<Inner>>,
    /// Our current offer per session: source, formats, offer number.
    published: HashMap<u64, (Arc<LocalSource>, Vec<Format>, u32)>,
    /// File lists the peer is reading, by session and offer.
    tasks: HashMap<(u64, u32), Arc<LocalFiles>>,
    owner: Option<(IDataObject, Arc<RemoteOffer>)>,
    pending_offer: Option<(IDataObject, Arc<RemoteOffer>, u8)>,
    sequence: u32,
    local_burst: BurstGuard,
}
pub(super) fn start() -> Result<()> {
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = sync_channel(64);
            let (ready, wait) = sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("farwing-clipboard-sta".into())
                .spawn(move || unsafe {
                    let result = (|| -> windows::core::Result<HWND> {
                        OleInitialize(None)?;
                        let module = GetModuleHandleW(None)?;
                        let class = windows::core::w!("Farwing.Clipboard.STA");
                        let wc = WNDCLASSW {
                            lpfnWndProc: Some(window_proc),
                            hInstance: module.into(),
                            lpszClassName: class,
                            ..Default::default()
                        };
                        if RegisterClassW(&wc) == 0 {
                            return Err(windows::core::Error::from_thread());
                        }
                        STATE.with(|s| {
                            *s.borrow_mut() = Some(State {
                                receiver,
                                sessions: HashMap::new(),
                                published: HashMap::new(),
                                tasks: HashMap::new(),
                                owner: None,
                                pending_offer: None,
                                sequence: 0,
                                local_burst: BurstGuard::new(),
                            })
                        });
                        let hwnd = CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            class,
                            windows::core::w!(""),
                            WINDOW_STYLE(0),
                            0,
                            0,
                            0,
                            0,
                            Some(HWND_MESSAGE),
                            None,
                            Some(module.into()),
                            None,
                        )?;
                        AddClipboardFormatListener(hwnd)?;
                        Ok(hwnd)
                    })();
                    match result {
                        Ok(hwnd) => {
                            let _ = ready.send(Ok(hwnd.0 as isize));
                            let mut msg = MSG::default();
                            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            let _ = RemoveClipboardFormatListener(hwnd);
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e.to_string()));
                        }
                    }
                    STATE.with(|s| {
                        s.borrow_mut().take();
                    });
                    OleUninitialize();
                })
                .map_err(|e| e.to_string())?;
            let hwnd = wait.recv().map_err(|e| e.to_string())??;
            Ok(Worker {
                sender,
                hwnd,
                thread: Mutex::new(Some(thread)),
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow!(e.clone()))
}
pub(super) fn post(command: Command) -> Result<()> {
    let Some(worker) = WORKER.get() else {
        return if matches!(command, Command::Remove(_)) {
            Ok(())
        } else {
            Err(anyhow!("{}", t().features.clipboard_not_started))
        };
    };
    let worker = worker.as_ref().map_err(|e| anyhow!(e.clone()))?;
    worker
        .sender
        .try_send(command)
        .map_err(|_| anyhow!("{}", t().features.clipboard_worker_busy))?;
    unsafe {
        PostMessageW(Some(HWND(worker.hwnd as _)), WAKE, WPARAM(0), LPARAM(0))?;
    }
    Ok(())
}
pub(super) fn pump() {
    unsafe {
        let mut msg = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
pub(super) fn shutdown() {
    if let Some(Ok(worker)) = WORKER.get() {
        let _ =
            unsafe { PostMessageW(Some(HWND(worker.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = lock(&worker.thread).take() {
            let _ = thread.join();
        }
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_CLOSE => {
            disarm_timer(hwnd, TIMER_DEBOUNCE);
            disarm_timer(hwnd, TIMER_RETRY_OFFER);
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = None;
                }
            });
            for s in sessions() {
                s.active.store(false, Ordering::Release);
                s.cancel_pending();
            }
            retire_owner(true);
            unsafe { PostQuitMessage(0) };
            true
        }
        WM_CLIPBOARDUPDATE => {
            if WRITING.with(Cell::get) {
                return true;
            }
            if RENDER_DEPTH.with(Cell::get) > 0 {
                DEFERRED_CHANGE.with(|flag| flag.set(true));
            } else {
                arm_timer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS);
            }
            true
        }
        WM_TIMER => match w.0 {
            TIMER_DEBOUNCE => {
                disarm_timer(hwnd, TIMER_DEBOUNCE);
                if RENDER_DEPTH.with(Cell::get) > 0 {
                    DEFERRED_CHANGE.with(|flag| flag.set(true));
                } else if let Err(error) = local_change() {
                    tracing::warn!(%error, "local clipboard change sync failed");
                    set_error_all(error.to_string());
                }
                true
            }
            TIMER_RETRY_OFFER => {
                disarm_timer(hwnd, TIMER_RETRY_OFFER);
                if RENDER_DEPTH.with(Cell::get) > 0 {
                    DEFERRED_RETRY_OFFER.with(|flag| flag.set(true));
                } else {
                    retry_pending_offer();
                }
                true
            }
            _ => false,
        },
        WAKE => {
            if RENDER_DEPTH.with(Cell::get) > 0 {
                DEFERRED_WAKE.with(|flag| flag.set(true));
                return true;
            }
            for _ in 0..64 {
                if RENDER_DEPTH.with(Cell::get) > 0 {
                    DEFERRED_WAKE.with(|flag| flag.set(true));
                    break;
                }
                let command =
                    STATE.with(|s| s.borrow().as_ref().and_then(|s| s.receiver.try_recv().ok()));
                let Some(command) = command else {
                    break;
                };
                process(command);
            }
            true
        }
        _ => false,
    }));
    if matches!(result, Ok(true)) {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }
}
fn sessions() -> Vec<Arc<Inner>> {
    STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| {
                s.sessions
                    .values()
                    .filter_map(Weak::upgrade)
                    .filter(|s| s.valid(s.epoch.load(Ordering::Acquire)))
                    .collect()
            })
            .unwrap_or_default()
    })
}
fn set_error_all(error: String) {
    for s in sessions().into_iter().filter(|s| s.file_offers.is_none()) {
        s.fail(error.clone());
    }
}
fn retire_owner(clear: bool) {
    let owner = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.owner.take()));
    if let Some((object, offer)) = owner {
        offer.cancel();
        offer.session.cancel_pending();
        if clear && is_current(&object) {
            let _writing = Writing::new();
            if let Err(error) = retain_rendered(&offer) {
                offer.session.fail(error.to_string());
            }
        }
    }
}
fn retain_rendered(offer: &RemoteOffer) -> Result<()> {
    let hwnd = worker_hwnd().ok_or_else(|| anyhow!("{}", t().features.clipboard_window_closed))?;
    let cache = lock(&offer.cached).clone();
    let _clipboard = open_clipboard_retry(Some(hwnd))?;
    let result = (|| -> Result<()> {
        unsafe {
            EmptyClipboard()?;
        }
        // Preserve our marker and the official UU 4.51+ inbound marker while
        // retaining rendered data so neither process rebroadcasts this cleanup
        // as a new local copy.
        for (marker_name, payload) in [
            (REMOTE_MARKER, &[1u8][..]),
            (OFFICIAL_INBOUND_MARKER, OFFICIAL_INBOUND_PAYLOAD),
        ] {
            let marker = memory_medium(payload)?;
            if unsafe {
                SetClipboardData(
                    formats::register(marker_name),
                    Some(HANDLE(marker.u.hGlobal.0)),
                )
            }
            .is_err()
            {
                let mut marker = marker;
                unsafe {
                    ReleaseStgMedium(&mut marker);
                }
            }
        }
        for (id, bytes) in cache {
            if matches!(id, 14 | 0x8e) {
                unsafe {
                    let h = SetEnhMetaFileBits(&bytes);
                    if !h.is_invalid() && SetClipboardData(id, Some(HANDLE(h.0))).is_err() {
                        let _ = DeleteEnhMetaFile(Some(h));
                    }
                }
            } else {
                let mut medium = memory_medium(&bytes)?;
                if unsafe { SetClipboardData(id, Some(HANDLE(medium.u.hGlobal.0))) }.is_err() {
                    unsafe {
                        ReleaseStgMedium(&mut medium);
                    }
                }
            }
        }
        Ok(())
    })();
    result
}
fn process(command: Command) {
    match command {
        Command::PublishFiles(weak, epoch, files, reply) => {
            let result = (|| -> Result<()> {
                let s = weak
                    .upgrade()
                    .filter(|s| s.valid(epoch) && s.file_allowed())
                    .ok_or_else(|| anyhow!("{}", t().features.clipboard_publish_cancelled))?;
                let ids = vec![
                    (
                        formats::register("FileGroupDescriptorW"),
                        "FileGroupDescriptorW".into(),
                    ),
                    (formats::register("FileContents"), "FileContents".into()),
                ];
                let links = formats::outgoing(&ids, true);
                let source = Arc::new(LocalSource {
                    object: None,
                    sequence: None,
                    bitmap_dib: false,
                    webp_source: None,
                    files: true,
                    prepared: Some(Arc::new(LocalFiles {
                        items: files.items,
                        object: None,
                    })),
                });
                let offer = s.offer(epoch, links.iter().map(|v| v.wire.clone()).collect())?;
                STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.published.insert(s.id, (source, links, offer));
                    }
                });
                Ok(())
            })();
            let _ = reply.send(result.map_err(|e| e.to_string()));
        }
        Command::Activate(weak) => {
            if let Some(s) = weak.upgrade() {
                STATE.with(|v| {
                    if let Some(v) = v.borrow_mut().as_mut() {
                        v.sessions.insert(s.id, Arc::downgrade(&s));
                    }
                });
            }
        }
        Command::Remove(id) => {
            let clear = STATE.with(|v| {
                let mut v = v.borrow_mut();
                let Some(v) = v.as_mut() else {
                    return false;
                };
                v.sessions.remove(&id);
                v.published.remove(&id);
                v.tasks.retain(|(s, _), _| *s != id);
                v.owner.as_ref().is_some_and(|(_, o)| o.session.id == id)
            });
            if clear {
                retire_owner(true);
            }
        }
        Command::Release(session, offer) => STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.tasks.remove(&(session, offer));
            }
        }),
        Command::Offer(weak, epoch, offer, formats, pulled) => {
            if let Some(s) = weak
                .upgrade()
                .filter(|s| s.valid(epoch) && (pulled || s.auto.load(Ordering::Acquire)))
            {
                if let Err(e) = set_offer(s.clone(), epoch, offer, formats) {
                    s.fail(e.to_string());
                }
            }
        }
        Command::Request(weak, epoch, id, body) => {
            if let Some(s) = weak.upgrade() {
                if !s.valid(epoch) {
                    s.refuse(
                        id,
                        farwing_protocol::peer::error_code::UNAVAILABLE,
                        super::wire::reason::PAUSED,
                    );
                } else if let Err(e) = serve(&s, epoch, id, body) {
                    tracing::warn!(error = %format!("{e:#}"), "clipboard request failed");
                    s.refuse(
                        id,
                        farwing_protocol::peer::error_code::INTERNAL,
                        super::wire::reason::FAILED,
                    );
                    if s.valid(epoch) {
                        s.fail(e.to_string());
                    }
                }
            }
        }
    }
}
fn set_offer(s: Arc<Inner>, epoch: u64, offer: u32, formats: Vec<wire::Format>) -> Result<()> {
    ensure!(
        s.file_offers.is_none() || !formats.is_empty(),
        "{}",
        t().features.clipboard_empty_file_offer
    );
    if formats.is_empty() {
        retire_owner(false);
        clear_pending_offer();
        clear_inbound_echo();
        let _writing = Writing::new();
        if let Err(error) = clipboard_retry(|| unsafe { OleSetClipboard(None::<&IDataObject>) }) {
            tracing::debug!(%error, "clearing clipboard on empty remote offer failed");
            if !is_transient_hresult(error.code()) {
                return Err(error.into());
            }
        }
        *lock(&s.error) = None;
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = unsafe { GetClipboardSequenceNumber() };
            }
        });
        return Ok(());
    }
    let mut links: Vec<Format> = formats
        .into_iter()
        .filter_map(|f| formats::incoming(f, s.file_allowed()))
        .collect();
    if let Some(webp) = links.iter().find(|f| formats::webp(&f.wire.name)).cloned() {
        // A bitmap consumer (including Chromium) need not understand WebP.
        // Keep the wire request compressed, converting only at paste time.
        for local in [8, 17, formats::register("PNG")] {
            if let Some(existing) = links.iter_mut().find(|f| f.local == local) {
                if local == 8 || local == 17 { existing.wire = webp.wire.clone(); }
            } else {
                links.push(Format { local, wire: webp.wire.clone() });
            }
        }
    }
    let descriptor = formats::register("FileGroupDescriptorW");
    let is_files = links.iter().any(|f| f.local == descriptor);
    if is_files && s.file_allowed() {
        let contents = formats::register("FileContents");
        if !links.iter().any(|f| f.local == contents) {
            links.push(Format {
                wire: wire::Format {
                    id: contents,
                    name: "FileContents".into(),
                },
                local: contents,
            });
        }
    }
    if links.is_empty() {
        ensure!(s.file_offers.is_none(), "{}", t().features.clipboard_no_file_format);
        return Ok(());
    }
    if s.file_offers.is_some() {
        ensure!(
            is_files
                && s.file_allowed()
                && links
                    .iter()
                    .all(|f| f.local == descriptor || f.local == formats::register("FileContents")),
            "{}",
            t().features.clipboard_files_only
        );
    } else {
        retire_owner(false);
        clear_pending_offer();
    }
    let offer = Arc::new(RemoteOffer {
        file_operation: s.file_offers.is_some(),
        failure: Mutex::new(None),
        session: s,
        epoch,
        offer,
        alive: AtomicBool::new(true),
        formats: links,
        listed: AtomicBool::new(false),
        descriptors: Mutex::new(None),
        reading: Mutex::new(()),
        cached: Mutex::new(HashMap::new()),
        dragging: AtomicBool::new(false),
        objects: AtomicU32::new(0),
        streams: AtomicU32::new(0),
        had_object: AtomicBool::new(false),
        async_started: AtomicBool::new(false),
        async_done: AtomicBool::new(false),
        async_result: AtomicI32::new(0),
        bytes_read: AtomicU64::new(0),
    });
    if let Some(sender) = &offer.session.file_offers {
        sender
            .try_send(FileOffer(offer.clone()))
            .map_err(|_| anyhow!("{}", t().features.clipboard_offer_receiver_busy))?;
        return Ok(());
    }
    let object = data_object(offer.clone());
    let set_result = {
        let _writing = Writing::new();
        clipboard_retry(|| unsafe { OleSetClipboard(&object) })
    };
    match set_result {
        Ok(()) => {
            *lock(&offer.session.error) = None;
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.owner = Some((object, offer));
                    s.sequence = unsafe { GetClipboardSequenceNumber() };
                }
            });
        }
        Err(error) if is_transient_hresult(error.code()) => {
            tracing::warn!(%error, "OleSetClipboard contended; scheduling deferred retry");
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = Some((object, offer, 0));
                }
            });
            if let Some(hwnd) = worker_hwnd() {
                arm_timer(hwnd, TIMER_RETRY_OFFER, RETRY_OFFER_MS);
            }
        }
        Err(error) => {
            return Err(error.into());
        }
    }
    Ok(())
}

fn clear_pending_offer() {
    STATE.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.pending_offer = None;
        }
    });
    if let Some(hwnd) = worker_hwnd() {
        disarm_timer(hwnd, TIMER_RETRY_OFFER);
    }
}

fn retry_pending_offer() {
    let pending = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.pending_offer.take()));
    let Some((object, offer, attempt)) = pending else {
        return;
    };
    if offer.valid().is_err() {
        return;
    }
    let result = {
        let _writing = Writing::new();
        clipboard_retry(|| unsafe { OleSetClipboard(&object) })
    };
    match result {
        Ok(()) => {
            tracing::info!(attempt = attempt + 1, "deferred OleSetClipboard succeeded");
            *lock(&offer.session.error) = None;
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.owner = Some((object, offer));
                    s.sequence = unsafe { GetClipboardSequenceNumber() };
                }
            });
        }
        Err(error)
            if is_transient_hresult(error.code()) && attempt + 1 < MAX_DEFERRED_OFFER_RETRIES =>
        {
            tracing::warn!(attempt = attempt + 1, %error, "deferred OleSetClipboard still contended");
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = Some((object, offer, attempt + 1));
                }
            });
            if let Some(hwnd) = worker_hwnd() {
                arm_timer(hwnd, TIMER_RETRY_OFFER, RETRY_OFFER_MS + 50);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "deferred OleSetClipboard failed permanently");
            offer.session.fail(error.to_string());
        }
    }
}
fn clipboard_matches_inbound_echo(fp: ContentFingerprint) -> bool {
    unsafe {
        if IsClipboardFormatAvailable(fp.format_id).is_err() {
            return false;
        }
        let Ok(handle) = GetClipboardData(fp.format_id) else {
            return false;
        };
        let h = HGLOBAL(handle.0);
        let size = GlobalSize(h);
        if size == 0 {
            return false;
        }
        if fp.format_id == 13 && size > MAX_TEXT_FINGERPRINT_BYTES {
            return false;
        }
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            return false;
        }
        let matched = match fp.format_id {
            13 => {
                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
                fingerprint_bytes(13, slice)
                    .is_some_and(|cur| cur.len == fp.len && cur.hash == fp.hash)
            }
            8 | 17 => {
                let prefix_len = size.min(MAX_DIB_FINGERPRINT_PREFIX);
                let prefix = std::slice::from_raw_parts(ptr.cast::<u8>(), prefix_len);
                size == fp.len && fnv1a64(prefix) == fp.hash
            }
            _ => false,
        };
        let _ = GlobalUnlock(h);
        matched
    }
}

fn local_change() -> Result<()> {
    if WRITING.with(Cell::get) {
        return Ok(());
    }
    let Some(hwnd) = worker_hwnd() else {
        return Ok(());
    };
    if unsafe { GetClipboardOwner() }.is_ok_and(|h| h == hwnd) {
        return Ok(());
    }
    // Only sessions with automatic sync receive local copies; the others
    // copy the host clipboard on demand (`Pull`).
    let sessions = sessions()
        .into_iter()
        .filter(|s| s.file_offers.is_none() && s.auto.load(Ordering::Acquire))
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Ok(());
    }
    let (owner, sequence) = STATE.with(|s| {
        let s = s.borrow();
        let s = s.as_ref().unwrap();
        (s.owner.as_ref().map(|(o, _)| o.clone()), s.sequence)
    });
    let now = unsafe { GetClipboardSequenceNumber() };
    if now == sequence {
        return Ok(());
    }
    if owner.as_ref().is_some_and(is_current) {
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    let remote_marker = formats::register(REMOTE_MARKER);
    let official_marker = formats::register(OFFICIAL_INBOUND_MARKER);
    let mut synthetic_or_echo = false;
    {
        let clipboard = match open_clipboard_retry(Some(hwnd)) {
            Ok(clipboard) => clipboard,
            Err(error) => {
                if unsafe { GetClipboardSequenceNumber() } != now {
                    arm_timer(hwnd, TIMER_DEBOUNCE, 20);
                    return Ok(());
                }
                return Err(error);
            }
        };
        // Empty clipboard (transient EmptyClipboard before SetClipboardData,
        // or password-manager auto-clear): never wipe remote offers mid-copy.
        if unsafe { CountClipboardFormats() } == 0 {
            drop(clipboard);
            retire_owner(false);
            clear_pending_offer();
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.sequence = now;
                }
            });
            return Ok(());
        }
        if unsafe {
            IsClipboardFormatAvailable(remote_marker).is_ok()
                || IsClipboardFormatAvailable(official_marker).is_ok()
        } {
            synthetic_or_echo = true;
        } else if let Some(fp) = current_inbound_echo()
            && clipboard_matches_inbound_echo(fp)
        {
            tracing::debug!(
                format_id = fp.format_id,
                len = fp.len,
                "suppressing echoed inbound clipboard rewrite from third-party clipboard sync"
            );
            synthetic_or_echo = true;
        }
    }
    if synthetic_or_echo {
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    if unsafe { GetClipboardSequenceNumber() } != now {
        arm_timer(hwnd, TIMER_DEBOUNCE, 20);
        return Ok(());
    }
    let object = clipboard_retry(|| unsafe { OleGetClipboard() })?;
    for marker in [remote_marker, official_marker] {
        let format = format_etc(marker, -1, TYMED_HGLOBAL.0 as u32);
        if unsafe { object.QueryGetData(&format) } == S_OK {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.sequence = now;
                }
            });
            return Ok(());
        }
    }
    if excluded(&object) {
        // Password managers and similar sources ask monitors not to copy
        // this content elsewhere; it stays on this device.
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        tracing::debug!("local clipboard content excluded from remote sync by its source");
        return Ok(());
    }
    let (source, ids) = describe(object, Some(now))?;
    if unsafe { GetClipboardSequenceNumber() } != now {
        arm_timer(hwnd, TIMER_DEBOUNCE, 20);
        return Ok(());
    }
    let burst_ok = STATE.with(|v| {
        v.borrow_mut().as_mut().is_some_and(|v| {
            v.local_burst
                .allow(10, Duration::from_secs(2), Duration::from_millis(1500))
        })
    });
    if !burst_ok {
        tracing::warn!("local clipboard broadcast rate-limited to prevent echo loop");
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    clear_inbound_echo();
    retire_owner(false);
    clear_pending_offer();
    STATE.with(|v| {
        if let Some(v) = v.borrow_mut().as_mut() {
            v.sequence = now;
        }
    });
    for session in sessions {
        let links = formats::outgoing(&ids, session.file_allowed());
        if links.is_empty() && !ids.is_empty() {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.published.remove(&session.id);
                }
            });
            continue;
        }
        let offer = session.offer(
            session.epoch.load(Ordering::Acquire),
            links.iter().map(|f| f.wire.clone()).collect(),
        )?;
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.published
                    .insert(session.id, (source.clone(), links, offer));
            }
        });
        *lock(&session.error) = None;
    }
    Ok(())
}

/// Enumeration and GetData must agree on the media we can read.
fn clipboard_media(id: u32, name: &str) -> u32 {
    if matches!(id, 14 | 0x8e) {
        TYMED_ENHMF.0 as u32
    } else if formats::image(id, name) || formats::rich_text(name) {
        (TYMED_HGLOBAL.0 | TYMED_ISTREAM.0) as u32
    } else {
        TYMED_HGLOBAL.0 as u32
    }
}

/// Describe the native formats and any bitmap or WebP we can synthesize.
fn describe(
    object: IDataObject,
    sequence: Option<u32>,
) -> Result<(Arc<LocalSource>, Vec<(u32, String)>)> {
    let enumeration = clipboard_retry(|| unsafe { object.EnumFormatEtc(DATADIR_GET.0 as u32) })?;
    let mut ids = Vec::new();
    let mut has_files = false;
    let mut bitmap = false;
    for _ in 0..256 {
        let mut f = [FORMATETC::default()];
        let mut got = 0;
        if unsafe { enumeration.Next(&mut f, Some(&mut got)) } != S_OK || got != 1 {
            break;
        }
        if !f[0].ptd.is_null() {
            unsafe { CoTaskMemFree(Some(f[0].ptd.cast())) };
        }
        let id = f[0].cfFormat as u32;
        let name = formats::name(id);
        bitmap |= id == 2 && f[0].tymed & TYMED_GDI.0 as u32 != 0;
        has_files |= id == 15 || name == "FileGroupDescriptorW";
        if f[0].tymed & clipboard_media(id, &name) != 0
            && formats::supported(id, &name, false)
            && !ids.iter().any(|(i, _)| *i == id)
        {
            ids.push((id, name));
        }
    }
    // A GDI bitmap handle is process-local. Offer a device-independent bitmap
    // when the OLE source doesn't already advertise CF_DIB.
    let bitmap_dib = bitmap && !ids.iter().any(|(id, _)| *id == 8);
    if bitmap_dib { ids.push((8, String::new())); }
    if has_files {
        // Some editors advertise a file representation alongside formatted text.
        // Do not publish shell-private formats or path-only text from Explorer.
        let rich = ids.iter().any(|(_, name)| formats::rich_text(name));
        ids.retain(|(id, name)| {
            formats::image(*id, name) || rich && (matches!(id, 1 | 7 | 13 | 16) || formats::rich_text(name))
        });
        for name in ["FileGroupDescriptorW", "FileContents"] {
            ids.push((formats::register(name), name.into()));
        }
    }
    let webp_source = if ids.iter().any(|(_, name)| formats::webp(name)) { None } else {
        ids.iter().filter(|(id, name)| formats::image(*id, name))
            .min_by_key(|(id, _)| match id { 17 => 1, 8 => 2, _ => 0 })
            .cloned()
    };
    if webp_source.is_some() {
        ids.push((formats::register("image/webp"), "image/webp".into()));
    }
    let (object, sequence) = match sequence {
        Some(sequence) => (None, Some(sequence)),
        None => (Some(object), None),
    };
    let source = Arc::new(LocalSource {
        webp_source,
        object,
        sequence,
        bitmap_dib,
        files: has_files,
        prepared: None,
    });
    Ok((source, ids))
}
/// Answer `Pull`: offer the current system clipboard to this session now,
/// whatever its automatic-sync state. Contents the source excluded from
/// monitoring are refused.
fn pull(s: &Arc<Inner>, epoch: u64, id: u32) -> Result<()> {
    use farwing_protocol::peer::error_code;
    let object = clipboard_retry(|| unsafe { OleGetClipboard() })?;
    if excluded(&object) {
        s.refuse(id, error_code::FORBIDDEN, super::wire::reason::EXCLUDED);
        return Ok(());
    }
    let (source, ids) = describe(object, None)?;
    let links = formats::outgoing(&ids, s.file_allowed());
    let offer = s.next_offer();
    STATE.with(|v| {
        if let Some(v) = v.borrow_mut().as_mut() {
            v.published.insert(s.id, (source, links.clone(), offer));
        }
    });
    tracing::info!(formats = links.len(), "host clipboard pulled by a participant");
    s.respond(
        epoch,
        id,
        Body::Offer(wire::Offer {
            offer,
            formats: links.into_iter().map(|f| f.wire).collect(),
        }),
    )
}
/// Whether the clipboard source opted out of monitoring and cloud sync:
/// `ExcludeClipboardContentFromMonitorProcessing` or `Clipboard Viewer Ignore`
/// present, or `CanUploadToCloudClipboard`/`CanIncludeInClipboardHistory`
/// set to 0.
fn excluded(object: &IDataObject) -> bool {
    let present = |name: &str| {
        let format = format_etc(formats::register(name), -1, TYMED_HGLOBAL.0 as u32);
        let result = unsafe { object.QueryGetData(&format) };
        result == S_OK
    };
    let disallowed = |name: &str| {
        present(name)
            && get_medium(object, formats::register(name), -1, TYMED_HGLOBAL.0 as u32)
                .ok()
                .and_then(|medium| global_bytes(unsafe { medium.0.u.hGlobal }).ok())
                .is_some_and(|bytes| {
                    bytes.len() >= 4 && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0
                })
    };
    present("ExcludeClipboardContentFromMonitorProcessing")
        || present("Clipboard Viewer Ignore")
        || disallowed("CanUploadToCloudClipboard")
        || disallowed("CanIncludeInClipboardHistory")
}
struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}
fn format_etc(id: u32, index: i32, tymed: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: id as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed,
    }
}
fn get_medium(o: &IDataObject, id: u32, index: i32, tymed: u32) -> Result<Medium> {
    Ok(Medium(clipboard_retry(|| unsafe {
        o.GetData(&format_etc(id, index, tymed))
    })?))
}
fn global_bytes(h: HGLOBAL) -> Result<Vec<u8>> {
    unsafe {
        let size = GlobalSize(h);
        ensure!(size <= MAX_DATA, "{}", t().features.clipboard_over_budget);
        if size == 0 {
            return Ok(Vec::new());
        }
        let ptr = GlobalLock(h);
        ensure!(!ptr.is_null(), "{}", t().features.clipboard_lock_failed);
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(h);
        Ok(bytes)
    }
}
fn memory_medium(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        let _ = GlobalUnlock(h);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}
#[path = "image.rs"]
mod clipboard_image;

fn bitmap_dib_bytes(bitmap: HBITMAP) -> Result<Vec<u8>> {
    let mut source = BITMAP::default();
    ensure!(unsafe { GetObjectW(bitmap.into(), size_of::<BITMAP>() as i32,
        Some((&raw mut source).cast())) } != 0, "invalid clipboard bitmap");
    let (width, height) = (usize::try_from(source.bmWidth)?, usize::try_from(source.bmHeight)?);
    // Opaque 24-bit BGR, rows aligned to DWORD boundaries.
    let stride = (width * 3).next_multiple_of(4);
    let header = size_of::<BITMAPINFOHEADER>();
    ensure!(width > 0 && height > 0 && stride <= (MAX_DATA - header) / height,
        "{}", t().features.clipboard_over_budget);
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize = header as u32;
    info.bmiHeader.biWidth = source.bmWidth;
    info.bmiHeader.biHeight = source.bmHeight;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 24;
    let mut bytes = vec![0; header + stride * height];
    unsafe {
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.is_invalid(), "create clipboard bitmap DC");
        let rows = GetDIBits(dc, bitmap, 0, height as u32,
            Some(bytes.as_mut_ptr().add(header).cast()), &mut info, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        ensure!(rows == height as i32, "incomplete clipboard bitmap");
        std::ptr::copy_nonoverlapping((&raw const info.bmiHeader).cast::<u8>(), bytes.as_mut_ptr(), header);
    }
    Ok(bytes)
}

#[cfg(test)]
#[test]
fn clipboard_bitmap_is_a_pasteable_padded_dib() {
    let pixels = [0u8, 0, 255, 0];
    unsafe {
        let h = CreateBitmap(1, 1, 1, 32, Some(pixels.as_ptr().cast()));
        assert!(!h.is_invalid());
        let dib = bitmap_dib_bytes(h).unwrap();
        let _ = DeleteObject(h.into());
        assert_eq!(&dib[0..4], &40u32.to_le_bytes());
        assert_eq!(&dib[14..16], &24u16.to_le_bytes());
        assert_eq!(dib.len(), 44);
        assert_eq!(&dib[40..43], &[0, 0, 255]);
    }
}

fn rich_stream_bytes(stream: &IStream) -> Result<Vec<u8>> {
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None)?; }
    let mut data = Vec::new();
    let mut block = [0u8; 16 * 1024];
    loop {
        let mut got = 0;
        let status = unsafe { stream.Read(block.as_mut_ptr().cast(), block.len() as u32, Some(&mut got)) };
        status.ok()?;
        ensure!(data.len() + got as usize <= MAX_DATA, "{}", t().features.clipboard_over_budget);
        data.extend_from_slice(&block[..got as usize]);
        if got == 0 || status == S_FALSE { return Ok(data); }
    }
}

#[cfg(test)]
#[test]
fn rich_stream_keeps_every_byte_after_source_position_changes() {
    let bytes = [br"{\rtf1 ".as_slice(), &vec![b'x'; 32769], b"}"].concat();
    let stream = unsafe { SHCreateMemStream(Some(&bytes)) }.unwrap();
    unsafe { stream.Seek(47, STREAM_SEEK_SET, None) }.unwrap();
    assert_eq!(rich_stream_bytes(&stream).unwrap(), bytes);
}

struct LocalSource {
    webp_source: Option<(u32, String)>,
    bitmap_dib: bool,
    /// A retained source object (explicitly offered by `Pull` and drag).
    object: Option<IDataObject>,
    /// Sequence of the caller's clipboard at capture time. Local copies are
    /// re-resolved on demand instead of retaining another process's OLE proxy.
    sequence: Option<u32>,
    files: bool,
    prepared: Option<Arc<LocalFiles>>,
}
impl LocalSource {
    fn object(&self) -> Result<IDataObject> {
        if let Some(object) = &self.object {
            return Ok(object.clone());
        }
        let sequence = self
            .sequence
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_source_no_text))?;
        ensure!(
            unsafe { GetClipboardSequenceNumber() } == sequence,
            "{}",
            t().features.clipboard_offer_expired
        );
        let object = clipboard_retry(|| unsafe { OleGetClipboard() })?;
        ensure!(
            unsafe { GetClipboardSequenceNumber() } == sequence,
            "{}",
            t().features.clipboard_offer_expired
        );
        Ok(object)
    }
    fn data(&self, format: &Format) -> Result<Vec<u8>> {
        ensure!(!formats::file_format(format.local, &format.wire.name), "{}", t().features.clipboard_files_need_request);
        if formats::webp(&format.wire.name) && let Some((id, name)) = &self.webp_source {
            return clipboard_image::to_webp(&self.native_data(*id, name)?, *id);
        }
        self.native_data(format.local, &format.wire.name)
    }
    fn native_data(&self, id: u32, name: &str) -> Result<Vec<u8>> {
        let object = self.object()?;
        let object = &object;
        if self.bitmap_dib && id == 8 {
            let medium = get_medium(object, 2, -1, TYMED_GDI.0 as u32)?;
            return bitmap_dib_bytes(unsafe { medium.0.u.hBitmap });
        }
        let medium = get_medium(object, id, -1, clipboard_media(id, name))?;
        if medium.0.tymed == TYMED_ISTREAM.0 as u32 {
            let stream = unsafe { medium.0.u.pstm.as_ref() }
                .ok_or_else(|| anyhow!("{}", t().features.clipboard_no_file_stream))?;
            return rich_stream_bytes(stream);
        }
        Ok(if medium.0.tymed == TYMED_ENHMF.0 as u32 {
            unsafe {
                let h = medium.0.u.hEnhMetaFile;
                let n = GetEnhMetaFileBits(h, None);
                ensure!(n as usize <= MAX_DATA, "{}", t().features.clipboard_metafile_too_large);
                let mut data = vec![0; n as usize];
                ensure!(
                    GetEnhMetaFileBits(h, Some(&mut data)) == n,
                    "{}",
                    t().features.clipboard_metafile_read_failed
                );
                data
            }
        } else {
            global_bytes(unsafe { medium.0.u.hGlobal })?
        })
    }
    fn files(&self) -> Result<Arc<LocalFiles>> {
        ensure!(self.files, "{}", t().features.clipboard_no_files);
        if let Some(prepared) = &self.prepared {
            return Ok(prepared.clone());
        }
        let object = self.object()?;
        let object = &object;
        if let Ok(m) = get_medium(object, 15, -1, TYMED_HGLOBAL.0 as u32) {
            let drop = HDROP(unsafe { m.0.u.hGlobal.0 });
            let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
            ensure!(count as usize <= MAX_FILES, "{}", t().features.clipboard_too_many_files);
            let mut items = Vec::new();
            for i in 0..count {
                let size = unsafe { DragQueryFileW(drop, i, None) };
                ensure!(size > 0 && size < 32768, "{}", t().features.clipboard_invalid_path);
                let mut buf = vec![0u16; size as usize + 1];
                unsafe {
                    DragQueryFileW(drop, i, Some(&mut buf));
                }
                let path = PathBuf::from(String::from_utf16(&buf[..size as usize])?);
                ensure!(
                    std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
                    "{}",
                    t().features.clipboard_no_links
                );
                let root = dunce::canonicalize(&path)?;
                let name = path
                    .file_name()
                    .ok_or_else(|| anyhow!("{}", t().features.clipboard_drive_root_copy))?
                    .to_string_lossy()
                    .into_owned();
                collect_file(&root, &root, &name, &mut items)?;
            }
            return Ok(Arc::new(LocalFiles {
                items,
                object: None,
            }));
        }
        let medium = get_medium(
            object,
            formats::register("FileGroupDescriptorW"),
            -1,
            TYMED_HGLOBAL.0 as u32,
        )?;
        let data = global_bytes(unsafe { medium.0.u.hGlobal })?;
        let mut desc = parse_descriptors(&data)?;
        for (index, desc) in desc.iter_mut().enumerate() {
            let start = 4 + index * 592;
            let flags = u32::from_le_bytes(data[start..start + 4].try_into().unwrap());
            if flags & 0x40 == 0 && desc.attributes & 0x10 == 0 {
                let content = get_medium(
                    object,
                    formats::register("FileContents"),
                    index as i32,
                    (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
                )?;
                desc.size = if content.0.tymed == TYMED_HGLOBAL.0 as u32 {
                    unsafe { GlobalSize(content.0.u.hGlobal) as u64 }
                } else {
                    let stream = unsafe { content.0.u.pstm.as_ref().cloned() }
                        .ok_or_else(|| anyhow!("{}", t().features.clipboard_stream_unavailable))?;
                    let mut stat = STATSTG::default();
                    unsafe {
                        stream.Stat(&mut stat, STATFLAG_NONAME)?;
                    }
                    stat.cbSize
                };
            }
        }
        Ok(Arc::new(LocalFiles {
            items: desc
                .into_iter()
                .map(|desc| LocalFile {
                    desc,
                    path: None,
                    root: None,
                })
                .collect(),
            object: Some(object.clone()),
        }))
    }
}
struct LocalFile {
    desc: FileItem,
    path: Option<PathBuf>,
    root: Option<PathBuf>,
}
pub(super) struct PreparedFiles {
    items: Vec<LocalFile>,
    summary: FileSummary,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSummary {
    pub count: u32,
    pub bytes: u64,
    pub first_name: String,
}
impl PreparedFiles {
    pub fn summary(&self) -> FileSummary {
        self.summary.clone()
    }
}
pub(super) fn prepare_files(
    paths: Vec<PathBuf>,
    allowed: impl Fn() -> bool,
) -> Result<PreparedFiles> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_FILES,
        "{}",
        t().features.clipboard_drag_count_invalid
    );
    let mut items = Vec::new();
    for path in paths {
        ensure!(allowed(), "{}", t().features.clipboard_prepare_cancelled);
        ensure!(
            std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
            "{}",
            t().features.clipboard_no_links
        );
        let root = dunce::canonicalize(&path)?;
        let name = path
            .file_name()
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_drive_root_drag))?
            .to_string_lossy();
        collect_file_guarded(&root, &root, &name, &mut items, &allowed)?;
    }
    let summary = file_summary(items.iter().map(|v| &v.desc))?;
    Ok(PreparedFiles { items, summary })
}
fn file_summary<'a>(items: impl Iterator<Item = &'a FileItem>) -> Result<FileSummary> {
    let mut summary = FileSummary {
        count: 0,
        bytes: 0,
        first_name: String::new(),
    };
    for item in items {
        if summary.first_name.is_empty() {
            summary.first_name = item.path.clone();
        }
        ensure!(safe_name(&item.path), "{}", t().features.clipboard_unsafe_name);
        summary.count += 1;
        summary.bytes = summary
            .bytes
            .checked_add(item.size)
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_total_size_overflow))?;
    }
    ensure!(
        summary.count > 0 && summary.count as usize <= MAX_FILES,
        "{}",
        t().features.clipboard_file_list_size
    );
    Ok(summary)
}
struct LocalFiles {
    items: Vec<LocalFile>,
    object: Option<IDataObject>,
}
fn collect_file(path: &Path, root: &Path, name: &str, items: &mut Vec<LocalFile>) -> Result<()> {
    collect_file_guarded(path, root, name, items, &|| true)
}
fn collect_file_guarded(
    path: &Path,
    root: &Path,
    name: &str,
    items: &mut Vec<LocalFile>,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    ensure!(allowed(), "{}", t().features.clipboard_prepare_cancelled);
    ensure!(
        items.len() < MAX_FILES && safe_name(name),
        "{}",
        t().features.clipboard_files_unsupported
    );
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(meta.file_attributes() & 0x400 == 0, "{}", t().features.clipboard_no_links);
    let canonical = dunce::canonicalize(path)?;
    ensure!(canonical.starts_with(root), "{}", t().features.clipboard_outside_copy);
    items.push(LocalFile {
        desc: FileItem {
            path: name.replace('/', "\\"),
            attributes: meta.file_attributes(),
            mtime: meta.last_write_time(),
            size: if meta.is_dir() { 0 } else { meta.file_size() },
        },
        path: Some(canonical.clone()),
        root: Some(root.into()),
    });
    if meta.is_dir() {
        for entry in std::fs::read_dir(canonical)? {
            let e = entry?;
            collect_file_guarded(
                &e.path(),
                root,
                &format!("{}\\{}", name, e.file_name().to_string_lossy()),
                items,
                allowed,
            )?;
        }
    }
    Ok(())
}
impl LocalFiles {
    /// None means the viewer handed this paste to the file manager.
    fn read(&self, s: &Inner, r: &wire::ReadFile) -> Result<Option<Vec<u8>>> {
        let f = self
            .items
            .get(r.index as usize)
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_invalid_index))?;
        ensure!(r.length as usize <= FILE_BLOCK, "{}", t().features.clipboard_read_too_large);
        ensure!(f.desc.attributes & 0x10 == 0, "{}", t().features.clipboard_directory_no_content);
        let n = (r.length as u64).min(f.desc.size.saturating_sub(r.offset)) as usize;
        if let Some(path) = &f.path {
            ensure!(
                dunce::canonicalize(path)?.starts_with(f.root.as_ref().unwrap()),
                "{}",
                t().features.clipboard_outside_original
            );
            if n > 0 && r.offset == 0 && self.items.len() == 1
                && file_transfer::multipath::large(f.desc.size)
                && let Some(destination) = &r.destination
                && let Some(source) = path.to_str()
                && s.redirect_paste(Direction::Upload, source, destination)
            {
                return Ok(None);
            }
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(7)
                .custom_flags(0x00200000)
                .open(path)?;
            ensure!(
                file.metadata()?.file_attributes() & 0x400 == 0,
                "{}",
                t().features.clipboard_became_link
            );
            // Validate the opened handle, not just the path before opening (junction races).
            let mut final_name = vec![0u16; 32768];
            let size = unsafe {
                windows::Win32::Storage::FileSystem::GetFinalPathNameByHandleW(
                    HANDLE(file.as_raw_handle()),
                    &mut final_name,
                    windows::Win32::Storage::FileSystem::FILE_NAME_NORMALIZED,
                )
            } as usize;
            ensure!(
                size > 0 && size < final_name.len(),
                "{}",
                t().features.clipboard_path_unverified
            );
            let final_path =
                dunce::simplified(Path::new(&String::from_utf16(&final_name[..size])?))
                    .to_path_buf();
            ensure!(
                final_path.starts_with(f.root.as_ref().unwrap()),
                "{}",
                t().features.clipboard_opened_outside
            );
            file.seek(SeekFrom::Start(r.offset))?;
            let mut data = vec![0; n];
            let mut done = 0;
            while done < n {
                let got = file.read(&mut data[done..])?;
                if got == 0 {
                    break;
                }
                done += got;
            }
            data.truncate(done);
            return Ok(Some(data));
        }
        let source = self
            .object
            .as_ref()
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_source_closed))?;
        let medium = get_medium(
            source,
            formats::register("FileContents"),
            r.index as i32,
            (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
        )?;
        if medium.0.tymed == TYMED_HGLOBAL.0 as u32 {
            let bytes = global_bytes(unsafe { medium.0.u.hGlobal })?;
            let start = usize::try_from(r.offset)?.min(bytes.len());
            return Ok(Some(bytes[start..(start + n).min(bytes.len())].to_vec()));
        }
        let stream =
            unsafe { medium.0.u.pstm.as_ref().cloned() }.ok_or_else(|| anyhow!("{}", t().features.clipboard_no_file_stream))?;
        unsafe {
            stream.Seek(i64::try_from(r.offset)?, STREAM_SEEK_SET, None)?;
            let mut bytes = vec![0; n];
            let mut got = 0;
            stream
                .Read(bytes.as_mut_ptr().cast(), n as u32, Some(&mut got))
                .ok()?;
            bytes.truncate(got as usize);
            Ok(Some(bytes))
        }
    }
}
#[test]
fn large_file_read_uses_the_offered_file_or_returns_its_bytes_without_a_target() -> Result<()> {
    let path = std::env::temp_dir().join(format!("farwing-{}.bin", uuid::Uuid::new_v4()));
    std::fs::File::create_new(&path)?.set_len(10 * 1024 * 1024 + 1)?;
    let source = dunce::canonicalize(&path)?;
    let mut items = Vec::new();
    collect_file(&source, &source, source.file_name().unwrap().to_str().unwrap(), &mut items)?;
    let files = LocalFiles { items, object: None };
    let clipboard = Clipboard::memory(transfer::kind::CLIPBOARD);
    let (tx, rx) = std::sync::mpsc::channel();
    clipboard.on_large_paste(move |record| tx.send(record).is_ok());
    let mut read = wire::ReadFile { length: 4, ..Default::default() };
    let native = files.read(&clipboard.0, &read)?;
    read.destination = Some(r"D:\粘贴目录".into());
    let handed_off = files.read(&clipboard.0, &read)?;
    std::fs::remove_file(path)?;
    assert_eq!(native, Some(vec![0; 4]));
    assert!(handed_off.is_none());
    let record = rx.try_recv()?;
    assert!(record.direction == Direction::Upload);
    assert_eq!(Path::new(&record.source), source);
    assert_eq!(record.destination, read.destination.unwrap());
    assert!(rx.try_recv().is_err());
    Ok(())
}

/// Answer a peer request from our current offer (on the clipboard STA).
fn serve(s: &Arc<Inner>, epoch: u64, id: u32, body: Body) -> Result<()> {
    use farwing_protocol::peer::error_code;
    let published = STATE.with(|v| {
        v.borrow()
            .as_ref()
            .and_then(|v| v.published.get(&s.id).cloned())
    });
    match body {
        Body::Fetch(fetch) => {
            let result = (|| -> Result<Vec<u8>> {
                let (source, formats, offer) =
                    published.ok_or_else(|| anyhow!("{}", t().features.clipboard_offer_expired))?;
                ensure!(offer == fetch.offer, "{}", t().features.clipboard_offer_expired);
                let wanted = fetch.format.ok_or_else(|| anyhow!("{}", t().features.clipboard_format_missing))?;
                let format = formats
                    .iter()
                    .find(|f| {
                        f.wire.id == wanted.id
                            && (wanted.name.is_empty() || wanted.name == f.wire.name)
                    })
                    .ok_or_else(|| anyhow!("{}", t().features.clipboard_format_not_offered))?;
                source.data(format)
            })();
            match result {
                Ok(data) if !data.is_empty() => s.respond_data(epoch, id, fetch.stream, data, false),
                Ok(_) => {
                    s.refuse(id, error_code::NOT_FOUND, super::wire::reason::EMPTY);
                    Ok(())
                }
                Err(error) => {
                    tracing::debug!(%error, "clipboard fetch rejected");
                    tracing::debug!(error = %format!("{error:#}"), "clipboard request refused");
                    s.refuse(id, error_code::NOT_FOUND, super::wire::reason::FORMAT_UNAVAILABLE);
                    Ok(())
                }
            }
        }
        Body::ListFiles(list) => {
            let result = (|| -> Result<Arc<LocalFiles>> {
                ensure!(s.file_allowed(), "{}", t().features.clipboard_files_off);
                let existing = STATE.with(|v| {
                    v.borrow()
                        .as_ref()
                        .and_then(|v| v.tasks.get(&(s.id, list.offer)).cloned())
                });
                if let Some(files) = existing {
                    return Ok(files);
                }
                let (source, _, offer) =
                    published.ok_or_else(|| anyhow!("{}", t().features.clipboard_file_offer_expired))?;
                ensure!(offer == list.offer, "{}", t().features.clipboard_file_offer_expired);
                let files = source.files()?;
                ensure!(!files.items.is_empty(), "{}", t().features.clipboard_file_list_empty);
                let inserted = STATE.with(|v| {
                    let mut v = v.borrow_mut();
                    let v = v.as_mut().unwrap();
                    if v.tasks.len() >= 32 {
                        return false;
                    }
                    v.tasks.insert((s.id, list.offer), files.clone());
                    true
                });
                ensure!(inserted, "{}", t().features.clipboard_too_many_reads);
                Ok(files)
            })();
            match result {
                Ok(files) => s.respond(
                    epoch,
                    id,
                    Body::Files(wire::Files {
                        source: match files.items.as_slice() {
                            [file] if list.handoff && s.file_access.load(Ordering::Acquire)
                                && file_transfer::multipath::large(file.desc.size) =>
                            {
                                file.path.as_deref().and_then(Path::to_str).map(str::to_owned)
                            }
                            _ => None,
                        },
                        items: files.items.iter().map(|f| f.desc.clone()).collect(),
                    }),
                ),
                Err(error) => {
                    tracing::debug!(%error, "clipboard file list rejected");
                    tracing::debug!(error = %format!("{error:#}"), "clipboard request refused");
                    s.refuse(id, error_code::NOT_FOUND, super::wire::reason::FILES_UNAVAILABLE);
                    Ok(())
                }
            }
        }
        Body::ReadFile(read) => {
            let files = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.tasks.get(&(s.id, read.offer)).cloned())
            });
            let result = if s.file_allowed() {
                files
                    .ok_or_else(|| anyhow!("{}", t().features.clipboard_file_task_expired))
                    .and_then(|f| f.read(s, &read))
            } else {
                Err(anyhow!("{}", t().features.clipboard_files_off))
            };
            match result {
                Ok(Some(data)) => s.respond_data(epoch, id, read.stream, data, read.independent),
                Ok(None) => {
                    s.refuse(id, error_code::UNAVAILABLE, wire::reason::FILE_TRANSFER);
                    Ok(())
                }
                Err(error) => {
                    tracing::debug!(%error, "clipboard file read rejected");
                    tracing::debug!(error = %format!("{error:#}"), "clipboard request refused");
                    s.refuse(id, error_code::NOT_FOUND, super::wire::reason::FILES_UNAVAILABLE);
                    Ok(())
                }
            }
        }
        Body::Pull(_) => pull(s, epoch, id),
        _ => {
            s.refuse(id, error_code::BAD_REQUEST, super::wire::reason::INVALID_REQUEST);
            Ok(())
        }
    }
}
pub(super) fn parse_descriptors(bytes: &[u8]) -> Result<Vec<FileItem>> {
    ensure!(bytes.len() >= 4, "{}", t().features.clipboard_invalid_descriptor);
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    ensure!(
        count <= MAX_FILES && 4 + count * 592 <= bytes.len(),
        "{}",
        t().features.clipboard_invalid_descriptor_length
    );
    let mut out = Vec::with_capacity(count);
    for b in bytes[4..4 + count * 592].chunks_exact(592) {
        let u32at = |i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let name: Vec<u16> = b[72..592]
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .take_while(|c| *c != 0)
            .collect();
        let name = String::from_utf16(&name)?;
        ensure!(safe_name(&name), "{}", t().features.clipboard_unsupported_name);
        out.push(FileItem {
            path: name,
            attributes: u32at(36),
            mtime: u32at(56) as u64 | ((u32at(60) as u64) << 32),
            size: u32at(68) as u64 | ((u32at(64) as u64) << 32),
        });
    }
    Ok(out)
}
fn descriptor_bytes(items: &[FileItem]) -> Result<Vec<u8>> {
    ensure!(items.len() <= MAX_FILES, "{}", t().features.clipboard_too_many_files);
    let mut bytes = vec![0; 4 + items.len() * 592];
    bytes[..4].copy_from_slice(&(items.len() as u32).to_le_bytes());
    for (b, f) in bytes[4..].chunks_exact_mut(592).zip(items) {
        ensure!(safe_name(&f.path), "{}", t().features.clipboard_unsafe_remote_name);
        b[..4].copy_from_slice(&0x4064u32.to_le_bytes());
        b[36..40].copy_from_slice(&f.attributes.to_le_bytes());
        b[56..64].copy_from_slice(&f.mtime.to_le_bytes());
        b[64..68].copy_from_slice(&((f.size >> 32) as u32).to_le_bytes());
        b[68..72].copy_from_slice(&(f.size as u32).to_le_bytes());
        for (out, c) in b[72..]
            .chunks_exact_mut(2)
            .zip(f.path.replace('/', "\\").encode_utf16())
        {
            out.copy_from_slice(&c.to_le_bytes());
        }
    }
    Ok(bytes)
}
pub(super) struct RemoteOffer {
    file_operation: bool,
    failure: Mutex<Option<String>>,
    pub(super) session: Arc<Inner>,
    pub(super) epoch: u64,
    /// The peer's offer number.
    offer: u32,
    alive: AtomicBool,
    formats: Vec<Format>,
    /// The file list was requested; the peer keeps it until `Release`.
    listed: AtomicBool,
    descriptors: Mutex<Option<Arc<wire::Files>>>,
    reading: Mutex<()>,
    cached: Mutex<HashMap<u32, Vec<u8>>>,
    dragging: AtomicBool,
    objects: AtomicU32,
    streams: AtomicU32,
    had_object: AtomicBool,
    async_started: AtomicBool,
    async_done: AtomicBool,
    async_result: AtomicI32,
    bytes_read: AtomicU64,
}
#[derive(Clone)]
pub(crate) struct FileOffer(pub(super) Arc<RemoteOffer>);
pub(crate) struct FileOfferStatus {
    pub bytes_read: u64,
    pub completed: Option<Result<(), String>>,
}
impl FileOffer {
    pub fn prepare(&self) -> Result<FileSummary> {
        file_summary(self.0.list()?.items.iter())
    }
    pub fn object(&self) -> Result<IDataObject> {
        self.0.valid()?;
        Ok(data_object(self.0.clone()))
    }
    pub fn dragging(&self, value: bool) {
        self.0.dragging.store(value, Ordering::Release);
    }
    pub fn cancel(&self) {
        self.0.cancel();
        self.0.session.cancel_pending();
    }
    pub fn status(&self) -> FileOfferStatus {
        let error = if self.0.file_operation {
            lock(&self.0.failure).clone()
        } else {
            lock(&self.0.session.error).clone()
        };
        let completed = if let Some(error) = error {
            Some(Err(error))
        } else if self.0.async_done.load(Ordering::Acquire) {
            let result = HRESULT(self.0.async_result.load(Ordering::Acquire));
            Some(result.ok().map_err(|e| e.to_string()))
        } else if !self.0.async_started.load(Ordering::Acquire)
            && self.0.had_object.load(Ordering::Acquire)
            && self.0.objects.load(Ordering::Acquire) == 0
            && self.0.streams.load(Ordering::Acquire) == 0
        {
            Some(Ok(()))
        } else {
            None
        };
        FileOfferStatus {
            bytes_read: self.0.bytes_read.load(Ordering::Acquire),
            completed,
        }
    }
}
fn data_object(offer: Arc<RemoteOffer>) -> IDataObject {
    offer.objects.fetch_add(1, Ordering::AcqRel);
    offer.had_object.store(true, Ordering::Release);
    RemoteData {
        offer,
        async_mode: AtomicBool::new(true),
        in_operation: AtomicBool::new(false),
        paste_target: Mutex::new(None),
        shell: Mutex::new(HashMap::new()),
    }
    .into()
}
impl RemoteOffer {
    fn cancel(&self) {
        self.alive.store(false, Ordering::Release);
        self.release();
    }
    /// Let the peer drop the file list it keeps for this offer.
    fn release(&self) {
        if self.listed.swap(false, Ordering::AcqRel) {
            self.session.release(self.offer);
        }
    }
    fn valid(&self) -> Result<()> {
        ensure!(
            self.alive.load(Ordering::Acquire) && self.session.valid(self.epoch),
            "{}",
            t().features.clipboard_source_expired
        );
        Ok(())
    }
    fn list(&self) -> Result<Arc<wire::Files>> {
        self.valid()?;
        let existing = lock(&self.descriptors).clone();
        if let Some(v) = existing {
            return Ok(v);
        }
        let _busy = self.enter_read()?;
        self.listed.store(true, Ordering::Release);
        let list = Arc::new(self.session.descriptors(self.epoch, self.offer)?);
        self.valid()?;
        *lock(&self.descriptors) = Some(list.clone());
        Ok(list)
    }
    fn enter_read(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        let guard = lock(&self.reading);
        self.valid()?;
        Ok(guard)
    }
}
impl Drop for RemoteOffer {
    fn drop(&mut self) {
        self.cancel();
    }
}
// OLE supplies a file index but no destination. Match the visible folder
// view, not just its top-level HWND: Explorer tabs share the same window.
fn paste_folder() -> Option<String> {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return None;
        }
        let folder = if foreground == GetShellWindow() {
            file_transfer::known_folder(&FOLDERID_Desktop)?
        } else {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
            let mut matches = (0..windows.Count().ok()?).filter_map(|index| {
                let item = windows.Item(&index.into()).ok()?;
                let provider: IServiceProvider = item.cast().ok()?;
                let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser).ok()?;
                let view = browser.QueryActiveShellView().ok()?;
                let hwnd = view.GetWindow().ok()?;
                if GetAncestor(hwnd, GA_ROOT) != foreground || !IsWindowVisible(hwnd).as_bool() {
                    return None;
                }
                let folder: IPersistFolder2 = view.cast::<IFolderView>().ok()?.GetFolder().ok()?;
                let pidl = folder.GetCurFolder().ok()?;
                let mut path = vec![0u16; 32768];
                let ok = SHGetPathFromIDListEx(pidl, &mut path, GPFIDL_DEFAULT);
                CoTaskMemFree(Some(pidl.cast()));
                if !ok.as_bool() {
                    return None;
                }
                Some(PathBuf::from(String::from_utf16(&path[..path.iter().position(|&c| c == 0)?]).ok()?))
            });
            let path = matches.next()?;
            if matches.any(|other| other != path) {
                return None;
            }
            path
        };
        if GetForegroundWindow() != foreground || folder.to_str()?.as_bytes().get(1) != Some(&b':') || !folder.is_dir() {
            return None;
        }
        folder.into_os_string().into_string().ok()
    }
}

pub(super) fn paste_cancelled() -> windows::core::Error {
    windows::core::Error::from(ERROR_CANCELLED.to_hresult())
}

fn com_error(e: anyhow::Error) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, e.to_string())
}
enum ShellMedium {
    Memory(Vec<u8>),
    Stream(windows::core::AgileReference<IStream>, usize),
}
impl ShellMedium {
    fn kind(&self) -> TYMED {
        match self {
            Self::Memory(_) => TYMED_HGLOBAL,
            Self::Stream(_, _) => TYMED_ISTREAM,
        }
    }
    fn size(&self) -> usize {
        match self {
            Self::Memory(v) => v.len(),
            Self::Stream(_, n) => *n,
        }
    }
}
#[implement(IDataObject, IDataObjectAsyncCapability)]
struct RemoteData {
    offer: Arc<RemoteOffer>,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    paste_target: Mutex<Option<String>>,
    shell: Mutex<HashMap<u32, Arc<ShellMedium>>>,
}
impl Drop for RemoteData {
    fn drop(&mut self) {
        self.offer.objects.fetch_sub(1, Ordering::AcqRel);
    }
}
impl IDataObjectAsyncCapability_Impl for RemoteData_Impl {
    fn SetAsyncMode(&self, value: BOOL) -> windows::core::Result<()> {
        self.async_mode.store(value.as_bool(), Ordering::Release);
        Ok(())
    }
    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(self.async_mode.load(Ordering::Acquire).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.offer.valid().map_err(com_error)?;
        // Explorer can put its progress window in front before FileContents.
        if self.offer.session.kind == transfer::kind::CLIPBOARD && self.offer.session.file_allowed() {
            let target = paste_folder();
            *lock(&self.paste_target) = target;
        }
        self.in_operation.store(true, Ordering::Release);
        self.offer.async_started.store(true, Ordering::Release);
        Ok(())
    }
    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.in_operation.load(Ordering::Acquire).into())
    }
    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.in_operation.store(false, Ordering::Release);
        *lock(&self.paste_target) = None;
        self.offer.async_result.store(result.0, Ordering::Release);
        self.offer.async_done.store(true, Ordering::Release);
        if result.is_err() {
            self.offer.session.cancel_pending();
            *lock(&self.offer.descriptors) = None;
            self.offer.release();
        }
        Ok(())
    }
}
impl IDataObject_Impl for RemoteData_Impl {
    fn GetData(&self, p: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let _render = RenderGuard::new();
        self.QueryGetData(p).ok()?;
        let f = unsafe { &*p };
        self.offer.valid().map_err(com_error)?;
        let id = f.cfFormat as u32;
        let private = lock(&self.shell).get(&id).cloned();
        if let Some(private) = private {
            return match private.as_ref() {
                ShellMedium::Memory(bytes) => memory_medium(&bytes),
                ShellMedium::Stream(reference, _) => {
                    // Resolve in the caller's apartment and give every consumer
                    // its own cursor. Never hold our mutex across COM calls.
                    let stream = unsafe { reference.resolve()?.Clone()? };
                    unsafe {
                        stream.Seek(0, STREAM_SEEK_SET, None)?;
                    }
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 {
                            pstm: ManuallyDrop::new(Some(stream)),
                        },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
            };
        }
        if id == formats::register(REMOTE_MARKER) {
            return memory_medium(&[1]);
        }
        if id == formats::register(OFFICIAL_INBOUND_MARKER) {
            return memory_medium(OFFICIAL_INBOUND_PAYLOAD);
        }
        if self.offer.file_operation {
            if id == formats::register("InShellDragLoop") {
                return memory_medium(
                    &u32::from(self.offer.dragging.load(Ordering::Acquire)).to_le_bytes(),
                );
            }
            if id == formats::register("Preferred DropEffect") {
                return memory_medium(&1u32.to_le_bytes());
            }
        }
        if id == formats::register("FileContents") {
            let list = self.offer.list().map_err(com_error)?;
            let d = list.items
                .get(f.lindex as usize)
                .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
            let session = &self.offer.session;
            let mut destination = None;
            if session.kind == transfer::kind::CLIPBOARD && list.items.len() == 1
                && file_transfer::multipath::large(d.size)
                && let Some(folder) = (if self.in_operation.load(Ordering::Acquire) {
                    lock(&self.paste_target).clone()
                } else {
                    paste_folder()
                })
            {
                if session.host_role.load(Ordering::Acquire) {
                    if session.file_access.load(Ordering::Acquire) {
                        destination = Some(folder);
                    }
                } else if let Some(source) = &list.source
                    && Path::new(source).file_name().and_then(|name| name.to_str()) == Some(&d.path)
                    && session.redirect_paste(Direction::Download, source, &folder)
                {
                    return Err(paste_cancelled());
                }
            }
            self.offer.streams.fetch_add(1, Ordering::AcqRel);
            let stream: IStream = RemoteStream {
                offer: self.offer.clone(),
                index: f.lindex as u32,
                size: d.size,
                destination,
                position: Mutex::new(0),
                cache: Mutex::new(None),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let data = if id == formats::register("FileGroupDescriptorW") {
            descriptor_bytes(&self.offer.list().map_err(com_error)?.items).map_err(com_error)?
        } else {
            let cache = lock(&self.offer.cached).get(&id).cloned();
            if let Some(v) = cache {
                v
            } else {
                let f = self
                    .offer
                    .formats
                    .iter()
                    .find(|f| f.local == id)
                    .ok_or_else(|| windows::core::Error::from(DV_E_FORMATETC))?;
                let data = self
                    .offer
                    .session
                    .data(self.offer.epoch, self.offer.offer, &f.wire)
                    .map_err(com_error)?;
                self.offer.valid().map_err(com_error)?;
                let data = if formats::webp(&f.wire.name) && !formats::webp(&formats::name(id)) {
                    clipboard_image::from_webp(&data, id).map_err(com_error)?
                } else {
                    data
                };
                {
                    let mut cache = lock(&self.offer.cached);
                    if cache.values().map(Vec::len).sum::<usize>() + data.len() <= MAX_DATA {
                        cache.insert(id, data.clone());
                    }
                }
                data
            }
        };
        if matches!(id, 14 | 0x8e) {
            let metafile = unsafe { SetEnhMetaFileBits(&data) };
            if metafile.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }
            return Ok(STGMEDIUM {
                tymed: TYMED_ENHMF.0 as u32,
                u: STGMEDIUM_0 {
                    hEnhMetaFile: metafile,
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if matches!(id, 13 | 8 | 17) {
            record_inbound_echo(id, &data);
        }
        memory_medium(&data)
    }
    fn QueryGetData(&self, p: *const FORMATETC) -> HRESULT {
        if p.is_null() {
            return E_POINTER;
        }
        let f = unsafe { &*p };
        if self.offer.valid().is_err() {
            return E_FAIL;
        }
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }
        let id = f.cfFormat as u32;
        let private = self.offer.file_operation
            && (id == formats::register("InShellDragLoop")
                || id == formats::register("Preferred DropEffect")
                || lock(&self.shell).contains_key(&id));
        if id != formats::register(REMOTE_MARKER)
            && id != formats::register(OFFICIAL_INBOUND_MARKER)
            && !self.offer.formats.iter().any(|v| v.local == id)
            && !private
        {
            return DV_E_FORMATETC;
        }
        let private_kind = lock(&self.shell).get(&id).map(|v| v.kind());
        let kind = if let Some(kind) = private_kind {
            kind
        } else if id == formats::register("FileContents") {
            if f.lindex < 0 {
                return DV_E_LINDEX;
            }
            TYMED_ISTREAM
        } else if matches!(id, 14 | 0x8e) {
            TYMED_ENHMF
        } else {
            TYMED_HGLOBAL
        };
        if f.tymed & kind.0 as u32 == 0 {
            return DV_E_TYMED;
        }
        S_OK
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe {
                (*out).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> windows::core::Result<()> {
        if !self.offer.file_operation {
            return Err(E_NOTIMPL.into());
        }
        if format.is_null() || medium.is_null() {
            return Err(E_POINTER.into());
        }
        let (format, medium) = unsafe { (&*format, &*medium) };

        // Shell's drag-image helper uses registered private formats through
        // SetData/GetData. Never let them replace the read-only file provider.
        if format.cfFormat < 0xc000
            || format.dwAspect != DVASPECT_CONTENT.0
            || format.lindex != -1
            || !format.ptd.is_null()
            || format.cfFormat as u32 == formats::register(REMOTE_MARKER)
            || self
                .offer
                .formats
                .iter()
                .any(|f| f.local == format.cfFormat as u32)
        {
            return Err(E_NOTIMPL.into());
        }
        if format.tymed & medium.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        let data = if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let size = unsafe { GlobalSize(medium.u.hGlobal) };
            if !(1..=1024 * 1024).contains(&size) {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Memory(global_bytes(unsafe { medium.u.hGlobal }).map_err(com_error)?)
        } else if medium.tymed == TYMED_ISTREAM.0 as u32 {
            // The Shell helper supplies an owning IStream. Keep an agile COM
            // reference, not an apartment-bound pointer in our thread-safe object.
            if medium.pUnkForRelease.is_some() {
                return Err(E_NOTIMPL.into());
            }
            let stream = unsafe { medium.u.pstm.as_ref() }
                .ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let mut stat = STATSTG::default();
            unsafe {
                stream.Stat(&mut stat, STATFLAG_NONAME)?;
            }
            if stat.cbSize > 1024 * 1024 {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Stream(
                windows::core::AgileReference::new(stream)?,
                stat.cbSize as usize,
            )
        } else {
            return Err(DV_E_TYMED.into());
        };
        let retired = {
            let mut cache = lock(&self.shell);
            let old = cache.get(&(format.cfFormat as u32)).map_or(0, |v| v.size());
            if (!cache.contains_key(&(format.cfFormat as u32)) && cache.len() >= 32)
                || cache.values().map(|v| v.size()).sum::<usize>() - old + data.size()
                    > 4 * 1024 * 1024
            {
                return Err(E_OUTOFMEMORY.into());
            }
            cache.insert(format.cfFormat as u32, Arc::new(data))
        };
        drop(retired); // COM references may release outside our application mutex.
        if release.as_bool() {
            unsafe {
                let mut owned = std::ptr::read(medium);
                ReleaseStgMedium(&mut owned);
            }
        }
        Ok(())
    }
    fn EnumFormatEtc(&self, dir: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut formats: Vec<_> = self
            .offer
            .formats
            .iter()
            .map(|f| {
                format_etc(
                    f.local,
                    -1,
                    if f.local == formats::register("FileContents") {
                        TYMED_ISTREAM.0
                    } else if matches!(f.local, 14 | 0x8e) {
                        TYMED_ENHMF.0
                    } else {
                        TYMED_HGLOBAL.0
                    } as u32,
                )
            })
            .collect();
        for marker in [REMOTE_MARKER, OFFICIAL_INBOUND_MARKER] {
            formats.push(format_etc(
                formats::register(marker),
                -1,
                TYMED_HGLOBAL.0 as u32,
            ));
        }
        if self.offer.file_operation {
            for name in ["InShellDragLoop", "Preferred DropEffect"] {
                formats.push(format_etc(
                    formats::register(name),
                    -1,
                    TYMED_HGLOBAL.0 as u32,
                ));
            }
            for (id, medium) in lock(&self.shell).iter() {
                if !formats.iter().any(|f| f.cfFormat as u32 == *id) {
                    formats.push(format_etc(*id, -1, medium.kind().0 as u32));
                }
            }
        }
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
#[implement(IStream)]
struct RemoteStream {
    offer: Arc<RemoteOffer>,
    index: u32,
    size: u64,
    destination: Option<String>,
    position: Mutex<u64>,
    cache: Mutex<Option<ReadCache>>,
}
static READ_CACHE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct ReadCache {
    offset: u64,
    bytes: Vec<u8>,
}
impl ReadCache {
    fn reserve(offset: u64) -> Option<Self> {
        READ_CACHE_BYTES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(FILE_BLOCK).filter(|n| *n <= 16 * 1024 * 1024)
            })
            .ok()?;
        Some(Self {
            offset,
            bytes: Vec::new(),
        })
    }
    fn contains(&self, offset: u64) -> bool {
        offset >= self.offset && offset - self.offset < self.bytes.len() as u64
    }
}
impl Drop for ReadCache {
    fn drop(&mut self) {
        READ_CACHE_BYTES.fetch_sub(FILE_BLOCK, Ordering::AcqRel);
    }
}
impl Drop for RemoteStream {
    fn drop(&mut self) {
        self.offer.streams.fetch_sub(1, Ordering::AcqRel);
    }
}
impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, p: *mut std::ffi::c_void, length: u32, read: *mut u32) -> HRESULT {
        let _render = RenderGuard::new();
        if !read.is_null() {
            unsafe {
                *read = 0;
            }
        }
        if p.is_null() && length != 0 {
            return E_POINTER;
        }
        let result = (|| -> Result<u32> {
            self.offer.valid()?;
            // Serialize before taking the cursor: another Read may have moved
            // it while this caller waited for the task's current RPC to finish.
            let _busy = self.offer.enter_read()?;
            let pos = *lock(&self.position);
            if pos >= self.size || length == 0 {
                return Ok(0);
            }
            // GetData(FileContents) already established this stream's descriptor.
            // Do not clone the entire directory manifest for every small read.
            let wanted = (length as u64).min(self.size - pos);
            // Shell commonly asks for small reads. Reuse one ordinary protocol
            // block locally, preserving task-only response correlation.
            let mut cache = lock(&self.cache).take();
            let mut done = 0u64;
            while done < wanted {
                let mut uncached = Vec::new();
                let offset = pos + done;
                if !cache.as_ref().is_some_and(|c| c.contains(offset)) {
                    drop(cache.take());
                    cache = ReadCache::reserve(offset);
                    let length = (if cache.is_some() {
                        FILE_BLOCK as u64
                    } else {
                        wanted - done
                    })
                    .min(FILE_BLOCK as u64)
                    .min(self.size - offset) as usize;
                    let data = self.offer.session.read_file(
                        self.offer.epoch,
                        self.offer.offer,
                        self.index,
                        self.size,
                        offset,
                        length,
                        self.destination.as_deref().filter(|_| offset == 0),
                    )?;
                    self.offer.valid()?;
                    if data.is_empty() {
                        break;
                    }
                    if let Some(c) = cache.as_mut() {
                        c.bytes = data;
                    } else {
                        uncached = data;
                    }
                }
                let data = if let Some(cached) = cache.as_ref() {
                    let start = (offset - cached.offset) as usize;
                    &cached.bytes
                        [start..start + ((wanted - done) as usize).min(cached.bytes.len() - start)]
                } else {
                    &uncached[..]
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        p.cast::<u8>().add(done as usize),
                        data.len(),
                    );
                }
                done += data.len() as u64;
                self.offer
                    .bytes_read
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                *lock(&self.position) = pos + done;
                if !read.is_null() {
                    unsafe {
                        *read = done as u32;
                    }
                }
            }
            *lock(&self.cache) = cache;
            Ok(done as u32)
        })();
        match result {
            Ok(done) => {
                if !read.is_null() {
                    unsafe {
                        *read = done;
                    }
                }
                if done == length { S_OK } else { S_FALSE }
            }
            Err(e) if e.downcast_ref::<windows::core::Error>()
                .is_some_and(|error| error.code() == ERROR_CANCELLED.to_hresult()) =>
            {
                ERROR_CANCELLED.to_hresult()
            }
            Err(e) => {
                *lock(&self.offer.failure) = Some(e.to_string());
                self.offer.session.fail(e.to_string());
                E_FAIL
            }
        }
    }
    fn Write(&self, _: *const std::ffi::c_void, _: u32, w: *mut u32) -> HRESULT {
        if !w.is_null() {
            unsafe {
                *w = 0;
            }
        }
        STG_E_ACCESSDENIED
    }
}
impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, delta: i64, origin: STREAM_SEEK, out: *mut u64) -> windows::core::Result<()> {
        let mut pos = lock(&self.position);
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos,
            STREAM_SEEK_END => self.size,
            _ => return Err(E_INVALIDARG.into()),
        };
        let new = base
            .checked_add_signed(delta)
            .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
        *pos = new;
        // Keep an adjacent seek inside the cached block, but do not retain an
        // unrelated block when a consumer jumps to another part of the file.
        let mut cache = lock(&self.cache);
        if !cache.as_ref().is_some_and(|c| c.contains(new)) {
            *cache = None;
        }
        if !out.is_null() {
            unsafe {
                *out = new;
            }
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(
        &self,
        target: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> windows::core::Result<()> {
        let target = target.ok()?;
        let mut total = 0;
        let mut bytes = vec![0; FILE_BLOCK];
        while total < count {
            let n = (count - total).min(FILE_BLOCK as u64) as u32;
            let mut got = 0;
            self.Read(bytes.as_mut_ptr().cast(), n, &mut got).ok()?;
            if got == 0 {
                break;
            }
            let mut sent = 0;
            unsafe {
                target
                    .Write(bytes.as_ptr().cast(), got, Some(&mut sent))
                    .ok()?;
            }
            if sent != got {
                return Err(STG_E_WRITEFAULT.into());
            }
            total += got as u64;
        }
        if !read.is_null() {
            unsafe {
                *read = total;
            }
        }
        if !written.is_null() {
            unsafe {
                *written = total;
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, p: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *p = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                grfMode: STGM_READ,
                ..Default::default()
            };
        }
        Ok(())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        self.offer.streams.fetch_add(1, Ordering::AcqRel);
        Ok(RemoteStream {
            offer: self.offer.clone(),
            index: self.index,
            size: self.size,
            destination: self.destination.clone(),
            position: Mutex::new(*lock(&self.position)),
            cache: Mutex::new(None),
        }
        .into())
    }
}

#[cfg(test)]
#[test]
fn clipboard_echo_fingerprint_normalizes_text_and_dib() {
    let text: Vec<u8> = "Hello".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let fingerprint = fingerprint_bytes(13, &text).expect("text fingerprint");
    assert_eq!(fingerprint.len, 10);
    let mut padded = text;
    padded.extend_from_slice(&[0, 0, 0, 0]);
    let padded_fingerprint = fingerprint_bytes(13, &padded).expect("padded text fingerprint");
    assert_eq!(padded_fingerprint.len, fingerprint.len);
    assert_eq!(padded_fingerprint.hash, fingerprint.hash);
    assert!(fingerprint_bytes(13, &[0, 0]).is_none());
    let mut dib = vec![0u8; 64];
    dib[0] = 40;
    let first = fingerprint_bytes(8, &dib).expect("DIB fingerprint");
    dib[60] = 1; // beyond the inspected prefix? 64 < 64 KiB, so content changes hash
    let second = fingerprint_bytes(8, &dib).expect("DIB fingerprint");
    assert_eq!(first.len, second.len);
    assert_ne!(first.hash, second.hash);
    assert!(fingerprint_bytes(15, &dib).is_none());
    assert!(is_transient_hresult(HRESULT(0x8007_000E_u32 as i32)));
    assert!(is_transient_hresult(HRESULT(0x8004_01D0_u32 as i32)));
    assert!(!is_transient_hresult(HRESULT(0x8004_00E4_u32 as i32)));
}
