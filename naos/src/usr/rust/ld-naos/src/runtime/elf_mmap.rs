//! NaOS mapping adapter for the shared `elf_loader` image pipeline.
//!
//! The loader writes through a private writable alias while it copies and relocates
//! an image. Final target mappings are installed only after relocation, using
//! the per-page permissions recorded by the crate. This keeps executable pages
//! free of writable target mappings and leaves reservation ownership with the
//! runtime module table.

use core::ptr::{NonNull, copy_nonoverlapping, write_bytes};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use naos_elf_loader_core::{
    ELF_PAGE_SIZE, MapFlags, MappedRegion, Mmap, MmapError, PageSize, ProtFlags, RegionAccess,
    ScannedProgramHeader, SpaceInit, SpaceLayout, VmAddr,
};
use naos_idl::OwnedHandle;
use naos_memory::{ImageReservation, MappedMemory, MemoryError, MemoryObject};
use naos_sys::loader::{Outcome, Stage};
use std::sync::{Arc, Mutex, MutexGuard};
use std::vec::Vec;

const PAGE: usize = ELF_PAGE_SIZE as usize;
const ALIAS_FLAGS: u32 = naos_sys::MEMORY_MAP_READ | naos_sys::MEMORY_MAP_WRITE;

pub(crate) trait MappingSource {
    fn handle(&self) -> &OwnedHandle;
    fn shared_offset(&self, offset: usize, relocated: &[u8]) -> Option<u64>;
}

type Reservation = Arc<Mutex<Option<ImageReservation>>>;
type LastRegion = Arc<Mutex<Option<Arc<RegionState>>>>;
type FileSourceSlot = Arc<Mutex<Option<FileSource>>>;

struct FileSource {
    object: OwnedHandle,
    // `FileBacking` carries the reader's opaque descriptor; its retained
    // mapping handle may be a distinct capability duplicate.
    descriptor: isize,
    offset: u64,
    length: u64,
    share_readonly: bool,
    load_segments: Vec<FileSegment>,
}

#[derive(Clone, Copy)]
struct FileSegment {
    image_offset: u64,
    offset: u64,
    file_length: u64,
}

/// One mapper instance belongs to one image-load transaction.
#[derive(Clone, Default)]
pub(crate) struct NaosMmap {
    reservation: Reservation,
    region: LastRegion,
    failure: Arc<Mutex<Option<Outcome>>>,
    file_source: FileSourceSlot,
}

struct RegionState {
    base: VmAddr,
    length: usize,
    object: naos_idl::OwnedHandle,
    alias: Mutex<Option<MappedMemory>>,
    alias_address: AtomicUsize,
    permissions: Mutex<Vec<u32>>,
    reservation: Reservation,
    direct: bool,
    finalized: AtomicBool,
}

/// `MappedMemory` is a process VMA. Access is serialized by `alias`, and the
/// mapping outlives every pointer returned by `RegionAccess`.
unsafe impl Send for RegionState {}
unsafe impl Sync for RegionState {}

#[derive(Clone)]
pub struct NaosRegion(Arc<RegionState>);

impl NaosMmap {
    pub(crate) fn failure(&self) -> Option<Outcome> {
        *lock(&self.failure)
    }

    fn memory_failure(&self, error: MemoryError, stage: Stage) -> MmapError {
        *lock(&self.failure) = Some(crate::runtime_image::memory_error(error, stage));
        map_memory_error(error)
    }

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn use_reservation(&self, reservation: ImageReservation) -> Result<(), MmapError> {
        let mut pending = lock(&self.reservation);
        if pending.is_some() {
            return Err(MmapError::InvalidMappedRegionRange);
        }
        *pending = Some(reservation);
        Ok(())
    }

