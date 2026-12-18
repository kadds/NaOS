//! Modern direct queues backed by externally authorized, pre-mapped DMA.
use super::*;

/// A contiguous device address range.
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    /// Device address, never a CPU pointer.
    pub iova: u64,
    /// Size in bytes.
    pub len: u32,
    /// True if this buffer is written by the device.
    pub writable: bool,
}

/// Byte requirements for descriptor/available and used mappings, respectively.
pub fn requirements(size: u16) -> Result<(usize, usize)> {
    if !size.is_power_of_two() {
        return Err(Error::InvalidParam);
    }
    let (desc, avail, used) = queue_part_sizes(size);
    Ok((desc + avail, used.next_multiple_of(4)))
}

/// A pre-mapped queue with no HAL mapping operations.
pub struct MappedQueue<const N: usize>(VirtQueue<External, N>);

impl<const N: usize> MappedQueue<N> {
    /// Construct without touching the transport. Returns the available ring offset.
    ///
    /// # Safety
    /// Both slices must be disjoint, zeroed, stable and exclusively leased to
    /// this queue until it is dropped and DMA is quiesced. The device may
    /// only write the used mapping. The mappings must be thread independent.
    pub unsafe fn new(index: u16, driver: &mut [u8], device: &mut [u8]) -> Result<(Self, usize)> {
        let (a, b) = requirements(N.try_into().map_err(|_| Error::InvalidParam)?)?;
        if driver.len() < a
            || device.len() < b
            || driver.as_ptr().align_offset(16) != 0
            || device.as_ptr().align_offset(4) != 0
        {
            return Err(Error::InvalidParam);
        }
        let offset = N * size_of::<Descriptor>();
        let (table, avail) = driver.split_at_mut(offset);
        let desc = NonNull::slice_from_raw_parts(NonNull::from(table).cast(), N);
        let q = VirtQueue::initialize(
            None,
            index,
            false,
            false,
            desc,
            NonNull::from(avail).cast(),
            NonNull::from(device).cast(),
        )?;
        Ok((Self(q), offset))
    }
}

/// Non-blocking operations shared across device-selected queue depths.
pub trait Queue: Send + Sync {
    /// Remaining direct descriptors.
    fn available(&self) -> usize;
    /// Submit a direct chain. Device-readable buffers precede writable ones.
    ///
    /// # Safety
    /// The caller owns the mappings and must retain them without CPU access
    /// until completion or confirmed quiescence, with matching DMA rights.
    unsafe fn submit(&mut self, segments: &[Segment]) -> Result<u16>;
    /// Validate one snapshot before recycling. A rejected item remains pending.
    fn complete(&mut self, validate: &mut dyn FnMut(u16, u32) -> bool) -> Result<bool>;
}
impl<const N: usize> Queue for MappedQueue<N> {
    fn available(&self) -> usize {
        self.0.available_desc()
    }
    unsafe fn submit(&mut self, segments: &[Segment]) -> Result<u16> {
        if segments.is_empty() {
            return Err(Error::InvalidParam);
        }
        if segments.len() > self.available() {
            return Err(Error::QueueFull);
        }
        let mut capacity = 0u32;
        for s in segments {
            if s.len == 0
                || s.iova == 0
                || s.iova.checked_add(u64::from(s.len)).is_none()
                || (!s.writable && capacity != 0)
            {
                return Err(Error::InvalidParam);
            }
            if s.writable {
                capacity = capacity.checked_add(s.len).ok_or(Error::InvalidParam)?;
            }
        }
        let head = self.0.chain(segments.iter().map(|s| Descriptor {
            addr: s.iova,
            len: s.len,
            next: 0,
            flags: if s.writable {
                DescFlags::NEXT | DescFlags::WRITE
            } else {
                DescFlags::NEXT
            },
        }));
        self.0.publish(head, capacity)
    }
    fn complete(&mut self, validate: &mut dyn FnMut(u16, u32) -> bool) -> Result<bool> {
        let q = &mut self.0;
        let Some((head, len)) = q.snapshot()? else {
            return Ok(false);
        };
        if !validate(head, len) {
            return Err(Error::InvalidParam);
        }
        let old = core::mem::replace(&mut q.free_head, head);
        q.release_direct(head, old, |_| {});
        q.advance(head);
        Ok(true)
    }
}

