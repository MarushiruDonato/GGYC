//! macOS 双向按需剪贴板引擎：基于 `NSPasteboard` + `ImageIO`，零正文信令与焦点边界保护。
//!
//! - 主控端使用进程级单例 [`MacControllerClipboardHub`]，支持多个会话窗口并发，
//!   远端复制只在窗口失焦切回本机时才拉取写入（以及失焦后 1 秒内的晚到通知）。
//! - 被控端每会话独立 [`MacHostClipboardSession`]，锁屏时暂停并清空待拉取任务。
//! - 任何日志都不记录剪贴板正文。

use std::{
    collections::HashMap,
    ffi::c_int,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use stream_client::clipboard::{ClientClipboardEvent, ClientClipboardSession};
use stream_host::{HostClipboardEvent, HostClipboardSession};
use stream_proto::clipboard::{
    ClipboardErrorCode, ClipboardFormat, ClipboardPayload,
    MAX_CLIPBOARD_IMAGE_DECODED_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_WIRE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES, RecentHashCache, content_hash,
};
use tokio::sync::mpsc;

const POLL_INTERVAL: Duration = Duration::from_millis(120);
const LATE_OFFER_GRACE: Duration = Duration::from_secs(1);
const MAX_HASH_PRECOMPUTE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FormatFlags {
    pub has_text: bool,
    pub has_image: bool,
    pub has_files: bool,
    pub excluded: bool,
    pub internal: bool,
}

impl FormatFlags {
    pub(crate) fn supported_formats(self) -> Vec<ClipboardFormat> {
        if self.excluded || self.internal {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.has_image {
            out.push(ClipboardFormat::Image);
        }
        if self.has_text && !self.has_files {
            out.push(ClipboardFormat::Text);
        }
        out
    }
}

fn preferred_format(formats: &[ClipboardFormat]) -> Option<ClipboardFormat> {
    if formats.contains(&ClipboardFormat::Image) {
        Some(ClipboardFormat::Image)
    } else if formats.contains(&ClipboardFormat::Text) {
        Some(ClipboardFormat::Text)
    } else {
        None
    }
}

pub(crate) trait PasteboardOs: Send + Sync {
    fn change_count(&self) -> i64;
    fn inspect(&self) -> Option<FormatFlags>;
    fn read_text(&self) -> Result<String, (ClipboardErrorCode, String)>;
    fn read_png(&self) -> Result<Vec<u8>, (ClipboardErrorCode, String)>;
    fn write_text(&self, text: &str, expected_cc: i64) -> Option<i64>;
    fn write_png(&self, png: &[u8], expected_cc: i64) -> Option<i64>;
    fn desktop_active(&self) -> bool;
}

unsafe extern "C" {
    fn gg_pb_change_count() -> i64;
    fn gg_pb_inspect(
        has_text: *mut c_int,
        has_image: *mut c_int,
        has_files: *mut c_int,
        excluded: *mut c_int,
        internal: *mut c_int,
    ) -> c_int;
    fn gg_pb_read_text(out_ptr: *mut *mut u8, out_len: *mut usize, max_bytes: usize) -> c_int;
    fn gg_pb_read_png(
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
        max_dim: u32,
        max_decoded_bytes: usize,
        max_wire_bytes: usize,
    ) -> c_int;
    fn gg_pb_write_text(utf8: *const u8, len: usize, expected_change_count: i64) -> i64;
    fn gg_pb_write_png(png: *const u8, len: usize, expected_change_count: i64) -> i64;
    fn gg_pb_free(ptr: *mut u8);
}

struct MacPasteboardOs;

impl PasteboardOs for MacPasteboardOs {
    fn change_count(&self) -> i64 {
        unsafe { gg_pb_change_count() }
    }

    fn inspect(&self) -> Option<FormatFlags> {
        let (mut has_text, mut has_image, mut has_files, mut excluded, mut internal) = (0, 0, 0, 0, 0);
        let ok = unsafe {
            gg_pb_inspect(&mut has_text, &mut has_image, &mut has_files, &mut excluded, &mut internal)
        };
        (ok != 0).then_some(FormatFlags {
            has_text: has_text != 0,
            has_image: has_image != 0,
            has_files: has_files != 0,
            excluded: excluded != 0,
            internal: internal != 0,
        })
    }

    fn read_text(&self) -> Result<String, (ClipboardErrorCode, String)> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let rc = unsafe { gg_pb_read_text(&mut ptr, &mut len, MAX_CLIPBOARD_TEXT_BYTES) };
        match rc {
            0 if !ptr.is_null() => {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
                unsafe { gg_pb_free(ptr) };
                String::from_utf8(bytes)
                    .map_err(|_| (ClipboardErrorCode::Internal, "剪贴板文本编码无效".into()))
            }
            2 => Err((ClipboardErrorCode::TooLarge, "剪贴板文本超过上限".into())),
            _ => Err((ClipboardErrorCode::Stale, "剪贴板文本已不可用".into())),
        }
    }

    fn read_png(&self) -> Result<Vec<u8>, (ClipboardErrorCode, String)> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let rc = unsafe {
            gg_pb_read_png(
                &mut ptr,
                &mut len,
                MAX_CLIPBOARD_IMAGE_DIM,
                MAX_CLIPBOARD_IMAGE_DECODED_BYTES,
                MAX_CLIPBOARD_IMAGE_WIRE_BYTES,
            )
        };
        match rc {
            0 if !ptr.is_null() => {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
                unsafe { gg_pb_free(ptr) };
                Ok(bytes)
            }
            2 => Err((ClipboardErrorCode::TooLarge, "剪贴板图片超过上限".into())),
            _ => Err((ClipboardErrorCode::Stale, "剪贴板图片已不可用".into())),
        }
    }

    fn write_text(&self, text: &str, expected_cc: i64) -> Option<i64> {
        let cc = unsafe { gg_pb_write_text(text.as_ptr(), text.len(), expected_cc) };
        (cc >= 0).then_some(cc)
    }

    fn write_png(&self, png: &[u8], expected_cc: i64) -> Option<i64> {
        let cc = unsafe { gg_pb_write_png(png.as_ptr(), png.len(), expected_cc) };
        (cc >= 0).then_some(cc)
    }

    fn desktop_active(&self) -> bool {
        crate::host::desktop_active()
    }
}

