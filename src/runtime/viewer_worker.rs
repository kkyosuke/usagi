//! Each Home viewer has its own resident worker, one pending request and one
//! completion. Replacing or cancelling a request never waits for viewer IO.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

struct State<Job, Completion> {
    generation: u64,
    pending: Option<Job>,
    completed: Option<Completion>,
    stopped: bool,
}

struct Shared<Job, Completion> {
    state: Mutex<State<Job, Completion>>,
    signal: Condvar,
}

impl<Job, Completion> Shared<Job, Completion> {
    fn lock(&self) -> MutexGuard<'_, State<Job, Completion>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn next_job(&self) -> Option<(Job, u64)> {
        let mut state = self
            .signal
            .wait_while(self.lock(), |state| {
                state.pending.is_none() && !state.stopped
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Drop clears the pending job when it sets stopped.
        state.pending.take().map(|job| (job, state.generation))
    }
}

pub(super) struct ViewerWorker<Job, Completion> {
    shared: Arc<Shared<Job, Completion>>,
    handle: Option<JoinHandle<()>>,
}

impl<Job: Send + 'static, Completion: Send + 'static> ViewerWorker<Job, Completion> {
    pub(super) fn spawn(mut run: impl FnMut(Job) -> Completion + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                pending: None,
                completed: None,
                stopped: false,
            }),
            signal: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            while let Some((job, generation)) = worker.next_job() {
                // A request or cancellation during IO invalidates this generation.
                let result = run(job);
                let mut state = worker.lock();
                if state.generation == generation && !state.stopped {
                    state.completed = Some(result);
                }
            }
        });
        Self {
            shared,
            handle: Some(handle),
        }
    }

    fn replace(&self, pending: Option<Job>) {
        let mut state = self.shared.lock();
        state.generation = state.generation.wrapping_add(1);
        state.pending = pending;
        state.completed = None;
    }

    pub(super) fn request(&self, job: Job) {
        self.replace(Some(job));
        self.shared.signal.notify_one();
    }

    pub(super) fn cancel(&self) {
        self.replace(None);
    }

    pub(super) fn take(&self) -> Option<Completion> {
        self.shared.lock().completed.take()
    }

    #[cfg(test)]
    pub(super) fn wait_ready(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while self.shared.lock().completed.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "viewer worker did not complete"
            );
            std::thread::yield_now();
        }
    }
}

impl<Job, Completion> Drop for ViewerWorker<Job, Completion> {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stopped = true;
            state.pending = None;
            state.completed = None;
        }
        self.shared.signal.notify_one();
        let handle = self
            .handle
            .take()
            .expect("worker handle is present until drop");
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::ViewerWorker;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn cancellation_discards_pending_and_in_flight_results() {
        let timeout = Duration::from_secs(2);
        let (started, busy) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let worker = ViewerWorker::spawn(move |job| {
            started.send(()).unwrap();
            gate.recv_timeout(timeout).unwrap();
            job
        });

        for queued in [false, true] {
            // Disconnection proves both the pending job and the in-flight
            // result were dropped, without sending another request to flush them.
            let (job, discarded) = mpsc::channel::<()>();
            worker.request(job.clone());
            busy.recv_timeout(timeout).unwrap();
            if queued {
                worker.request(job.clone());
            }
            drop(job);
            worker.cancel();
            release.send(()).unwrap();
            assert_eq!(
                discarded.recv_timeout(timeout),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            assert!(worker.take().is_none());
            assert_eq!(busy.try_recv(), Err(mpsc::TryRecvError::Empty));
        }
    }
}