    pub(crate) fn use_file_source(
        &self,
        object: OwnedHandle,
        descriptor: isize,
        offset: u64,
        length: u64,
        share_readonly: bool,
        program_headers: &[ScannedProgramHeader],
    ) -> Result<(), MmapError> {
        if length == 0 || offset.checked_add(length).is_none() {
            return Err(MmapError::InvalidMappedRegionRange);
        }
        let mut source = lock(&self.file_source);
        if source.is_some() {
            return Err(MmapError::InvalidMappedRegionRange);
        }
        let mut load_segments = Vec::new();
        load_segments
            .try_reserve_exact(program_headers.len())
            .map_err(|_| MmapError::InvalidMappedRegionRange)?;
        let min_vaddr = program_headers
            .iter()
            .filter(|header| header.program_type == 1)
            .map(|header| {
                u64::try_from(header.virtual_address)
                    .map(|vaddr| vaddr & !(PAGE as u64 - 1))
            })
            .try_fold(u64::MAX, |acc, vaddr| Ok(acc.min(vaddr?)))
            .map_err(|_: core::num::TryFromIntError| MmapError::InvalidMappedRegionRange)?;
        for header in program_headers
            .iter()
            .filter(|header| header.program_type == 1 && header.file_size != 0)
        {
            let header_vaddr = u64::try_from(header.virtual_address)
                .map_err(|_| MmapError::InvalidMappedRegionRange)?;
            let aligned_vaddr = header_vaddr & !(PAGE as u64 - 1);
            let image_offset = aligned_vaddr
                .checked_sub(min_vaddr)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            let header_offset = u64::try_from(header.file_offset)
                .map_err(|_| MmapError::InvalidMappedRegionRange)?;
            let prefix = header_offset % PAGE as u64;
            let aligned_offset = header_offset - prefix;
            let file_length = u64::try_from(header.file_size)
                .map_err(|_| MmapError::InvalidMappedRegionRange)?
                .checked_add(prefix)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            load_segments.push(FileSegment {
                image_offset,
                offset: aligned_offset,
                file_length,
            });
        }
        *source = Some(FileSource {
            object,
            descriptor,
            offset,
            length,
            share_readonly,
            load_segments,
        });
        Ok(())
    }

    /// Install target mappings and transfer their reservation to the caller.
    /// The loaded `RegionAccess` keeps the immutable backing and read alias.
    pub(crate) fn finish(
        &self,
        source: Option<&dyn MappingSource>,
    ) -> Result<ImageReservation, MmapError> {
        let region = lock(&self.region)
            .as_ref()
            .cloned()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        region.finish(source)?;
        let reservation = lock(&self.reservation)
            .take()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        Ok(reservation)
    }

    /// Release a reservation retained by a failed load transaction.
    pub(crate) fn release_pending(&self) -> Result<(), (MemoryError, ImageReservation)> {
        let Some(mut reservation) = lock(&self.reservation).take() else {
            return Ok(());
        };
        match reservation.release() {
            Ok(()) => Ok(()),
            Err(error) => Err((error, reservation)),
        }
    }
}

impl RegionState {
    fn finish(&self, source: Option<&dyn MappingSource>) -> Result<(), MmapError> {
        if self.finalized.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.direct {
            // Direct immutable mappings already received their final per-page
            // permissions during ELF loading, so inject the final protection
            // failure at this commit boundary as well.
            #[cfg(feature = "smoke-faults")]
            if super::faults::take(Stage::Protect) {
                return Err(map_memory_error(MemoryError::Io));
            }
            self.finalized.store(true, Ordering::Release);
            return Ok(());
        }
        let reservation = lock(&self.reservation);
        let mapping = reservation
            .as_ref()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        // Cached ELF views keep the alias alive. Drop write access before
        // installing any executable page backed by the same object.
        let mut alias_guard = lock(&self.alias);
        let alias = alias_guard
            .as_mut()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        alias
            .protect(naos_sys::MEMORY_PROTECT_READ)
            .map_err(map_memory_error)?;
        let permissions = lock(&self.permissions);
        let shared_offset = |page: usize| {
            if permissions[page] & naos_sys::MEMORY_MAP_WRITE != 0 {
                return None;
            }
            let offset = page * PAGE;
            source?.shared_offset(offset, &alias.as_slice()[offset..offset + PAGE])
        };
        let mut page = 0;
        while page < permissions.len() {
            let flags = permissions[page];
            if flags == 0 {
                page += 1;
                continue;
            }
            let start = page;
            let shared = shared_offset(page);
            page += 1;
            while page < permissions.len()
                && permissions[page] == flags
                && shared_offset(page)
                    == shared.map(|offset| offset + ((page - start) * PAGE) as u64)
            {
                page += 1;
            }
            let image_offset = start
                .checked_mul(PAGE)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            let length = (page - start)
                .checked_mul(PAGE)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            let (object, offset, flags) = match (source, shared) {
                (Some(image), Some(offset)) => (
                    image.handle(),
                    offset,
                    flags | naos_sys::MEMORY_MAP_SHARED | naos_sys::MEMORY_MAP_IMMUTABLE,
                ),
                _ => (&self.object, image_offset as u64, flags),
            };
            mapping
                .map_object(object, offset, image_offset as u64, length as u64, flags)
                .map_err(map_memory_error)?;
        }
        #[cfg(feature = "smoke-faults")]
        if super::faults::take(Stage::Protect) {
            return Err(map_memory_error(MemoryError::Io));
        }
        drop(permissions);
        drop(reservation);

        self.finalized.store(true, Ordering::Release);
        Ok(())
    }