fn read_format_payload(
    os: &dyn PasteboardOs,
    format: ClipboardFormat,
) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
    match format {
        ClipboardFormat::Text => os.read_text().map(ClipboardPayload::Text),
        ClipboardFormat::Image => os.read_png().map(ClipboardPayload::ImagePng),
    }
}

fn precompute_hash(os: &dyn PasteboardOs, formats: &[ClipboardFormat]) -> Option<String> {
    let format = preferred_format(formats)?;
    match format {
        ClipboardFormat::Text => {
            let text = os.read_text().ok()?;
            (text.len() <= MAX_HASH_PRECOMPUTE_BYTES).then(|| content_hash(text.as_bytes()))
        }
        ClipboardFormat::Image => {
            let png = os.read_png().ok()?;
            (png.len() <= MAX_HASH_PRECOMPUTE_BYTES).then(|| content_hash(&png))
        }
    }
}

#[derive(Clone)]
struct PendingRemote {
    seq: u64,
    format: ClipboardFormat,
}

#[derive(Default)]
struct ControllerSlot {
    tx: Option<mpsc::Sender<ClientClipboardEvent>>,
    sync_active: bool,
    local_snapshot: Option<(u64, i64)>,
    pending_remote: Option<PendingRemote>,
    in_flight_fetch: Option<(u64, i64)>,
}

struct ControllerState {
    next_seq: u64,
    last_seen_cc: i64,
    last_written_cc: i64,
    focused_session: Option<u64>,
    last_unfocus: Option<(u64, Instant)>,
    recent_hashes: RecentHashCache,
    sessions: HashMap<u64, ControllerSlot>,
}

