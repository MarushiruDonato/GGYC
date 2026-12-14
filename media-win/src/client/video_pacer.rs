//! Pacing is strictly scoped to one decoder pipeline. Stop and join the worker
//! before dismantling its chain so it cannot submit work to a newer decoder.
use super::*;

pub(super) type Pending = Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>;

/// 等着准点送去解码的一帧（均衡、流畅模式，见 `stream_client::playout`）。
pub(super) struct PacedFrame {
    pub(super) appsrc: gst_app::AppSrc,
    pub(super) buf: gst::Buffer,
    pub(super) pts_ns: u64,
    pub(super) frame_id: u32,
    pub(super) capture_ts_us: u64,
    pub(super) due: Option<Instant>,
}

pub(super) fn push_paced(pending: &Pending, job: PacedFrame) -> bool {
    // The decoder can deliver a sample before push_buffer returns.
    pending.lock()
        .insert(job.pts_ns, (job.frame_id, job.capture_ts_us, Instant::now()));
    if let Err(err) = job.appsrc.push_buffer(job.buf) {
        pending.lock().remove(&job.pts_ns);
        diag::warn!("win-client: failed to submit frame {}: {err:?}", job.frame_id);
        return false;
    }
    true
}

pub(super) struct VideoPacer {
    tx: Option<std::sync::mpsc::SyncSender<PacedFrame>>,
    worker: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}

impl VideoPacer {
    pub(super) fn start(pending: Pending) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PacedFrame>(128);
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (cancel, error) = (stop.clone(), failed.clone());
        let worker = std::thread::Builder::new().name("ggyc-video-pacer".into()).spawn(move || {
            let (mut sent, mut late, mut max_late_ms) = (0u64, 0u64, 0.0f64);
            for job in rx {
                if let Some(due) = job.due {
                    while let Some(delay) = due.checked_duration_since(Instant::now()) {
                        if cancel.load(Ordering::Acquire) { return; }
                        std::thread::park_timeout(delay);
                    }
                    let late_ms = due.elapsed().as_secs_f64() * 1000.0;
                    late += u64::from(late_ms > 2.0);
                    max_late_ms = max_late_ms.max(late_ms);
                }
                if cancel.load(Ordering::Acquire) { break; }
                if !push_paced(&pending, job) {
                    error.store(true, Ordering::Release);
                    break;
                }
                sent += 1;
            }
            diag::log!("win-client: video pacer sent={sent} late_over_2ms={late} max_late_ms={max_late_ms:.1}");
        }).context("无法创建视频节拍线程")?;
        Ok(Self { tx: Some(tx), worker: Some(worker), stop, failed })
    }

    pub(super) fn submit(&self, frame: PacedFrame) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.try_send(frame).is_ok())
    }

    pub(super) fn failed(&self) -> bool { self.failed.load(Ordering::Acquire) }
}

impl Drop for VideoPacer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(due: Option<Instant>) -> PacedFrame {
        gst::init().unwrap();
        PacedFrame {
            appsrc: gst_app::AppSrc::builder().build(), buf: gst::Buffer::new(),
            pts_ns: 123, frame_id: 1, capture_ts_us: 1, due,
        }
    }

    #[test]
    fn reset_interrupts_sleep_and_discards_queued_frames() {
        let pending = Pending::default();
        let pacer = VideoPacer::start(pending.clone()).unwrap();
        for _ in 0..4 {
            assert!(pacer.submit(job(Some(Instant::now() + Duration::from_secs(4)))));
        }
        std::thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        drop(pacer);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(pending.lock().is_empty());
    }

    #[test]
    fn failed_push_is_not_counted_as_decoder_backlog() {
        let pending = Pending::default();
        let frame = job(None);
        let _ = frame.appsrc.end_of_stream();
        assert!(!push_paced(&pending, frame));
        assert!(pending.lock().is_empty());
    }
}
