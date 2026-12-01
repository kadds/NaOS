//! ELF64 x86-64 ET_DYN single-image planning and transactional mapping.

use crate::{DynamicSymbolObject, ImageLinkError, link_sysv_et_dyn_image};

/// ELF page size assumed by this image planner.
pub const ELF_PAGE_SIZE: u64 = 4096;
const ELF_HEADER_SIZE: usize = 64;
const ELF_PROGRAM_HEADER_SIZE: usize = 56;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;

/// Select the program header table without imposing an executable entry point.
pub(crate) fn et_dyn_program_headers<E>(elf: &[u8]) -> Result<&[u8], EtDynImageError<E>> {
    if elf.len() < ELF_HEADER_SIZE || &elf[..4] != b"\x7fELF" {
        return Err(EtDynImageError::InvalidElf);
    }
    if elf[4] != 2
        || elf[5] != 1
        || elf[6] != 1
        || u16at(elf, 16) != ET_DYN
        || u16at(elf, 18) != EM_X86_64
        || u32at(elf, 20) != 1
    {
        return Err(EtDynImageError::UnsupportedElf);
    }
    if u16at(elf, 52) as usize != ELF_HEADER_SIZE
        || u16at(elf, 54) as usize != ELF_PROGRAM_HEADER_SIZE
    {
        return Err(EtDynImageError::InvalidElf);
    }
    let count = u16at(elf, 56) as usize;
    let offset = usize::try_from(u64at(elf, 32)).map_err(|_| EtDynImageError::InvalidElf)?;
    if count == 0 || offset < ELF_HEADER_SIZE {
        return Err(EtDynImageError::InvalidElf);
    }
    let size = count
        .checked_mul(ELF_PROGRAM_HEADER_SIZE)
        .ok_or(EtDynImageError::InvalidElf)?;
    let end = offset
        .checked_add(size)
        .ok_or(EtDynImageError::InvalidElf)?;
    elf.get(offset..end).ok_or(EtDynImageError::InvalidElf)
}

fn validate_load_header<E>(elf: &[u8], header: &[u8]) -> Result<(), EtDynImageError<E>> {
    let offset = u64at(header, 8);
    let vaddr = u64at(header, 16);
    let filesz = u64at(header, 32);
    let memsz = u64at(header, 40);
    let align = u64at(header, 48);
    if filesz > memsz
        || offset
            .checked_add(filesz)
            .filter(|end| *end <= elf.len() as u64)
            .is_none()
        || vaddr.checked_add(memsz).is_none()
        || (align > 1 && (!align.is_power_of_two() || vaddr % align != offset % align))
    {
        return Err(EtDynImageError::MalformedSegment);
    }
    Ok(())
}

/// Translate a metadata range contained in one unambiguous, file-backed PT_LOAD.
pub(crate) fn file_backing(
    elf: &[u8],
    headers: &[u8],
    addr: u64,
    size: u64,
) -> Option<core::ops::Range<usize>> {
    let end = addr.checked_add(size)?;
    let mut range = None;
    for header in headers.chunks_exact(ELF_PROGRAM_HEADER_SIZE) {
        if u32at(header, 0) != PT_LOAD {
            continue;
        }
        validate_load_header::<core::convert::Infallible>(elf, header).ok()?;
        let load_addr = u64at(header, 16);
        let memsz = u64at(header, 40);
        if memsz == 0 || addr >= load_addr + memsz || end <= load_addr {
            continue;
        }
        let offset = addr.checked_sub(load_addr)?;
        let filesz = u64at(header, 32);
        if range.is_some() || offset > filesz || size > filesz - offset {
            return None;
        }
        let start = usize::try_from(u64at(header, 8) + offset).ok()?;
        range = Some(start..start.checked_add(usize::try_from(size).ok()?)?);
    }
    range
}

pub(crate) const DYNAMIC_ENTRY_SIZE: usize = 16;

