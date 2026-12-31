use super::{MemoryError, OwnedHandle};
use crate::sys;
use naos_idl::{
    CallError, Invocation, ProtocolClientEndpoint, ResourceTransferBuilder, memory_object,
};

pub struct MemoryObject {
    handle: OwnedHandle,
    /// Extent when this process created the object.  A capability that
    /// arrived over a transfer has no local extent, and the kernel
    /// enforces the bound when a service maps it.
    size: Option<u64>,
    /// Mapping installed by `map_persistent`, reused by every later
    /// `read_region`/`write_region`.
    region: core::cell::RefCell<Option<MappedMemory>>,
}

/// A submitted seal request. The caller supplies a readiness adapter and
/// polls completion, keeping Tokio and servicekit out of this crate.
pub struct SealOperation {
    invocation: Invocation,
    completed: bool,
}

/// A pending immutable conversion retains the object until sealing finishes.
pub struct ImmutableOperation {
    object: MemoryObject,
    seal: SealOperation,
}

impl SealOperation {
    pub fn handle(&self) -> sys::Handle {
        self.invocation.get()
    }

    pub fn try_complete(&mut self) -> Result<bool, MemoryError> {
        if self.completed {
            return Ok(true);
        }
        match memory_object::take_seal(&mut self.invocation, &mut []) {
            Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => Ok(false),
            result => {
                result.map_err(map_seal_error)?;
                self.completed = true;
                Ok(true)
            }
        }
    }
}

impl ImmutableOperation {
    pub fn handle(&self) -> sys::Handle {
        self.seal.handle()
    }

    pub fn try_complete(&mut self) -> Result<bool, MemoryError> {
        self.seal.try_complete()
    }

    pub fn finish(self) -> Result<OwnedHandle, MemoryError> {
        if !self.seal.completed {
            return Err(MemoryError::WouldBlock);
        }
        self.object.into_read_only()
    }

    /// Finish sealing and retain DUPLICATE on the resulting read-only
    /// capability. Loaders use this for immutable snapshots that must be
    /// consumed by more than one mapping transaction.
    pub fn finish_duplicateable(self) -> Result<OwnedHandle, MemoryError> {
        if !self.seal.completed {
            return Err(MemoryError::WouldBlock);
        }
        self.object.into_read_only_duplicateable()
    }
}

/// A bounded capability view over a MemoryObject. The handle is a
/// restricted capability to the same storage identity; creating a view
/// does not allocate pages or another kernel storage object.
pub struct MemoryView {
    handle: OwnedHandle,
    size: u64,
    region: core::cell::RefCell<Option<MappedMemory>>,
}

impl MemoryObject {
    pub fn new(size: usize) -> Result<Self, MemoryError> {
        Self::create(size, 0)
    }

    pub fn new_sealable(size: usize) -> Result<Self, MemoryError> {
        Self::create(size, sys::MEMORY_FLAG_SEALABLE)
    }

    /// Allocate private RAM that can be sealed and used as a loader source.
    pub fn new_library_image(size: usize) -> Result<Self, MemoryError> {
        Self::create(
            size,
            sys::MEMORY_FLAG_SEALABLE | sys::MEMORY_FLAG_LOADER_IMAGE,
        )
    }

    fn create(size: usize, flags: u32) -> Result<Self, MemoryError> {
        if size == 0 {
            return Err(MemoryError::InvalidArgument);
        }
        let mut handle = sys::HANDLE_INVALID;
        let status = unsafe { sys::_na_memory_create(size as u64, flags.into(), &mut handle) };
        if status != sys::STATUS_OK || handle == sys::HANDLE_INVALID {
            return Err(map_status(status));
        }
        Ok(Self {
            handle: unsafe { OwnedHandle::from_raw(handle) },
            size: Some(size as u64),
            region: core::cell::RefCell::new(None),
        })
    }

