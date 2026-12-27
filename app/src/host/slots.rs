//! 正在连着本机的控制端：能不能再接一台、断开哪一台、给界面看的名单。
//!
//! 每个控制端是一路独立的会话（各自采集、编码、注入），所以可以几台同时控制。网络测试要独占带宽，
//! 有人在控制时不接，测试期间也不接别人。
use super::Accepted;
use crate::{
    backend::{Controller, HostStatus},
    state::now_unix_secs,
};
use peerlink::{EndpointId, Store, tunnel::Availability};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
};

/// 每路会话都要单独编码一份画面。老显卡的编码器同时只能开几路，再多也会互相抢带宽。
pub(crate) const MAX_CONTROLLERS: usize = 4;

const TESTING: &str = "对方电脑正在进行网络测试，请稍后再试";

fn full() -> String {
    format!("对方电脑已经有 {MAX_CONTROLLERS} 台设备在控制，请稍后再试")
}

struct Active {
    info: Controller,
    device: Option<EndpointId>,
    conn: quinn::Connection,
    /// 同一台设备又连了一路进来，这一路正在收尾，不再占名额
    replaced: bool,
    _lease: SessionLease,
}

impl Active {
    /// 占着名额，而且不是 `device` 自己（没配对的传 `None`，全部算别人）。
    fn takes_slot_from(&self, device: Option<EndpointId>) -> bool {
        !self.replaced && (device.is_none() || self.device != device)
    }
}

pub(crate) struct Slots {
    active: Mutex<Vec<Active>>,
    /// 和本机其他被控端约定用的名字，见 [`SessionLease`]
    lease: String,
}

impl Slots {
    pub fn new(lease: String) -> Self {
        Self { active: Mutex::default(), lease }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Active>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// 正在网络测试：别人来测本机，或本机的任何一个进程在往外测。
    pub fn testing(&self) -> bool {
        SessionLease::testing(&self.lease)
    }

    /// 传文件该用多快：测速时停下，本机有画面在传（不管哪个进程）时让路。
    pub fn traffic(&self) -> stream_proto::courtesy::Mode {
        traffic(&self.lease, !self.is_empty())
    }

    /// 还能不能再接 `device`（没配对的传 `None`）。已经连着的设备重连时顶掉自己的旧会话，不受名额限制。
    pub fn check(&self, device: Option<EndpointId>) -> Result<(), String> {
        self.room(&self.lock(), device)
    }

    fn room(&self, active: &[Active], device: Option<EndpointId>) -> Result<(), String> {
        if self.testing() {
            return Err(TESTING.into());
        }
        let others = active.iter().filter(|a| a.takes_slot_from(device)).count();
        if others >= MAX_CONTROLLERS { Err(full()) } else { Ok(()) }
    }

    /// 已配对的 `device` 来查询或连接时的答复。和 [`Self::check`] 一样不算它自己；
    /// `negotiating` 是正在打洞的设备，其中已经连着的是在重连，不多占名额。
    pub fn availability(&self, device: EndpointId, negotiating: impl Iterator<Item = EndpointId>) -> Availability {
        if self.testing() {
            return Availability::Testing;
        }
        let active = self.lock();
        let taken = active.iter().filter(|a| a.takes_slot_from(Some(device))).count();
        let joining: HashSet<_> = negotiating
            .filter(|id| *id != device && !active.iter().any(|a| !a.replaced && a.device == Some(*id)))
            .collect();
        if taken + joining.len() >= MAX_CONTROLLERS { Availability::Busy } else { Availability::Available }
    }

    /// 登记一个控制端，返回的凭据丢弃时注销。检查和登记在同一把锁里，不会超出名额。
    pub fn admit(self: &Arc<Self>, accepted: &Accepted) -> Result<SlotGuard, String> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let is_probe = accepted.opened.is_probe();
        let (chain, platform) = match &accepted.opened.hello {
            stream_proto::ControlMessage::Hello { chain, capabilities, .. } => {
                (chain.clone(), peerlink::Platform::parse(&capabilities.platform))
            }
            _ => (Vec::new(), None),
        };
        let mut active = self.lock();
        let lease = if is_probe {
            SessionLease::test(&self.lease)?
        } else {
            self.room(&active, accepted.peer_id)?;
            SessionLease::session(&self.lease)?
        };
        if let Some(device) = accepted.peer_id {
            for old in active.iter_mut().filter(|a| a.device == Some(device) && !a.replaced) {
                diag::log!("host: {} connected again, closing its previous session", accepted.peer);
                old.replaced = true;
                old.conn.close(0u32.into(), &stream_proto::host_ended_reason("replaced"));
            }
        }
        // 界面和系统服务各有一个被控端，编号里带上进程号，两边的名单合在一起也不会重
        let id = u64::from(std::process::id()) << 32 | u64::from(NEXT.fetch_add(1, Ordering::Relaxed));
        active.push(Active {
            info: Controller {
                id,
                peer: accepted.peer.clone(),
                since_unix: now_unix_secs(),
                is_probe,
                chain,
                peer_id: accepted.peer_id.map(|id| id.to_string()),
                peer_platform: platform,
            },
            device: accepted.peer_id,
            conn: accepted.conn.clone(),
            replaced: false,
            _lease: lease,
        });
        Ok(SlotGuard { slots: self.clone(), id })
    }

