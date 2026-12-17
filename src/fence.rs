//! Keeps a zone's backing-file work in the order the drive accepted it.
//!
//! The drive moves a zone's write pointer when it accepts a request, but
//! the data lands, and a reset's hole punch runs, later and in any order.
//! Left alone, a punch could overtake a write accepted before it, leaving
//! data beyond the write pointer, or be overtaken by a write accepted after
//! it and then wipe data the drive has acknowledged.
//!
//! So each zone has a queue, joined in acceptance order: writes share the
//! zone with each other, a reset has it to itself. It is a fair read-write
//! lock whose order is fixed when a request joins, not when it first waits.

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};

#[derive(Debug, Default)]
pub struct ZoneFence {
    inner: Mutex<Inner>,
    /// For turns waited for with a blocked thread.
    moved: Condvar,
}

#[derive(Debug, Default)]
struct Inner {
    next_id: u64,
    /// Zone index to the requests with work outstanding there, oldest
    /// first. Zones with none have no entry.
    zones: HashMap<u64, VecDeque<Waiter>>,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    exclusive: bool,
    /// Set while the request waits for its turn as a future.
    waker: Option<Waker>,
}

/// A request's place in its zones' queues. Dropping it gives the place up
/// and lets the requests behind it go.
#[derive(Debug)]
pub struct Turn {
    fence: Arc<ZoneFence>,
    id: u64,
    exclusive: bool,
    zones: Vec<u64>,
}

impl ZoneFence {
    /// Join the queue of every zone in `zones`, sharing them with other
    /// writes or, for a reset, exclusively. Call this where the request is
    /// accepted, under the lock that orders acceptance.
    pub fn join(self: &Arc<Self>, zones: Vec<u64>, exclusive: bool) -> Turn {
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_id;
        inner.next_id += 1;
        for &zone in &zones {
            inner.zones.entry(zone).or_default().push_back(Waiter {
                id,
                exclusive,
                waker: None,
            });
        }
        Turn {
            fence: self.clone(),
            id,
            exclusive,
            zones,
        }
    }
}

impl Inner {
    /// Whether nothing ahead of `turn` in any of its zones holds it back:
    /// anything at all for an exclusive turn, an exclusive one otherwise.
    fn is_up(&self, turn: &Turn) -> bool {
        turn.zones.iter().all(|zone| {
            self.zones[zone]
                .iter()
                .take_while(|w| w.id != turn.id)
                .all(|w| !turn.exclusive && !w.exclusive)
        })
    }

    fn waiter(&mut self, turn: &Turn, zone: u64) -> &mut Waiter {
        let queue = self
            .zones
            .get_mut(&zone)
            .expect("a turn's zone has a queue");
        queue
            .iter_mut()
            .find(|w| w.id == turn.id)
            .expect("a turn is in its zone's queue")
    }
}

impl Turn {
    /// Wait, as a future, until the backing work may start.
    pub async fn wait(&self) {
        poll_fn(|cx| self.poll(cx)).await
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut inner = self.fence.inner.lock().unwrap();
        if inner.is_up(self) {
            return Poll::Ready(());
        }
        // Whichever zone holds this turn back wakes it; it then looks at
        // them all again.
        for &zone in &self.zones {
            inner.waiter(self, zone).waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }

    /// Wait, blocking the thread, until the backing work may start.
    pub fn wait_blocking(&self) {
        let inner = self.fence.inner.lock().unwrap();
        let _up = self
            .fence
            .moved
            .wait_while(inner, |inner| !inner.is_up(self))
            .unwrap();
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut wakers = Vec::new();
        {
            let mut inner = self.fence.inner.lock().unwrap();
            for zone in &self.zones {
                let queue = inner
                    .zones
                    .get_mut(zone)
                    .expect("a turn's zone has a queue");
                queue.retain(|w| w.id != self.id);
                wakers.extend(queue.iter_mut().filter_map(|w| w.waker.take()));
                if queue.is_empty() {
                    inner.zones.remove(zone);
                }
            }
        }
        self.fence.moved.notify_all();
        // Woken outside the lock: a waker may poll its turn right away.
        for waker in wakers {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    fn is_up(turn: &Turn) -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        pin!(turn.wait()).poll(&mut cx).is_ready()
    }

    #[test]
    fn writes_share_a_zone_and_a_reset_waits_for_them_all() {
        let fence = Arc::new(ZoneFence::default());
        let w1 = fence.join(vec![7], false);
        let w2 = fence.join(vec![7], false);
        let reset = fence.join(vec![7], true);
        assert!(is_up(&w1) && is_up(&w2));
        assert!(!is_up(&reset));
        drop(w2);
        assert!(!is_up(&reset));
        drop(w1);
        assert!(is_up(&reset));
    }

    #[test]
    fn a_write_behind_a_reset_waits_even_if_the_reset_is_waiting() {
        let fence = Arc::new(ZoneFence::default());
        let before = fence.join(vec![7], false);
        let reset = fence.join(vec![7], true);
        let after = fence.join(vec![7], false);
        let elsewhere = fence.join(vec![8], false);
        assert!(!is_up(&after));
        assert!(is_up(&elsewhere));
        drop(before);
        assert!(!is_up(&after));
        drop(reset);
        assert!(is_up(&after));
    }

    #[test]
    fn a_turn_over_several_zones_needs_them_all() {
        let fence = Arc::new(ZoneFence::default());
        let w7 = fence.join(vec![7], false);
        let w9 = fence.join(vec![9], false);
        let reset_all = fence.join(vec![7, 9], true);
        drop(w7);
        assert!(!is_up(&reset_all));
        drop(w9);
        assert!(is_up(&reset_all));
    }

    #[test]
    fn leaving_wakes_a_turn_waiting_as_a_future() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let fence = Arc::new(ZoneFence::default());
        let write = fence.join(vec![7], false);
        let reset = fence.join(vec![7], true);
        let woken = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiting = pin!(reset.wait());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!woken.0.load(Ordering::SeqCst));
        drop(write);
        assert!(woken.0.load(Ordering::SeqCst));
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn leaving_wakes_the_turns_behind_and_forgets_idle_zones() {
        let fence = Arc::new(ZoneFence::default());
        let write = fence.join(vec![7], false);
        let reset = fence.join(vec![7], true);
        std::thread::scope(|s| {
            let waited = s.spawn(|| reset.wait_blocking());
            drop(write);
            waited.join().unwrap();
        });
        drop(reset);
        assert!(fence.inner.lock().unwrap().zones.is_empty());
    }
}
