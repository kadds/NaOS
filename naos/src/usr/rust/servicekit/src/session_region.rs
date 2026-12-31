//! Session-level pre-registered shared memory regions (`RegisteredRegionTable`
//! on the server side and `SessionRegionPool` on the client side).
//!
//! Both NaOS (`MemoryObject` + persistent shared mapping) and Linux (`memfd` +
//! persistent mapping) share the exact same quota, bounds, rights, and
//! reference-counted lifetime contract: steady-state data-plane transfers
//! execute with 0 `map`/`unmap` syscalls, 0 page faults, and 0 TLB shootdowns.

use std::collections::HashMap;
use std::sync::Arc;

use crate::memory::{MEMORY_PAGE_SIZE, MemoryError, MemoryObject};
use crate::sys;

pub const DEFAULT_MAX_REGIONS_PER_SESSION: usize = 4;
pub const DEFAULT_MAX_BYTES_PER_SESSION: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegionError {
    InvalidArgument,
    AccessDenied,
    NotFound,
    QuotaExceeded,
    Memory(MemoryError),
}

impl From<MemoryError> for RegionError {
    fn from(err: MemoryError) -> Self {
        Self::Memory(err)
    }
}

/// One persistently mapped shared memory region owned by a service session.
///
/// Wrapped in `Arc` so `unregister` or session disconnect removes the table
/// entry immediately while any in-flight request finishes safely before the
/// single `unmap` executes on `Drop`.
pub struct RegisteredRegion {
    id: u32,
    size: usize,
    rights: u64,
    memory: MemoryObject,
}

impl RegisteredRegion {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn rights(&self) -> u64 {
        self.rights
    }

    fn check_bounds(&self, offset: u64, length: usize) -> Result<(), RegionError> {
        let end = offset
            .checked_add(length as u64)
            .ok_or(RegionError::InvalidArgument)?;
        if end > self.size as u64 {
            return Err(RegionError::InvalidArgument);
        }
        Ok(())
    }

    pub fn read_into(&self, offset: u64, dst: &mut [u8]) -> Result<(), RegionError> {
        if self.rights & sys::MEMORY_RIGHT_READ == 0 {
            return Err(RegionError::AccessDenied);
        }
        self.check_bounds(offset, dst.len())?;
        self.memory.read_region(offset, dst)?;
        Ok(())
    }

    pub fn write_from(&self, offset: u64, src: &[u8]) -> Result<(), RegionError> {
        if self.rights & sys::MEMORY_RIGHT_WRITE == 0 {
            return Err(RegionError::AccessDenied);
        }
        self.check_bounds(offset, src.len())?;
        self.memory.write_region(offset, src)?;
        Ok(())
    }

    pub fn with_read_slice<T>(
        &self,
        offset: u64,
        length: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, RegionError> {
        if self.rights & sys::MEMORY_RIGHT_READ == 0 {
            return Err(RegionError::AccessDenied);
        }
        self.check_bounds(offset, length)?;
        Ok(self.memory.with_persistent_read(offset, length, f)?)
    }

    pub fn with_write_slice<T>(
        &self,
        offset: u64,
        length: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, RegionError> {
        if self.rights & sys::MEMORY_RIGHT_WRITE == 0 {
            return Err(RegionError::AccessDenied);
        }
        self.check_bounds(offset, length)?;
        Ok(self.memory.with_persistent_write(offset, length, f)?)
    }
}

/// Per-session table of pre-registered shared memory regions.
pub struct RegisteredRegionTable {
    max_regions: usize,
    max_total_bytes: usize,
    total_bytes: usize,
    next_id: u32,
    regions: HashMap<u32, Arc<RegisteredRegion>>,
}

impl Default for RegisteredRegionTable {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_REGIONS_PER_SESSION,
            DEFAULT_MAX_BYTES_PER_SESSION,
        )
    }
}

impl RegisteredRegionTable {
    pub fn new(max_regions: usize, max_total_bytes: usize) -> Self {
        Self {
            max_regions,
            max_total_bytes,
            total_bytes: 0,
            next_id: 1,
            regions: HashMap::new(),
        }
    }

    pub fn register(
        &mut self,
        memory: MemoryObject,
        size: usize,
        rights: u64,
    ) -> Result<u32, RegionError> {
        if size == 0 || size % MEMORY_PAGE_SIZE != 0 {
            return Err(RegionError::InvalidArgument);
        }
        if rights & sys::MEMORY_RIGHT_MAP == 0 {
            return Err(RegionError::AccessDenied);
        }
        if (rights & (sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE)) == 0 {
            return Err(RegionError::AccessDenied);
        }
        if self.regions.len() >= self.max_regions {
            return Err(RegionError::QuotaExceeded);
        }
        let new_total = self
            .total_bytes
            .checked_add(size)
            .ok_or(RegionError::QuotaExceeded)?;
        if new_total > self.max_total_bytes {
            return Err(RegionError::QuotaExceeded);
        }
        if let Some(actual) = memory.size() {
            if (size as u64) > actual {
                return Err(RegionError::InvalidArgument);
            }
        }

        let writable = (rights & sys::MEMORY_RIGHT_WRITE) != 0;
        memory.map_persistent(size, writable)?;

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.total_bytes = new_total;
        self.regions.insert(
            id,
            Arc::new(RegisteredRegion {
                id,
                size,
                rights,
                memory,
            }),
        );
        Ok(id)
    }

