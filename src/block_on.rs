//! Runs one future to its end on the thread that asks. The GPU engine needs
//! no more of an async runtime than this.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::{Context, Poll, Wake};

/// What: whether the future wants to be asked again.
/// Why: `thread::park` would need no lock, but its token belongs to the whole
/// thread. The search rests with `thread::park_timeout`, and a token left
/// over from here would end such a rest before it begins.
#[derive(Default)]
struct Alarm {
    rung: Mutex<bool>,
    changed: Condvar,
}

impl Alarm {
    /// Sleeps until it rings, or not at all when it already has.
    fn sleep(&self) {
        let rung = self.rung.lock().unwrap_or_else(PoisonError::into_inner);
        *self
            .changed
            .wait_while(rung, |rung| !*rung)
            .unwrap_or_else(PoisonError::into_inner) = false;
    }
}

impl Wake for Alarm {
    fn wake(self: Arc<Self>) {
        *self.rung.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }
}

/// Runs `future` and returns its value. The thread sleeps while the future
/// has nothing to do.
pub(crate) fn block_on<T>(future: impl Future<Output = T>) -> T {
    let alarm = Arc::new(Alarm::default());
    let waker = Arc::clone(&alarm).into();
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        alarm.sleep();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::thread;
    use std::time::{Duration, Instant};

    const SHORT: Duration = Duration::from_millis(20);
    const LONG: Duration = Duration::from_secs(10);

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

    /// Lets another thread wake the future after a while.
    fn wake_later(context: &mut Context<'_>) {
        let waker = context.waker().clone();
        thread::spawn(move || {
            thread::sleep(SHORT);
            waker.wake();
        });
    }

    /// Whether this thread rests for `time`, or is up again at once. Half of
    /// it is enough, since the timers of a system may end a little early.
    fn rests_for(time: Duration) -> bool {
        let started = Instant::now();
        thread::park_timeout(time);
        started.elapsed() >= time / 2
    }

    #[test]
    fn a_ready_future_gives_its_value() {
        assert_eq!(block_on(async { 7 }), 7);
    }

    #[test]
    fn another_thread_wakes_it() {
        assert_eq!(block_on(ready_after(wake_later)), 2);
    }

    #[test]
    fn a_wake_up_before_it_sleeps_counts() {
        assert_eq!(
            block_on(ready_after(|context| context.waker().wake_by_ref())),
            2
        );
    }

    #[test]
    fn a_wake_up_leaves_the_next_rest_of_the_thread_alone() {
        block_on(ready_after(wake_later));
        block_on(ready_after(|context| context.waker().wake_by_ref()));
        block_on(poll_fn(|context| {
            context.waker().wake_by_ref();
            Poll::Ready(())
        }));
        assert!(rests_for(SHORT));
    }

    #[test]
    fn unparking_the_thread_is_no_wake_up_and_is_not_forgotten() {
        let started = Instant::now();
        block_on(ready_after(|context| {
            thread::current().unpark();
            wake_later(context);
        }));
        assert!(started.elapsed() >= SHORT / 2);
        assert!(!rests_for(LONG));
    }
}
