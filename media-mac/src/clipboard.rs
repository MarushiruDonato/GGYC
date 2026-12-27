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
        mpsc::RecvTimeoutError,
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
/// 复制的程序先清空、再逐项写入，而 changeCount 只在清空时变。变化后过这么久再看，免得只看到一半。
const SETTLE: Duration = Duration::from_millis(40);
/// 一直看不到内容时，过这么久才当作真的清空了。
const EMPTY_WAIT: Duration = Duration::from_secs(1);
const LATE_OFFER_GRACE: Duration = Duration::from_secs(1);
const MAX_HASH_PRECOMPUTE_BYTES: usize = 256 * 1024;
/// 图文混合的内容只比对了文字，图片可能不同。别的工具几秒内就会同步过来，隔得更久的算新内容。
const MIXED_ECHO: Duration = Duration::from_secs(10);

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

/// 新内容是否已经写完、可以处理。`changed` 记着正在等的 changeCount 和第一次看到它的时间。
fn settled(changed: &mut Option<(i64, Instant)>, cc: i64, flags: Option<FormatFlags>, settle: Duration) -> bool {
    let now = Instant::now();
    let since = match *changed {
        Some((seen, at)) if seen == cc => at,
        _ => changed.insert((cc, now)).1,
    };
    let empty = flags.is_none_or(|f| !(f.has_text || f.has_image || f.has_files || f.excluded));
    let done = now.saturating_duration_since(since) >= if empty { EMPTY_WAIT } else { settle };
    if done {
        *changed = None;
    }
    done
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

/// 读取 changeCount 为 `cc` 的那份内容。读的途中换了内容就不能用：新内容可能标着不许同步。
fn read_format_payload(
    os: &dyn PasteboardOs,
    cc: i64,
    format: ClipboardFormat,
) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
    let payload = match format {
        ClipboardFormat::Text => os.read_text().map(ClipboardPayload::Text),
        ClipboardFormat::Image => os.read_png().map(ClipboardPayload::ImagePng),
    };
    if os.change_count() != cc {
        return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into()));
    }
    payload
}

/// 只给文字算哈希，用来认出两端已经都有的内容。读图片可能要现场转成 PNG，太慢，图片靠内部标记防回传。
fn text_hash(os: &dyn PasteboardOs, cc: i64, formats: &[ClipboardFormat]) -> Option<String> {
    if !formats.contains(&ClipboardFormat::Text) {
        return None;
    }
    let Ok(ClipboardPayload::Text(text)) = read_format_payload(os, cc, ClipboardFormat::Text) else { return None };
    (text.len() <= MAX_HASH_PRECOMPUTE_BYTES).then(|| content_hash(text.as_bytes()))
}

fn has_image(formats: &[ClipboardFormat]) -> bool {
    formats.contains(&ClipboardFormat::Image)
}

/// 出现过的一份内容，用来认出再次出现的同一份。
#[derive(Clone)]
struct Seen {
    hash: String,
    mixed: bool,
    at: Instant,
}

impl Seen {
    fn new(hash: Option<String>, formats: &[ClipboardFormat]) -> Option<Self> {
        hash.map(|hash| Self { hash, mixed: has_image(formats), at: Instant::now() })
    }

    fn matches(&self, hash: &str, formats: &[ClipboardFormat]) -> bool {
        self.hash == hash && (!(self.mixed || has_image(formats)) || self.at.elapsed() < MIXED_ECHO)
    }
}

/// 本机剪贴板当前的内容，由用户复制或别的工具写入。
#[derive(Clone)]
struct LocalEntry {
    seq: u64,
    cc: i64,
    formats: Vec<ClipboardFormat>,
    seen: Option<Seen>,
    /// 内容来自这些设备，不能再提供给它们，重连后也一样
    from: Vec<String>,
}

impl LocalEntry {
    fn content_hash(&self) -> Option<String> {
        self.seen.as_ref().map(|s| s.hash.clone())
    }
}

#[derive(Clone)]
struct PendingRemote {
    seq: u64,
    format: ClipboardFormat,
}

#[derive(Default)]
struct ControllerSlot {
    /// 设备标识，见 [`MacClientClipboardSession::new_pair`]
    peer: String,
    tx: Option<mpsc::Sender<ClientClipboardEvent>>,
    sync_active: bool,
    /// 最近一次提供给这个会话的本机内容：（序号, changeCount）
    local_snapshot: Option<(u64, i64)>,
    pending_remote: Option<PendingRemote>,
    in_flight_fetch: Option<(u64, i64)>,
    remote_seq: u64,
    /// 远端当前的内容。取回之后也留着，用来认出别的工具同步过来的同一份内容
    remote_hash: Option<Seen>,
}

struct ControllerState {
    next_seq: u64,
    last_seen_cc: i64,
    last_written_cc: i64,
    /// 最近一次写入的内容来自哪台设备
    written_from: String,
    /// 自己写入的远端内容和不能同步的内容不算
    local: Option<LocalEntry>,
    /// 刚变化、还没处理的内容，见 [`settled`]
    settling: Option<(i64, Instant)>,
    focused_session: Option<u64>,
    last_unfocus: Option<(u64, Instant)>,
    recent_hashes: RecentHashCache,
    sessions: HashMap<u64, ControllerSlot>,
}

/// 会话窗口得到或失去焦点。
struct FocusEvent {
    session: u64,
    focused: bool,
    at: Instant,
}

pub(crate) struct ControllerHub {
    os: Arc<dyn PasteboardOs>,
    settle: Duration,
    state: Mutex<ControllerState>,
    next_id: AtomicU64,
}

