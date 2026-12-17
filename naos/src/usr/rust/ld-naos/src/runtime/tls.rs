//! Prepare per-thread mappings outside STATE. Both sides of a registration
//! race validate the same generation before making their blocks visible.

use super::{
    Error, MAX_ERRORS, MODULE_LIMIT, ModuleTlsTemplate, Outcome, STATE, Stage, Table, TlsBlock,
    UNSUPPORTED,
};
use core::sync::atomic::{AtomicUsize, Ordering};
use naos_elf_loader_core::{
    NativeArch, TlsBinding, TlsError, TlsInfo, TlsModule, TlsModuleId, TlsRegistration, TlsRequest,
    TlsResolver, TlsTemplate, VmAddr,
};
use naos_sys::loader::Stats;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::vec::Vec;

const RETRIES: usize = 8;
const BUSY: Outcome = Outcome::new(Error::Busy, Stage::Tls);
const LIMIT: Outcome = Outcome::new(Error::LimitExceeded, Stage::Tls);
const OOM: Outcome = Outcome::new(Error::OutOfMemory, Stage::Tls);
const TLS_MODULE_PREFIX: u64 = 1 << 63;
const LOADER_TLS_INDEX: u64 = 1;
const LOADER_TLS_MODULE: u64 = TLS_MODULE_PREFIX | (1 << 62);
const MAIN_TLS_MODULE: u64 = TLS_MODULE_PREFIX | 1;
static NEXT_TLS_MODULE: AtomicUsize = AtomicUsize::new(LOADER_TLS_INDEX as usize + 1);
static BOOTSTRAP_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static LOADER_TLS_IMAGE: AtomicUsize = AtomicUsize::new(0);
static LOADER_TLS_FILESZ: AtomicUsize = AtomicUsize::new(0);
static LOADER_TLS_MEMSZ: AtomicUsize = AtomicUsize::new(0);
static LOADER_TLS_ALIGN: AtomicUsize = AtomicUsize::new(1);

struct LoaderTlsSlot {
    tp: AtomicUsize,
    base: AtomicUsize,
    size: AtomicUsize,
}

impl LoaderTlsSlot {
    const fn empty() -> Self {
        Self {
            tp: AtomicUsize::new(0),
            base: AtomicUsize::new(0),
            size: AtomicUsize::new(0),
        }
    }
}

// Lock-free lookup table for the loader's own GD TLS blocks. Heap operations
// inside `STATE.with(...)` touch mimalloc's thread-local state via
// `__tls_get_addr(LOADER_TLS_INDEX)`, so resolving loader TLS must never
// acquire `STATE`.
static LOADER_TLS_SLOTS: [LoaderTlsSlot; MAX_ERRORS] =
    [const { LoaderTlsSlot::empty() }; MAX_ERRORS];

fn register_loader_tls(tp: usize, base: usize, size: usize) -> Result<(), Outcome> {
    for slot in &LOADER_TLS_SLOTS {
        let current = slot.tp.load(Ordering::Relaxed);
        if current == tp || current == 0 {
            slot.base.store(base, Ordering::Relaxed);
            slot.size.store(size, Ordering::Relaxed);
            slot.tp.store(tp, Ordering::Release);
            return Ok(());
        }
    }
    Err(LIMIT)
}

fn unregister_loader_tls(tp: usize) {
    for slot in &LOADER_TLS_SLOTS {
        if slot.tp.load(Ordering::Relaxed) == tp {
            slot.tp.store(0, Ordering::Release);
            break;
        }
    }
}

fn loader_tls_address(thread: usize, offset: u64) -> Option<usize> {
    if thread == 0 {
        return None;
    }
    let offset = usize::try_from(offset).ok()?;
    for slot in &LOADER_TLS_SLOTS {
        if slot.tp.load(Ordering::Acquire) == thread {
            let size = slot.size.load(Ordering::Relaxed);
            if offset > size {
                return None;
            }
            return slot.base.load(Ordering::Relaxed).checked_add(offset);
        }
    }
    None
}
// Count actual page-rounded mappings, including provisional blocks dropped
// on rollback or generation mismatch. Never acquire STATE under this lock.
static USAGE: Mutex<Stats> = Mutex::new(Stats {
    module_count: 0,
    tls_blocks: 0,
    tls_mapped_bytes: 0,
    tls_peak_bytes: 0,
    tls_maps: 0,
    tls_unmaps: 0,
});

