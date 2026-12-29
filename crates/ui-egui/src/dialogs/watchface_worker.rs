//! One native watchface render at a time across all of this application's windows.
//! A result receiver lives with its consumer. Only the app owns the actual worker.
use std::thread::{Builder, JoinHandle};

#[derive(Default)]
pub(crate) struct WatchfaceWorker(Option<JoinHandle<()>>);

impl WatchfaceWorker {
    pub(crate) fn reap(&mut self) {
        if self.0.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(done) = self.0.take()
        {
            // Never wait for an active render. A panic disconnects the private result channel.
            let _ = done.join();
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.0.is_some()
    }

    /// A busy slot refuses the job without changing the current setup or worker.
    pub(crate) fn start(&mut self, builder: Builder, task: impl FnOnce() + Send + 'static) -> std::io::Result<bool> {
        self.reap();
        if self.busy() {
            return Ok(false);
        }
        self.0 = Some(builder.spawn(task)?);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn closing_and_reopening_or_reassigning_cannot_overlap_a_preview() {
        let mut slot = WatchfaceWorker::default();
        let (release, wait) = mpsc::channel();
        let (send, old_receiver) = mpsc::channel();
        let (done, discarded) = mpsc::channel();
        assert!(
            slot.start(Builder::new(), move || {
                if wait.recv().is_ok() {
                    let _ = done.send(send.send(()).is_err());
                }
            })
            .unwrap()
        );
        // Closing Setup or assigning a new pair drops the private result receiver.
        drop(old_receiver);
        for _ in 0..3 {
            assert!(!slot.start(Builder::new(), || {}).unwrap());
        }
        release.send(()).unwrap();
        assert!(discarded.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn receiving_a_reply_does_not_permit_export_until_the_worker_exits() {
        let mut slot = WatchfaceWorker::default();
        let (result, receive) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        assert!(
            slot.start(Builder::new(), move || {
                let _ = result.send(());
                let _ = wait.recv();
            })
            .unwrap()
        );
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!slot.start(Builder::new(), || {}).unwrap());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (done, exported) = mpsc::channel();
        loop {
            let done = done.clone();
            if slot
                .start(Builder::new(), move || {
                    let _ = done.send(());
                })
                .unwrap()
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        exported.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