    fn record_permissions(
        &self,
        address: VmAddr,
        length: usize,
        prot: ProtFlags,
    ) -> Result<(), MmapError> {
        let start = address
            .get()
            .checked_sub(self.base.get())
            .filter(|offset| offset.is_multiple_of(PAGE))
            .ok_or_else(|| {
                log::error!(
                    "ELF permission range starts outside image: address={:#x} base={:#x} length={length:#x} image_length={:#x}",
                    address.get(),
                    self.base.get(),
                    self.length
                );
                MmapError::InvalidMappedRegionRange
            })?;
        // An empty PT_LOAD contributes an empty protection range.
        if !length.is_multiple_of(PAGE) {
            log::error!("ELF permission range is not page aligned: length={length:#x}");
            return Err(MmapError::InvalidMappedRegionRange);
        }
        let end = start
            .checked_add(length)
            .filter(|end| *end <= self.length)
            .ok_or_else(|| {
                log::error!(
                    "ELF permission range exceeds image: start={start:#x} length={length:#x} image_length={:#x}",
                    self.length
                );
                MmapError::InvalidMappedRegionRange
            })?;
        let flags = protection_flags(prot);
        if self.finalized.load(Ordering::Acquire) {
            log::error!("ELF permission update after image finalization");
            return Err(MmapError::InvalidMappedRegionRange);
        }
        let mut permissions = lock(&self.permissions);
        permissions[start / PAGE..end / PAGE].fill(flags);
        Ok(())
    }
}

impl Mmap for NaosMmap {
    type Region = NaosRegion;

    fn page_size(&self) -> PageSize {
        PageSize::Base
    }

