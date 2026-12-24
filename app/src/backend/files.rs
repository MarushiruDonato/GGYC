//! 文件传输窗口用到的会话：每台设备一个，和远程画面互不影响。

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use parking_lot::Mutex;

use super::{Backend, signal_endpoint};
use crate::files::link::{self, Env, FileSession};

/// 关窗或退出时最多等这么久，把进度存好。
const CLOSE_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct FileSessions {
    open: Mutex<HashMap<String, Arc<FileSession>>>,
    /// 会话工具条上点了“文件传输”、等界面开窗的设备
    requested: Mutex<Vec<String>>,
}

impl Backend {
    fn files_state(&self, device_id: &str) -> PathBuf {
        self.store.dir().join("files").join(format!("{device_id}.json"))
    }

    /// 打开和一台设备的文件传输，已经开着时返回原来的。
    pub fn open_files(&self, device_id: &str) -> Result<Arc<FileSession>> {
        let id: peerlink::EndpointId = device_id.parse().context("被控设备 ID 无效")?;
        self.store.paired_host(id)?;
        let mut open = self.files.open.lock();
        if let Some(session) = open.get(device_id) {
            return Ok(session.clone());
        }
        let lease = crate::host::SessionLease::default_name(&self.store);
        let env = Env {
            dial: {
                let (store, signal, snap) = (self.store.clone(), self.signal.clone(), self.snap.clone());
                let (paths, id_str) = (self.paths.clone(), device_id.to_owned());
                Box::new(move |sink| {
                    let (store, signal, paths, id_str) = (store.clone(), signal.clone(), paths.clone(), id_str.clone());
                    let hint = snap.lock().lan_hint(&id_str);
                    Box::pin(async move {
                        let (name, transport) = (peerlink::host_name(), stream_proto::file_transport_config());
                        let dial = peerlink::tunnel::connect_files(
                            &store, id, &name,
                            stream_proto::discovery::connect_files_candidate(&id_str, hint),
                            signal_endpoint(&signal, &store), transport.clone(), &sink,
                        );
                        // 正在看这台电脑的画面时线路已经通了，直接用
                        paths.connect(id, peerlink::path::Use::Files, transport, dial).await
                    })
                })
            },
            traffic: {
                let snap = self.snap.clone();
                Box::new(move || {
                    // 本机在看别人的画面；别的情况（本机被控、测速）看系统对象
                    crate::host::traffic(&lease, !snap.lock().active_sessions.is_empty())
                })
            },
            state_file: self.files_state(device_id),
        };
        let session = FileSession::open(self.rt.handle().clone(), env);
        open.insert(device_id.to_owned(), session.clone());
        Ok(session)
    }

    /// 关掉文件传输窗口：暂停并保存没传完的任务，断开连接。会等到存好为止，一般几十毫秒。
    pub fn close_files(&self, device_id: &str) {
        let session = self.files.open.lock().remove(device_id);
        self.close_sessions(session);
    }

    /// 退出程序前调用，同 [`Self::close_files`]，关掉全部。
    pub fn close_all_files(&self) {
        let sessions: Vec<_> = self.files.open.lock().drain().map(|(_, s)| s).collect();
        self.close_sessions(sessions);
    }

    fn close_sessions(&self, sessions: impl IntoIterator<Item = Arc<FileSession>>) {
        let closing: Vec<_> = sessions.into_iter().map(|s| self.rt.spawn(async move { s.close().await })).collect();
        if closing.is_empty() {
            return;
        }
        self.rt.block_on(async {
            let all = async {
                for one in closing {
                    let _ = one.await;
                }
            };
            if tokio::time::timeout(CLOSE_WAIT, all).await.is_err() {
                diag::warn!("files: saving progress timed out");
            }
        });
    }

    /// 正在传或在排队的任务数，正在复制也算一个。关窗、退出前提醒用。`device_id` 为空时算全部设备。
    pub fn unfinished_files(&self, device_id: Option<&str>) -> usize {
        let open = self.files.open.lock();
        open.iter().filter(|(id, _)| device_id.is_none_or(|d| d == *id)).map(|(_, s)| s.queue().snapshot().unfinished() + usize::from(s.copying())).sum()
    }

    /// 取消配对后：停掉任务，清掉本机上没下载完的部分和保存的进度。
    pub(super) fn forget_files(&self, device_id: &str) {
        let session = self.files.open.lock().remove(device_id);
        let state = self.files_state(device_id);
        self.rt.spawn(async move { link::forget(session, &state).await });
    }

    /// 从会话窗口里要求打开文件传输。
    pub(crate) fn request_files(&self, device_id: &str) {
        self.files.requested.lock().push(device_id.to_owned());
        self.bump();
    }

    /// 界面取走要打开文件传输窗口的设备。
    pub fn take_files_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.files.requested.lock())
    }

    /// 本机的常用位置。
    pub fn local_places(&self) -> impl Future<Output = file_transfer::Places> + use<> {
        let task = self.rt.spawn_blocking(file_transfer::fs::places);
        async move { task.await.expect("listing places never panics") }
    }

    /// 列出本机的目录。
    pub fn local_list(&self, path: String) -> impl Future<Output = link::Reply<file_transfer::fs::Tree>> + use<> {
        link::local(self.rt.handle(), move || file_transfer::fs::listing(&file_transfer::fs::abs_path(&path)?))
    }

    /// 在本机新建文件夹，返回它的路径。
    pub fn local_mkdir(&self, parent: String, name: String) -> impl Future<Output = link::Reply<String>> + use<> {
        link::local(self.rt.handle(), move || {
            file_transfer::fs::mkdir(&file_transfer::fs::abs_path(&parent)?, &name).map(|p| p.to_string_lossy().into_owned())
        })
    }

    pub fn local_rename(&self, dir: String, name: String, to: String) -> impl Future<Output = link::Reply<()>> + Send + use<> {
        link::local(self.rt.handle(), move || file_transfer::fs::rename(&file_transfer::fs::abs_path(&dir)?, &name, &to))
    }

    /// 永久删除本机的文件和文件夹。
    pub fn local_remove(&self, dir: String, names: Vec<String>) -> impl Future<Output = link::Reply<file_transfer::Outcome>> + Send + use<> {
        link::local(self.rt.handle(), move || Ok(file_transfer::fs::remove(&file_transfer::fs::abs_path(&dir)?, &names)))
    }
}