// SAFETY: private marker for VirtQueue's type parameter. MappedQueue
// exposes no path to allocation, sharing, unsharing or MMIO via this HAL.
enum External {}
unsafe impl Hal for External {
    fn dma_alloc(_: usize, _: BufferDirection) -> (u64, NonNull<u8>) {
        unreachable!()
    }
    unsafe fn dma_dealloc(_: u64, _: NonNull<u8>, _: usize) -> i32 {
        unreachable!()
    }
    unsafe fn mmio_phys_to_virt(_: u64, _: usize) -> NonNull<u8> {
        unreachable!()
    }
    unsafe fn share(_: NonNull<[u8]>, _: BufferDirection) -> u64 {
        unreachable!()
    }
    unsafe fn unshare(_: u64, _: NonNull<[u8]>, _: BufferDirection) {
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::blk::Operation;
    #[repr(align(16))]
    struct Page([u8; 4096]);

    fn fixture(test: impl FnOnce(&mut MappedQueue<64>)) {
        let mut driver = Page([0; 4096]);
        let mut device = Page([0; 4096]);
        // SAFETY: both pages remain exclusive through the callback.
        let (mut q, offset) = unsafe { MappedQueue::new(0, &mut driver.0, &mut device.0) }.unwrap();
        assert_eq!(offset, 1024);
        test(&mut q);
    }
    fn publish(q: &mut MappedQueue<64>, id: u32, len: u32) {
        // SAFETY: the test acts as the sole device, writing the next slot.
        unsafe {
            let ring = &mut *q.0.used.as_ptr();
            let index = ring.idx.load(Ordering::Relaxed);
            ring.ring[index as usize % 64] = UsedElem { id, len };
            ring.idx.store(index.wrapping_add(1), Ordering::Release);
        }
    }
    fn read(q: &mut MappedQueue<64>, slot: u64) -> u16 {
        // SAFETY: simulated IOVAs are never dereferenced by the fake device.
        unsafe {
            Operation::Read.submit(
                q,
                0x10000 + slot * 16,
                0x20000 + slot * 512,
                512,
                0x30000 + slot,
            )
        }
        .unwrap()
    }
    #[test]
    fn reverse_batch_across_wrap() {
        fixture(|q| {
            q.0.avail_idx = u16::MAX - 7;
            q.0.last_used_idx = q.0.avail_idx;
            // SAFETY: initialize the simulated device's index before submission.
            unsafe {
                (*q.0.used.as_ptr())
                    .idx
                    .store(q.0.last_used_idx, Ordering::Release)
            };
            let heads: Vec<_> = (0..16).map(|i| read(q, i)).collect();
            assert_eq!(q.available(), 16);
            assert_eq!(q.0.avail_idx, 8);
            for &head in heads.iter().rev() {
                // SAFETY: each returned head is in the live descriptor table.
                let addr = unsafe { (*q.0.desc.as_ptr())[head as usize].addr };
                assert_eq!(addr, 0x10000 + u64::from(head / 3) * 16);
                publish(q, head.into(), 513);
            }
            for &head in heads.iter().rev() {
                assert!(q.complete(&mut |h, n| h == head && n == 513).unwrap());
            }
            assert_eq!(q.available(), 64);
            assert_eq!(q.0.last_used_idx, 8);
        });
    }
    #[test]
    fn invalid_completion_retains_chain() {
        for (id, len) in [
            (65536, 513),
            (64, 513),
            (1, 513),
            (3, 513),
            (0, 514),
            (0, 512),
        ] {
            fixture(|q| {
                read(q, 0);
                publish(q, id, len);
                assert!(
                    q.complete(&mut |_, n| Operation::Read.decode(512, n, 0).is_ok())
                        .is_err()
                );
                assert_eq!(q.available(), 61);
            });
        }
        fixture(|q| {
            read(q, 0);
            publish(q, 0, 513);
            publish(q, 0, 513);
            assert!(q.complete(&mut |_, _| true).is_err());
            assert_eq!(q.available(), 61);
        });
        fixture(|q| {
            read(q, 0);
            read(q, 1);
            publish(q, 0, 513);
            publish(q, 0, 513);
            assert!(q.complete(&mut |_, _| true).unwrap());
            assert!(q.complete(&mut |_, _| true).is_err());
            assert_eq!(q.available(), 61);
        });
    }
    #[test]
    fn direction_and_exhaustion() {
        fixture(|q| {
            let mut s = Segment {
                iova: 4096,
                len: 1,
                writable: true,
            };
            // SAFETY: these are simulated device addresses only.
            unsafe {
                assert!(
                    q.submit(&[
                        s,
                        Segment {
                            writable: false,
                            ..s
                        }
                    ])
                    .is_err()
                );
                for _ in 0..64 {
                    q.submit(&[s]).unwrap();
                    s.iova += 1;
                }
                assert!(matches!(q.submit(&[s]), Err(Error::QueueFull)));
                publish(q, 0, 1);
                assert!(q.complete(&mut |_, _| true).unwrap());
                assert_eq!(q.submit(&[s]).unwrap(), 0);
            }
        });
    }
}
