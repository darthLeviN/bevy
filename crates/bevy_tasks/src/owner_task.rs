//! Keep browser I/O futures and their destruction on their originating realm.
//!
//! The returned task may be cancelled/dropped by an ECS worker. Its scheduler
//! contains only Rust executor state; the JS microtask driver is never in that
//! cross-thread handle. The driver exits on completion or cancellation.
use alloc::rc::Rc;
use core::future::Future;

pub(crate) fn spawn<T: 'static>(
    future: impl Future<Output = T> + 'static,
) -> (crate::Task<T>, impl Future<Output = ()> + 'static) {
    let executor = Rc::new(crate::executor::LocalExecutor::new());
    let (complete, finished) = crate::pool_signal::channel();
    let task = executor.spawn(async move {
        // Capture before the first poll as well: early cancellation must also
        // close the signal and release the owner-local driver.
        let _complete = complete;
        future.await
    });
    let driver = async move {
        let _ = executor.run(finished.recv()).await;
    };
    (task, driver)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use core::{cell::Cell, sync::atomic::{AtomicUsize, Ordering}, task::Poll};
    use std::{thread, time::Duration};

    struct OwnerDrop {
        owner: thread::ThreadId,
        drops: Arc<AtomicUsize>,
        // Models a !Send browser future, not a stub of task cancellation.
        _local: Rc<Cell<bool>>,
    }
    impl Drop for OwnerDrop {
        fn drop(&mut self) {
            assert_eq!(thread::current().id(), self.owner);
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn guard(drops: &Arc<AtomicUsize>) -> OwnerDrop {
        OwnerDrop { owner: thread::current().id(), drops: drops.clone(), _local: Rc::new(Cell::new(false)) }
    }

    #[test]
    fn cross_thread_cancellation_drops_unpolled_and_pending_futures_on_owner() {
        for start in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let owned = guard(&drops);
            let (task, driver) = spawn(async move {
                let _owned = owned;
                core::future::pending::<()>().await;
            });
            let mut driver = core::pin::pin!(driver);
            if start {
                assert!(futures_lite::future::block_on(futures_lite::future::poll_once(driver.as_mut())).is_none());
            }
            thread::spawn(move || drop(task)).join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 0, "worker must only queue cancellation");
            let started = std::time::Instant::now();
            futures_lite::future::block_on(core::future::poll_fn(|cx| {
                assert!(started.elapsed() < Duration::from_secs(2), "owner cancellation driver stalled");
                match driver.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(()),
                    Poll::Pending => { cx.waker().wake_by_ref(); Poll::Pending }
                }
            }));
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn completed_handle_can_be_dropped_on_worker_after_owner_driver_exits() {
        let drops = Arc::new(AtomicUsize::new(0));
        let owned = guard(&drops);
        let (task, driver) = spawn(async move { let _owned = owned; 42_u32 });
        futures_lite::future::block_on(driver);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        thread::spawn(move || {
            assert_eq!(futures_lite::future::block_on(task), 42);
        }).join().unwrap();
    }
}