pub(super) fn record_mapping(bytes: u64) {
    let mut usage = lock(&USAGE);
    usage.tls_maps += 1;
    usage.tls_blocks += 1;
    usage.tls_mapped_bytes += bytes;
    usage.tls_peak_bytes = usage.tls_peak_bytes.max(usage.tls_mapped_bytes);
}

pub(super) fn record_unmap(bytes: u64) {
    let mut usage = lock(&USAGE);
    usage.tls_unmaps += 1;
    usage.tls_blocks -= 1;
    usage.tls_mapped_bytes -= bytes;
}

pub(super) fn stats() -> Stats {
    *lock(&USAGE)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[derive(Clone, Default)]
pub(crate) struct NaosTlsResolver {
    registrations: Arc<Mutex<HashMap<usize, TlsInfo>>>,
    failure: Arc<Mutex<Option<Outcome>>>,
}

impl NaosTlsResolver {
    pub(crate) fn failure(&self) -> Option<Outcome> {
        *lock(&self.failure)
    }

    pub(crate) fn runtime_module(module: TlsModuleId) -> u64 {
        TLS_MODULE_PREFIX | module.get() as u64
    }
}

/// Publish the initial loader TLS block before any heap-backed Rust code runs.
/// This lets the loader allocator resolve its own GD TLS during bootstrap.
pub(crate) fn bootstrap_loader_tls(
    owner: usize,
    image: usize,
    file_size: usize,
    memory_size: usize,
    alignment: usize,
) -> Result<(), Outcome> {
    if owner == 0
        || file_size > memory_size
        || alignment == 0
        || !alignment.is_power_of_two()
        || (file_size != 0 && image == 0)
    {
        return Err(Outcome::new(Error::InvalidArgument, Stage::Tls));
    }
    if BOOTSTRAP_DONE.swap(true, Ordering::AcqRel) {
        return Err(BUSY);
    }
    // The first allocation must already see the permanent GD block.
    let bytes = if file_size == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(image as *const u8, file_size) }
    };
    let block = match TlsBlock::from_image(owner, bytes, memory_size, alignment) {
        Ok(block) => block,
        Err(error) => {
            BOOTSTRAP_DONE.store(false, Ordering::Release);
            return Err(error);
        }
    };
    if let Err(error) = register_loader_tls(owner, block.address, memory_size) {
        BOOTSTRAP_DONE.store(false, Ordering::Release);
        return Err(error);
    }
    LOADER_TLS_IMAGE.store(image, Ordering::Relaxed);
    LOADER_TLS_FILESZ.store(file_size, Ordering::Relaxed);
    LOADER_TLS_MEMSZ.store(memory_size, Ordering::Relaxed);
    LOADER_TLS_ALIGN.store(alignment, Ordering::Release);

    let mut initializer = Vec::new();
    if initializer.try_reserve_exact(file_size).is_err() {
        unregister_loader_tls(owner);
        BOOTSTRAP_DONE.store(false, Ordering::Release);
        return Err(OOM);
    }
    initializer.extend_from_slice(bytes);
    let template = Arc::new(ModuleTlsTemplate {
        module: LOADER_TLS_MODULE,
        initializer,
        memory_size,
        alignment: alignment.max(1),
    });
    if let Err(error) = install_bootstrap(block, &template) {
        unregister_loader_tls(owner);
        BOOTSTRAP_DONE.store(false, Ordering::Release);
        return Err(error);
    }
    Ok(())
}

/// Allocate and register a loader TLS block for an externally created managed
/// auxiliary thread before any heap allocation runs on that thread.
pub(super) fn bootstrap_attach_thread(tp: usize) -> Result<TlsBlock, Outcome> {
    if tp == 0 || !BOOTSTRAP_DONE.load(Ordering::Acquire) {
        return Err(UNSUPPORTED);
    }
    let align = LOADER_TLS_ALIGN.load(Ordering::Acquire);
    let memsz = LOADER_TLS_MEMSZ.load(Ordering::Relaxed);
    let filesz = LOADER_TLS_FILESZ.load(Ordering::Relaxed);
    let image = LOADER_TLS_IMAGE.load(Ordering::Relaxed);
    let bytes = if filesz == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(image as *const u8, filesz) }
    };
    let block = TlsBlock::from_image(tp, bytes, memsz, align)?;
    if let Err(error) = register_loader_tls(tp, block.address, memsz) {
        return Err(error);
    }
    Ok(block)
}

pub(super) fn release_attach_thread_loader_tls(tp: usize, block: TlsBlock) {
    unregister_loader_tls(tp);
    drop(block);
}

