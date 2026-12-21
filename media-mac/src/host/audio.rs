//! 订阅属于会话，不属于某一版视频管线。切分辨率可以复用订阅，静音后旧回调不能进入新通道。
use bytes::Bytes;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

#[derive(Default)]
struct State {
    generation: u64,
    tx: Option<mpsc::Sender<Bytes>>,
}

#[derive(Clone)]
pub(super) struct Audio {
    allowed: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
}

struct Subscription {
    audio: Audio,
    generation: u64,
}

impl Audio {
    pub(super) fn new(allowed: Arc<AtomicBool>) -> Self {
        Self {
            allowed,
            state: Default::default(),
        }
    }

    pub(super) fn subscribe(&self, tx: mpsc::Sender<Bytes>) -> Box<dyn Send> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1).max(1);
        state.tx = Some(tx);
        Box::new(Subscription {
            audio: self.clone(),
            generation: state.generation,
        })
    }

    // 返回 0 表示未订阅。队列拥堵时不阻塞 ScreenCaptureKit，不追发积压的声音。
    pub(super) fn packet(&self, generation: u64, data: &[u8]) -> u64 {
        if !self.allowed.load(Ordering::Acquire) {
            return 0;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tx) = state.tx.as_ref().filter(|tx| !tx.is_closed()) else {
            return 0;
        };
        if !data.is_empty() && generation == state.generation {
            // 限制为约 60 ms，避免刚恢复网络时把陈旧声音一并播放。
            if tx.max_capacity() - tx.capacity() < 6 {
                let _ = tx.try_send(Bytes::copy_from_slice(data));
            }
        }
        state.generation
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.audio.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation == self.generation {
            state.tx = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_resume_and_late_callbacks_obey_the_subscription() {
        let gate = Arc::new(AtomicBool::new(false));
        let audio = Audio::new(gate.clone());
        assert_eq!(audio.packet(0, &[]), 0);
        let (tx, mut first) = mpsc::channel(32);
        let old = audio.subscribe(tx);
        assert_eq!(audio.packet(0, &[]), 0);
        gate.store(true, Ordering::Release);
        let a = audio.packet(0, &[]);
        assert_ne!(a, 0);
        audio.packet(a, b"first");
        assert_eq!(first.try_recv().unwrap().as_ref(), b"first");
        gate.store(false, Ordering::Release);
        assert_eq!(audio.packet(a, b"local mute"), 0);
        assert!(first.try_recv().is_err());
        gate.store(true, Ordering::Release);
        let (tx, mut second) = mpsc::channel(32);
        let new = audio.subscribe(tx);
        let b = audio.packet(0, &[]);
        assert_ne!(a, b);
        drop(old);
        audio.packet(a, b"stale");
        assert!(second.try_recv().is_err());
        for _ in 0..32 {
            audio.packet(b, b"new");
        }
        assert_eq!(second.len(), 6);
        drop(new);
        assert_eq!(audio.packet(b, b"muted"), 0);
        assert!(second.is_closed());
        let (tx, rx) = mpsc::channel(1);
        let _guard = audio.subscribe(tx);
        drop(rx);
        assert_eq!(audio.packet(0, &[]), 0);
    }
}