    /// Take ownership of an already-transferred capability.
    ///
    /// ServiceDirectory resources are moved to the caller and therefore
    /// do not necessarily carry the DUPLICATE meta-right.  Wrapping the
    /// received handle must not attempt to duplicate it.
    pub fn from_owned(handle: OwnedHandle) -> Self {
        let size = handle_size(&handle);
        Self {
            handle,
            size,
            region: core::cell::RefCell::new(None),
        }
    }

    pub fn duplicate_from(source: &OwnedHandle) -> Result<Self, MemoryError> {
        let handle = source.duplicate(0).map_err(map_status)?;
        Ok(Self::from_owned(handle))
    }

    pub fn as_handle(&self) -> &OwnedHandle {
        &self.handle
    }

    /// Extent of the region in bytes, when it is known locally.
    pub fn size(&self) -> Option<u64> {
        self.size
    }

    /// Create a bounded view relative to this capability. The returned
    /// capability cannot be widened by choosing a different operation
    /// offset later; nested views are attenuated against the parent.
    pub fn subspan(&self, offset: u64, length: u64) -> Result<MemoryView, MemoryError> {
        if length == 0 {
            return Err(MemoryError::InvalidArgument);
        }
        if let Some(size) = self.size {
            if offset > size || length > size - offset {
                return Err(MemoryError::InvalidArgument);
            }
        }
        let restricted = self.handle.duplicate(0).map_err(map_status)?;
        let restriction = sys::HandleRestriction {
            struct_size: core::mem::size_of::<sys::HandleRestriction>() as u32,
            flags: sys::RESTRICTION_RANGE,
            view_offset: offset,
            view_length: length,
            ..sys::HandleRestriction::default()
        };
        let handle = restricted.restrict(&restriction).map_err(map_status)?;
        Ok(MemoryView {
            handle,
            size: length,
            region: core::cell::RefCell::new(None),
        })
    }

    pub fn slice(&self, offset: u64, length: u64) -> Result<MemoryView, MemoryError> {
        self.subspan(offset, length)
    }

    /// Return the native capability handle when the transport needs to
    /// put the object into a NaOS resource table.  Linux has no native
    /// handle table, so the platform implementation returns `None`.
    pub fn native_handle(&self) -> Option<&OwnedHandle> {
        Some(&self.handle)
    }

    pub fn into_handle(self) -> OwnedHandle {
        self.handle
    }

    /// Submit a seal request. Drop writable mappings before polling it.
    pub fn begin_seal(&self) -> Result<SealOperation, MemoryError> {
        // The MemoryObject keeps the target handle. The invocation owns
        // its own reference once submit succeeds.
        let target = core::mem::ManuallyDrop::new(unsafe {
            ProtocolClientEndpoint::from_raw(self.handle.get())
        });
        let invocation = memory_object::submit_seal(
            &target,
            &memory_object::seal_request {},
            ResourceTransferBuilder::new(),
            &mut [],
            0,
        )
        .map_err(map_seal_error)?;
        Ok(SealOperation {
            invocation,
            completed: false,
        })
    }

    pub fn begin_into_immutable(mut self) -> Result<ImmutableOperation, MemoryError> {
        if let Some(mut mapping) = self.region.get_mut().take() {
            mapping.unmap()?;
        }
        let seal = self.begin_seal()?;
        Ok(ImmutableOperation { object: self, seal })
    }

    pub fn into_read_only(self) -> Result<OwnedHandle, MemoryError> {
        self.into_read_only_with_meta_rights(0)
    }

    pub fn into_read_only_duplicateable(self) -> Result<OwnedHandle, MemoryError> {
        self.into_read_only_with_meta_rights(sys::RIGHT_DUPLICATE | sys::RIGHT_INSPECT)
    }