pub(crate) struct ControllerHub {
    os: Arc<dyn PasteboardOs>,
    state: Mutex<ControllerState>,
    next_id: AtomicU64,
}

impl ControllerHub {
    fn new(os: Arc<dyn PasteboardOs>) -> Arc<Self> {
        let initial_cc = os.change_count();
        Arc::new(Self {
            os,
            state: Mutex::new(ControllerState {
                next_seq: 1,
                last_seen_cc: initial_cc,
                last_written_cc: -1,
                focused_session: None,
                last_unfocus: None,
                recent_hashes: RecentHashCache::default(),
                sessions: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
        })
    }

    fn global() -> Arc<Self> {
        static HUB: OnceLock<Arc<ControllerHub>> = OnceLock::new();
        HUB.get_or_init(|| {
            let hub = Self::new(Arc::new(MacPasteboardOs));
            let bg = Arc::downgrade(&hub);
            let _ = std::thread::Builder::new()
                .name("ggyc-mac-clip-hub".into())
                .spawn(move || {
                    while let Some(hub) = bg.upgrade() {
                        hub.poll_override();
                        std::thread::sleep(POLL_INTERVAL);
                    }
                });
            hub
        })
        .clone()
    }

    fn register(&self) -> (u64, mpsc::Receiver<ClientClipboardEvent>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(32);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sessions.insert(id, ControllerSlot { tx: Some(tx), ..Default::default() });
        (id, rx)
    }

    fn unregister(&self, id: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sessions.remove(&id);
        if st.focused_session == Some(id) {
            st.focused_session = None;
        }
        if st.last_unfocus.is_some_and(|(sid, _)| sid == id) {
            st.last_unfocus = None;
        }
    }

    fn snapshot_local(&self, st: &mut ControllerState, id: u64, cc: i64) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let flags = self.os.inspect()?;
        let formats = flags.supported_formats();
        if formats.is_empty() {
            return None;
        }
        let hash = precompute_hash(self.os.as_ref(), &formats);
        if let Some(h) = hash.as_deref()
            && st.recent_hashes.contains(h, Instant::now())
        {
            return None;
        }
        let seq = st.next_seq;
        st.next_seq += 1;
        if let Some(slot) = st.sessions.get_mut(&id) {
            slot.local_snapshot = Some((seq, cc));
        }
        Some((seq, formats, hash))
    }

    fn initial_offer(&self, id: u64) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let cc = self.os.change_count();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let offer = self.snapshot_local(&mut st, id, cc)?;
        st.last_seen_cc = cc;
        Some(offer)
    }

