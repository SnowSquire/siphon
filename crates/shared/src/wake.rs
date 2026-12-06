//! Task wakes for the single-threaded reactor.
//!
//! Every waiting primitive in the daemon is one of two shapes: one task waiting
//! on an event ([`CellWake`]), or several tasks waiting on the same event
//! ([`WakeList`]). The single-waiter one latches the signal as well as waking,
//! so a signal that arrives between a check and a park is not lost.

use std::cell::Cell;
use std::cell::RefCell;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

/// One task's wake slot, with a latch.
#[derive(Default)]
pub struct CellWake {
    signaled: Cell<bool>,
    waker: Cell<Option<Waker>>,
}

impl CellWake {
    #[must_use]
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    pub fn park(&self, context: &Context<'_>) {
        self.waker.set(Some(context.waker().clone()));
    }

    /// Wake the waiting task and leave the latch set.
    pub fn wake(&self) {
        self.signaled.set(true);
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    /// [`Self::wake`] under the name a write-side producer uses.
    pub fn signal(&self) {
        self.wake();
    }

    /// Consume the latch.
    pub const fn take_signal(&self) -> bool {
        self.signaled.replace(false)
    }

    /// Resolves once a signal arrived since the last call.
    #[allow(clippy::future_not_send)] // one reactor thread; the caller is not Send either
    pub async fn wait(&self) {
        poll_fn(|context| {
            if self.signaled.replace(false) {
                return Poll::Ready(());
            }
            self.park(context);
            // A signal between the check above and the park is in the latch.
            if self.signaled.replace(false) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Many tasks waiting on one event, woken together.
#[derive(Default)]
pub struct WakeList {
    wakers: RefCell<Vec<Waker>>,
}

impl WakeList {
    pub fn park(&self, context: &Context<'_>) {
        self.wakers.borrow_mut().push(context.waker().clone());
    }

    pub fn wake_all(&self) {
        for waker in self.wakers.borrow_mut().drain(..) {
            waker.wake();
        }
    }
}