pub(crate) fn file_dynamic_table<'a, E>(
    elf: &'a [u8],
    headers: &[u8],
) -> Result<(u64, &'a [u8]), EtDynImageError<E>> {
    let mut dynamic = None;
    for header in headers.chunks_exact(ELF_PROGRAM_HEADER_SIZE) {
        if u32at(header, 0) != PT_DYNAMIC {
            continue;
        }
        if dynamic.is_some() {
            return Err(EtDynImageError::DuplicateDynamicSegment);
        }
        let offset = u64at(header, 8);
        let addr = u64at(header, 16);
        let size = u64at(header, 32);
        let memsz = u64at(header, 40);
        if size == 0
            || size % DYNAMIC_ENTRY_SIZE as u64 != 0
            || size > memsz
            || addr.checked_add(memsz).is_none()
            || offset
                .checked_add(size)
                .filter(|end| *end <= elf.len() as u64)
                .is_none()
        {
            return Err(EtDynImageError::MalformedSegment);
        }
        dynamic = Some((offset, addr, size));
    }
    let (offset, addr, size) = dynamic.ok_or(EtDynImageError::MissingDynamicSegment)?;
    let backing = file_backing(elf, headers, addr, size)
        .filter(|backing| backing.start as u64 == offset)
        .ok_or(EtDynImageError::DynamicOutsideLoadSegment)?;
    Ok((addr, &elf[backing]))
}

/// Permissions requested for one page or contiguous mapping run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PagePermissions(u8);

impl PagePermissions {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXECUTE: Self = Self(4);
    pub const READ_WRITE: Self = Self(3);
    pub const READ_EXECUTE: Self = Self(5);

    pub const fn readable(self) -> bool {
        self.0 & 1 != 0
    }
    pub const fn writable(self) -> bool {
        self.0 & 2 != 0
    }
    pub const fn executable(self) -> bool {
        self.0 & 4 != 0
    }
}

/// One contiguous run of pages with identical permissions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageRun {
    /// Offset from the reserved image base.
    pub offset: u64,
    /// Run length, always a non-zero multiple of [`ELF_PAGE_SIZE`].
    pub size: u64,
    pub permissions: PagePermissions,
}

/// Parsed ELF segment coordinates and image layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImagePlan {
    /// Lowest page-aligned PT_LOAD virtual address, before bias.
    pub image_vaddr_start: u64,
    /// Page-aligned reserved span length.
    pub image_size: u64,
    /// Unbiased ELF entry point.
    pub entry_vaddr: u64,
    /// PT_DYNAMIC virtual address.
    pub dynamic_vaddr: u64,
    /// PT_DYNAMIC byte size.
    pub dynamic_size: u64,
    /// Number of pages represented in the caller's permissions workspace.
    pub page_count: usize,
}

/// Failures while parsing, planning, linking, or installing an image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EtDynImageError<E> {
    InvalidElf,
    UnsupportedElf,
    MalformedSegment,
    MissingLoadSegment,
    MissingDynamicSegment,
    DuplicateDynamicSegment,
    DynamicOutsideLoadSegment,
    EntryNotExecutable,
    ImageTooLarge,
    WorkspaceTooSmall,
    OverlappingFileRanges,
    WriteExecutePage,
    AddressOverflow,
    Link(ImageLinkError),
    Backend(E),
    /// Mapping failed and rollback also failed; the reservation may remain live.
    RollbackFailure {
        operation: E,
        release: E,
    },
    /// Link failed and releasing the reservation also failed.
    LinkRollbackFailure {
        link: ImageLinkError,
        release: E,
    },
    /// Address calculation failed and releasing the reservation also failed.
    AddressRollbackFailure(E),
}