    pub(crate) fn on_focus_change(&self, id: u64, focused: bool) {
        let now = Instant::now();
        let cc = self.os.change_count();
        let mut to_send: Option<(mpsc::Sender<ClientClipboardEvent>, ClientClipboardEvent)> = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if focused {
                st.focused_session = Some(id);
                let active = st.sessions.get(&id).is_some_and(|s| s.sync_active);
                if active && cc != st.last_seen_cc && cc != st.last_written_cc {
                    st.last_seen_cc = cc;
                    // Local clipboard changed while away — cancel pending remote fetches across sessions.
                    for slot in st.sessions.values_mut() {
                        if let Some((rseq, _)) = slot.in_flight_fetch.take()
                            && let Some(tx) = &slot.tx
                        {
                            let _ = tx.try_send(ClientClipboardEvent::LocalOverride {
                                cancelled_remote_seq: rseq,
                            });
                        }
                        slot.pending_remote = None;
                    }
                    if let Some((seq, formats, content_hash)) = self.snapshot_local(&mut st, id, cc)
                        && let Some(tx) = st.sessions.get(&id).and_then(|s| s.tx.clone())
                    {
                        to_send = Some((tx, ClientClipboardEvent::LocalOffer { seq, formats, content_hash }));
                    }
                }
            } else {
                st.last_unfocus = Some((id, now));
                if st.focused_session == Some(id) {
                    st.focused_session = None;
                }
                if let Some(slot) = st.sessions.get_mut(&id)
                    && slot.sync_active
                    && let Some(pending) = slot.pending_remote.clone()
                {
                    slot.in_flight_fetch = Some((pending.seq, cc));
                    if let Some(tx) = slot.tx.clone() {
                        to_send = Some((
                            tx,
                            ClientClipboardEvent::FetchRequested {
                                remote_seq: pending.seq,
                                format: pending.format,
                            },
                        ));
                    }
                }
            }
        }
        if let Some((tx, ev)) = to_send {
            let _ = tx.try_send(ev);
        }
    }

    fn on_remote_offer(&self, id: u64, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        let now = Instant::now();
        let Some(format) = preferred_format(&formats) else { return };
        let cc = self.os.change_count();
        let mut fetch_ev = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = content_hash.as_deref()
                && st.recent_hashes.contains(h, now)
            {
                return;
            }
            let focused = st.focused_session == Some(id);
            let within_grace = st
                .last_unfocus
                .is_some_and(|(sid, at)| sid == id && now.saturating_duration_since(at) <= LATE_OFFER_GRACE);
            let Some(slot) = st.sessions.get_mut(&id) else { return };
            slot.pending_remote = Some(PendingRemote { seq, format });
            slot.in_flight_fetch = None;
            if slot.sync_active && !focused && within_grace {
                slot.in_flight_fetch = Some((seq, cc));
                if let Some(tx) = slot.tx.clone() {
                    fetch_ev = Some((tx, ClientClipboardEvent::FetchRequested { remote_seq: seq, format }));
                }
            }
        }
        if let Some((tx, ev)) = fetch_ev {
            let _ = tx.try_send(ev);
        }
    }

    fn on_remote_cancel(&self, id: u64, seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = st.sessions.get_mut(&id) {
            if slot.pending_remote.as_ref().is_some_and(|p| p.seq == seq) {
                slot.pending_remote = None;
            }
            if slot.in_flight_fetch.is_some_and(|(s, _)| s == seq) {
                slot.in_flight_fetch = None;
            }
        }
    }

    fn poll_override(&self) {
        let cc = self.os.change_count();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if cc == st.last_seen_cc || cc == st.last_written_cc {
            return;
        }
        st.last_seen_cc = cc;
        for slot in st.sessions.values_mut() {
            if let Some((rseq, _)) = slot.in_flight_fetch.take()
                && let Some(tx) = &slot.tx
            {
                let _ = tx.try_send(ClientClipboardEvent::LocalOverride { cancelled_remote_seq: rseq });
            }
            slot.pending_remote = None;
        }
    }

    fn complete_remote_fetch(&self, id: u64, seq: u64, payload: ClipboardPayload, hash: String) -> bool {
        let expected_cc = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = st.sessions.get_mut(&id) else { return false };
            if !slot.sync_active {
                slot.in_flight_fetch = None;
                slot.pending_remote = None;
                return false;
            }
            let Some((fseq, cc)) = slot.in_flight_fetch.take() else { return false };
            if fseq != seq {
                return false;
            }
            slot.pending_remote = None;
            cc
        };
        let wrote = match payload {
            ClipboardPayload::Text(text) => self.os.write_text(&text, expected_cc),
            ClipboardPayload::ImagePng(png) => self.os.write_png(&png, expected_cc),
        };
        if let Some(new_cc) = wrote {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_written_cc = new_cc;
            st.last_seen_cc = new_cc;
            st.recent_hashes.remember(hash, Instant::now());
            true
        } else {
            false
        }
    }

    fn read_local(&self, id: u64, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        let snap_cc = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = st.sessions.get(&id) else {
                return Err((ClipboardErrorCode::Disabled, "会话已关闭".into()));
            };
            if !slot.sync_active {
                return Err((ClipboardErrorCode::Disabled, "剪贴板同步已关闭".into()));
            }
            match slot.local_snapshot {
                Some((s, cc)) if s == seq => cc,
                _ => return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into())),
            }
        };
        if self.os.change_count() != snap_cc {
            return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into()));
        }
        let Some(flags) = self.os.inspect() else {
            return Err((ClipboardErrorCode::Stale, "剪贴板不可用".into()));
        };
        if flags.excluded || flags.internal {
            return Err((ClipboardErrorCode::Stale, "剪贴板内容不可同步".into()));
        }
        read_format_payload(self.os.as_ref(), format)
    }

    fn set_sync_active(&self, id: u64, active: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = st.sessions.get_mut(&id) {
            slot.sync_active = active;
            if !active {
                slot.pending_remote = None;
                slot.in_flight_fetch = None;
            }
        }
    }
}