    pub fn get(&self, region_id: u32) -> Result<Arc<RegisteredRegion>, RegionError> {
        self.regions
            .get(&region_id)
            .cloned()
            .ok_or(RegionError::NotFound)
    }

    pub fn unregister(&mut self, region_id: u32) -> Result<(), RegionError> {
        let removed = self
            .regions
            .remove(&region_id)
            .ok_or(RegionError::NotFound)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.size);
        Ok(())
    }

    pub fn clear(&mut self) {
        self.regions.clear();
        self.total_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.regions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(target_os = "naos")]
    pub fn register_from_raw_handle(
        &mut self,
        handle: sys::Handle,
        size: usize,
        requested_rights: u64,
    ) -> Result<u32, RegionError> {
        let info = naos_idl::handle_info(handle).map_err(|_| RegionError::AccessDenied)?;
        if info.binding != sys::BINDING_MEMORY_OBJECT || info.scope != sys::SCOPE_MEMORY_OBJECT {
            return Err(RegionError::InvalidArgument);
        }
        let mut dup: sys::Handle = sys::HANDLE_INVALID;
        let status = unsafe { sys::_na_handle_duplicate(handle, 0, &mut dup) };
        if status != sys::STATUS_OK || dup == sys::HANDLE_INVALID {
            return Err(RegionError::AccessDenied);
        }
        let owned = unsafe { naos_idl::OwnedHandle::from_raw(dup) };
        let memory = MemoryObject::from_owned(owned);
        let effective_rights = requested_rights & info.protocol_rights;
        self.register(memory, size, effective_rights)
    }

    #[cfg(not(target_os = "naos"))]
    pub fn register_from_raw_handle(
        &mut self,
        _handle: sys::Handle,
        _size: usize,
        _requested_rights: u64,
    ) -> Result<u32, RegionError> {
        Err(RegionError::InvalidArgument)
    }
}

/// Client-side fixed-slot shared memory pool backed by one persistently mapped
/// `MemoryObject`.
pub struct SessionRegionPool {
    memory: MemoryObject,
    slot_size: usize,
    slot_count: usize,
    free_slots: Vec<usize>,
    region_id: u32,
}

impl SessionRegionPool {
    pub fn new(slot_size: usize, slot_count: usize) -> Result<Self, RegionError> {
        if slot_size == 0 || slot_size % MEMORY_PAGE_SIZE != 0 || slot_count == 0 {
            return Err(RegionError::InvalidArgument);
        }
        let total = slot_size
            .checked_mul(slot_count)
            .ok_or(RegionError::InvalidArgument)?;
        let memory = MemoryObject::new(total)?;
        memory.map_persistent(total, true)?;
        let free_slots = (0..slot_count).rev().collect();
        Ok(Self {
            memory,
            slot_size,
            slot_count,
            free_slots,
            region_id: 0,
        })
    }

    pub fn set_region_id(&mut self, region_id: u32) {
        self.region_id = region_id;
    }

    pub fn region_id(&self) -> u32 {
        self.region_id
    }

    pub fn memory(&self) -> &MemoryObject {
        &self.memory
    }

    pub fn slot_size(&self) -> usize {
        self.slot_size
    }

    pub fn slot_count(&self) -> usize {
        self.slot_count
    }

    pub fn total_size(&self) -> usize {
        self.slot_size * self.slot_count
    }

    pub fn acquire_slot(&mut self) -> Option<usize> {
        self.free_slots.pop()
    }

    pub fn release_slot(&mut self, slot: usize) {
        if slot < self.slot_count && !self.free_slots.contains(&slot) {
            self.free_slots.push(slot);
        }
    }

    pub fn slot_offset(&self, slot: usize) -> u64 {
        (slot * self.slot_size) as u64
    }

    pub fn write_slot(&self, slot: usize, data: &[u8]) -> Result<(), RegionError> {
        if slot >= self.slot_count || data.len() > self.slot_size {
            return Err(RegionError::InvalidArgument);
        }
        self.memory.write_region(self.slot_offset(slot), data)?;
        Ok(())
    }

    pub fn read_slot(&self, slot: usize, dst: &mut [u8]) -> Result<(), RegionError> {
        if slot >= self.slot_count || dst.len() > self.slot_size {
            return Err(RegionError::InvalidArgument);
        }
        self.memory.read_region(self.slot_offset(slot), dst)?;
        Ok(())
    }
}
