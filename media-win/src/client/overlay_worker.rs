//! Coalesce redraws before waking the worker. Queued work is bounded even if a
//! slow driver holds up a paint. The window thread presents the finished bitmaps.
use parking_lot::{Condvar, Mutex};
use std::{sync::Arc, thread::JoinHandle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RenderJob {
    Toolbar,
    Stats,
}

#[derive(Default)]
struct Dirty {
    toolbar: bool,
    stats: bool,
    stop: bool,
}

#[derive(Default)]
struct Pending {
    jobs: Mutex<Dirty>,
    ready: Condvar,
}

pub(super) struct OverlayWorker {
    pending: Arc<Pending>,
    thread: Option<JoinHandle<()>>,
}

impl OverlayWorker {
    pub(super) fn start(
        mut paint: impl FnMut(RenderJob) + Send + 'static,
    ) -> std::io::Result<Self> {
        let pending = Arc::new(Pending::default());
        let worker = pending.clone();
        let thread = std::thread::Builder::new()
            .name("ggyc-overlay-render".into())
            .spawn(move || {
                loop {
                    let (toolbar, stats) = {
                        let mut jobs = worker.jobs.lock();
                        while !jobs.stop && !jobs.toolbar && !jobs.stats {
                            worker.ready.wait(&mut jobs);
                        }
                        if jobs.stop {
                            return;
                        }
                        (
                            std::mem::take(&mut jobs.toolbar),
                            std::mem::take(&mut jobs.stats),
                        )
                    };
                    if toolbar {
                        paint(RenderJob::Toolbar);
                    }
                    if stats {
                        paint(RenderJob::Stats);
                    }
                }
            })?;
        Ok(Self {
            pending,
            thread: Some(thread),
        })
    }

    pub(super) fn request(&self, job: RenderJob) {
        let mut jobs = self.pending.jobs.lock();
        let dirty = match job {
            RenderJob::Toolbar => &mut jobs.toolbar,
            RenderJob::Stats => &mut jobs.stats,
        };
        if !*dirty {
            *dirty = true;
            self.pending.ready.notify_one();
        }
    }
}

impl Drop for OverlayWorker {
    fn drop(&mut self) {
        self.pending.jobs.lock().stop = true;
        self.pending.ready.notify_one();
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn redraws_are_coalesced_and_shutdown_joins_the_worker() {
        let (send, received) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let mut first = true;
        let worker = OverlayWorker::start(move |job| {
            send.send(job).unwrap();
            if first {
                first = false;
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })
        .unwrap();
        worker.request(RenderJob::Toolbar);
        let next = || received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(next(), RenderJob::Toolbar);
        for _ in 0..10_000 {
            worker.request(RenderJob::Toolbar);
            worker.request(RenderJob::Stats);
        }
        resume.send(()).unwrap();
        assert_eq!(next(), RenderJob::Toolbar);
        assert_eq!(next(), RenderJob::Stats);
        drop(worker);
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