/// Validate and plan a SysV ELF64 x86-64 ET_DYN image.
///
/// `page_permissions` must have room for the resulting image pages. Unsupported
/// GNU-hash-only objects are rejected later by the existing dynamic-symbol API.
pub fn plan_sysv_et_dyn_image<E>(
    elf: &[u8],
    page_permissions: &mut [PagePermissions],
) -> Result<ImagePlan, EtDynImageError<E>> {
    let headers = et_dyn_program_headers(elf)?;
    let entry = u64at(elf, 24);
    let mut lowest = u64::MAX;
    let mut highest = 0u64;
    let mut load_count = 0usize;
    let mut entry_executable = false;
    for header in headers.chunks_exact(ELF_PROGRAM_HEADER_SIZE) {
        if u32at(header, 0) != PT_LOAD {
            continue;
        }
        validate_load_header(elf, header)?;
        let flags = u32at(header, 4);
        let vaddr = u64at(header, 16);
        let memsz = u64at(header, 40);
        if memsz == 0 {
            continue;
        }
        load_count += 1;
        lowest = lowest.min(vaddr);
        highest = highest.max(
            vaddr
                .checked_add(memsz)
                .ok_or(EtDynImageError::MalformedSegment)?,
        );
        if flags & PF_X != 0 && entry >= vaddr && entry < vaddr + memsz {
            entry_executable = true;
        }
    }
    if load_count == 0 {
        return Err(EtDynImageError::MissingLoadSegment);
    }
    let image_start = lowest & !(ELF_PAGE_SIZE - 1);
    let image_end = highest
        .checked_add(ELF_PAGE_SIZE - 1)
        .ok_or(EtDynImageError::ImageTooLarge)?
        & !(ELF_PAGE_SIZE - 1);
    let image_size = image_end
        .checked_sub(image_start)
        .ok_or(EtDynImageError::ImageTooLarge)?;
    let pages_u64 = image_size / ELF_PAGE_SIZE;
    let page_count = usize::try_from(pages_u64).map_err(|_| EtDynImageError::ImageTooLarge)?;
    if page_count > page_permissions.len() {
        return Err(EtDynImageError::WorkspaceTooSmall);
    }
    if !entry_executable {
        return Err(EtDynImageError::EntryNotExecutable);
    }
    let (dynamic_vaddr, dynamic) = file_dynamic_table(elf, headers)?;
    let dynamic_size = dynamic.len() as u64;
    page_permissions[..page_count].fill(PagePermissions::NONE);
    for header in headers.chunks_exact(ELF_PROGRAM_HEADER_SIZE) {
        if u32at(header, 0) != PT_LOAD {
            continue;
        }
        let flags = u32at(header, 4);
        let vaddr = u64at(header, 16);
        let memsz = u64at(header, 40);
        if memsz == 0 {
            continue;
        }
        let segment_end = vaddr + memsz;
        let first = ((vaddr & !(ELF_PAGE_SIZE - 1)) - image_start) / ELF_PAGE_SIZE;
        let last_addr = segment_end
            .checked_add(ELF_PAGE_SIZE - 1)
            .ok_or(EtDynImageError::ImageTooLarge)?
            & !(ELF_PAGE_SIZE - 1);
        let last = (last_addr - image_start) / ELF_PAGE_SIZE;
        let perm = PagePermissions(
            (if flags & PF_R != 0 { 1 } else { 0 })
                | (if flags & PF_W != 0 { 2 } else { 0 })
                | (if flags & PF_X != 0 { 4 } else { 0 }),
        );
        for page in first..last {
            let idx = usize::try_from(page).map_err(|_| EtDynImageError::ImageTooLarge)?;
            let union = PagePermissions(page_permissions[idx].0 | perm.0);
            if union.writable() && union.executable() {
                return Err(EtDynImageError::WriteExecutePage);
            }
            page_permissions[idx] = union;
        }
    }
    Ok(ImagePlan {
        image_vaddr_start: image_start,
        image_size,
        entry_vaddr: entry,
        dynamic_vaddr,
        dynamic_size,
        page_count,
    })
}

/// Build contiguous permission runs from page permissions into caller workspace.
pub fn group_page_runs<E>(
    permissions: &[PagePermissions],
    runs: &mut [PageRun],
) -> Result<usize, EtDynImageError<E>> {
    if permissions.is_empty() {
        return Ok(0);
    }
    let mut count = 0usize;
    let mut start = 0usize;
    while start < permissions.len() {
        let perm = permissions[start];
        let mut end = start + 1;
        while end < permissions.len() && permissions[end] == perm {
            end += 1;
        }
        if count >= runs.len() {
            return Err(EtDynImageError::WorkspaceTooSmall);
        }
        runs[count] = PageRun {
            offset: (start as u64) * ELF_PAGE_SIZE,
            size: ((end - start) as u64) * ELF_PAGE_SIZE,
            permissions: perm,
        };
        count += 1;
        start = end;
    }
    Ok(count)
}