impl ControllerHub {
    fn new(os: Arc<dyn PasteboardOs>, settle: Duration) -> Arc<Self> {
        let initial_cc = os.change_count();
        Arc::new(Self {
            os,
            settle,
            state: Mutex::new(ControllerState {
                next_seq: 1,
                last_seen_cc: initial_cc,
                last_written_cc: -1,
                written_from: String::new(),
                local: None,
                settling: None,
                focused_session: None,
                last_unfocus: None,
                recent_hashes: RecentHashCache::default(),
                sessions: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
        })
    }

    /// 进程里唯一的中枢，以及把窗口焦点变化交给它的通道。
    fn global() -> (Arc<Self>, std::sync::mpsc::Sender<FocusEvent>) {
        static HUB: OnceLock<(Arc<ControllerHub>, std::sync::mpsc::Sender<FocusEvent>)> = OnceLock::new();
        HUB.get_or_init(|| {
            let hub = Self::new(Arc::new(MacPasteboardOs), SETTLE);
            let bg = hub.clone();
            let (tx, rx) = std::sync::mpsc::channel::<FocusEvent>();
            let _ = std::thread::Builder::new()
                .name("ggyc-mac-clip-hub".into())
                .spawn(move || {
                    loop {
                        match rx.recv_timeout(bg.next_look()) {
                            Ok(ev) => bg.on_focus_change(ev.session, ev.focused, ev.at),
                            Err(RecvTimeoutError::Timeout) => bg.poll_local(),
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                });
            (hub, tx)
        })
        .clone()
    }

    fn register(&self, peer: &str) -> (u64, mpsc::Receiver<ClientClipboardEvent>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(32);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sessions.insert(id, ControllerSlot { peer: peer.into(), tx: Some(tx), ..Default::default() });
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

    /// 看看本机剪贴板有没有变。用户复制了新内容时，还没取回的远端内容都作废，不能再盖上去。
    /// 没有会话在同步，或锁屏时不看，返回 `false`。
    fn refresh_local(&self, st: &mut ControllerState) -> bool {
        if !st.sessions.values().any(|slot| slot.sync_active) || !self.os.desktop_active() {
            st.settling = None;
            return false;
        }
        let cc = self.os.change_count();
        if cc == st.last_seen_cc || cc == st.last_written_cc {
            st.last_seen_cc = cc;
            st.settling = None;
            return true;
        }
        st.local = None;
        let flags = self.os.inspect();
        if flags.is_some_and(|f| f.internal) {
            // 自己刚写入的远端内容
            st.last_seen_cc = cc;
            st.settling = None;
            return true;
        }
        for slot in st.sessions.values_mut() {
            if let Some((rseq, _)) = slot.in_flight_fetch.take()
                && let Some(tx) = &slot.tx
            {
                let _ = tx.try_send(ClientClipboardEvent::LocalOverride { cancelled_remote_seq: rseq });
            }
        }
        if !settled(&mut st.settling, cc, flags, self.settle) {
            return true;
        }
        st.last_seen_cc = cc;
        let formats = flags.unwrap_or_default().supported_formats();
        let hash = text_hash(self.os.as_ref(), cc, &formats);
        // 别的工具可能改写了刚同步过来的内容，或抢先把远端的内容同步了过来，都不是用户新复制的
        let mut from = Vec::new();
        if let Some(h) = hash.as_deref() {
            if !has_image(&formats) && st.recent_hashes.contains(h, Instant::now()) {
                from.push(st.written_from.clone());
            } else {
                st.recent_hashes.clear();
            }
            for slot in st.sessions.values_mut() {
                if slot.remote_hash.as_ref().is_some_and(|r| r.matches(h, &formats)) {
                    from.push(slot.peer.clone());
                    // 文字已经在本机了，不用再取
                    slot.pending_remote.take_if(|p| p.format == ClipboardFormat::Text);
                }
            }
        }
        if from.is_empty() {
            st.recent_hashes.clear();
            st.last_unfocus = None;
            for slot in st.sessions.values_mut() {
                slot.pending_remote = None;
                slot.remote_hash = None;
            }
        }
        Self::remember_local(st, cc, formats, hash, from);
        true
    }

    fn remember_local(
        st: &mut ControllerState,
        cc: i64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
        from: Vec<String>,
    ) {
        if !formats.is_empty() {
            let seen = Seen::new(content_hash, &formats);
            st.local = Some(LocalEntry { seq: st.next_seq, cc, formats, seen, from });
            st.next_seq += 1;
        }
    }

    /// 把本机当前的内容提供给这个会话。同一份内容每个会话只提供一次。
    fn offer_local(st: &mut ControllerState, id: u64) {
        let Some(local) = st.local.clone() else { return };
        let Some(slot) = st.sessions.get_mut(&id) else { return };
        let offered = Some((local.seq, local.cc));
        if !slot.sync_active || slot.local_snapshot == offered || local.from.contains(&slot.peer) {
            return;
        }
        let Some(tx) = &slot.tx else { return };
        let ev = ClientClipboardEvent::LocalOffer {
            seq: local.seq,
            content_hash: local.content_hash(),
            formats: local.formats,
        };
        if tx.try_send(ev).is_ok() {
            slot.local_snapshot = offered;
        }
    }

    fn initial_offer(&self, id: u64) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.refresh_local(&mut st) || st.settling.is_some() {
            // 等解锁或写完后由轮询提供
            return None;
        }
        let cc = st.last_seen_cc;
        if st.local.is_none() && cc != st.last_written_cc {
            // 程序启动前就在剪贴板里的内容
            let formats = self.os.inspect()?.supported_formats();
            let hash = text_hash(self.os.as_ref(), cc, &formats);
            Self::remember_local(&mut st, cc, formats, hash, Vec::new());
        }
        let local = st.local.clone()?;
        let slot = st.sessions.get_mut(&id)?;
        let offered = Some((local.seq, local.cc));
        if slot.local_snapshot == offered || local.from.contains(&slot.peer) {
            // 等连接时轮询已经提供过了，或者本来就来自对方
            return None;
        }
        slot.local_snapshot = offered;
        let hash = local.content_hash();
        Some((local.seq, local.formats, hash))
    }

    fn on_focus_change(&self, id: u64, focused: bool, at: Instant) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.sessions.contains_key(&id) {
            return;
        }
        let readable = self.refresh_local(&mut st);
        if focused {
            st.focused_session = Some(id);
            if readable {
                Self::offer_local(&mut st, id);
            }
            return;
        }
        st.last_unfocus = Some((id, at));
        if st.focused_session == Some(id) {
            st.focused_session = None;
        }
        if !readable || st.settling.is_some() {
            // 锁屏了，或者本机刚有新内容，不能再用远端的盖掉
            return;
        }
        let cc = st.last_seen_cc;
        if let Some(slot) = st.sessions.get_mut(&id)
            && slot.sync_active
            && let Some(pending) = slot.pending_remote.clone()
        {
            slot.in_flight_fetch = Some((pending.seq, cc));
            if let Some(tx) = &slot.tx {
                let _ = tx.try_send(ClientClipboardEvent::FetchRequested {
                    remote_seq: pending.seq,
                    format: pending.format,
                });
            }
        }
    }

    fn on_remote_offer(&self, id: u64, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        let now = Instant::now();
        let Some(format) = preferred_format(&formats) else { return };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cc = self.os.change_count();
        let known = content_hash.as_deref().is_some_and(|h| {
            (!has_image(&formats) && st.recent_hashes.contains(h, now))
                || st
                    .local
                    .as_ref()
                    .is_some_and(|l| l.cc == cc && l.seen.as_ref().is_some_and(|s| s.matches(h, &formats)))
        });
        let within_grace = st.focused_session.is_none()
            && self.os.desktop_active()
            // 对不上说明用户刚在本机复制了新内容，只是还没轮询到
            && cc == st.last_seen_cc
            && st
                .last_unfocus
                .is_some_and(|(sid, at)| sid == id && now.saturating_duration_since(at) <= LATE_OFFER_GRACE);
        let Some(slot) = st.sessions.get_mut(&id) else { return };
        // 远端较早的内容已经过时，哪怕这次的内容本机已经有了
        slot.pending_remote = None;
        slot.in_flight_fetch = None;
        slot.remote_hash = None;
        if !slot.sync_active {
            return;
        }
        slot.remote_seq = seq;
        slot.remote_hash = Seen::new(content_hash, &formats);
        if known {
            // 别的工具比通知先到，本机这份其实来自对方
            let peer = slot.peer.clone();
            if let Some(local) = st.local.as_mut().filter(|l| l.cc == cc)
                && !local.from.contains(&peer)
            {
                local.from.push(peer);
            }
            return;
        }
        slot.pending_remote = Some(PendingRemote { seq, format });
        if within_grace {
            slot.in_flight_fetch = Some((seq, cc));
            if let Some(tx) = &slot.tx {
                let _ = tx.try_send(ClientClipboardEvent::FetchRequested { remote_seq: seq, format });
            }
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
            if slot.remote_seq == seq {
                slot.remote_hash = None;
            }
        }
    }

    /// 隔多久再看一次剪贴板。
    fn next_look(&self) -> Duration {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.settling.is_some() { SETTLE } else { POLL_INTERVAL }
    }

    fn poll_local(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // 只同步给当前聚焦的会话，不向后台的会话广播
        if self.refresh_local(&mut st)
            && let Some(id) = st.focused_session
        {
            Self::offer_local(&mut st, id);
        }
    }

    fn complete_remote_fetch(&self, id: u64, seq: u64, payload: ClipboardPayload, hash: String) -> bool {
        let (expected_cc, peer) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = st.sessions.get_mut(&id) else { return false };
            if !slot.sync_active {
                slot.in_flight_fetch = None;
                slot.pending_remote = None;
                return false;
            }
            // 晚到的旧回调不能清掉正在等的新请求
            let Some((_, cc)) = slot.in_flight_fetch.take_if(|(s, _)| *s == seq) else { return false };
            if !self.os.desktop_active() {
                // 解锁后再离开窗口时重新取
                return false;
            }
            slot.pending_remote = None;
            (cc, slot.peer.clone())
        };
        let wrote = match payload {
            ClipboardPayload::Text(text) => self.os.write_text(&text, expected_cc),
            ClipboardPayload::ImagePng(png) => self.os.write_png(&png, expected_cc),
        };
        if let Some(new_cc) = wrote {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_written_cc = new_cc;
            st.last_seen_cc = new_cc;
            st.written_from = peer;
            st.local = None;
            // 之前同步过的内容已经不在剪贴板里了
            st.recent_hashes.clear();
            st.recent_hashes.remember(hash, Instant::now());
            true
        } else {
            false
        }
    }

    fn read_local(&self, id: u64, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        if !self.os.desktop_active() {
            return Err((ClipboardErrorCode::DesktopLocked, "主控端已锁定".into()));
        }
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
        read_format_payload(self.os.as_ref(), snap_cc, format)
    }

    fn set_sync_active(&self, id: u64, active: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = st.sessions.get_mut(&id) {
            slot.sync_active = active;
            if !active {
                slot.pending_remote = None;
                slot.in_flight_fetch = None;
                slot.remote_hash = None;
            }
        }
    }
}

pub(crate) struct MacClientClipboardHandle {
    focus: std::sync::mpsc::Sender<FocusEvent>,
    id: u64,
}

impl MacClientClipboardHandle {
    /// 在主线程调用，只发通知。读剪贴板可能很慢，由后台线程做。
    pub(crate) fn notify_focus(&self, focused: bool) {
        let _ = self.focus.send(FocusEvent { session: self.id, focused, at: Instant::now() });
    }
}

pub(crate) struct MacClientClipboardSession {
    hub: Arc<ControllerHub>,
    id: u64,
    rx: Option<mpsc::Receiver<ClientClipboardEvent>>,
}

impl MacClientClipboardSession {
    /// `peer` 区分内容来自哪台设备：核实过的设备 ID，临时连接没有时用设备名。
    pub(crate) fn new_pair(peer: &str) -> (MacClientClipboardHandle, Box<dyn ClientClipboardSession>) {
        let (hub, focus) = ControllerHub::global();
        let (id, rx) = hub.register(peer);
        (
            MacClientClipboardHandle { focus, id },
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
    /// 本机当前的内容和它的 changeCount，自己写入的远端内容不算
    local_hash: Option<(i64, Seen)>,
    in_flight_fetch: Option<(u64, i64)>,
    /// 控制端最近一次提供的内容，用来认出别的工具同步过来的同一份内容
    remote_hash: Option<Seen>,
    /// 刚变化、还没处理的内容，见 [`settled`]
    settling: Option<(i64, Instant)>,
    recent_hashes: RecentHashCache,
}

impl HostState {
    fn forget(&mut self) {
        self.settling = None;
        self.local_hash = None;
        self.remote_hash = None;
        self.recent_hashes.clear();
    }
}

struct HostInner {
    os: Arc<dyn PasteboardOs>,
    settle: Duration,
    tx: mpsc::Sender<HostClipboardEvent>,
    state: Mutex<HostState>,
}

impl HostInner {
    /// 返回隔多久再看一次。
    fn poll_once(&self) -> Duration {
        let now = Instant::now();
        let desktop = self.os.desktop_active();
        let mut events = Vec::new();
        let next = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // 必须在锁里读：和 set_enabled 错开的话，关闭期间复制的内容会被当成新内容
            let cc = if desktop { self.os.change_count() } else { -1 };
            if st.desktop_active != desktop {
                st.desktop_active = desktop;
                events.push(HostClipboardEvent::DesktopAvailable(desktop));
                if !desktop {
                    st.in_flight_fetch = None;
                    st.local_snapshot = None;
                } else {
                    st.last_seen_cc = cc;
                    st.forget();
                }
            }
            if !desktop || !st.enabled || cc == st.last_seen_cc || cc == st.last_written_cc {
                // Nothing new to emit.
                st.settling = None;
            } else {
                let flags = self.os.inspect();
                let internal = flags.is_some_and(|f| f.internal);
                if internal {
                    // 自己刚写入的远端内容
                    st.last_seen_cc = cc;
                    st.settling = None;
                } else if let Some((rseq, _)) = st.in_flight_fetch.take() {
                    events.push(HostClipboardEvent::LocalOverride { cancelled_remote_seq: rseq });
                }
                if !internal && settled(&mut st.settling, cc, flags, self.settle) {
                    st.last_seen_cc = cc;
                    let formats = flags.unwrap_or_default().supported_formats();
                    let hash = text_hash(self.os.as_ref(), cc, &formats);
                    let seen = Seen::new(hash.clone(), &formats).map(|seen| (cc, seen));
                    let written = !has_image(&formats)
                        && hash.as_deref().is_some_and(|h| st.recent_hashes.contains(h, now));
                    let offered = hash
                        .as_deref()
                        .is_some_and(|h| st.remote_hash.as_ref().is_some_and(|r| r.matches(h, &formats)));
                    if !written {
                        st.recent_hashes.clear();
                    }
                    if written || offered {
                        st.local_hash = seen;
                    } else {
                        st.forget();
                        st.local_hash = seen;
                        if !formats.is_empty() {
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
            if st.settling.is_some() { SETTLE } else { POLL_INTERVAL }
        };
        for ev in events {
            let _ = self.tx.try_send(ev);
        }
        next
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
        let (inner, rx) = Self::with_os(os, SETTLE);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let bg = inner.clone();
        let thread = std::thread::Builder::new()
            .name("ggyc-mac-clip-host".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    std::thread::sleep(bg.poll_once());
                }
            })
            .ok();
        Self { inner, rx: Some(rx), stop, thread }
    }

    fn with_os(os: Arc<dyn PasteboardOs>, settle: Duration) -> (Arc<HostInner>, mpsc::Receiver<HostClipboardEvent>) {
        let (tx, rx) = mpsc::channel(32);
        let desktop = os.desktop_active();
        let cc = if desktop { os.change_count() } else { -1 };
        let inner = Arc::new(HostInner {
            os,
            settle,
            tx,
            state: Mutex::new(HostState {
                next_seq: 1,
                enabled: false,
                desktop_active: desktop,
                last_seen_cc: cc,
                last_written_cc: -1,
                local_snapshot: None,
                local_hash: None,
                in_flight_fetch: None,
                remote_hash: None,
                settling: None,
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
            // 远端较早的内容已经过时，哪怕这次的内容本机已经有了
            st.in_flight_fetch = None;
            st.remote_hash = Seen::new(content_hash.clone(), &formats);
            if let Some(h) = content_hash.as_deref()
                && ((!has_image(&formats) && st.recent_hashes.contains(h, Instant::now()))
                    || st.local_hash.as_ref().is_some_and(|(at, l)| *at == cc && l.matches(h, &formats)))
            {
                return;
            }
            if st.settling.is_some() {
                // 本机刚有新内容，不能盖掉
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
            if !st.enabled || !self.inner.os.desktop_active() {
                st.in_flight_fetch = None;
                return false;
            }
            // 晚到的旧回调不能清掉正在等的新请求
            let Some((_, cc)) = st.in_flight_fetch.take_if(|(s, _)| *s == seq) else { return false };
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
            // 之前同步过的内容已经不在剪贴板里了
            st.recent_hashes.clear();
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
        read_format_payload(self.inner.os.as_ref(), snap_cc, format)
    }

    fn set_enabled(&self, enabled: bool) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.enabled == enabled {
            return;
        }
        st.enabled = enabled;
        st.in_flight_fetch = None;
        st.local_snapshot = None;
        // 关闭期间复制的内容不算新内容，重新打开后不发给对方
        st.forget();
        if st.desktop_active {
            st.last_seen_cc = self.inner.os.change_count();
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
        text_reads: u32,
        /// 下一次读正文之前换成这份内容，模拟检查完格式后别的程序又复制了东西
        swap: Option<(String, FormatFlags)>,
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
            let swap = self.0.lock().unwrap().swap.take();
            if let Some((text, flags)) = swap {
                self.set_text(&text, flags);
            }
            let mut d = self.0.lock().unwrap();
            d.text_reads += 1;
            d.text.clone().ok_or((ClipboardErrorCode::Stale, "empty".into()))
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
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);

        // Local copy while unfocused -> offered on focus gain, even after the background poll saw it.
        os.set_text("hello", FormatFlags { has_text: true, ..Default::default() });
        hub.poll_local();
        assert!(rx.try_recv().is_err());
        hub.on_focus_change(id, true, Instant::now());
        let Some(ClientClipboardEvent::LocalOffer { seq, .. }) = rx.try_recv().ok() else {
            panic!("expected LocalOffer on focus gain");
        };
        assert_eq!(hub.read_local(id, seq, ClipboardFormat::Text).unwrap(), ClipboardPayload::Text("hello".into()));

        // Remote offer arrives while focused -> held until unfocus.
        let remote_hash = content_hash(b"remote-text");
        hub.on_remote_offer(id, 42, vec![ClipboardFormat::Text], Some(remote_hash.clone()));
        assert!(rx.try_recv().is_err());
        hub.on_focus_change(id, false, Instant::now());
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientClipboardEvent::FetchRequested { remote_seq: 42, format: ClipboardFormat::Text })
        ));
        assert!(hub.complete_remote_fetch(id, 42, ClipboardPayload::Text("remote-text".into()), remote_hash.clone()));

        // Same hash echoed back is ignored; user copy does not get overwritten.
        hub.on_remote_offer(id, 43, vec![ClipboardFormat::Text], Some(remote_hash));
        hub.on_focus_change(id, false, Instant::now());
        assert!(rx.try_recv().is_err());

        // Local copy while remote fetch is in flight cancels and refuses write.
        hub.on_remote_offer(id, 44, vec![ClipboardFormat::Text], Some(content_hash(b"late")));
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { remote_seq: 44, .. })));
        os.set_text("user-new", FormatFlags { has_text: true, ..Default::default() });
        hub.poll_local();
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::LocalOverride { cancelled_remote_seq: 44 })));
        assert!(!hub.complete_remote_fetch(id, 44, ClipboardPayload::Text("late".into()), content_hash(b"late")));
        assert_eq!(os.read_text().unwrap(), "user-new");

        // Revoke clears pending offer.
        hub.on_focus_change(id, true, Instant::now());
        let _ = rx.try_recv();
        hub.on_remote_offer(id, 45, vec![ClipboardFormat::Text], Some(content_hash(b"x")));
        hub.set_sync_active(id, false);
        hub.on_focus_change(id, false, Instant::now());
        assert!(rx.try_recv().is_err());
    }