pub(crate) struct MacClientClipboardHandle {
    hub: Arc<ControllerHub>,
    id: u64,
}

impl MacClientClipboardHandle {
    pub(crate) fn notify_focus(&self, focused: bool) {
        self.hub.on_focus_change(self.id, focused);
    }
}

pub(crate) struct MacClientClipboardSession {
    hub: Arc<ControllerHub>,
    id: u64,
    rx: Option<mpsc::Receiver<ClientClipboardEvent>>,
}

impl MacClientClipboardSession {
    pub(crate) fn new_pair() -> (MacClientClipboardHandle, Box<dyn ClientClipboardSession>) {
        let hub = ControllerHub::global();
        let (id, rx) = hub.register();
        (
            MacClientClipboardHandle { hub: hub.clone(), id },
            Box::new(Self { hub, id, rx: Some(rx) }),
        )
    }
}

impl Drop for MacClientClipboardSession {
    fn drop(&mut self) {
        self.hub.unregister(self.id);
    }
}

impl ClientClipboardSession for MacClientClipboardSession {
    fn take_events(&mut self) -> Option<mpsc::Receiver<ClientClipboardEvent>> {
        self.rx.take()
    }

    fn initial_offer(&self) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        self.hub.initial_offer(self.id)
    }

    fn on_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        self.hub.on_remote_offer(self.id, seq, formats, content_hash);
    }

    fn on_remote_cancel(&self, seq: u64) {
        self.hub.on_remote_cancel(self.id, seq);
    }

    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, content_hash: String) -> bool {
        self.hub.complete_remote_fetch(self.id, seq, payload, content_hash)
    }

    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        self.hub.read_local(self.id, seq, format)
    }

    fn set_sync_active(&self, active: bool) {
        self.hub.set_sync_active(self.id, active);
    }
}

// ─── 被控端剪贴板会话 ────────────────────────────────────────────────────────

struct HostState {
    next_seq: u64,
    enabled: bool,
    desktop_active: bool,
    last_seen_cc: i64,
    last_written_cc: i64,
    local_snapshot: Option<(u64, i64)>,
    in_flight_fetch: Option<(u64, i64)>,
    recent_hashes: RecentHashCache,
}

struct HostInner {
    os: Arc<dyn PasteboardOs>,
    tx: mpsc::Sender<HostClipboardEvent>,
    state: Mutex<HostState>,
}

impl HostInner {
    fn poll_once(&self) {
        let now = Instant::now();
        let desktop = self.os.desktop_active();
        let cc = if desktop { self.os.change_count() } else { -1 };
        let mut events = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.desktop_active != desktop {
                st.desktop_active = desktop;
                events.push(HostClipboardEvent::DesktopAvailable(desktop));
                if !desktop {
                    st.in_flight_fetch = None;
                    st.local_snapshot = None;
                } else {
                    st.last_seen_cc = cc;
                }
            }
            if !desktop || !st.enabled || cc == st.last_seen_cc || cc == st.last_written_cc {
                // Nothing new to emit.
            } else {
                st.last_seen_cc = cc;
                if let Some((rseq, _)) = st.in_flight_fetch.take() {
                    events.push(HostClipboardEvent::LocalOverride { cancelled_remote_seq: rseq });
                }
                if let Some(flags) = self.os.inspect() {
                    let formats = flags.supported_formats();
                    if !formats.is_empty() {
                        let hash = precompute_hash(self.os.as_ref(), &formats);
                        let is_echo = hash.as_deref().is_some_and(|h| st.recent_hashes.contains(h, now));
                        if !is_echo {
                            let seq = st.next_seq;
                            st.next_seq += 1;
                            st.local_snapshot = Some((seq, cc));
                            events.push(HostClipboardEvent::LocalChanged {
                                seq,
                                formats,
                                content_hash: hash,
                            });
                        }
                    }
                }
            }
        }
        for ev in events {
            let _ = self.tx.try_send(ev);
        }
    }
}