/// Backend for reserving an image span and installing exact permission runs.
pub trait ImageMapping {
    type Reservation;
    type Error;
    /// Reserve `span` bytes, optionally guided by `hint`; return the chosen base.
    fn reserve(&mut self, hint: u64, span: u64) -> Result<(Self::Reservation, u64), Self::Error>;
    /// Whether the backend can map pages from this exact immutable ELF source.
    fn supports_source_pages(&self, _elf: &[u8]) -> bool {
        false
    }
    /// Install one exact permission run at `base + image_offset`.
    /// With `source_offset`, the corresponding source bytes equal `bytes`.
    fn install(
        &mut self,
        reservation: &mut Self::Reservation,
        image_offset: u64,
        permissions: PagePermissions,
        bytes: &[u8],
        source_offset: Option<u64>,
    ) -> Result<(), Self::Error>;
    /// Consume and release the entire reservation, including installed runs.
    /// Return cleanup failures so rollback errors are never silently discarded.
    fn release(&mut self, reservation: Self::Reservation) -> Result<(), Self::Error>;
}

/// A successfully mapped image. The reservation owns the mapped image.
#[derive(Debug, Eq, PartialEq)]
pub struct LoadedImage<R> {
    pub reservation: R,
    pub base: u64,
    pub load_bias: u64,
    pub entry: u64,
    pub image_vaddr_start: u64,
    pub image_size: u64,
}

