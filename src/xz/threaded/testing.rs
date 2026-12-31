//! Helpers for the tests that control the workers.

use std::sync::{Arc, Condvar, Mutex};

/// Lets a test wait, panic or make allocations fail in a worker before it codes a block. It gets the
/// number of the block.
pub(super) type BlockHook = Arc<dyn Fn(u64) + Send + Sync>;

/// Stops workers until a test opens it.
#[derive(Default)]
pub(super) struct Gate {
    is_open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    pub(super) fn wait(&self) {
        let is_open = self.is_open.lock().unwrap();
        drop(
            self.opened
                .wait_while(is_open, |is_open| !*is_open)
                .unwrap(),
        );
    }

    pub(super) fn open(&self) {
        *self.is_open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// Opens the gate when a test ends or fails, because dropping a coder waits for the workers. It must be
/// dropped before the coder.
pub(super) struct OpenOnDrop(pub(super) Arc<Gate>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// Returns a hook that waits before every block for which `is_held` returns `true`.
pub(super) fn hold_blocks(
    is_held: impl Fn(u64) -> bool + Send + Sync + 'static,
) -> (BlockHook, OpenOnDrop) {
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    let hook = move |number| {
        if is_held(number) {
            worker_gate.wait();
        }
    };
    (Arc::new(hook), OpenOnDrop(gate))
}