    const TEXT: FormatFlags =
        FormatFlags { has_text: true, has_image: false, has_files: false, excluded: false, internal: false };

    fn local_offer(rx: &mut mpsc::Receiver<ClientClipboardEvent>) -> Option<Option<String>> {
        match rx.try_recv() {
            Ok(ClientClipboardEvent::LocalOffer { content_hash, .. }) => Some(content_hash),
            _ => None,
        }
    }

    #[test]
    fn each_session_is_offered_a_local_copy_once() {
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let ((a, mut rx_a), (b, mut rx_b)) = (hub.register("A"), hub.register("B"));
        hub.set_sync_active(a, true);
        hub.set_sync_active(b, true);
        os.set_text("one", TEXT);
        hub.poll_local();
        for _ in 0..2 {
            hub.on_focus_change(a, true, Instant::now());
            hub.on_focus_change(a, false, Instant::now());
        }
        assert!(local_offer(&mut rx_a).is_some());
        assert!(rx_a.try_recv().is_err());
        hub.on_focus_change(b, true, Instant::now());
        assert!(local_offer(&mut rx_b).is_some());
        // 焦点在会话里时，本机剪贴板变了也马上提供
        os.set_text("two", TEXT);
        hub.poll_local();
        assert!(local_offer(&mut rx_b).is_some());
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn content_present_before_start_is_offered_when_a_session_connects() {
        let os = FakePasteboard::new();
        os.set_text("early", TEXT);
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        let (seq, ..) = hub.initial_offer(id).unwrap();
        assert_eq!(hub.read_local(id, seq, ClipboardFormat::Text).unwrap(), ClipboardPayload::Text("early".into()));
        hub.on_focus_change(id, true, Instant::now());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn copying_the_same_text_again_after_something_else_still_syncs() {
        let (a, b) = (content_hash(b"A"), content_hash(b"B"));
        let text = |s: &str| ClipboardPayload::Text(s.into());

        // 主控端：远端先后复制 A、B、A
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        for (seq, s, h) in [(1, "A", &a), (2, "B", &b), (3, "A", &a)] {
            hub.on_focus_change(id, true, Instant::now());
            hub.on_remote_offer(id, seq, vec![ClipboardFormat::Text], Some(h.clone()));
            hub.on_focus_change(id, false, Instant::now());
            assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { .. })), "{seq}");
            assert!(hub.complete_remote_fetch(id, seq, text(s), h.clone()));
            hub.poll_local();
        }
        // 远端复制 B 后又复制回本机已有的 A：B 已经过时，不能取
        hub.on_focus_change(id, true, Instant::now());
        hub.on_remote_offer(id, 4, vec![ClipboardFormat::Text], Some(b.clone()));
        hub.on_remote_offer(id, 5, vec![ClipboardFormat::Text], Some(a.clone()));
        hub.on_focus_change(id, false, Instant::now());
        assert!(rx.try_recv().is_err());
        assert_eq!(os.read_text().unwrap(), "A");