/// Load, self-link, then transactionally map one ET_DYN image.
///
/// `base_hint` is a backend placement hint (pass zero for ordinary ET_DYN
/// placement). Caller supplies workspaces for page permissions, runs, private
/// image bytes, metadata bytes, symbol results, and the ordered symbol scope. The last slot of
/// `scope` is reserved for this image; preceding slots contain external objects.
/// No allocation is performed. The existing SysV symbol parser supports bounded
/// `DT_HASH` objects only (GNU-hash-only inputs fail closed).
pub fn load_sysv_et_dyn_image<'a, B: ImageMapping>(
    backend: &mut B,
    elf: &[u8],
    base_hint: u64,
    image_workspace: &mut [u8],
    metadata_workspace: &'a mut [u8],
    page_permissions: &mut [PagePermissions],
    runs: &mut [PageRun],
    scope: &mut [DynamicSymbolObject<'a>],
    resolved_symbols: &mut [Option<u64>],
    symbol_workspace: &mut [Option<u64>],
) -> Result<LoadedImage<B::Reservation>, EtDynImageError<B::Error>> {
    let plan = plan_sysv_et_dyn_image::<B::Error>(elf, page_permissions)?;
    let size = usize::try_from(plan.image_size).map_err(|_| EtDynImageError::ImageTooLarge)?;
    if image_workspace.len() < size || metadata_workspace.len() < size {
        return Err(EtDynImageError::WorkspaceTooSmall);
    }
    let run_count = group_page_runs::<B::Error>(&page_permissions[..plan.page_count], runs)?;
    if scope.is_empty() {
        return Err(EtDynImageError::WorkspaceTooSmall);
    }
    let entry_offset = plan
        .entry_vaddr
        .checked_sub(plan.image_vaddr_start)
        .ok_or(EtDynImageError::AddressOverflow)?;
    let image = &mut image_workspace[..size];
    image.fill(0);
    // Reject overlapping file-backed segment ranges to keep byte provenance unambiguous.
    let phoff = u64at(elf, 32) as usize;
    let phnum = u16at(elf, 56) as usize;
    for i in 0..phnum {
        let p = phoff + i * ELF_PROGRAM_HEADER_SIZE;
        if u32at(elf, p) != PT_LOAD {
            continue;
        }
        let offset = u64at(elf, p + 8);
        let vaddr = u64at(elf, p + 16);
        let filesz = u64at(elf, p + 32);
        let end = offset
            .checked_add(filesz)
            .ok_or(EtDynImageError::MalformedSegment)?;
        for j in 0..i {
            let q = phoff + j * ELF_PROGRAM_HEADER_SIZE;
            if u32at(elf, q) != PT_LOAD {
                continue;
            }
            let other_start = u64at(elf, q + 8);
            let other_end = other_start
                .checked_add(u64at(elf, q + 32))
                .ok_or(EtDynImageError::MalformedSegment)?;
            if offset < other_end && end > other_start {
                return Err(EtDynImageError::OverlappingFileRanges);
            }
        }
        let rel = vaddr
            .checked_sub(plan.image_vaddr_start)
            .ok_or(EtDynImageError::MalformedSegment)?;
        let a = usize::try_from(rel).map_err(|_| EtDynImageError::ImageTooLarge)?;
        let b = a
            .checked_add(filesz as usize)
            .filter(|b| *b <= size)
            .ok_or(EtDynImageError::MalformedSegment)?;
        let src = usize::try_from(offset).map_err(|_| EtDynImageError::MalformedSegment)?;
        image[a..b].copy_from_slice(&elf[src..src + filesz as usize]);
    }
    metadata_workspace[..size].copy_from_slice(image);
    // Validate every slice calculation and result address before acquiring a reservation.
    let (reservation, base) = backend
        .reserve(base_hint, plan.image_size)
        .map_err(EtDynImageError::Backend)?;
    let bias = match base.checked_sub(plan.image_vaddr_start) {
        Some(value) => value,
        None => {
            return match backend.release(reservation) {
                Ok(()) => Err(EtDynImageError::AddressOverflow),
                Err(release) => Err(EtDynImageError::AddressRollbackFailure(release)),
            };
        }
    };
    let entry = match base.checked_add(entry_offset) {
        Some(value) => value,
        None => {
            return match backend.release(reservation) {
                Ok(()) => Err(EtDynImageError::AddressOverflow),
                Err(release) => Err(EtDynImageError::AddressRollbackFailure(release)),
            };
        }
    };
    let requester = DynamicSymbolObject {
        image: &metadata_workspace[..size],
        image_vaddr_start: plan.image_vaddr_start,
        dynamic_vaddr: plan.dynamic_vaddr,
        dynamic_size: plan.dynamic_size,
        load_bias: bias,
    };
    let self_index = scope.len() - 1;
    scope[self_index] = requester;
    if let Err(error) =
        link_sysv_et_dyn_image(image, &requester, scope, resolved_symbols, symbol_workspace)
    {
        return match backend.release(reservation) {
            Ok(()) => Err(EtDynImageError::Link(error)),
            Err(release) => Err(EtDynImageError::LinkRollbackFailure {
                link: error,
                release,
            }),
        };
    }
    let mut reservation = reservation;
    let use_source = backend.supports_source_pages(elf);
    let headers = &elf[phoff..phoff + phnum * ELF_PROGRAM_HEADER_SIZE];
    let install = (|| {
        for run in &runs[..run_count] {
            if run.permissions == PagePermissions::NONE {
                continue;
            }
            let start = run.offset as usize;
            let end = start + run.size as usize;
            if !use_source || run.permissions.writable() {
                backend.install(
                    &mut reservation,
                    run.offset,
                    run.permissions,
                    &image[start..end],
                    None,
                )?;
                continue;
            }
            let mut pages = (start..end)
                .step_by(ELF_PAGE_SIZE as usize)
                .map(|offset| {
                    let page = &image[offset..offset + ELF_PAGE_SIZE as usize];
                    let source = matching_source_page(
                        elf,
                        headers,
                        plan.image_vaddr_start + offset as u64,
                        page,
                    );
                    (offset, source)
                })
                .peekable();
            while let Some((start, source)) = pages.next() {
                let mut end = start + ELF_PAGE_SIZE as usize;
                while let Some(&(offset, next_source)) = pages.peek() {
                    let expected = source.map(|source| source + (offset - start) as u64);
                    if next_source != expected {
                        break;
                    }
                    pages.next();
                    end += ELF_PAGE_SIZE as usize;
                }
                backend.install(
                    &mut reservation,
                    start as u64,
                    run.permissions,
                    &image[start..end],
                    source,
                )?;
            }
        }
        Ok(())
    })();
    if let Err(error) = install {
        return match backend.release(reservation) {
            Ok(()) => Err(EtDynImageError::Backend(error)),
            Err(release) => Err(EtDynImageError::RollbackFailure {
                operation: error,
                release,
            }),
        };
    }
    Ok(LoadedImage {
        reservation,
        base,
        load_bias: bias,
        entry,
        image_vaddr_start: plan.image_vaddr_start,
        image_size: plan.image_size,
    })
}