    unsafe fn create_space(
        &self,
        layout: SpaceLayout,
        _prot: ProtFlags,
        init: SpaceInit,
    ) -> naos_elf_loader_core::Result<MappedRegion<Self::Region>> {
        if matches!(init, SpaceInit::File { .. }) {
            if lock(&self.file_source).is_some() {
                return Err(MmapError::FileMappingUnsupported.into());
            }
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        if layout.len == 0
            || !layout.len.is_multiple_of(PAGE)
            || layout.align < PAGE
            || !layout.align.is_power_of_two()
            || !layout.offset.is_multiple_of(PAGE)
        {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }

        let reserve_length = layout
            .len
            .checked_add(layout.align - PAGE)
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if !reserve_length.is_multiple_of(PAGE) {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        let direct = lock(&self.file_source).is_some();
        let pending = lock(&self.reservation).take();
        let reservation = if let Some(reservation) = pending {
            let expected = layout.addr.map(|address| address.get() as u64);
            if expected != Some(reservation.base())
                || reservation.length() != layout.len as u64
                || layout.offset.wrapping_sub(reservation.base() as usize) & (layout.align - 1) != 0
            {
                *lock(&self.reservation) = Some(reservation);
                return Err(MmapError::InvalidMappedRegionRange.into());
            }
            reservation
        } else {
            // The child inherits the module table and must be able to
            // release its own copy of the complete image on dlclose.
            #[cfg(feature = "smoke-faults")]
            if super::faults::take(Stage::Reserve) {
                return Err(self.memory_failure(MemoryError::Io, Stage::Reserve).into());
            }
            let mut reservation = ImageReservation::reserve_inheritable(
                layout.addr.map_or(0, |address| address.get() as u64),
                reserve_length as u64,
            )
            .map_err(|e| self.memory_failure(e, Stage::Reserve))?;
            let raw_base = reservation.base();
            let padding = layout.offset.wrapping_sub(raw_base as usize) & (layout.align - 1);
            if !padding.is_multiple_of(PAGE)
                || padding
                    .checked_add(layout.len)
                    .is_none_or(|end| end > reserve_length)
            {
                return Err(MmapError::InvalidMappedRegionRange.into());
            }
            reservation
                .select_image_range(padding as u64, layout.len as u64)
                .map_err(map_memory_error)?;
            reservation
        };
        let base = VmAddr::new(reservation.base() as usize);
        let (object, alias) = if direct {
            (OwnedHandle::invalid(), None)
        } else {
            let object =
                MemoryObject::new(layout.len).map_err(|e| self.memory_failure(e, Stage::Map))?;
            let alias = object
                .map(0, layout.len, ALIAS_FLAGS | naos_sys::MEMORY_MAP_SHARED)
                .map_err(|e| self.memory_failure(e, Stage::Map))?;
            (object.into_handle(), Some(alias))
        };
        let alias_address = alias
            .as_ref()
            .map_or(base.get(), |alias| alias.as_ptr() as usize);
        let state = Arc::new(RegionState {
            base,
            length: layout.len,
            object,
            alias_address: AtomicUsize::new(alias_address),
            alias: Mutex::new(alias),
            permissions: Mutex::new(vec![0; layout.len / PAGE]),
            reservation: self.reservation.clone(),
            direct,
            finalized: AtomicBool::new(false),
        });
        *lock(&self.reservation) = Some(reservation);
        *lock(&self.region) = Some(state.clone());
        #[cfg(feature = "smoke-faults")]
        if super::faults::take(Stage::Map) {
            return Err(self.memory_failure(MemoryError::Io, Stage::Map).into());
        }
        Ok(MappedRegion::new(NaosRegion(state)))
    }

    unsafe fn alias_space(
        &self,
        _addr: VmAddr,
        _len: usize,
    ) -> naos_elf_loader_core::Result<MappedRegion<Self::Region>> {
        Err(MmapError::InvalidMappedRegionRange.into())
    }

    unsafe fn map_zero_at(
        &self,
        addr: VmAddr,
        length: usize,
        prot: ProtFlags,
        _flags: naos_elf_loader_core::MapFlags,
    ) -> naos_elf_loader_core::Result<()> {
        let state = lock(&self.region)
            .as_ref()
            .cloned()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if state.direct {
            let reservation = lock(&state.reservation);
            let reservation = reservation
                .as_ref()
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            let object = MemoryObject::new(length)
                .map_err(|error| {
                    log::error!(
                        "anonymous zero backing allocation failed address={:#x} length={length:#x}: {error:?}",
                        addr.get()
                    );
                    self.memory_failure(error, Stage::Map)
                })?;
            reservation
                .map_object(
                    object.as_handle(),
                    0,
                    addr.get()
                        .checked_sub(state.base.get())
                        .ok_or(MmapError::InvalidMappedRegionRange)? as u64,
                    length as u64,
                    protection_flags(prot),
                )
                .map_err(|error| {
                    log::error!(
                        "anonymous zero backing map failed address={:#x} length={length:#x} image_offset={:#x}: {error:?}",
                        addr.get(),
                        addr.get().saturating_sub(state.base.get())
                    );
                    self.memory_failure(error, Stage::Map)
                })?;
        }
        state.record_permissions(addr, length, prot)?;
        Ok(())
    }

    unsafe fn map_file_at(
        &self,
        addr: VmAddr,
        length: usize,
        prot: ProtFlags,
        _flags: MapFlags,
        offset: usize,
        fd: isize,
    ) -> naos_elf_loader_core::Result<()> {
        let state = lock(&self.region)
            .as_ref()
            .cloned()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if !state.direct || !length.is_multiple_of(PAGE) || offset % PAGE != 0 {
            log::error!(
                "ELF file mapping arguments invalid: direct={} length={length:#x} offset={offset:#x}",
                state.direct
            );
            return Err(MmapError::FileMappingUnsupported.into());
        }
        let source = lock(&self.file_source);
        let source = source
            .as_ref()
            .filter(|source| source.descriptor == fd)
            .ok_or_else(|| {
                log::error!("ELF file mapping source mismatch: fd={fd}");
                MmapError::InvalidMappedRegionRange
            })?;
        let relative = (offset as u64)
            .checked_sub(source.offset)
            .filter(|relative| *relative < source.length)
            .ok_or_else(|| {
                log::error!(
                    "ELF file mapping offset outside source: offset={offset:#x} source_offset={:#x} source_length={:#x}",
                    source.offset,
                    source.length
                );
                MmapError::InvalidMappedRegionRange
            })?;
        let image_offset = addr
            .get()
            .checked_sub(state.base.get())
            .filter(|offset| offset.is_multiple_of(PAGE))
            .ok_or_else(|| {
                log::error!(
                    "ELF mapped segment address outside image: address={:#x} base={:#x} image_length={:#x}",
                    addr.get(),
                    state.base.get(),
                    state.length
                );
                MmapError::InvalidMappedRegionRange
            })? as u64;
        let segment = source
            .load_segments
            .iter()
            .find(|segment| {
                segment.image_offset == image_offset
                    && segment.offset == relative
                    && segment
                        .file_length
                        .checked_add(PAGE as u64 - 1)
                        .is_some_and(|rounded| rounded & !(PAGE as u64 - 1) == length as u64)
            })
            .ok_or_else(|| {
                log::error!(
                    "ELF file mapping does not match a validated PT_LOAD: relative={relative:#x} length={length:#x}"
                );
                MmapError::InvalidMappedRegionRange
            })?;
        if segment.file_length > source.length - relative {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        let full_length = segment.file_length / PAGE as u64 * PAGE as u64;
        let mut access = protection_flags(prot);
        if access & naos_sys::MEMORY_MAP_WRITE == 0 && source.share_readonly {
            access |= naos_sys::MEMORY_MAP_SHARED | naos_sys::MEMORY_MAP_IMMUTABLE;
        }
        let reservation = lock(&state.reservation);
        let reservation = reservation
            .as_ref()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if full_length != 0 {
            reservation
                .map_object(
                    &source.object,
                    offset as u64,
                    image_offset,
                    full_length,
                    access,
                )
                .map_err(|error| {
                    log::error!(
                        "ELF file backing map failed address={:#x} offset={offset:#x} length={full_length:#x}: {error:?}",
                        addr.get()
                    );
                    self.memory_failure(error, Stage::Map)
                })?;
        }
        let tail_length = segment.file_length - full_length;
        if tail_length != 0 {
            // The kernel copies the final partial page and zero-fills the
            // remainder before installing it, so the mapping can use its
            // final permissions directly. Adding WRITE here made RX text
            // tails non-executable and exposed read-only data tails as RW.
            let tail_access = protection_flags(prot);
            reservation
                .map_object_bytes(
                    &source.object,
                    (offset as u64) + full_length,
                    image_offset + full_length,
                    tail_length,
                    tail_access,
                )
                .map_err(|error| {
                    log::error!(
                        "ELF file tail map failed address={:#x} offset={:#x} length={tail_length:#x}: {error:?}",
                        addr.get(),
                        (offset as u64) + full_length
                    );
                    self.memory_failure(error, Stage::Map)
                })?;
        }
        state.record_permissions(addr, length, prot)?;
        Ok(())
    }

    unsafe fn munmap(&self, addr: VmAddr, length: usize) -> naos_elf_loader_core::Result<()> {
        let state = lock(&self.region)
            .as_ref()
            .cloned()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if addr != state.base || length != state.length {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        let pending = lock(&self.reservation).take();
        if let Some(mut reservation) = pending {
            if let Err(error) = reservation.release() {
                *lock(&self.reservation) = Some(reservation);
                return Err(map_memory_error(error).into());
            }
        }
        Ok(())
    }

    unsafe fn madvise(
        &self,
        _addr: VmAddr,
        _length: usize,
        _behavior: naos_elf_loader_core::MadviseAdvice,
    ) -> naos_elf_loader_core::Result<()> {
        Ok(())
    }

    unsafe fn mprotect(
        &self,
        addr: VmAddr,
        length: usize,
        prot: ProtFlags,
    ) -> naos_elf_loader_core::Result<()> {
        let state = lock(&self.region)
            .as_ref()
            .cloned()
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        let prot = staging_protection(prot);
        if state.direct {
            lock(&state.reservation)
                .as_ref()
                .ok_or(MmapError::InvalidMappedRegionRange)?
                .protect(
                    addr.get()
                        .checked_sub(state.base.get())
                        .ok_or(MmapError::InvalidMappedRegionRange)? as u64,
                    length as u64,
                    protection_flags(prot),
                )
                .map_err(|error| {
                    log::error!(
                        "ELF target protection update failed address={:#x} image_offset={:#x} length={length:#x} flags={:#x}: {error:?}",
                        addr.get(),
                        addr.get().saturating_sub(state.base.get()),
                        protection_flags(prot)
                    );
                    map_memory_error(error)
                })?;
        }
        state.record_permissions(addr, length, prot)?;
        Ok(())
    }
}

impl RegionAccess for NaosRegion {
    fn addr(&self) -> VmAddr {
        self.0.base
    }

    fn len(&self) -> usize {
        self.0.length
    }

    unsafe fn read_bytes(
        &self,
        offset: usize,
        destination: &mut [u8],
    ) -> naos_elf_loader_core::Result<()> {
        let pointer = self.pointer(offset, destination.len())?;
        unsafe { copy_nonoverlapping(pointer, destination.as_mut_ptr(), destination.len()) };
        Ok(())
    }

    unsafe fn write_bytes(&self, offset: usize, source: &[u8]) -> naos_elf_loader_core::Result<()> {
        if self.0.finalized.load(Ordering::Acquire) {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        let end = offset
            .checked_add(source.len())
            .filter(|end| *end <= self.0.length)
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if !source.is_empty()
            && lock(&self.0.permissions)[offset / PAGE..(end - 1) / PAGE + 1]
                .iter()
                .any(|flags| *flags != 0 && flags & naos_sys::MEMORY_MAP_WRITE == 0)
        {
            log::error!(
                "ELF write targets non-writable pages: offset={offset:#x} length={:#x}",
                source.len()
            );
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        if self.0.direct {
            let pointer = self.pointer(offset, source.len())?;
            unsafe { core::ptr::copy_nonoverlapping(source.as_ptr(), pointer, source.len()) };
        } else {
            let mut alias = lock(&self.0.alias);
            let alias = alias.as_mut().ok_or(MmapError::InvalidMappedRegionRange)?;
            alias.as_mut_slice()[offset..end].copy_from_slice(source);
        }
        Ok(())
    }

    unsafe fn zero_bytes(&self, offset: usize, length: usize) -> naos_elf_loader_core::Result<()> {
        if self.0.finalized.load(Ordering::Acquire) {
            return Err(MmapError::InvalidMappedRegionRange.into());
        }
        let alias_guard = if self.0.direct {
            let end = offset
                .checked_add(length)
                .filter(|end| *end <= self.0.length)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            if length != 0
                && lock(&self.0.permissions)[offset / PAGE..(end - 1) / PAGE + 1]
                    .iter()
                    .any(|flags| flags & naos_sys::MEMORY_MAP_WRITE == 0)
            {
                log::error!(
                    "ELF zero targets non-writable pages: offset={offset:#x} length={length:#x}"
                );
                return Err(MmapError::InvalidMappedRegionRange.into());
            }
            None
        } else {
            let end = offset
                .checked_add(length)
                .filter(|end| *end <= self.0.length)
                .ok_or(MmapError::InvalidMappedRegionRange)?;
            if length != 0
                && lock(&self.0.permissions)[offset / PAGE..(end - 1) / PAGE + 1]
                    .iter()
                    .any(|flags| *flags != 0 && flags & naos_sys::MEMORY_MAP_WRITE == 0)
            {
                log::error!(
                    "ELF zero targets non-writable pages: offset={offset:#x} length={length:#x}"
                );
                return Err(MmapError::InvalidMappedRegionRange.into());
            }
            Some(lock(&self.0.alias))
        };
        let pointer = self.pointer(offset, length)?;
        unsafe { write_bytes(pointer, 0, length) };
        drop(alias_guard);
        Ok(())
    }

    unsafe fn borrow_bytes(&self, offset: usize, length: usize) -> Option<&'static [u8]> {
        let pointer = self.pointer(offset, length).ok()?;
        Some(unsafe { core::slice::from_raw_parts(pointer, length) })
    }

    unsafe fn host_ptr(&self, offset: usize) -> Option<NonNull<u8>> {
        // NativeCodeExecutor calls this pointer directly. After relocation
        // code and mutable globals must use the final PT_LOAD addresses.
        if self.0.finalized.load(Ordering::Acquire) {
            if offset >= self.0.length || lock(&self.0.permissions)[offset / PAGE] == 0 {
                return None;
            }
            return NonNull::new(self.0.base.get().checked_add(offset)? as *mut u8);
        }
        self.pointer(offset, 1).ok().and_then(NonNull::new)
    }

    unsafe fn madvise(
        &self,
        _offset: usize,
        _length: usize,
        _behavior: naos_elf_loader_core::MadviseAdvice,
    ) -> naos_elf_loader_core::Result<()> {
        Ok(())
    }

    unsafe fn mprotect(
        &self,
        offset: usize,
        length: usize,
        prot: ProtFlags,
    ) -> naos_elf_loader_core::Result<()> {
        let prot = staging_protection(prot);
        let address = self
            .0
            .base
            .get()
            .checked_add(offset)
            .map(VmAddr::new)
            .ok_or(MmapError::InvalidMappedRegionRange)?;
        if self.0.direct {
            let reservation = lock(&self.0.reservation);
            reservation
                .as_ref()
                .ok_or(MmapError::InvalidMappedRegionRange)?
                .protect(offset as u64, length as u64, protection_flags(prot))
                .map_err(|error| {
                    log::error!(
                        "ELF mapped-region protection failed address={:#x} offset={offset:#x} length={length:#x} flags={:#x} image_length={:#x}: {error:?}",
                        address.get(),
                        protection_flags(prot),
                        self.0.length
                    );
                    map_memory_error(error)
                })?;
        }
        self.0.record_permissions(address, length, prot)?;
        Ok(())
    }
}

impl NaosRegion {
    fn pointer(&self, offset: usize, length: usize) -> Result<*mut u8, MmapError> {
        let pointer = offset
            .checked_add(length)
            .filter(|end| *end <= self.0.length)
            .and_then(|_| {
                self.0
                    .alias_address
                    .load(Ordering::Acquire)
                    .checked_add(offset)
            })
            .map(|address| address as *mut u8);
        if pointer.is_none() {
            log::error!(
                "ELF region pointer out of range: offset={offset:#x} length={length:#x} image_length={:#x}",
                self.0.length
            );
        }
        pointer.ok_or(MmapError::InvalidMappedRegionRange)
    }
}

fn protection_flags(prot: ProtFlags) -> u32 {
    let mut flags = 0;
    if prot.contains(ProtFlags::PROT_READ) {
        flags |= naos_sys::MEMORY_MAP_READ;
    }
    if prot.contains(ProtFlags::PROT_WRITE) {
        flags |= naos_sys::MEMORY_MAP_WRITE;
    }
    if prot.contains(ProtFlags::PROT_EXEC) {
        flags |= naos_sys::MEMORY_MAP_EXEC;
    }
    flags
}

fn staging_protection(prot: ProtFlags) -> ProtFlags {
    if prot.contains(ProtFlags::PROT_WRITE) && prot.contains(ProtFlags::PROT_EXEC) {
        ProtFlags::PROT_READ | ProtFlags::PROT_WRITE
    } else {
        prot
    }
}

fn map_memory_error(error: MemoryError) -> MmapError {
    let code = match error {
        MemoryError::InvalidArgument => 22,
        MemoryError::AccessDenied => 13,
        MemoryError::WouldBlock => 11,
        MemoryError::Unsupported => 95,
        MemoryError::Io => 5,
    };
    MmapError::MmapAnonymousFailed { code }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