    fn into_read_only_with_meta_rights(self, meta_rights: u64) -> Result<OwnedHandle, MemoryError> {
        let restriction = sys::HandleRestriction {
            struct_size: core::mem::size_of::<sys::HandleRestriction>() as u32,
            flags: sys::RESTRICTION_PROTOCOL_RIGHTS
                | if meta_rights != 0 {
                    sys::RESTRICTION_META_RIGHTS
                } else {
                    0
                },
            scope: 0,
            revision: 0,
            features: 0,
            meta_rights,
            protocol_rights: sys::MEMORY_RIGHT_READ
                | sys::MEMORY_RIGHT_MAP
                | sys::MEMORY_RIGHT_INFO,
            ..sys::HandleRestriction::default()
        };
        let restricted = self.handle.duplicate(0).map_err(map_status)?;
        restricted.restrict(&restriction).map_err(map_status)
    }

    /// Install one bounded read/write mapping for direct data-plane users.
    /// The capability's protocol rights still decide whether the
    /// requested flags are admitted by the kernel.
    pub fn map(&self, offset: u64, length: usize, flags: u32) -> Result<MappedMemory, MemoryError> {
        if length == 0 {
            return Err(MemoryError::InvalidArgument);
        }
        if let Some(size) = self.size {
            check_view_range(offset, length as u64, size)?;
        }
        map(self.handle.get(), offset, length, flags)
    }

    pub fn map_all(&self, flags: u32) -> Result<MappedMemory, MemoryError> {
        let size = self.size.ok_or(MemoryError::InvalidArgument)?;
        self.map(
            0,
            usize::try_from(size).map_err(|_| MemoryError::InvalidArgument)?,
            flags,
        )
    }

