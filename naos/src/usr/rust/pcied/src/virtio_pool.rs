//! One queue owns these buffers. A cancelled waiter cannot free its lease.
use tokio::time::Instant;

pub(crate) struct Pool<B, W> {
    free: Vec<B>,
    pending: Vec<Option<Pending<B, W>>>,
}
struct Pending<B, W> {
    buffer: B,
    limit: u32,
    waiter: W,
    deadline: Instant,
}
impl<B, W> Pool<B, W> {
    pub fn new(depth: usize, buffers: Vec<B>) -> Self {
        assert!(!buffers.is_empty() && buffers.len() <= depth);
        Self {
            free: buffers,
            pending: std::iter::repeat_with(|| None).take(depth).collect(),
        }
    }
    pub fn available(&self) -> bool {
        !self.free.is_empty()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.iter().flatten().map(|p| p.deadline).min()
    }
    pub fn submit<E>(
        &mut self,
        limit: u32,
        waiter: W,
        deadline: Instant,
        publish: impl FnOnce(&mut B) -> Result<u16, E>,
    ) -> Result<(), E> {
        // publish uses the trusted descriptor allocator, never a device ID.
        let buffer = self
            .free
            .last_mut()
            .expect("reserve capacity before receiving work");
        let head = publish(buffer)?;
        let entry = &mut self.pending[usize::from(head)];
        assert!(entry.is_none());
        *entry = Some(Pending {
            buffer: self.free.pop().unwrap(),
            limit,
            waiter,
            deadline,
        });
        Ok(())
    }
    pub fn validate(&self, head: u16, written: u32, valid: impl FnOnce(u32, u32) -> bool) -> bool {
        self.pending
            .get(usize::from(head))
            .and_then(Option::as_ref)
            .is_some_and(|entry| valid(entry.limit, written))
    }
    pub fn finish(&mut self, head: u16, deliver: impl FnOnce(&B, W)) {
        let pending = self.pending[usize::from(head)]
            .take()
            .expect("validated active chain");
        deliver(&pending.buffer, pending.waiter);
        self.free.push(pending.buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    use virtio_drivers::device::rng::valid_completion;
    #[test]
    fn cancelled_waiter_keeps_lease_until_late_completion() {
        let mut pool = Pool::new(8, vec![0x9000u64]);
        let (tx, rx) = oneshot::channel::<u32>();
        pool.submit(32, tx, Instant::now(), |b| {
            assert_eq!(*b, 0x9000);
            Ok::<_, ()>(5)
        })
        .unwrap();
        drop(rx);
        assert!(!pool.available());
        assert!(!pool.validate(0, 7, valid_completion));
        assert!(!pool.validate(5, 0, valid_completion));
        assert!(!pool.validate(5, 33, valid_completion));
        assert!(pool.validate(5, 7, valid_completion));
        pool.finish(5, |_, tx| assert_eq!(tx.send(7), Err(7)));
        assert!(pool.available());
        assert!(pool.deadline().is_none());
        assert!(!pool.validate(5, 7, valid_completion));
    }
    #[test]
    fn publish_error_does_not_consume_pool() {
        let mut pool = Pool::new(4, vec![0x1000u64]);
        assert_eq!(
            pool.submit(1, (), Instant::now(), |_| Err("full")),
            Err("full")
        );
        assert!(pool.available());
        assert_eq!(pool.deadline(), None);
    }
}
