//! DSO-owned exit handlers, including those registered before publication.
//! The registry is protected by STATE. No user code runs under that lock.

use super::{
    Instance, LoaderThreadGuard, MODULE_LIMIT, STATE, Table, retire, with_application_tls,
};
use crate::runtime_query::ImageInfo;
use core::ffi::c_void;

type Destructor = unsafe extern "C" fn(*mut c_void);

#[derive(Clone, Copy)]
enum Callback {
    Cxx(Destructor, *mut c_void),
    Plain(unsafe extern "C" fn()),
}

struct Handler {
    callback: Callback,
    tag: usize,
    provider: Option<Instance>,
}

struct Owner {
    instance: Instance,
    info: ImageInfo,
    order: u64,
    loading: bool,
    draining: i64,
    handlers: Vec<Handler>,
}

pub(super) struct Registry {
    owners: [Option<Owner>; MODULE_LIMIT],
    next_order: u64,
}

impl Registry {
    pub const fn new() -> Self {
        Self {
            owners: [const { None }; MODULE_LIMIT],
            next_order: 0,
        }
    }

    pub fn begin(&mut self, instance: Instance, info: ImageInfo) {
        // Instance serials are never reused. Every initialization consumes at
        // most one order number and the module table stops before wrapping.
        self.next_order += 1;
        self.owners[instance.slot] = Some(Owner {
            instance,
            info,
            order: self.next_order,
            loading: true,
            draining: 0,
            handlers: Vec::new(),
        });
    }

    fn find(&self, address: usize) -> Option<&Owner> {
        self.owners
            .iter()
            .flatten()
            .find(|owner| owner.info.contains(address as u64))
    }

    pub fn loading_instance(&self, address: usize) -> Option<Instance> {
        self.find(address)
            .filter(|owner| owner.loading)
            .map(|owner| owner.instance)
    }

    pub fn stop_loading(&mut self, instance: Instance) {
        if let Some(owner) = &mut self.owners[instance.slot] {
            owner.loading = false;
        }
    }

    pub fn last(&self) -> Option<Instance> {
        self.owners
            .iter()
            .flatten()
            .max_by_key(|owner| owner.order)
            .map(|owner| owner.instance)
    }

    pub fn is_loading(&self, instance: Instance) -> bool {
        self.owners[instance.slot]
            .as_ref()
            .is_some_and(|owner| owner.instance == instance && owner.loading)
    }
}

impl Table {
    // Return the required scratch capacity if another registration won
    // the race. Reserve outside STATE, then revalidate both modules.
    fn register_exit(
        &mut self,
        tag: usize,
        callback: Callback,
        spare: &mut Vec<Handler>,
    ) -> Option<usize> {
        let code = match callback {
            Callback::Cxx(f, _) => f as usize,
            Callback::Plain(f) => f as usize,
        };
        let owner = self.finalizers.find(if tag == 0 { code } else { tag })?;
        let instance = owner.instance;
        let provider = match self.finalizers.find(code) {
            Some(other) if other.instance == instance => None,
            // A callback may keep a previously initialized provider alive.
            // Dependencies initialize first. Requiring this direction for
            // extra edges also rules out cycles with ordinary DT_NEEDED edges.
            Some(other) if other.order < owner.order => Some(other.instance),
            _ => return None,
        };
        let slot = self.finalizers.owners[instance.slot].as_mut()?;
        if slot.handlers.len() >= 4096 {
            return None;
        }
        if slot.handlers.len() == slot.handlers.capacity() {
            if spare.capacity() <= slot.handlers.len() {
                return Some((slot.handlers.len() * 2).max(4));
            }
            spare.append(&mut slot.handlers);
            core::mem::swap(&mut slot.handlers, spare);
        }
        if let Some(provider) = provider {
            self.modules.pin(provider).ok()?;
        }
        slot.handlers.push(Handler {
            callback,
            tag,
            provider,
        });
        Some(0)
    }
}

fn register(tag: usize, callback: Callback) -> i32 {
    let Ok(_guard) = LoaderThreadGuard::enter() else {
        return -1;
    };
    let mut spare = Vec::new();
    loop {
        match STATE.with(|table| table.register_exit(tag, callback, &mut spare)) {
            Some(0) => return 0,
            Some(capacity) if spare.try_reserve_exact(capacity).is_ok() => continue,
            _ => return -1,
        }
    }
}

pub(super) unsafe extern "C" fn cxa_atexit(
    function: Option<Destructor>,
    arg: *mut c_void,
    tag: usize,
) -> i32 {
    let Some(function) = function else { return -1 };
    register(tag, Callback::Cxx(function, arg))
}

// The C atexit ABI carries no DSO handle. Preserve the caller's return
// address across the tail call to identify the registering module.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn atexit(_function: Option<unsafe extern "C" fn()>) -> i32 {
    core::arch::naked_asm!("mov rsi, [rsp]", "jmp {}", sym register_plain);
}

unsafe extern "C" fn register_plain(
    function: Option<unsafe extern "C" fn()>,
    caller: usize,
) -> i32 {
    let Some(function) = function else { return -1 };
    register(caller.saturating_sub(1), Callback::Plain(function))
}

pub(super) unsafe extern "C" fn cxa_finalize(tag: usize) {
    let Ok(_guard) = LoaderThreadGuard::enter() else {
        return;
    };
    let tid = unsafe { naos_sys::_s_current_tid() };
    let Some((instance, pinned, previous_callback)) = STATE.with(|table| {
        let owner = table.finalizers.find(tag)?;
        let instance = owner.instance;
        if owner.draining != 0 && owner.draining != tid {
            return None;
        }
        // The loader owns the instance during its init/fini callbacks.
        let pinned = table.callbacks[instance.slot] != tid;
        if pinned {
            table.modules.pin(instance).ok()?;
        }
        let previous_callback = table.callbacks[instance.slot];
        table.callbacks[instance.slot] = tid;
        Some((instance, pinned, previous_callback))
    }) else {
        return;
    };
    drain(instance, tid, Some(tag));
    if previous_callback == 0 {
        STATE.with(|table| table.callbacks[instance.slot] = 0);
    }
    if pinned {
        unpin(instance, tid);
    }
}

fn unpin(instance: Instance, tid: i64) {
    if let Some(retiring) = STATE.with(|table| table.modules.unpin(instance)) {
        retire(retiring, tid);
    }
}

// An explicit finalize selects one tag. Unload consumes the entire instance,
// including plain atexit handlers and registrations made by a destructor.
pub(super) fn drain(instance: Instance, tid: i64, tag: Option<usize>) {
    let mut nested = false;
    let mut first = true;
    let mut retired = None;
    loop {
        let next = STATE.with(|table| {
            let slot = &mut table.finalizers.owners[instance.slot];
            let owner = slot.as_mut()?;
            if owner.instance != instance || (owner.draining != 0 && owner.draining != tid) {
                return None;
            }
            if first {
                nested = owner.draining == tid;
                first = false;
                owner.draining = tid;
            }
            if let Some(i) = owner
                .handlers
                .iter()
                .rposition(|h| tag.is_none_or(|t| t == h.tag))
            {
                return Some(owner.handlers.remove(i));
            }
            if tag.is_none() {
                retired = slot.take();
            } else if !nested {
                owner.draining = 0;
            }
            None
        });
        let Some(handler) = next else { break };
        with_application_tls(|| unsafe {
            match handler.callback {
                Callback::Cxx(f, arg) => f(arg),
                Callback::Plain(f) => f(),
            }
        });
        if let Some(provider) = handler.provider {
            unpin(provider, tid);
        }
    }
}
