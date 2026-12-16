//! CRT thread registration used for loader lifetime barriers.

use naos_sys::loader::{Error, Outcome, Stage};

#[derive(Clone, Copy)]
struct Thread {
    tp: usize,
    tid: i64,
}

pub struct Threads<const N: usize> {
    slots: [Option<Thread>; N],
    fork_owner: i64,
}

const INVALID: Outcome = Outcome::new(Error::InvalidArgument, Stage::Runtime);
const BUSY: Outcome = Outcome::new(Error::Busy, Stage::Runtime);
const LIMIT: Outcome = Outcome::new(Error::LimitExceeded, Stage::Runtime);

impl<const N: usize> Threads<N> {
    pub const fn new() -> Self {
        Self {
            slots: [None; N],
            fork_owner: 0,
        }
    }

    pub fn main(&mut self, tid: i64, tp: usize) -> Result<(), Outcome> {
        self.prepare(tp)?;
        self.start_main(tid, tp)
    }

    pub fn start_main(&mut self, tid: i64, tp: usize) -> Result<(), Outcome> {
        if self.slots.iter().flatten().count() != 1 {
            return Err(BUSY);
        }
        if tid <= 0 || self.contains(tid) {
            return Err(INVALID);
        }
        let thread = self
            .slots
            .iter_mut()
            .flatten()
            .find(|thread| thread.tp == tp && thread.tid == 0)
            .ok_or(INVALID)?;
        thread.tid = tid;
        Ok(())
    }

    pub fn prepare(&mut self, tp: usize) -> Result<(), Outcome> {
        if tp == 0 {
            return Err(INVALID);
        }
        if self.fork_owner != 0 || self.slots.iter().flatten().any(|thread| thread.tp == tp) {
            return Err(BUSY);
        }
        *self
            .slots
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(LIMIT)? = Some(Thread { tp, tid: 0 });
        Ok(())
    }

    pub fn start(&mut self, tid: i64, tp: usize) -> Result<(), Outcome> {
        if tid <= 0 || self.contains(tid) {
            return Err(INVALID);
        }
        let thread = self
            .slots
            .iter_mut()
            .flatten()
            .find(|thread| thread.tp == tp && thread.tid == 0)
            .ok_or(INVALID)?;
        thread.tid = tid;
        Ok(())
    }

    pub fn cancel(&mut self, tp: usize) -> Result<(), Outcome> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.is_some_and(|thread| thread.tp == tp && thread.tid == 0))
            .ok_or(INVALID)?;
        *slot = None;
        Ok(())
    }

    pub fn leave(&mut self, tid: i64) -> Result<(), Outcome> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.is_some_and(|thread| tid > 0 && thread.tid == tid))
            .ok_or(INVALID)?;
        *slot = None;
        Ok(())
    }

    pub fn contains(&self, tid: i64) -> bool {
        tid > 0 && self.slots.iter().flatten().any(|thread| thread.tid == tid)
    }

    pub fn contains_tp(&self, tp: usize) -> bool {
        tp != 0 && self.slots.iter().flatten().any(|thread| thread.tp == tp)
    }

    pub fn thread_pointers(&self) -> [usize; N] {
        core::array::from_fn(|index| {
            self.slots[index]
                .map(|thread| thread.tp)
                .unwrap_or_default()
        })
    }

    pub fn sole_thread(&self, tid: i64) -> bool {
        self.contains(tid) && self.slots.iter().flatten().count() == 1
    }

    pub fn begin_fork(&mut self, tid: i64) -> Result<(), Outcome> {
        if self.fork_owner != 0 || !self.sole_thread(tid) {
            return Err(BUSY);
        }
        self.fork_owner = tid;
        Ok(())
    }

    pub fn finish_fork(&mut self, tid: i64, child: bool) -> Result<i64, Outcome> {
        let parent = self.fork_owner;
        if tid <= 0 || parent == 0 || (!child && parent != tid) {
            return Err(INVALID);
        }
        let slot = self
            .slots
            .iter_mut()
            .flatten()
            .find(|thread| thread.tid == parent)
            .ok_or(INVALID)?;
        slot.tid = tid;
        self.fork_owner = 0;
        Ok(parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_requires_one_registered_thread_and_no_pending_clone() {
        let mut threads = Threads::<2>::new();
        assert_eq!(threads.begin_fork(41), Err(BUSY));
        threads.main(41, 0x1000).unwrap();
        threads.prepare(0x2000).unwrap();
        assert_eq!(threads.begin_fork(41), Err(BUSY));
        threads.start(42, 0x2000).unwrap();
        assert_eq!(threads.begin_fork(41), Err(BUSY));
        threads.leave(42).unwrap();
        threads.begin_fork(41).unwrap();
        assert_eq!(threads.prepare(0x3000), Err(BUSY));
        assert_eq!(threads.finish_fork(99, true), Ok(41));
        assert!(threads.contains(99));
        assert!(!threads.contains(41));
        threads.prepare(0x3000).unwrap();
        threads.cancel(0x3000).unwrap();
        threads.begin_fork(99).unwrap();
        assert_eq!(threads.finish_fork(99, false), Ok(99));
    }

    #[test]
    fn main_activation_uses_the_prepared_tls_slot() {
        let mut threads = Threads::<2>::new();
        threads.prepare(0x1000).unwrap();
        threads.start_main(41, 0x1000).unwrap();
        assert!(threads.contains(41));
        assert!(threads.sole_thread(41));
        assert_eq!(threads.start_main(42, 0x2000), Err(INVALID));
    }
}