fn matching_source_page(elf: &[u8], headers: &[u8], vaddr: u64, page: &[u8]) -> Option<u64> {
    let source = file_backing(elf, headers, vaddr, ELF_PAGE_SIZE)?;
    let offset = source.start as u64;
    (offset % ELF_PAGE_SIZE == 0 && elf.get(source)? == page).then_some(offset)
}

// Little-endian field readers are only called after enclosing table bounds checks.
fn u16at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}
fn u32at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn u64at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn groups_permission_runs_and_rejects_wx_union() {
        let permissions = [
            PagePermissions::READ_EXECUTE,
            PagePermissions::READ_EXECUTE,
            PagePermissions::READ_WRITE,
            PagePermissions::NONE,
        ];
        let mut runs = [PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        }; 4];
        assert_eq!(group_page_runs::<()>(&permissions, &mut runs), Ok(3));
        assert_eq!(
            runs[0],
            PageRun {
                offset: 0,
                size: 8192,
                permissions: PagePermissions::READ_EXECUTE
            }
        );
        let mut elf = fixture();
        set_ph_flags(&mut elf, 1, PF_R | PF_W | PF_X);
        let mut pages = [PagePermissions::NONE; 4];
        assert_eq!(
            plan_sysv_et_dyn_image::<()>(&elf, &mut pages),
            Err(EtDynImageError::WriteExecutePage)
        );
    }

    #[test]
    fn maps_rx_and_rw_runs_and_returns_runtime_entry() {
        let elf = fixture();
        let mut backend = Fake {
            fail_after: None,
            release_fails: false,
            released: false,
            installed: 0,
            mapped: [0; 0x2000],
        };
        let mut image = [0u8; 0x2000];
        let mut metadata = [0u8; 0x2000];
        let mut pages = [PagePermissions::NONE; 4];
        let mut runs = [PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        }; 4];
        let mut scope = [DynamicSymbolObject {
            image: &[],
            image_vaddr_start: 0,
            dynamic_vaddr: 0,
            dynamic_size: 0,
            load_bias: 0,
        }];
        let loaded = load_sysv_et_dyn_image(
            &mut backend,
            &elf,
            0,
            &mut image,
            &mut metadata,
            &mut pages,
            &mut runs,
            &mut scope,
            &mut [],
            &mut [],
        )
        .unwrap();
        assert_eq!(loaded.base, 0x400000);
        assert_eq!(loaded.load_bias, 0x3ff000);
        assert_eq!(loaded.entry, 0x400000);
        assert_eq!(loaded.image_size, 0x2000);
        assert_eq!(backend.installed, 2);
        assert!(!backend.released);
    }

    #[test]
    fn splits_shared_rx_pages_from_the_partial_tail_and_rw_pages() {
        let mut elf = fixture();
        elf.resize(0x3100, 0);
        put_ph(&mut elf, 0, PT_LOAD, PF_R | PF_X, 0, 0x1000, 0x2100, 0x3000);
        put_ph(
            &mut elf,
            1,
            PT_LOAD,
            PF_R | PF_W,
            0x3000,
            0x4000,
            0x100,
            0x1000,
        );
        put_ph(
            &mut elf,
            2,
            PT_DYNAMIC,
            PF_R | PF_W,
            0x3000,
            0x4000,
            0x20,
            0x20,
        );
        let mut backend = SourceMapping::default();
        let mut image = [0; 0x4000];
        let mut metadata = [0; 0x4000];
        let mut pages = [PagePermissions::NONE; 4];
        let mut runs = [PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        }; 4];
        let mut scope = [DynamicSymbolObject {
            image: &[],
            image_vaddr_start: 0,
            dynamic_vaddr: 0,
            dynamic_size: 0,
            load_bias: 0,
        }];
        load_sysv_et_dyn_image(
            &mut backend,
            &elf,
            0,
            &mut image,
            &mut metadata,
            &mut pages,
            &mut runs,
            &mut scope,
            &mut [],
            &mut [],
        )
        .unwrap();
        assert_eq!(
            backend.runs,
            [
                (0, 0x2000, PagePermissions::READ_EXECUTE, Some(0)),
                (0x2000, 0x1000, PagePermissions::READ_EXECUTE, None),
                (0x3000, 0x1000, PagePermissions::READ_WRITE, None),
            ]
        );
        let headers = et_dyn_program_headers::<()>(&elf).unwrap();
        image[0x1000] = 1;
        assert_eq!(
            matching_source_page(&elf, headers, 0x2000, &image[0x1000..0x2000]),
            None
        );
    }

    #[derive(Default)]
    struct SourceMapping {
        runs: Vec<(u64, usize, PagePermissions, Option<u64>)>,
    }

    impl ImageMapping for SourceMapping {
        type Reservation = ();
        type Error = ();

        fn reserve(&mut self, _: u64, _: u64) -> Result<((), u64), ()> {
            Ok(((), 0x400000))
        }

        fn supports_source_pages(&self, _: &[u8]) -> bool {
            true
        }

        fn install(
            &mut self,
            _: &mut (),
            offset: u64,
            permissions: PagePermissions,
            bytes: &[u8],
            source: Option<u64>,
        ) -> Result<(), ()> {
            self.runs.push((offset, bytes.len(), permissions, source));
            Ok(())
        }

        fn release(&mut self, _: ()) -> Result<(), ()> {
            Ok(())
        }
    }

    #[test]
    fn end_to_end_relative_relocation_reaches_installed_rw_bytes() {
        let elf = relative_relocation_fixture();
        let mut backend = Fake {
            fail_after: None,
            release_fails: false,
            released: false,
            installed: 0,
            mapped: [0; 0x2000],
        };
        let mut image = [0u8; 0x2000];
        let mut metadata = [0u8; 0x2000];
        let mut pages = [PagePermissions::NONE; 4];
        let mut runs = [PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        }; 4];
        let mut scope = [DynamicSymbolObject {
            image: &[],
            image_vaddr_start: 0,
            dynamic_vaddr: 0,
            dynamic_size: 0,
            load_bias: 0,
        }];
        let loaded = load_sysv_et_dyn_image(
            &mut backend,
            &elf,
            0,
            &mut image,
            &mut metadata,
            &mut pages,
            &mut runs,
            &mut scope,
            &mut [None; 1],
            &mut [None; 1],
        )
        .unwrap();
        assert_eq!(loaded.load_bias, 0x3ff000);
        assert_eq!(loaded.entry, 0x400000);
        assert_eq!(backend.installed, 2);
        assert_eq!(
            u64::from_le_bytes(backend.mapped[0x1200..0x1208].try_into().unwrap()),
            0x400234
        );
    }

    #[test]
    fn parses_fixture_and_mapping_failure_rolls_back() {
        let elf = fixture();
        let mut pages = [PagePermissions::NONE; 4];
        let plan = plan_sysv_et_dyn_image::<()>(&elf, &mut pages).unwrap();
        assert_eq!(plan.image_vaddr_start, 0x1000);
        assert_eq!(plan.image_size, 0x2000);
        let mut backend = Fake {
            fail_after: Some(1),
            release_fails: false,
            released: false,
            installed: 0,
            mapped: [0; 0x2000],
        };
        let mut image = [0u8; 0x2000];
        let mut metadata = [0u8; 0x2000];
        let mut runs = [PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        }; 4];
        let mut scope = [DynamicSymbolObject {
            image: &[],
            image_vaddr_start: 0,
            dynamic_vaddr: 0,
            dynamic_size: 0,
            load_bias: 0,
        }];
        let result = load_sysv_et_dyn_image(
            &mut backend,
            &elf,
            0,
            &mut image,
            &mut metadata,
            &mut pages,
            &mut runs,
            &mut scope,
            &mut [],
            &mut [],
        );
        assert_eq!(result, Err(EtDynImageError::Backend(())));
        assert!(backend.released);
        assert_eq!(backend.installed, 1);

        backend.release_fails = true;
        backend.released = false;
        backend.installed = 0;
        let mut metadata_retry = [0u8; 0x2000];
        scope[0] = DynamicSymbolObject {
            image: &[],
            image_vaddr_start: 0,
            dynamic_vaddr: 0,
            dynamic_size: 0,
            load_bias: 0,
        };
        let result = load_sysv_et_dyn_image(
            &mut backend,
            &elf,
            0,
            &mut image,
            &mut metadata_retry,
            &mut pages,
            &mut runs,
            &mut scope,
            &mut [],
            &mut [],
        );
        assert!(matches!(
            result,
            Err(EtDynImageError::RollbackFailure { .. })
        ));
        assert!(!backend.released);
    }

    struct Fake {
        fail_after: Option<usize>,
        release_fails: bool,
        released: bool,
        installed: usize,
        mapped: [u8; 0x2000],
    }
    impl ImageMapping for Fake {
        type Reservation = ();
        type Error = ();
        fn reserve(&mut self, _: u64, _: u64) -> Result<((), u64), ()> {
            Ok(((), 0x400000))
        }
        fn install(
            &mut self,
            _: &mut (),
            offset: u64,
            _: PagePermissions,
            bytes: &[u8],
            _: Option<u64>,
        ) -> Result<(), ()> {
            if self.fail_after == Some(self.installed) {
                return Err(());
            }
            let start = offset as usize;
            let end = start.checked_add(bytes.len()).ok_or(())?;
            self.mapped[start..end].copy_from_slice(bytes);
            self.installed += 1;
            Ok(())
        }
        fn release(&mut self, _: ()) -> Result<(), ()> {
            if self.release_fails {
                return Err(());
            }
            self.released = true;
            Ok(())
        }
    }

    fn set_ph_flags(elf: &mut [u8], n: usize, flags: u32) {
        let p = 64 + n * 56;
        elf[p + 4..p + 8].copy_from_slice(&flags.to_le_bytes());
    }
    fn fixture() -> Vec<u8> {
        let mut b = vec![0u8; 0x1100];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        b[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[52..54].copy_from_slice(&64u16.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&3u16.to_le_bytes());
        put_ph(&mut b, 0, PT_LOAD, PF_R | PF_X, 0, 0x1000, 0x200, 0x1000);
        put_ph(
            &mut b,
            1,
            PT_LOAD,
            PF_R | PF_W,
            0x1000,
            0x2000,
            0x100,
            0x1000,
        );
        put_ph(
            &mut b,
            2,
            PT_DYNAMIC,
            PF_R | PF_W,
            0x1000,
            0x2000,
            0x20,
            0x20,
        );
        b
    }
    fn relative_relocation_fixture() -> Vec<u8> {
        let mut b = fixture();
        b.resize(0x2000, 0);
        put_ph(
            &mut b,
            1,
            PT_LOAD,
            PF_R | PF_W,
            0x1000,
            0x2000,
            0x1000,
            0x1000,
        );
        put_ph(&mut b, 2, PT_DYNAMIC, PF_R | PF_W, 0x1000, 0x2000, 144, 144);
        for (index, (tag, value)) in [
            (7i64, 0x2100u64),
            (8, 24),
            (9, 24),
            (4, 0x2240),
            (5, 0x2260),
            (10, 1),
            (6, 0x2280),
            (11, 24),
            (0, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let offset = 0x1000 + index * 16;
            b[offset..offset + 8].copy_from_slice(&tag.to_le_bytes());
            b[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
        }
        b[0x1240..0x1244].copy_from_slice(&1u32.to_le_bytes());
        b[0x1244..0x1248].copy_from_slice(&1u32.to_le_bytes());
        b[0x1248..0x124c].copy_from_slice(&0u32.to_le_bytes());
        b[0x124c..0x1250].copy_from_slice(&0u32.to_le_bytes());
        b[0x1260] = 0;
        b[0x1100..0x1108].copy_from_slice(&0x2200u64.to_le_bytes());
        b[0x1108..0x1110].copy_from_slice(&8u64.to_le_bytes());
        b[0x1110..0x1118].copy_from_slice(&0x1234i64.to_le_bytes());
        b
    }

    fn put_ph(b: &mut [u8], n: usize, kind: u32, flags: u32, off: u64, va: u64, fs: u64, ms: u64) {
        let p = 64 + n * 56;
        b[p..p + 4].copy_from_slice(&kind.to_le_bytes());
        b[p + 4..p + 8].copy_from_slice(&flags.to_le_bytes());
        b[p + 8..p + 16].copy_from_slice(&off.to_le_bytes());
        b[p + 16..p + 24].copy_from_slice(&va.to_le_bytes());
        b[p + 32..p + 40].copy_from_slice(&fs.to_le_bytes());
        b[p + 40..p + 48].copy_from_slice(&ms.to_le_bytes());
        b[p + 48..p + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    }
}
