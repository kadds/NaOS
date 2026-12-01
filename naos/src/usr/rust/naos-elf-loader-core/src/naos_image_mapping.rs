//! NaOS exact-address backend for the transactional ET_DYN image loader.

extern crate alloc;

use alloc::vec::Vec;
use servicekit::memory::{ImageReservation, MappedMemory, MemoryError, MemoryObject};

use crate::etdyn_image::{ImageMapping, PagePermissions};

pub struct SealedImageSource {
    mapping: MappedMemory,
    object: MemoryObject,
}

impl SealedImageSource {
    pub fn new(object: MemoryObject) -> Result<Self, MemoryError> {
        let mapping = object.map_immutable()?;
        Ok(Self { mapping, object })
    }

    pub fn bytes(&self) -> &[u8] {
        self.mapping.as_slice()
    }
}

/// Maps relocated ET_DYN runs from a sealed source or private MemoryObjects.
pub struct NaosImageMapping<'a> {
    pending_releases: Vec<ImageReservation>,
    source: Option<&'a SealedImageSource>,
}

impl<'a> NaosImageMapping<'a> {
    pub const fn new(source: Option<&'a SealedImageSource>) -> Self {
        Self {
            pending_releases: Vec::new(),
            source,
        }
    }

    pub fn pending_release_count(&self) -> usize {
        self.pending_releases.len()
    }

    /// Retry any reservation releases that previously failed. Failed tokens
    /// remain owned here and can be retried again by calling this method.
    pub fn retry_pending_releases(&mut self) -> Result<(), MemoryError> {
        while let Some(mut reservation) = self.pending_releases.pop() {
            if let Err(error) = reservation.release() {
                self.pending_releases.push(reservation);
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Default for NaosImageMapping<'_> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ImageMapping for NaosImageMapping<'_> {
    type Reservation = ImageReservation;
    type Error = MemoryError;

    fn reserve(&mut self, hint: u64, span: u64) -> Result<(Self::Reservation, u64), Self::Error> {
        let reservation = ImageReservation::reserve(hint, span)?;
        let base = reservation.base();
        Ok((reservation, base))
    }

    fn supports_source_pages(&self, elf: &[u8]) -> bool {
        self.source
            .is_some_and(|source| core::ptr::eq(source.bytes(), elf))
    }

    fn install(
        &mut self,
        reservation: &mut Self::Reservation,
        image_offset: u64,
        permissions: PagePermissions,
        bytes: &[u8],
        source_offset: Option<u64>,
    ) -> Result<(), Self::Error> {
        if bytes.is_empty() || bytes.len() % servicekit::memory::MEMORY_PAGE_SIZE != 0 {
            return Err(MemoryError::InvalidArgument);
        }
        let mut flags = 0;
        if permissions.readable() {
            flags |= servicekit::sys::MEMORY_MAP_READ;
        }
        if permissions.writable() {
            flags |= servicekit::sys::MEMORY_MAP_WRITE;
        }
        if permissions.executable() {
            flags |= servicekit::sys::MEMORY_MAP_EXEC;
        }
        if flags == 0
            || flags & servicekit::sys::MEMORY_MAP_WRITE != 0
                && flags & servicekit::sys::MEMORY_MAP_EXEC != 0
        {
            return Err(MemoryError::InvalidArgument);
        }

        if let Some(source_offset) = source_offset {
            let source = self.source.ok_or(MemoryError::InvalidArgument)?;
            reservation.map_object(
                source.object.as_handle(),
                source_offset,
                image_offset,
                bytes.len() as u64,
                flags | servicekit::sys::MEMORY_MAP_SHARED | servicekit::sys::MEMORY_MAP_IMMUTABLE,
            )?;
            return Ok(());
        }

        let object = MemoryObject::new(bytes.len())?;
        object.map_persistent(bytes.len(), true)?;
        object.write_region(0, bytes)?;
        let handle = object.native_handle().ok_or(MemoryError::Unsupported)?;
        reservation.map_object(handle, 0, image_offset, bytes.len() as u64, flags)?;
        Ok(())
    }

    fn release(&mut self, mut reservation: Self::Reservation) -> Result<(), Self::Error> {
        match reservation.release() {
            Ok(()) => Ok(()),
            Err(error) => {
                // Keep the token alive for an explicit retry instead of relying
                // on ImageReservation::drop, which is necessarily best-effort.
                self.pending_releases.push(reservation);
                Err(error)
            }
        }
    }
}