        // 被控端：远端 A，本机 B，远端 A
        let os = FakePasteboard::new();
        let (host, inner, mut rx) = host(&os);
        host.set_enabled(true);
        host.set_remote_offer(1, vec![ClipboardFormat::Text], Some(a.clone()));
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { .. })));
        assert!(host.complete_remote_fetch(1, text("A"), a.clone()));
        inner.poll_once();
        os.set_text("B", TEXT);
        inner.poll_once();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })));
        host.set_remote_offer(2, vec![ClipboardFormat::Text], Some(a));
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { remote_seq: 2, .. })));
    }

    /// 通用剪贴板之类的工具也在同步时，同一份内容不能再传回去，否则会冲掉对方原来的格式。
    #[test]
    fn content_delivered_by_another_tool_is_not_sent_back() {
        let a = content_hash(b"A");
        let offer = || (vec![ClipboardFormat::Text], Some(a.clone()));

        // 主控端：远端的 A 还没取回，或正在取回，或取回时晚了一步，工具已经写进本机
        for stage in 0..3 {
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let (id, mut rx) = hub.register("A");
            hub.set_sync_active(id, true);
            hub.on_focus_change(id, true, Instant::now());
            hub.on_remote_offer(id, 1, offer().0, offer().1);
            if stage > 0 {
                hub.on_focus_change(id, false, Instant::now());
                assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { .. })));
            }
            os.set_text("A", TEXT);
            if stage == 2 {
                assert!(!hub.complete_remote_fetch(id, 1, ClipboardPayload::Text("A".into()), a.clone()));
            }
            hub.poll_local();
            hub.on_focus_change(id, true, Instant::now());
            hub.on_focus_change(id, false, Instant::now());
            while let Ok(ev) = rx.try_recv() {
                assert!(matches!(ev, ClientClipboardEvent::LocalOverride { .. }), "stage {stage}: {ev:?}");
            }
            // 重连后也一样
            let (again, _rx) = hub.register("A");
            hub.set_sync_active(again, true);
            assert!(hub.initial_offer(again).is_none());
            // 新连接的另一台设备还没有这份内容
            let (other, _rx) = hub.register("B");
            hub.set_sync_active(other, true);
            assert!(hub.initial_offer(other).is_some());
            // 用户自己复制的仍然要同步
            os.set_text("B", TEXT);
            hub.on_focus_change(id, true, Instant::now());
            assert!(local_offer(&mut rx).is_some());
        }

        // 主控端：工具比远端的通知先到
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        os.set_text("A", TEXT);
        hub.on_focus_change(id, true, Instant::now());
        assert!(local_offer(&mut rx).is_some());
        hub.on_remote_offer(id, 1, offer().0, offer().1);
        hub.on_focus_change(id, false, Instant::now());
        assert!(rx.try_recv().is_err());
        // 重连后也不还给对方，别的设备照常提供
        let (again, _rx) = hub.register("A");
        hub.set_sync_active(again, true);
        assert!(hub.initial_offer(again).is_none());
        let (other, _rx) = hub.register("B");
        hub.set_sync_active(other, true);
        assert!(hub.initial_offer(other).is_some());

        // 被控端：自己刚复制的 A 被传了回来，不能再写一遍
        let os = FakePasteboard::new();
        let (session, inner, mut rx) = host(&os);
        session.set_enabled(true);
        os.set_text("A", TEXT);
        inner.poll_once();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })));
        session.set_remote_offer(1, offer().0, offer().1);
        assert!(rx.try_recv().is_err());

        // 被控端：正在取 A 时工具抢先写入
        let os = FakePasteboard::new();
        let (session, inner, mut rx) = host(&os);
        session.set_enabled(true);
        session.set_remote_offer(1, offer().0, offer().1);
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { .. })));
        os.set_text("A", TEXT);
        inner.poll_once();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalOverride { .. })));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn nothing_is_read_without_an_active_session_or_while_locked() {
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let reads = || os.0.lock().unwrap().text_reads;

        // 没有会话、会话只是观看、会话已经关闭
        os.set_text("no session", TEXT);
        hub.poll_local();
        let (id, mut rx) = hub.register("A");
        hub.on_focus_change(id, true, Instant::now());
        os.set_text("view only", TEXT);
        hub.poll_local();
        assert_eq!(reads(), 0);
        // 打开控制后和刚连接时一样，提供剪贴板里现有的内容
        hub.set_sync_active(id, true);
        hub.poll_local();
        assert!(local_offer(&mut rx).is_some());
        hub.unregister(id);
        let before = reads();
        os.set_text("closed", TEXT);
        hub.poll_local();
        assert_eq!(reads(), before);

        // 锁屏时窗口还没报告失去焦点
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, true, Instant::now());
        os.set_text("before lock", TEXT);
        hub.poll_local();
        let mut last = None;
        while let Ok(ClientClipboardEvent::LocalOffer { seq, .. }) = rx.try_recv() {
            last = Some(seq);
        }
        let seq = last.unwrap();
        os.set_desktop(false);
        assert_eq!(hub.read_local(id, seq, ClipboardFormat::Text).unwrap_err().0, ClipboardErrorCode::DesktopLocked);
        let before = reads();
        os.set_text("while locked", TEXT);
        hub.poll_local();
        assert!(hub.initial_offer(id).is_none());
        assert_eq!(reads(), before);
        assert!(rx.try_recv().is_err());
        assert_eq!(hub.next_look(), POLL_INTERVAL);
        os.set_desktop(true);
        hub.poll_local();
        assert!(local_offer(&mut rx).is_some());
    }

    /// 锁屏时不去取，已经在取的也不写入。解锁后再切换一次窗口就能拿到。
    #[test]
    fn nothing_is_fetched_or_written_while_locked() {
        let text = || (vec![ClipboardFormat::Text], Some(content_hash(b"T")));
        for stage in 0..3 {
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let (id, mut rx) = hub.register("A");
            hub.set_sync_active(id, true);
            hub.on_focus_change(id, true, Instant::now());
            let fetched = |rx: &mut mpsc::Receiver<ClientClipboardEvent>| {
                matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { .. }))
            };
            match stage {
                0 => {
                    // 锁屏前开始取
                    hub.on_remote_offer(id, 1, text().0, text().1);
                    hub.on_focus_change(id, false, Instant::now());
                    assert!(fetched(&mut rx));
                    os.set_desktop(false);
                }
                1 => {
                    // 锁屏让窗口失去焦点
                    hub.on_remote_offer(id, 1, text().0, text().1);
                    os.set_desktop(false);
                    hub.on_focus_change(id, false, Instant::now());
                }
                _ => {
                    // 锁屏后才收到通知
                    os.set_desktop(false);
                    hub.on_focus_change(id, false, Instant::now());
                    hub.on_remote_offer(id, 1, text().0, text().1);
                }
            }
            assert!(!fetched(&mut rx), "stage {stage}");
            assert!(!hub.complete_remote_fetch(id, 1, ClipboardPayload::Text("T".into()), content_hash(b"T")), "stage {stage}");
            assert_eq!(os.change_count(), 0);
            os.set_desktop(true);
            hub.on_focus_change(id, true, Instant::now());
            hub.on_focus_change(id, false, Instant::now());
            assert!(fetched(&mut rx), "stage {stage}");
            assert!(hub.complete_remote_fetch(id, 1, ClipboardPayload::Text("T".into()), content_hash(b"T")));
        }

        let os = FakePasteboard::new();
        let (session, _inner, mut rx) = host(&os);
        session.set_enabled(true);
        session.set_remote_offer(1, text().0, text().1);
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { .. })));
        os.set_desktop(false);
        assert!(!session.complete_remote_fetch(1, ClipboardPayload::Text("T".into()), content_hash(b"T")));
    }

    /// 检查完格式、读正文之前剪贴板变了：新内容可能是密码，不能发出去，也不能算出哈希发出去。
    #[test]
    fn content_swapped_in_before_reading_is_never_returned() {
        let secret = || Some(("secret".to_string(), FormatFlags { excluded: true, ..TEXT }));

        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        os.set_text("public", TEXT);
        hub.on_focus_change(id, true, Instant::now());
        let Ok(ClientClipboardEvent::LocalOffer { seq, .. }) = rx.try_recv() else { panic!("no offer") };
        os.0.lock().unwrap().swap = secret();
        assert_eq!(hub.read_local(id, seq, ClipboardFormat::Text).unwrap_err().0, ClipboardErrorCode::Stale);
        os.set_text("public again", TEXT);
        os.0.lock().unwrap().swap = secret();
        hub.poll_local();
        assert_ne!(local_offer(&mut rx), Some(Some(content_hash(b"secret"))));

        let os = FakePasteboard::new();
        let (session, inner, mut rx) = host(&os);
        session.set_enabled(true);
        os.set_text("public", TEXT);
        inner.poll_once();
        let Ok(HostClipboardEvent::LocalChanged { seq, .. }) = rx.try_recv() else { panic!("no offer") };
        os.0.lock().unwrap().swap = secret();
        assert_eq!(session.read_local(seq, ClipboardFormat::Text).unwrap_err().0, ClipboardErrorCode::Stale);
    }

    /// 上一次请求的内容晚到时，不能连带取消正在等的新请求。
    #[test]
    fn a_late_reply_does_not_cancel_the_newer_fetch() {
        let offer = |s: &str| (vec![ClipboardFormat::Text], Some(content_hash(s.as_bytes())));
        let text = |s: &str| ClipboardPayload::Text(s.into());
        let (old, new) = (content_hash(b"old"), content_hash(b"new"));

        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, _rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, false, Instant::now());
        hub.on_remote_offer(id, 1, offer("old").0, offer("old").1);
        hub.on_remote_offer(id, 2, offer("new").0, offer("new").1);
        assert!(!hub.complete_remote_fetch(id, 1, text("old"), old.clone()));
        assert!(hub.complete_remote_fetch(id, 2, text("new"), new.clone()));
        assert_eq!(os.read_text().unwrap(), "new");

        let os = FakePasteboard::new();
        let (session, _inner, _rx) = host(&os);
        session.set_enabled(true);
        session.set_remote_offer(1, offer("old").0, offer("old").1);
        session.set_remote_offer(2, offer("new").0, offer("new").1);
        assert!(!session.complete_remote_fetch(1, text("old"), old));
        assert!(session.complete_remote_fetch(2, text("new"), new));
        assert_eq!(os.read_text().unwrap(), "new");
    }

    /// 别的远端有同样的内容，不影响提供给这一个。
    #[test]
    fn content_known_to_one_session_is_still_offered_to_another() {
        for fetched in [false, true] {
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let ((a, mut rx_a), (b, mut rx_b)) = (hub.register("A"), hub.register("B"));
            hub.set_sync_active(a, true);
            hub.set_sync_active(b, true);
            let hash = content_hash(b"T");
            hub.on_focus_change(a, true, Instant::now());
            hub.on_remote_offer(a, 1, vec![ClipboardFormat::Text], Some(hash.clone()));
            if fetched {
                hub.on_focus_change(a, false, Instant::now());
                assert!(hub.complete_remote_fetch(a, 1, ClipboardPayload::Text("T".into()), hash));
            }
            while rx_a.try_recv().is_ok() {}
            os.set_text("T", TEXT);
            hub.on_focus_change(b, true, Instant::now());
            assert!(local_offer(&mut rx_b).is_some(), "fetched {fetched}");
            hub.on_focus_change(a, true, Instant::now());
            assert!(local_offer(&mut rx_a).is_none(), "fetched {fetched}");
        }
    }

    /// 图文混合时文字相同、图片不同的两份内容。
    #[test]
    fn mixed_copies_with_the_same_text_still_sync_later() {
        let mixed = FormatFlags { has_image: true, ..TEXT };
        let formats = || vec![ClipboardFormat::Image, ClipboardFormat::Text];
        let hash = || Some(content_hash(b"T"));
        for later in [false, true] {
            // 主控端：远端先复制，本机后复制
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let (id, mut rx) = hub.register("A");
            hub.set_sync_active(id, true);
            hub.on_focus_change(id, true, Instant::now());
            hub.on_remote_offer(id, 1, formats(), hash());
            if later {
                age_controller(&hub);
            }
            os.set_text("T", mixed);
            hub.poll_local();
            assert_eq!(local_offer(&mut rx).is_some(), later);

            // 主控端：远端复制了图文，本机后来单独复制其中的文字
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let (id, mut rx) = hub.register("A");
            hub.set_sync_active(id, true);
            hub.on_focus_change(id, true, Instant::now());
            hub.on_remote_offer(id, 1, formats(), hash());
            if later {
                os.set_text("T", mixed);
                hub.poll_local();
                age_controller(&hub);
            }
            os.set_text("T", TEXT);
            hub.poll_local();
            assert_eq!(local_offer(&mut rx).is_some(), later);

            // 主控端：本机先复制，远端后复制
            let os = FakePasteboard::new();
            let hub = ControllerHub::new(os.clone(), Duration::ZERO);
            let (id, mut rx) = hub.register("A");
            hub.set_sync_active(id, true);
            hub.on_focus_change(id, true, Instant::now());
            os.set_text("T", mixed);
            hub.poll_local();
            assert!(local_offer(&mut rx).is_some());
            if later {
                age_controller(&hub);
            }
            hub.on_remote_offer(id, 1, formats(), hash());
            hub.on_focus_change(id, false, Instant::now());
            assert_eq!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { .. })), later);

            // 被控端：对方先复制，本机后复制
            let os = FakePasteboard::new();
            let (session, inner, mut rx) = host(&os);
            session.set_enabled(true);
            session.set_remote_offer(1, formats(), hash());
            assert!(session.complete_remote_fetch(1, ClipboardPayload::ImagePng(vec![1]), content_hash(&[1])));
            while rx.try_recv().is_ok() {}
            if later {
                age_host(&inner);
            }
            os.set_text("T", mixed);
            inner.poll_once();
            assert_eq!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })), later);

            // 被控端：对方复制了图文，本机后来单独复制其中的文字
            let os = FakePasteboard::new();
            let (session, inner, mut rx) = host(&os);
            session.set_enabled(true);
            session.set_remote_offer(1, formats(), hash());
            if later {
                os.set_text("T", mixed);
                inner.poll_once();
                age_host(&inner);
            }
            while rx.try_recv().is_ok() {}
            session.complete_remote_fetch(1, ClipboardPayload::ImagePng(vec![1]), content_hash(&[1]));
            os.set_text("T", TEXT);
            inner.poll_once();
            assert_eq!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })), later);

            // 被控端：本机先复制，对方后复制
            let os = FakePasteboard::new();
            let (session, inner, mut rx) = host(&os);
            session.set_enabled(true);
            os.set_text("T", mixed);
            inner.poll_once();
            assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })));
            if later {
                age_host(&inner);
            }
            session.set_remote_offer(1, formats(), hash());
            assert_eq!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { .. })), later);
        }
    }

    fn long_ago() -> Instant {
        Instant::now().checked_sub(MIXED_ECHO).unwrap()
    }

    fn age_controller(hub: &ControllerHub) {
        let mut st = hub.state.lock().unwrap();
        if let Some(seen) = st.local.as_mut().and_then(|l| l.seen.as_mut()) {
            seen.at = long_ago();
        }
        for slot in st.sessions.values_mut() {
            if let Some(remote) = &mut slot.remote_hash {
                remote.at = long_ago();
            }
        }
    }

    fn age_host(inner: &HostInner) {
        let mut st = inner.state.lock().unwrap();
        if let Some(local) = &mut st.local_hash {
            local.1.at = long_ago();
        }
        if let Some(remote) = &mut st.remote_hash {
            remote.at = long_ago();
        }
    }

    /// 复制的程序先清空、再写入，中间正好被看到。
    #[test]
    fn a_copy_seen_halfway_is_not_lost() {
        let fill = |os: &FakePasteboard| {
            let mut d = os.0.lock().unwrap();
            d.text = Some("late".into());
            d.flags = TEXT;
        };

        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, true, Instant::now());
        hub.on_remote_offer(id, 1, vec![ClipboardFormat::Text], Some(content_hash(b"remote")));
        os.set_text("", FormatFlags::default());
        hub.poll_local();
        assert_eq!(hub.next_look(), SETTLE);
        // 这时离开窗口也不能用远端的旧内容盖掉
        hub.on_focus_change(id, false, Instant::now());
        assert!(rx.try_recv().is_err());
        fill(&os);
        hub.on_focus_change(id, true, Instant::now());
        assert!(local_offer(&mut rx).is_some());
        assert_eq!(hub.next_look(), POLL_INTERVAL);

        let os = FakePasteboard::new();
        let (session, inner, mut rx) = host(&os);
        session.set_enabled(true);
        os.set_text("", FormatFlags::default());
        assert_eq!(inner.poll_once(), SETTLE);
        assert!(rx.try_recv().is_err());
        fill(&os);
        assert_eq!(inner.poll_once(), POLL_INTERVAL);
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })));
    }

    /// 等待期间剪贴板又被换成 GGYC 写入的内容时，不能一直等下去。
    #[test]
    fn settling_ends_when_ggyc_content_takes_over() {
        let internal = FormatFlags { internal: true, ..TEXT };
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::from_secs(9));
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        os.set_text("half", TEXT);
        hub.poll_local();
        assert_eq!(hub.next_look(), SETTLE);
        os.set_text("synced", internal);
        hub.poll_local();
        assert_eq!(hub.next_look(), POLL_INTERVAL);
        hub.on_focus_change(id, true, Instant::now());
        hub.on_remote_offer(id, 1, vec![ClipboardFormat::Text], Some(content_hash(b"remote")));
        hub.on_focus_change(id, false, Instant::now());
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::FetchRequested { .. })));

        let os = FakePasteboard::new();
        let (session, inner, mut rx) = host(&os);
        session.set_enabled(true);
        os.set_text("", FormatFlags::default());
        assert_eq!(inner.poll_once(), SETTLE);
        session.set_remote_offer(1, vec![ClipboardFormat::Text], Some(content_hash(b"remote")));
        assert!(rx.try_recv().is_err());
        os.set_text("synced", internal);
        assert_eq!(inner.poll_once(), POLL_INTERVAL);
        session.set_remote_offer(2, vec![ClipboardFormat::Text], Some(content_hash(b"remote 2")));
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::FetchRequested { remote_seq: 2, .. })));
    }

    /// 先写文字、后写其他格式或敏感标记的程序：写完之前不能提供。
    #[test]
    fn a_copy_is_offered_only_after_it_settles() {
        let wait = Duration::from_millis(20);
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), wait);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, true, Instant::now());
        os.set_text("secret", TEXT);
        hub.poll_local();
        assert!(rx.try_recv().is_err());
        os.0.lock().unwrap().flags.excluded = true;
        std::thread::sleep(wait);
        hub.poll_local();
        assert!(rx.try_recv().is_err());
        os.set_text("plain", TEXT);
        hub.poll_local();
        std::thread::sleep(wait);
        hub.poll_local();
        assert!(local_offer(&mut rx).is_some());
    }

    #[test]
    fn the_first_offer_is_not_repeated() {
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, true, Instant::now());
        os.set_text("x", TEXT);
        hub.poll_local();
        assert!(local_offer(&mut rx).is_some());
        assert!(hub.initial_offer(id).is_none());
    }

    #[test]
    fn a_local_copy_right_after_leaving_the_window_is_not_overwritten() {
        let os = FakePasteboard::new();
        let hub = ControllerHub::new(os.clone(), Duration::ZERO);
        let (id, mut rx) = hub.register("A");
        hub.set_sync_active(id, true);
        hub.on_focus_change(id, true, Instant::now());
        hub.on_focus_change(id, false, Instant::now());
        os.set_text("mine", TEXT);
        // 轮询前后都不能取
        hub.on_remote_offer(id, 1, vec![ClipboardFormat::Text], Some(content_hash(b"x")));
        assert!(rx.try_recv().is_err());
        hub.poll_local();
        hub.on_remote_offer(id, 2, vec![ClipboardFormat::Text], Some(content_hash(b"y")));
        assert!(rx.try_recv().is_err());
    }

    fn host(os: &Arc<FakePasteboard>) -> (MacHostClipboardSession, Arc<HostInner>, mpsc::Receiver<HostClipboardEvent>) {
        let (inner, rx) = MacHostClipboardSession::with_os(os.clone(), Duration::ZERO);
        let host = MacHostClipboardSession {
            inner: inner.clone(),
            rx: None,
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
        };
        (host, inner, rx)
    }

    #[test]
    fn copies_made_while_sync_is_off_are_never_offered() {
        let os = FakePasteboard::new();
        let (host, inner, mut rx) = host(&os);
        os.set_text("before", TEXT);
        inner.poll_once();
        host.set_enabled(true);
        inner.poll_once();
        assert!(rx.try_recv().is_err());
        host.set_enabled(false);
        os.set_text("private", TEXT);
        inner.poll_once();
        host.set_enabled(true);
        inner.poll_once();
        assert!(rx.try_recv().is_err());
        os.set_text("public", TEXT);
        // 重复打开不能吞掉刚复制的内容
        host.set_enabled(true);
        inner.poll_once();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })));
    }

    #[test]
    fn host_pauses_on_lock_skips_excluded_and_prevents_echo() {
        let os = FakePasteboard::new();
        let (inner, mut rx) = MacHostClipboardSession::with_os(os.clone(), Duration::ZERO);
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
