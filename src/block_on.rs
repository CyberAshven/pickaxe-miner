//! Runs one future to its end on the thread that asks. The GPU engine needs
//! no more of an async runtime than this.

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake};
use std::thread::{self, Thread};

/// What: `woken` is kept beside the thread's own token.
/// Why: code inside the future may park this thread too and use the token up;
/// without `woken` the thread would then sleep through its wake-up.
struct Sleeper {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for Sleeper {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Runs `future` and returns its value. The thread sleeps while the future
/// has nothing to do.
pub(crate) fn block_on<T>(future: impl Future<Output = T>) -> T {
    let sleeper = Arc::new(Sleeper {
        thread: thread::current(),
        woken: AtomicBool::new(false),
    });
    let waker = Arc::clone(&sleeper).into();
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        while !sleeper.woken.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::time::Duration;

    /// A future that is ready when it is asked again after `first`.
    fn ready_after(mut first: impl FnMut(&mut Context<'_>)) -> impl Future<Output = u32> {
        let mut polls = 0;
        poll_fn(move |context| {
            polls += 1;
            if polls == 2 {
                return Poll::Ready(polls);
            }
            first(context);
            Poll::Pending
        })
    }

    #[test]
    fn a_ready_future_gives_its_value() {
        assert_eq!(block_on(async { 7 }), 7);
    }

    #[test]
    fn another_thread_wakes_it() {
        let future = ready_after(|context| {
            let waker = context.waker().clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(20));
                waker.wake();
            });
        });
        assert_eq!(block_on(future), 2);
    }

    #[test]
    fn a_wake_up_before_it_sleeps_counts() {
        assert_eq!(
            block_on(ready_after(|context| context.waker().wake_by_ref())),
            2
        );
    }

    // Look here if: this test hangs. Then a wake-up is lost when the future
    // parks the thread itself.
    #[test]
    fn a_future_that_parks_the_thread_does_not_lose_the_wake_up() {
        let future = ready_after(|context| {
            context.waker().wake_by_ref();
            thread::park();
        });
        assert_eq!(block_on(future), 2);
    }

    #[test]
    fn being_unparked_by_somebody_else_is_no_wake_up() {
        let future = ready_after(|context| {
            let (waker, this) = (context.waker().clone(), thread::current());
            thread::spawn(move || {
                this.unpark();
                thread::sleep(Duration::from_millis(20));
                waker.wake();
            });
        });
        assert_eq!(block_on(future), 2);
    }
}