    /// Borrow stable bytes directly from immutable backing.
    pub fn map_immutable(&self) -> Result<MappedMemory, MemoryError> {
        self.map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_IMMUTABLE)
    }

    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
        let mut mapping = map(
            self.handle.get(),
            offset,
            data.len(),
            sys::MEMORY_MAP_READ
                | sys::MEMORY_MAP_WRITE
                | sys::MEMORY_MAP_SHARED
                | sys::MEMORY_MAP_POPULATE,
        )?;
        mapping.as_mut_slice().copy_from_slice(data);
        Ok(())
    }

    pub fn read_at(&self, offset: u64, data: &mut [u8]) -> Result<(), MemoryError> {
        let mapping = map(
            self.handle.get(),
            offset,
            data.len(),
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_POPULATE,
        )?;
        data.copy_from_slice(mapping.as_slice());
        Ok(())
    }

    /// Install the mapping that later `read_region`/`write_region` calls
    /// reuse.  A block service runs one I/O after another through the same
    /// buffer, so keeping the mapping avoids a MEMORY_MAP/MEMORY_UNMAP
    /// pair per transfer; the mapping is torn down with the object.
    pub fn map_persistent(&self, length: usize, writable: bool) -> Result<(), MemoryError> {
        if length == 0 || length % super::MEMORY_PAGE_SIZE != 0 {
            return Err(MemoryError::InvalidArgument);
        }
        let flags = if writable {
            sys::MEMORY_MAP_READ
                | sys::MEMORY_MAP_WRITE
                | sys::MEMORY_MAP_SHARED
                | sys::MEMORY_MAP_POPULATE
        } else {
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_POPULATE
        };
        let mapping = map(self.handle.get(), 0, length, flags)?;
        *self.region.borrow_mut() = Some(mapping);
        Ok(())
    }

    /// Write through the persistent mapping.  This performs no syscall at
    /// all once `map_persistent` has installed it.
    pub fn write_region(&self, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
        let mut region = self.region.borrow_mut();
        let Some(mapping) = region.as_mut() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(MemoryError::InvalidArgument)?;
        let target = mapping
            .as_mut_slice()
            .get_mut(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        target.copy_from_slice(data);
        Ok(())
    }

    /// Read through the persistent mapping; no syscall once installed.
    pub fn read_region(&self, offset: u64, data: &mut [u8]) -> Result<(), MemoryError> {
        let region = self.region.borrow();
        let Some(mapping) = region.as_ref() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(MemoryError::InvalidArgument)?;
        let source = mapping
            .as_slice()
            .get(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        data.copy_from_slice(source);
        Ok(())
    }

    /// Borrow a read-only slice directly from the persistent mapping with zero
    /// syscalls and zero intermediate copies.
    pub fn with_persistent_read<T>(
        &self,
        offset: u64,
        length: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, MemoryError> {
        let region = self.region.borrow();
        let Some(mapping) = region.as_ref() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(length)
            .ok_or(MemoryError::InvalidArgument)?;
        let slice = mapping
            .as_slice()
            .get(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        Ok(f(slice))
    }

    /// Borrow a mutable slice directly from the persistent mapping with zero
    /// syscalls and zero intermediate copies.
    pub fn with_persistent_write<T>(
        &self,
        offset: u64,
        length: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, MemoryError> {
        let mut region = self.region.borrow_mut();
        let Some(mapping) = region.as_mut() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(length)
            .ok_or(MemoryError::InvalidArgument)?;
        let slice = mapping
            .as_mut_slice()
            .get_mut(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        Ok(f(slice))
    }
}

impl MemoryView {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn map(&self, offset: u64, length: usize, flags: u32) -> Result<MappedMemory, MemoryError> {
        check_view_range(offset, length as u64, self.size)?;
        map(self.handle.get(), offset, length, flags)
    }

    pub fn map_all(&self, flags: u32) -> Result<MappedMemory, MemoryError> {
        self.map(
            0,
            usize::try_from(self.size).map_err(|_| MemoryError::InvalidArgument)?,
            flags,
        )
    }

    pub fn as_handle(&self) -> &OwnedHandle {
        &self.handle
    }

    pub fn into_handle(self) -> OwnedHandle {
        self.handle
    }

    pub fn subspan(&self, offset: u64, length: u64) -> Result<MemoryView, MemoryError> {
        if length == 0 || offset > self.size || length > self.size - offset {
            return Err(MemoryError::InvalidArgument);
        }
        let restricted = self.handle.duplicate(0).map_err(map_status)?;
        let restriction = sys::HandleRestriction {
            struct_size: core::mem::size_of::<sys::HandleRestriction>() as u32,
            flags: sys::RESTRICTION_RANGE,
            view_offset: offset,
            view_length: length,
            ..sys::HandleRestriction::default()
        };
        let handle = restricted.restrict(&restriction).map_err(map_status)?;
        Ok(MemoryView {
            handle,
            size: length,
            region: core::cell::RefCell::new(None),
        })
    }

    pub fn slice(&self, offset: u64, length: u64) -> Result<MemoryView, MemoryError> {
        self.subspan(offset, length)
    }

    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
        check_view_range(offset, data.len() as u64, self.size)?;
        let mut mapping = map(
            self.handle.get(),
            offset,
            data.len(),
            sys::MEMORY_MAP_READ
                | sys::MEMORY_MAP_WRITE
                | sys::MEMORY_MAP_SHARED
                | sys::MEMORY_MAP_POPULATE,
        )?;
        mapping.as_mut_slice().copy_from_slice(data);
        Ok(())
    }

    pub fn read_at(&self, offset: u64, data: &mut [u8]) -> Result<(), MemoryError> {
        check_view_range(offset, data.len() as u64, self.size)?;
        let mapping = map(
            self.handle.get(),
            offset,
            data.len(),
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_POPULATE,
        )?;
        data.copy_from_slice(mapping.as_slice());
        Ok(())
    }

    pub fn map_persistent(&self, length: usize, writable: bool) -> Result<(), MemoryError> {
        check_view_range(0, length as u64, self.size)?;
        let flags = if writable {
            sys::MEMORY_MAP_READ
                | sys::MEMORY_MAP_WRITE
                | sys::MEMORY_MAP_SHARED
                | sys::MEMORY_MAP_POPULATE
        } else {
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_POPULATE
        };
        *self.region.borrow_mut() = Some(map(self.handle.get(), 0, length, flags)?);
        Ok(())
    }

    pub fn write_region(&self, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
        let mut region = self.region.borrow_mut();
        let Some(mapping) = region.as_mut() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(MemoryError::InvalidArgument)?;
        let target = mapping
            .as_mut_slice()
            .get_mut(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        target.copy_from_slice(data);
        Ok(())
    }

    pub fn read_region(&self, offset: u64, data: &mut [u8]) -> Result<(), MemoryError> {
        let region = self.region.borrow();
        let Some(mapping) = region.as_ref() else {
            return Err(MemoryError::Unsupported);
        };
        let start = usize::try_from(offset).map_err(|_| MemoryError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(MemoryError::InvalidArgument)?;
        let source = mapping
            .as_slice()
            .get(start..end)
            .ok_or(MemoryError::InvalidArgument)?;
        data.copy_from_slice(source);
        Ok(())
    }
}

/// Owns a persistent exact-address reservation for a multi-segment image.
/// Dropping or explicitly releasing it asks the kernel to unmap every
/// token-owned MemoryObject segment and release the remaining gaps.
pub struct ImageReservation {
    base: u64,
    length: u64,
    image_offset: u64,
    image_length: u64,
    token: u64,
}

impl ImageReservation {
    pub fn reserve(hint: u64, length: u64) -> Result<Self, MemoryError> {
        Self::reserve_with_flags(hint, length, 0)
    }

    pub fn reserve_inheritable(hint: u64, length: u64) -> Result<Self, MemoryError> {
        Self::reserve_with_flags(hint, length, sys::MEMORY_RESERVE_INHERIT)
    }

    fn reserve_with_flags(hint: u64, length: u64, flags: u32) -> Result<Self, MemoryError> {
        if length == 0 || length % super::MEMORY_PAGE_SIZE as u64 != 0 {
            return Err(MemoryError::InvalidArgument);
        }
        let mut frame = sys::MemoryReserveFrame {
            struct_size: core::mem::size_of::<sys::MemoryReserveFrame>() as u32,
            flags,
            hint,
            length,
            address: 0,
            token: 0,
            reserved0: 0,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_reserve(&mut frame) };
        if status != sys::STATUS_OK {
            return Err(map_status(status));
        }
        if frame.address == 0 || frame.token == 0 {
            if frame.token != 0 {
                let mut release = sys::MemoryReleaseReservationFrame {
                    struct_size: core::mem::size_of::<sys::MemoryReleaseReservationFrame>() as u32,
                    flags: 0,
                    token: frame.token,
                    reserved0: 0,
                    reserved1: 0,
                };
                let _ = unsafe { sys::_na_memory_release_reservation(&mut release) };
            }
            return Err(MemoryError::Io);
        }
        Ok(Self {
            base: frame.address,
            length,
            image_offset: 0,
            image_length: length,
            token: frame.token,
        })
    }

    pub fn base(&self) -> u64 {
        self.base + self.image_offset
    }

    pub fn length(&self) -> u64 {
        self.image_length
    }

    /// Includes alignment padding owned by the same reservation token.
    pub fn reserved_length(&self) -> u64 {
        self.length
    }

    /// Select an image-sized window inside a larger reservation. The
    /// reservation token still owns the full range and releases it all.
    pub fn select_image_range(&mut self, offset: u64, length: u64) -> Result<(), MemoryError> {
        if self.token == 0 || length == 0 || offset > self.length || length > self.length - offset {
            return Err(MemoryError::InvalidArgument);
        }
        self.image_offset = offset;
        self.image_length = length;
        Ok(())
    }

    /// Map one page-aligned MemoryObject range at its exact image offset.
    /// Access flags are a permission ceiling: later `protect` calls may
    /// only reduce them. W+X is rejected by both this adapter and kernel.
    pub fn map_object(
        &self,
        object: &OwnedHandle,
        object_offset: u64,
        image_offset: u64,
        length: u64,
        access_flags: u32,
    ) -> Result<u64, MemoryError> {
        if !length.is_multiple_of(super::MEMORY_PAGE_SIZE as u64) {
            return Err(MemoryError::InvalidArgument);
        }
        self.map_object_bytes(object, object_offset, image_offset, length, access_flags)
    }

    /// Map bytes from a memory object into a reserved image range. The
    /// kernel rounds the mapped range to pages and zero-fills the final
    /// partial page, which is needed for ELF file tails.
    pub fn map_object_bytes(
        &self,
        object: &OwnedHandle,
        object_offset: u64,
        image_offset: u64,
        length: u64,
        access_flags: u32,
    ) -> Result<u64, MemoryError> {
        let page = super::MEMORY_PAGE_SIZE as u64;
        let allowed = sys::MEMORY_MAP_READ
            | sys::MEMORY_MAP_WRITE
            | sys::MEMORY_MAP_EXEC
            | sys::MEMORY_MAP_SHARED
            | sys::MEMORY_MAP_IMMUTABLE;
        if self.token == 0
            || length == 0
            || object_offset % page != 0
            || image_offset % page != 0
            || image_offset > self.image_length
            || length > u64::MAX - (page - 1)
            || length
                .checked_add(page - 1)
                .map(|rounded| rounded & !(page - 1))
                .is_none_or(|rounded| rounded > self.image_length - image_offset)
            || access_flags == 0
            || access_flags & !allowed != 0
            || access_flags & (sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_EXEC)
                == (sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_EXEC)
        {
            return Err(MemoryError::InvalidArgument);
        }
        let address = self
            .base()
            .checked_add(image_offset)
            .ok_or(MemoryError::InvalidArgument)?;
        let mut frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags: access_flags | sys::MEMORY_MAP_RESERVED,
            hint: address,
            object: object.get(),
            pager: sys::HANDLE_INVALID,
            offset: object_offset,
            length,
            address: 0,
            data_offset: 0,
            reserved0: self.token,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_map(&mut frame) };
        if status != sys::STATUS_OK {
            return Err(map_status(status));
        }
        if frame.address != address {
            return Err(MemoryError::Io);
        }
        Ok(frame.address)
    }

    /// Reduce permissions on one exact token-owned mapping VMA.
    pub fn protect(
        &self,
        image_offset: u64,
        length: u64,
        access_flags: u32,
    ) -> Result<(), MemoryError> {
        let page = super::MEMORY_PAGE_SIZE as u64;
        let allowed =
            sys::MEMORY_PROTECT_READ | sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC;
        if self.token == 0
            || length == 0
            || image_offset % page != 0
            || length % page != 0
            || image_offset > self.image_length
            || length > self.image_length - image_offset
            || access_flags == 0
            || access_flags & !allowed != 0
            || access_flags & (sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC)
                == (sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC)
        {
            return Err(MemoryError::InvalidArgument);
        }
        let address = self
            .base()
            .checked_add(image_offset)
            .ok_or(MemoryError::InvalidArgument)?;
        let mut frame = sys::MemoryProtectFrame {
            struct_size: core::mem::size_of::<sys::MemoryProtectFrame>() as u32,
            flags: access_flags | sys::MEMORY_PROTECT_RESERVED,
            address,
            length,
            reserved0: self.token,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_protect(&mut frame) };
        if status == sys::STATUS_OK {
            Ok(())
        } else {
            Err(map_status(status))
        }
    }

    pub fn release(&mut self) -> Result<(), MemoryError> {
        if self.token == 0 {
            return Ok(());
        }
        let mut frame = sys::MemoryReleaseReservationFrame {
            struct_size: core::mem::size_of::<sys::MemoryReleaseReservationFrame>() as u32,
            flags: 0,
            token: self.token,
            reserved0: 0,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_release_reservation(&mut frame) };
        if status != sys::STATUS_OK {
            return Err(map_status(status));
        }
        self.base = 0;
        self.length = 0;
        self.image_offset = 0;
        self.image_length = 0;
        self.token = 0;
        Ok(())
    }
}

impl Drop for ImageReservation {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub struct MappedMemory {
    address: *mut u8,
    map_address: *mut u8,
    map_length: usize,
    length: usize,
}

impl MappedMemory {
    pub fn mapped_length(&self) -> usize {
        self.map_length
    }

    /// Reserve private, zero-filled user memory backed by anonymous pages.
    pub fn anonymous(length: usize) -> Result<Self, MemoryError> {
        map(
            sys::HANDLE_INVALID,
            0,
            length,
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE,
        )
    }

    /// Return the mapping's raw base pointer without creating a Rust
    /// reference to its contents. Device MMIO callers must use volatile
    /// pointer operations and keep this mapping alive for every access.
    pub fn as_ptr(&self) -> *const u8 {
        self.address.cast_const()
    }

    /// Return the mutable raw base pointer without creating a Rust
    /// reference to device memory. The mapping must include write rights;
    /// callers are responsible for bounded volatile accesses.
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.address
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the mapping is owned by `self` and remains live for the
        // returned borrow.
        unsafe { core::slice::from_raw_parts(self.address, self.length) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the mapping was created with MEMORY_MAP_WRITE and is
        // uniquely owned by this value.
        unsafe { core::slice::from_raw_parts_mut(self.address, self.length) }
    }

    /// Reduce or replace access on this exact mapping through the VM
    /// adapter. Callers must not keep mutable aliases after removing write
    /// access, and must retain this mapping while borrowed views exist.
    pub fn protect(&self, access_flags: u32) -> Result<(), MemoryError> {
        let allowed =
            sys::MEMORY_PROTECT_READ | sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC;
        if self.map_address.is_null()
            || access_flags & !allowed != 0
            || access_flags & (sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC)
                == (sys::MEMORY_PROTECT_WRITE | sys::MEMORY_PROTECT_EXEC)
        {
            return Err(MemoryError::InvalidArgument);
        }
        let mut frame = sys::MemoryProtectFrame {
            struct_size: core::mem::size_of::<sys::MemoryProtectFrame>() as u32,
            flags: access_flags,
            address: self.map_address as u64,
            length: self.map_length as u64,
            reserved0: 0,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_protect(&mut frame) };
        if status == sys::STATUS_OK {
            Ok(())
        } else {
            Err(map_status(status))
        }
    }

    /// Remove the process VMA and report failure without discarding its
    /// owner. Callers that revoke a physical lease must confirm this
    /// succeeds before releasing the backing capability.
    pub fn unmap(&mut self) -> Result<(), MemoryError> {
        if self.map_address.is_null() {
            return Ok(());
        }
        let mut frame = sys::MemoryUnmapFrame {
            struct_size: core::mem::size_of::<sys::MemoryUnmapFrame>() as u32,
            flags: 0,
            address: self.map_address as u64,
            length: self.map_length as u64,
            reserved0: 0,
            reserved1: 0,
        };
        let status = unsafe { sys::_na_memory_unmap(&mut frame) };
        if status != sys::STATUS_OK {
            return Err(map_status(status));
        }
        self.address = core::ptr::null_mut();
        self.map_address = core::ptr::null_mut();
        self.map_length = 0;
        self.length = 0;
        Ok(())
    }
}

impl Drop for MappedMemory {
    fn drop(&mut self) {
        let _ = self.unmap();
    }
}

fn map(
    handle: sys::Handle,
    offset: u64,
    length: usize,
    flags: u32,
) -> Result<MappedMemory, MemoryError> {
    if length == 0 {
        return Err(MemoryError::InvalidArgument);
    }
    let mut frame = sys::MemoryMapFrame {
        struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
        flags,
        hint: 0,
        object: handle,
        pager: 0,
        offset,
        length: u64::try_from(length).map_err(|_| MemoryError::InvalidArgument)?,
        address: 0,
        data_offset: 0,
        reserved0: 0,
        reserved1: 0,
    };
    let status = unsafe { sys::_na_memory_map(&mut frame) };
    if status != sys::STATUS_OK || frame.address == 0 {
        return Err(if status == sys::STATUS_OK {
            MemoryError::Io
        } else {
            map_status(status)
        });
    }
    let page = 4096_u64;
    let delta = usize::try_from(frame.data_offset).map_err(|_| MemoryError::InvalidArgument)?;
    let map_length = length
        .checked_add(delta)
        .ok_or(MemoryError::InvalidArgument)?;
    Ok(MappedMemory {
        address: (frame.address as usize + delta) as *mut u8,
        map_address: frame.address as *mut u8,
        map_length: map_length
            .checked_add((page - 1) as usize)
            .ok_or(MemoryError::InvalidArgument)?
            & !(page as usize - 1),
        length,
    })
}

pub fn map_anonymous(length: usize, flags: u32) -> Result<MappedMemory, MemoryError> {
    map(sys::HANDLE_INVALID, 0, length, flags)
}

pub fn map_read_at(
    handle: &OwnedHandle,
    offset: u64,
    length: usize,
) -> Result<MappedMemory, MemoryError> {
    map(handle.get(), offset, length, sys::MEMORY_MAP_READ)
}

pub fn map_write_at(
    handle: &OwnedHandle,
    offset: u64,
    length: usize,
) -> Result<MappedMemory, MemoryError> {
    map(
        handle.get(),
        offset,
        length,
        sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
    )
}

/// Run `f` over a request region named by a raw capability handle.
///
/// A server that took the generic `naos_idl::IncomingRequest` path holds
/// its resources as handles rather than as an owned wrapper, so the region
/// is mapped by value; the handle stays valid only for the dispatch that
/// received it.
pub fn with_region_read<T>(
    handle: sys::Handle,
    offset: u64,
    length: usize,
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T, MemoryError> {
    let mapping = map(handle, offset, length, sys::MEMORY_MAP_READ)?;
    Ok(f(mapping.as_slice()))
}

/// Run `f` over a request region the service writes into.  The mapping is
/// shared so the caller observes the writes when the invocation completes.
pub fn with_region_write<T>(
    handle: sys::Handle,
    offset: u64,
    length: usize,
    f: impl FnOnce(&mut [u8]) -> T,
) -> Result<T, MemoryError> {
    let mut mapping = map(
        handle,
        offset,
        length,
        sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
    )?;
    Ok(f(mapping.as_mut_slice()))
}

pub fn map_read(handle: &OwnedHandle, length: usize) -> Result<MappedMemory, MemoryError> {
    map_read_at(handle, 0, length)
}

pub fn map_write(handle: &OwnedHandle, length: usize) -> Result<MappedMemory, MemoryError> {
    map_write_at(handle, 0, length)
}

fn map_seal_error(error: CallError) -> MemoryError {
    match error {
        CallError::Status(status) => map_status(status),
        CallError::Outcome {
            execution: 0,
            protocol_error,
            ..
        } => match protocol_error {
            memory_object::SEAL_ERROR_EACCES => MemoryError::AccessDenied,
            memory_object::SEAL_ERROR_EBUSY => MemoryError::WouldBlock,
            memory_object::SEAL_ERROR_ENOTSUP => MemoryError::Unsupported,
            _ => MemoryError::Io,
        },
        _ => MemoryError::Io,
    }
}

fn map_status(status: sys::Status) -> MemoryError {
    match status {
        sys::STATUS_INVALID_ARGUMENT => MemoryError::InvalidArgument,
        sys::STATUS_ACCESS_DENIED => MemoryError::AccessDenied,
        sys::STATUS_WOULD_BLOCK => MemoryError::WouldBlock,
        sys::STATUS_NOT_SUPPORTED => MemoryError::Unsupported,
        _ => MemoryError::Io,
    }
}

fn check_view_range(offset: u64, length: u64, size: u64) -> Result<(), MemoryError> {
    if length == 0 || offset > size || length > size - offset {
        Err(MemoryError::InvalidArgument)
    } else {
        Ok(())
    }
}

fn handle_size(handle: &OwnedHandle) -> Option<u64> {
    let mut info = sys::HandleInfo {
        struct_size: core::mem::size_of::<sys::HandleInfo>() as u32,
        ..sys::HandleInfo::default()
    };
    (unsafe { sys::_na_handle_get_info(handle.get(), &mut info) } == sys::STATUS_OK)
        .then_some(info.view_length)
}
