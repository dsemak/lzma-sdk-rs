//! The threads that code the blocks.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

use crate::error::{Error, Result};

use super::queue::Shared;

/// The workers of one queue. Dropping them stops the queue and waits for them.
pub(super) struct Workers<T, E = ()> {
    shared: Arc<Shared<T, E>>,
    handles: Vec<JoinHandle<()>>,
}

impl<T: Send + 'static, E: Send + 'static> Workers<T, E> {
    /// Starts a worker. `run` must return when the queue is stopped. Its error or panic stops the queue.
    pub(super) fn start(
        &mut self,
        name: &str,
        run: impl FnOnce(&Shared<T, E>) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.handles.try_reserve(1).map_err(|_| Error::Mem)?;
        let shared = Arc::clone(&self.shared);
        let run = move || {
            // What `run` owns is gone after a panic, and the lock of the queue is never held then.
            let result = catch_unwind(AssertUnwindSafe(|| run(&shared)));
            if let Err(error) = result.unwrap_or(Err(Error::Thread)) {
                shared.fail(error);
            }
        };
        let handle = Builder::new()
            .name(name.into())
            .spawn(run)
            .map_err(|_| Error::Thread)?;
        self.handles.push(handle);
        Ok(())
    }
}

impl<T, E> Workers<T, E> {
    pub(super) fn new(shared: &Arc<Shared<T, E>>) -> Self {
        Self {
            shared: Arc::clone(shared),
            handles: Vec::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.handles.len()
    }
}

impl<T, E> Drop for Workers<T, E> {
    fn drop(&mut self) {
        self.shared.stop();
        for handle in self.handles.drain(..) {
            // The worker catches its panics, so there is no error to report.
            let _ = handle.join();
        }
    }
}
