//! Serial, coalesced UI saves. Enqueue while holding the snapshot lock to keep
//! the same order as edits. Neither serialization nor disk I/O holds that lock.
use crate::state::UiState;
use anyhow::{Context, Result};
use std::{path::Path, sync::{Arc, Mutex, mpsc}};

pub(super) struct StateWriter {
    pending: Arc<Mutex<Option<UiState>>>,
    wake: mpsc::SyncSender<Option<mpsc::Sender<Result<()>>>>,
}

impl StateWriter {
    pub fn new(dir: &Path) -> Result<Self> {
        let dir = dir.to_owned();
        let pending = Arc::new(Mutex::new(None::<UiState>));
        let (wake, rx) = mpsc::sync_channel::<Option<mpsc::Sender<Result<()>>>>(1);
        let data = pending.clone();
        std::thread::Builder::new().name("ggyc-save-settings".into()).spawn(move || {
            while let Ok(flush) = rx.recv() {
                let next = data.lock().unwrap_or_else(|e| e.into_inner()).take();
                let result = if let Some(state) = next {
                    let result = state.save(&dir);
                    if let Err(err) = &result {
                        diag::warn!("gui: saving UI state failed: {err:#}");
                        data.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(state);
                    }
                    result
                } else { Ok(()) };
                if let Some(reply) = flush { let _ = reply.send(result); }
            }
        }).context("无法启动配置保存线程")?;
        Ok(Self { pending, wake })
    }

    pub fn save(&self, state: &UiState) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
        // A wake already pending also covers this newer snapshot.
        let _ = self.wake.try_send(None);
    }

    pub fn flush(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.wake.send(Some(tx)).context("配置保存线程已经退出")?;
        rx.recv().context("未收到保存结果")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_settings_coalesce_and_corrupt_files_are_preserved() {
        let dir = std::env::temp_dir().join(format!("ggyc-saves-{}", std::process::id()));
        let writer = StateWriter::new(&dir).unwrap();
        let mut ui = UiState::default();
        for i in 0..128 {
            ui.settings.idle_disconnect_mins = i;
            writer.save(&ui);
        }
        writer.flush().unwrap();
        assert_eq!(UiState::load(&dir).unwrap().settings.idle_disconnect_mins, 127);
        drop(writer);
        let path = UiState::file_path(&dir);
        std::fs::write(&path, b"{broken").unwrap();
        // 启动失败的提示要说得出是哪个文件
        let err = UiState::load(&dir).unwrap_err();
        assert!(format!("{err:#}").contains(&path.display().to_string()), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
