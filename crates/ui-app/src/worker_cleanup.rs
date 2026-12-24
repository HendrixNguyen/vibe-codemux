use std::{
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Join a cancelled worker within the caller's cleanup budget.
pub(crate) fn join_worker_bounded(worker: JoinHandle<()>, cleanup_thread_name: &'static str) {
    let deadline = Instant::now() + Duration::from_millis(250);
    while !worker.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = thread::Builder::new()
                .name(cleanup_thread_name.into())
                .spawn(move || worker.join());
            return;
        }
        thread::sleep(remaining.min(Duration::from_millis(1)));
    }
    let _ = worker.join();
}