impl TlsResolver<NativeArch> for NaosTlsResolver {
    const OVERRIDE_TLS_GET_ADDR: bool = true;

    fn register(
        &self,
        info: TlsInfo,
        request: TlsRequest,
    ) -> naos_elf_loader_core::Result<TlsRegistration> {
        if request != TlsRequest::Dynamic || info.memsz > (1 << 20) {
            return Err(TlsError::ResolverUnsupported.into());
        }
        info.validate()?;
        let raw = NEXT_TLS_MODULE
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value != 0 && (value as u64) < TLS_MODULE_PREFIX)
                    .then(|| value.checked_add(1))
                    .flatten()
            })
            .map_err(|_| TlsError::ResolverUnsupported)?;
        let module_id = TlsModuleId::new(raw);
        {
            let mut registrations = lock(&self.registrations);
            registrations
                .try_reserve(1)
                .map_err(|_| TlsError::ResolverUnsupported)?;
            registrations.insert(raw, info);
        }

        let entry = VmAddr::from_ptr(naos_tls_get_addr as *const ());
        let module = unsafe { TlsModule::new(TlsBinding::new(module_id, None), entry) };
        let registrations = self.registrations.clone();
        let release = move || {
            lock(&registrations).remove(&raw);
            remove(NaosTlsResolver::runtime_module(module_id));
        };
        Ok(unsafe { TlsRegistration::new(module, release) })
    }

    fn publish(
        &self,
        source: TlsTemplate,
        module: TlsModuleId,
    ) -> naos_elf_loader_core::Result<()> {
        let info = {
            let registrations = lock(&self.registrations);
            *registrations
                .get(&module.get())
                .ok_or(TlsError::ModuleMismatch)?
        };
        if source.len() != info.filesz {
            return Err(TlsError::InvalidInfo.into());
        }
        let mut initializer = Vec::new();
        initializer
            .try_reserve_exact(source.len())
            .map_err(|_| TlsError::ResolverUnsupported)?;
        initializer.extend_from_slice(&source);
        let template = Arc::new(ModuleTlsTemplate {
            module: Self::runtime_module(module),
            initializer,
            memory_size: info.memsz,
            alignment: info.align.max(1),
        });
        install(&template).map_err(|error| {
            *lock(&self.failure) = Some(error);
            TlsError::ResolverUnsupported
        })?;
        Ok(())
    }

    fn bind_tls_get_addr(&self) -> naos_elf_loader_core::Result<VmAddr> {
        Ok(VmAddr::from_ptr(naos_tls_get_addr as *const ()))
    }
}

#[unsafe(export_name = "__tls_get_addr")]
unsafe extern "C" fn naos_tls_get_addr(index: *const naos_elf_loader_core::TlsIndex) -> *mut u8 {
    let Some(index) = (unsafe { index.as_ref() }) else {
        return core::ptr::null_mut();
    };
    let thread = super::current_thread_pointer();
    let module_index = index.ti_module.get() as u64;
    if module_index == MAIN_TLS_MODULE {
        let address = super::main_static_tls_address(thread, index.ti_offset as u64).unwrap_or(0);
        return address as *mut u8;
    }
    if module_index == LOADER_TLS_INDEX {
        let address = loader_tls_address(thread, index.ti_offset as u64).unwrap_or(0);
        return address as *mut u8;
    }
    let module = NaosTlsResolver::runtime_module(index.ti_module);
    let address = STATE
        .with(|table| table.tls_address(thread, module, index.ti_offset as u64))
        .unwrap_or(0);
    address as *mut u8
}

pub(super) struct ModuleTls {
    template: Arc<ModuleTlsTemplate>,
    accepting: bool,
    blocks: Vec<TlsBlock>,
}

pub(super) fn install(template: &Arc<ModuleTlsTemplate>) -> Result<(), Outcome> {
    let mut blocks = Vec::new();
    blocks.try_reserve_exact(MAX_ERRORS).map_err(|_| OOM)?;
    for _ in 0..RETRIES {
        let (generation, threads) = STATE.with(|t| (t.tls_generation, t.threads.thread_pointers()));
        blocks.clear();
        for tp in threads.into_iter().filter(|tp| *tp != 0) {
            blocks.push(TlsBlock::new(tp, template)?);
            #[cfg(feature = "smoke-faults")]
            if super::faults::take(Stage::Tls) {
                return Err(OOM);
            }
        }
        let committed = STATE.with(|table| {
            if generation != table.tls_generation {
                return Ok(false);
            }
            let slot = table
                .tls
                .iter_mut()
                .find(|slot| slot.is_none())
                .ok_or(LIMIT)?;
            *slot = Some(ModuleTls {
                template: template.clone(),
                accepting: true,
                blocks: core::mem::take(&mut blocks),
            });
            table.tls_generation += 1;
            Ok(true)
        })?;
        if committed {
            return Ok(());
        }
    }
    Err(BUSY)
}