pub(crate) struct MacHostClipboardSession {
    inner: Arc<HostInner>,
    rx: Option<mpsc::Receiver<HostClipboardEvent>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MacHostClipboardSession {
    pub(crate) fn new() -> Self {
        let os: Arc<dyn PasteboardOs> = Arc::new(MacPasteboardOs);
        let (inner, rx) = Self::with_os(os);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let bg = inner.clone();
        let thread = std::thread::Builder::new()
            .name("ggyc-mac-clip-host".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    bg.poll_once();
                    std::thread::sleep(POLL_INTERVAL);
                }
            })
            .ok();
        Self { inner, rx: Some(rx), stop, thread }
    }

    fn with_os(os: Arc<dyn PasteboardOs>) -> (Arc<HostInner>, mpsc::Receiver<HostClipboardEvent>) {
        let (tx, rx) = mpsc::channel(32);
        let desktop = os.desktop_active();
        let cc = if desktop { os.change_count() } else { -1 };
        let inner = Arc::new(HostInner {
            os,
            tx,
            state: Mutex::new(HostState {
                next_seq: 1,
                enabled: false,
                desktop_active: desktop,
                last_seen_cc: cc,
                last_written_cc: -1,
                local_snapshot: None,
                in_flight_fetch: None,
                recent_hashes: RecentHashCache::default(),
            }),
        });
        (inner, rx)
    }
}

impl Drop for MacHostClipboardSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl HostClipboardSession for MacHostClipboardSession {
    fn take_events(&mut self) -> Option<mpsc::Receiver<HostClipboardEvent>> {
        self.rx.take()
    }

    fn is_desktop_available(&self) -> bool {
        self.inner.os.desktop_active()
    }