    /// 断开指定的一台，`None` 是全部。
    pub fn disconnect(&self, id: Option<u64>, why: &str) {
        for a in self.lock().iter().filter(|a| id.is_none_or(|id| a.info.id == id)) {
            a.conn.close(0u32.into(), &stream_proto::host_ended_reason(why));
        }
    }

    pub fn status(&self, lan_addr: &str, p2p_online: bool) -> HostStatus {
        let sessions: Vec<_> = self.lock().iter().filter(|a| !a.replaced).map(|a| a.info.clone()).collect();
        let lan_addr = lan_addr.to_owned();
        if sessions.is_empty() {
            HostStatus::Listening { lan_addr, p2p_online }
        } else {
            HostStatus::Controlled { sessions, p2p_online, lan_addr }
        }
    }
}

/// 见 [`Slots::traffic`]。`streaming` 是调用方自己知道的画面，另外再看本机别的进程。
pub(crate) fn traffic(lease: &str, streaming: bool) -> stream_proto::courtesy::Mode {
    use stream_proto::courtesy::Mode;
    #[cfg(target_os = "windows")]
    let streaming = streaming || SessionLease::exists(lease);
    #[cfg(target_os = "macos")]
    let streaming = streaming || SessionLease::busy(lease);
    if SessionLease::testing(lease) { Mode::Hold } else if streaming { Mode::Yield } else { Mode::Free }
}

/// 一个控制端占着的名额。
pub(crate) struct SlotGuard {
    slots: Arc<Slots>,
    id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.slots.lock().retain(|a| a.info.id != self.id);
    }
}

// 界面、系统服务和命令行各有自己的被控端，互相看不到对方的名单，靠系统对象约定：
// 会话之间可以共存，网络测试（本机往外测、或别人来测）和它们互斥。进程崩溃时系统会自动释放。

/// 会话各自打开同一个具名对象；测试另占一个，并要求没有会话。两边都是先占自己的、再看对方的，
/// 所以同时开始时至少有一边会退让。
#[cfg(target_os = "windows")]
pub(crate) struct SessionLease {
    /// 对象由另一个权限更高的进程创建、打不开时为空（它在，约定就成立）
    _handle: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(target_os = "windows")]
impl SessionLease {
    pub(crate) fn default_name(_: &Store) -> String {
        r"Global\GGYC.Host.Active".into()
    }

    fn test_name(name: &str) -> String {
        format!("{name}.Test")
    }

    pub fn session(name: &str) -> Result<Self, String> {
        let (handle, _) = Self::open_or_create(name);
        if Self::exists(&Self::test_name(name)) { Err(TESTING.into()) } else { Ok(Self { _handle: handle }) }
    }

    pub fn test(name: &str) -> Result<Self, String> {
        let (handle, created) = Self::open_or_create(&Self::test_name(name));
        if !created || Self::exists(name) {
            return Err("对方电脑正在被控制或测速，请稍后再试".into());
        }
        Ok(Self { _handle: handle })
    }

    pub fn testing(name: &str) -> bool {
        Self::exists(&Self::test_name(name))
    }

    pub(crate) fn exists(name: &str) -> bool {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError},
            System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
        };
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let handle = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            CloseHandle(handle);
            true
        }
    }

    /// 返回句柄，以及是不是由这次调用新建的。
    fn open_or_create(name: &str) -> (Option<std::os::windows::io::OwnedHandle>, bool) {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LocalFree},
            Security::{
                Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
                SECURITY_ATTRIBUTES,
            },
            System::Threading::{CreateMutexExW, SYNCHRONIZATION_SYNCHRONIZE},
        };
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
        // 服务以 SYSTEM 运行、界面是普通用户。只放开“持有句柄”的权限，谁先创建都能让另一边也占住它。
        let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x100000;;;AU)");
        unsafe {
            let mut sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: 0,
            };
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(), SDDL_REVISION_1, &mut sa.lpSecurityDescriptor, std::ptr::null_mut(),
            );
            let handle = CreateMutexExW(&sa, wide(name).as_ptr(), 0, SYNCHRONIZATION_SYNCHRONIZE);
            let created = !handle.is_null() && GetLastError() != ERROR_ALREADY_EXISTS;
            LocalFree(sa.lpSecurityDescriptor);
            let handle = (!handle.is_null()).then(|| std::os::windows::io::OwnedHandle::from_raw_handle(handle));
            (handle, created)
        }
    }
}