fn install_bootstrap(block: TlsBlock, template: &Arc<ModuleTlsTemplate>) -> Result<(), Outcome> {
    let mut blocks = Vec::new();
    blocks.try_reserve_exact(MAX_ERRORS).map_err(|_| OOM)?;
    blocks.push(block);
    STATE.with(|table| {
        let slot = table
            .tls
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(LIMIT)?;
        *slot = Some(ModuleTls {
            template: template.clone(),
            accepting: true,
            blocks,
        });
        table.tls_generation += 1;
        Ok(())
    })
}

pub(super) fn prepare_thread(tp: usize) -> Result<(), Outcome> {
    prepare_thread_blocks(tp)
}

fn prepare_thread_blocks(tp: usize) -> Result<(), Outcome> {
    let mut templates = Vec::new();
    let mut blocks = Vec::new();
    templates.try_reserve_exact(MODULE_LIMIT).map_err(|_| OOM)?;
    blocks.try_reserve_exact(MODULE_LIMIT).map_err(|_| OOM)?;
    for _ in 0..RETRIES {
        templates.clear();
        blocks.clear();
        let skip_loader_tls = loader_tls_address(tp, 0).is_some();
        let generation = STATE.with(|table| {
            for (index, module) in table.tls.iter().enumerate() {
                if let Some(module) = module.as_ref().filter(|m| m.accepting) {
                    if skip_loader_tls && module.template.module == LOADER_TLS_MODULE {
                        continue;
                    }
                    templates.push((index, module.template.clone()));
                }
            }
            table.tls_generation
        });
        for (index, template) in &templates {
            blocks.push((*index, TlsBlock::new(tp, template)?));
        }
        let committed = STATE.with(|table| {
            if table.exiting {
                return Err(UNSUPPORTED);
            }
            if generation != table.tls_generation {
                return Ok(false);
            }
            table.threads.prepare(tp)?;
            for (index, block) in blocks.drain(..) {
                // A stable generation guarantees the slot still refers to
                // the same template. Each module reserved MAX_ERRORS slots.
                let entry = table.tls[index].as_mut().unwrap();
                if entry.template.module == LOADER_TLS_MODULE {
                    let _ = register_loader_tls(block.thread_tp, block.address, block.memory_size);
                }
                entry.blocks.push(block);
            }
            table.tls_generation += 1;
            Ok(true)
        })?;
        if committed {
            return Ok(());
        }
    }
    Err(BUSY)
}

pub(super) fn remove(module: u64) {
    let retired = STATE.with(|table| {
        let slot = table.tls.iter_mut().find(|slot| {
            slot.as_ref()
                .is_some_and(|entry| entry.template.module == module)
        })?;
        table.tls_generation += 1;
        slot.take()
    });
    drop(retired);
}

impl Table {
    fn tls_module(&self, module: u64) -> Option<&ModuleTls> {
        self.tls
            .iter()
            .flatten()
            .find(|m| m.template.module == module)
    }

    pub(super) fn stop_tls_module(&mut self, module: u64) {
        if let Some(entry) = self
            .tls
            .iter_mut()
            .flatten()
            .find(|m| m.template.module == module)
        {
            entry.accepting = false;
            self.tls_generation += 1;
        }
    }

    pub(super) fn remove_thread_tls(&mut self, tp: usize) -> [Option<TlsBlock>; MODULE_LIMIT] {
        self.tls_generation += 1;
        unregister_loader_tls(tp);
        core::array::from_fn(|index| {
            let entry = self.tls[index].as_mut()?;
            let slot = entry
                .blocks
                .iter()
                .position(|block| block.thread_tp == tp)?;
            Some(entry.blocks.swap_remove(slot))
        })
    }

    pub(super) fn tls_address(&self, tp: usize, module: u64, offset: u64) -> Option<usize> {
        self.tls_module(module)?
            .blocks
            .iter()
            .find(|block| block.thread_tp == tp)?
            .address(offset)
    }
}