    fn set_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        let Some(format) = preferred_format(&formats) else { return };
        if !self.inner.os.desktop_active() {
            return;
        }
        let cc = self.inner.os.change_count();
        let should_fetch = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || !st.desktop_active {
                return;
            }
            if let Some(h) = content_hash.as_deref()
                && st.recent_hashes.contains(h, Instant::now())
            {
                return;
            }
            st.in_flight_fetch = Some((seq, cc));
            true
        };
        if should_fetch {
            let _ = self.inner.tx.try_send(HostClipboardEvent::FetchRequested { remote_seq: seq, format });
        }
    }

    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, hash: String) -> bool {
        let expected_cc = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || !st.desktop_active {
                st.in_flight_fetch = None;
                return false;
            }
            let Some((fseq, cc)) = st.in_flight_fetch.take() else { return false };
            if fseq != seq {
                return false;
            }
            cc
        };
        let wrote = match payload {
            ClipboardPayload::Text(text) => self.inner.os.write_text(&text, expected_cc),
            ClipboardPayload::ImagePng(png) => self.inner.os.write_png(&png, expected_cc),
        };
        if let Some(new_cc) = wrote {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_written_cc = new_cc;
            st.last_seen_cc = new_cc;
            st.recent_hashes.remember(hash, Instant::now());
            true
        } else {
            false
        }
    }

    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        if !self.inner.os.desktop_active() {
            return Err((ClipboardErrorCode::DesktopLocked, "桌面已锁定".into()));
        }
        let snap_cc = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || !st.desktop_active {
                return Err((ClipboardErrorCode::Disabled, "剪贴板同步已关闭".into()));
            }
            match st.local_snapshot {
                Some((s, cc)) if s == seq => cc,
                _ => return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into())),
            }
        };
        if self.inner.os.change_count() != snap_cc {
            return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into()));
        }
        let Some(flags) = self.inner.os.inspect() else {
            return Err((ClipboardErrorCode::Stale, "剪贴板不可用".into()));
        };
        if flags.excluded || flags.internal {
            return Err((ClipboardErrorCode::Stale, "剪贴板内容不可同步".into()));
        }
        read_format_payload(self.inner.os.as_ref(), format)
    }

    fn set_enabled(&self, enabled: bool) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.enabled = enabled;
        if !enabled {
            st.in_flight_fetch = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeData {
        cc: i64,
        flags: FormatFlags,
        text: Option<String>,
        png: Option<Vec<u8>>,
        desktop: bool,
    }

    struct FakePasteboard(Mutex<FakeData>);

    impl FakePasteboard {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(FakeData { desktop: true, ..Default::default() })))
        }

        fn set_text(&self, s: &str, flags: FormatFlags) {
            let mut d = self.0.lock().unwrap();
            d.cc += 1;
            d.flags = flags;
            d.text = Some(s.into());
            d.png = None;
        }

        fn set_desktop(&self, active: bool) {
            self.0.lock().unwrap().desktop = active;
        }
    }

    impl PasteboardOs for FakePasteboard {
        fn change_count(&self) -> i64 {
            self.0.lock().unwrap().cc
        }
        fn inspect(&self) -> Option<FormatFlags> {
            Some(self.0.lock().unwrap().flags)
        }
        fn read_text(&self) -> Result<String, (ClipboardErrorCode, String)> {
            self.0.lock().unwrap().text.clone().ok_or((ClipboardErrorCode::Stale, "empty".into()))
        }
        fn read_png(&self) -> Result<Vec<u8>, (ClipboardErrorCode, String)> {
            self.0.lock().unwrap().png.clone().ok_or((ClipboardErrorCode::Stale, "empty".into()))
        }
        fn write_text(&self, text: &str, expected_cc: i64) -> Option<i64> {
            let mut d = self.0.lock().unwrap();
            if expected_cc >= 0 && d.cc != expected_cc {
                return None;
            }
            d.cc += 1;
            d.text = Some(text.into());
            d.png = None;
            d.flags = FormatFlags { has_text: true, internal: true, ..Default::default() };
            Some(d.cc)
        }
        fn write_png(&self, png: &[u8], expected_cc: i64) -> Option<i64> {
            let mut d = self.0.lock().unwrap();
            if expected_cc >= 0 && d.cc != expected_cc {
                return None;
            }
            d.cc += 1;
            d.png = Some(png.to_vec());
            d.text = None;
            d.flags = FormatFlags { has_image: true, internal: true, ..Default::default() };
            Some(d.cc)
        }
        fn desktop_active(&self) -> bool {
            self.0.lock().unwrap().desktop
        }
    }

    #[test]
    fn format_flags_respect_exclusions_internal_and_files() {
        assert!(FormatFlags { has_text: true, excluded: true, ..Default::default() }.supported_formats().is_empty());
        assert!(FormatFlags { has_text: true, internal: true, ..Default::default() }.supported_formats().is_empty());
        assert!(FormatFlags { has_text: true, has_files: true, ..Default::default() }.supported_formats().is_empty());
        assert_eq!(
            FormatFlags { has_text: true, has_image: true, has_files: true, ..Default::default() }.supported_formats(),
            vec![ClipboardFormat::Image]
        );
        assert_eq!(
            preferred_format(&[ClipboardFormat::Text, ClipboardFormat::Image]),
            Some(ClipboardFormat::Image)
        );
    }

    #[test]
    fn controller_uses_focus_boundary_and_blocks_echo_and_override() {
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone());
        let (id, mut rx) = hub.register();
        hub.set_sync_active(id, true);

        // Local copy while unfocused -> offered on focus gain.
        os.set_text("hello", FormatFlags { has_text: true, ..Default::default() });
        hub.on_focus_change(id, true);
        let Some(ClientClipboardEvent::LocalOffer { seq, .. }) = rx.try_recv().ok() else {
            panic!("expected LocalOffer on focus gain");
        };
        assert_eq!(hub.read_local(id, seq, ClipboardFormat::Text).unwrap(), ClipboardPayload::Text("hello".into()));

        // Remote offer arrives while focused -> held until unfocus.
        let remote_hash = content_hash(b"remote-text");
        hub.on_remote_offer(id, 42, vec![ClipboardFormat::Text], Some(remote_hash.clone()));
        assert!(rx.try_recv().is_err());
        hub.on_focus_change(id, false);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientClipboardEvent::FetchRequested { remote_seq: 42, format: ClipboardFormat::Text })
        ));
        assert!(hub.complete_remote_fetch(id, 42, ClipboardPayload::Text("remote-text".into()), remote_hash.clone()));

        // Same hash echoed back is ignored; user copy does not get overwritten.
        hub.on_remote_offer(id, 43, vec![ClipboardFormat::Text], Some(remote_hash));
        hub.on_focus_change(id, false);
        assert!(rx.try_recv().is_err());

        // Local copy while remote fetch is in flight cancels and refuses write.
        hub.on_remote_offer(id, 44, vec![ClipboardFormat::Text], Some(content_hash(b"late")));
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { remote_seq: 44, .. })));
        os.set_text("user-new", FormatFlags { has_text: true, ..Default::default() });
        hub.poll_override();
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::LocalOverride { cancelled_remote_seq: 44 })));
        assert!(!hub.complete_remote_fetch(id, 44, ClipboardPayload::Text("late".into()), content_hash(b"late")));
        assert_eq!(os.read_text().unwrap(), "user-new");

        // Revoke clears pending offer.
        hub.on_focus_change(id, true);
        let _ = rx.try_recv();
        hub.on_remote_offer(id, 45, vec![ClipboardFormat::Text], Some(content_hash(b"x")));
        hub.set_sync_active(id, false);
        hub.on_focus_change(id, false);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn host_pauses_on_lock_skips_excluded_and_prevents_echo() {
        let os = FakePasteboard::new();
        let (inner, mut rx) = MacHostClipboardSession::with_os(os.clone());
        let host = MacHostClipboardSession {
            inner: inner.clone(),
            rx: None,
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
        };
        host.set_enabled(true);

        // Excluded concealed content is never emitted.
        os.set_text("secret", FormatFlags { has_text: true, excluded: true, ..Default::default() });
        inner.poll_once();
        assert!(rx.try_recv().is_err());

        // Normal copy emits LocalChanged.
        os.set_text("copied", FormatFlags { has_text: true, ..Default::default() });
        inner.poll_once();
        let Some(HostClipboardEvent::LocalChanged { seq, .. }) = rx.try_recv().ok() else {
            panic!("expected LocalChanged");
        };
        assert_eq!(host.read_local(seq, ClipboardFormat::Text).unwrap(), ClipboardPayload::Text("copied".into()));

        // Remote offer writes atomically and does not trigger LocalChanged echo on next poll.
        let h = content_hash(b"from-client");
        host.set_remote_offer(7, vec![ClipboardFormat::Text], Some(h.clone()));
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { remote_seq: 7, .. })));
        assert!(host.complete_remote_fetch(7, ClipboardPayload::Text("from-client".into()), h));
        inner.poll_once();
        assert!(rx.try_recv().is_err());

        // Locking desktop notifies and blocks reads/offers.
        os.set_desktop(false);
        inner.poll_once();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::DesktopAvailable(false))));
        host.set_remote_offer(8, vec![ClipboardFormat::Text], Some(content_hash(b"blocked")));
        assert!(rx.try_recv().is_err());
        assert_eq!(host.read_local(seq, ClipboardFormat::Text).unwrap_err().0, ClipboardErrorCode::DesktopLocked);
    }
}