/// 界面和命令行共用当前用户的数据目录：会话持有共享文件锁，测试持有独占锁。文件在断开后保留。
#[cfg(target_os = "macos")]
pub(crate) struct SessionLease {
    _file: std::fs::File,
}

#[cfg(target_os = "macos")]
impl SessionLease {
    pub(crate) fn default_name(store: &Store) -> String {
        store.dir().join("host-session.lock").to_string_lossy().into_owned()
    }

    fn open(path: &str) -> Result<std::fs::File, String> {
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(|e| e.to_string())
    }

    pub fn session(path: &str) -> Result<Self, String> {
        let file = Self::open(path)?;
        file.try_lock_shared().map_err(|_| TESTING.to_string())?;
        Ok(Self { _file: file })
    }

    pub fn test(path: &str) -> Result<Self, String> {
        let file = Self::open(path)?;
        file.try_lock().map_err(|_| "对方电脑正在被控制或测速，请稍后再试".to_string())?;
        Ok(Self { _file: file })
    }

    pub fn testing(path: &str) -> bool {
        Self::held(path).is_none_or(|kind| kind == libc::F_WRLCK)
    }

    pub(crate) fn busy(path: &str) -> bool {
        Self::held(path).is_none_or(|kind| kind != libc::F_UNLCK)
    }

    /// 现在是哪种锁：没有、共享（会话）或独占（测试），查不到时为 `None`。
    /// 只查询，不去试着加锁：传文件时每 100 毫秒查一次，试锁会让恰好这时连入的会话被拒绝。
    fn held(path: &str) -> Option<libc::c_short> {
        use std::os::fd::AsRawFd;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) => return (e.kind() == std::io::ErrorKind::NotFound).then_some(libc::F_UNLCK),
        };
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        let ok = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) } == 0;
        ok.then_some(lock.l_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_share_the_machine_but_a_link_test_needs_it_alone() {
        #[cfg(target_os = "windows")]
        let name = format!(r"Local\GGYC.Test.{}", std::process::id());
        #[cfg(target_os = "macos")]
        let name = std::env::temp_dir().join(format!("ggyc-lease-{}", std::process::id())).to_string_lossy().into_owned();
        assert!(!SessionLease::testing(&name));
        let first = SessionLease::session(&name).unwrap();
        let second = SessionLease::session(&name).unwrap();
        assert!(SessionLease::test(&name).is_err());
        drop(first);
        assert!(SessionLease::test(&name).is_err());
        assert!(!SessionLease::testing(&name));
        drop(second);
        let test = SessionLease::test(&name).unwrap();
        assert!(SessionLease::testing(&name));
        assert!(SessionLease::session(&name).is_err());
        assert!(SessionLease::test(&name).is_err());
        drop(test);
        assert!(SessionLease::session(&name).is_ok());
        #[cfg(target_os = "macos")]
        {
            use stream_proto::courtesy::Mode;
            assert_eq!(traffic(&name, false), Mode::Free);
            let s = SessionLease::session(&name).unwrap();
            assert_eq!(traffic(&name, false), Mode::Yield);
            drop(s);
            let t = SessionLease::test(&name).unwrap();
            assert_eq!(traffic(&name, false), Mode::Hold);
            drop(t);
            // 一直查询也不会挡住会话和测试
            let stop = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            traffic(&name, false);
                        }
                    });
                }
                // 同时在跑的别的测试启动子进程时，子进程会短暂带着这个文件，那一小段时间里都会被拒绝。
                // 所以分成 50 批，看是不是到处都有拒绝
                let refused = (0..50)
                    .filter(|_| {
                        (0..100)
                            .filter(|_| SessionLease::session(&name).is_err() || SessionLease::test(&name).is_err())
                            .count() > 0
                    })
                    .count();
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                assert!(refused < 25, "refused in {refused} of 50 batches");
            });
            std::fs::remove_file(name).unwrap();
        }
    }
}
