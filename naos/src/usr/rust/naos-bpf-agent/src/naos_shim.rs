//! NaOS userspace JIT C ABI compatibility shim (mmap/mprotect/munmap + TLS errno)
//! and the managed auxiliary thread entry `naos_bpf_agent_run_naos_v1`.
use crate::{Event, MAX_BATCH, Message, Progress, Session, channel};
use naos_idl::{
    ChannelEndpoint, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder,
    event_reader as er,
};
use naos_sys as sys;
use std::cell::Cell;
use std::ffi::{CStr, c_int, c_void};

thread_local! {
    static JIT_ERRNO: Cell<c_int> = const { Cell::new(0) };
    static JIT_STATUS: Cell<u32> = const { Cell::new(0) };
}

fn record_error(status: sys::Status) -> c_int {
    let errno = match status {
        sys::STATUS_ACCESS_DENIED => 13, // EACCES
        sys::STATUS_RESOURCE_EXHAUSTED => 12, // ENOMEM
        sys::STATUS_INVALID_HANDLE => 9, // EBADF
        _ => 22, // EINVAL
    };
    JIT_STATUS.with(|s| s.set(status));
    JIT_ERRNO.with(|e| e.set(errno));
    errno
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __errno_location() -> *mut c_int {
    JIT_ERRNO.with(|cell| cell.as_ptr())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn naos_jit_last_status() -> u32 {
    JIT_STATUS.with(|cell| cell.get())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: usize,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    offset: i64,
) -> *mut c_void {
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
    const PROT_READ: c_int = 1 << 0;
    const PROT_WRITE: c_int = 1 << 1;
    const PROT_EXEC: c_int = 1 << 2;
    const MAP_PRIVATE: c_int = 1 << 1;
    const MAP_ANONYMOUS: c_int = 1 << 5;
    const MAP_JIT: c_int = 1 << 11;

    if len == 0 || fd != -1 || offset != 0 || (flags & (MAP_PRIVATE | MAP_ANONYMOUS)) != (MAP_PRIVATE | MAP_ANONYMOUS) {
        record_error(sys::STATUS_INVALID_ARGUMENT);
        return MAP_FAILED;
    }
    let mut na_flags = 0u32;
    if (prot & PROT_READ) != 0 {
        na_flags |= sys::MEMORY_MAP_READ;
    }
    if (prot & PROT_WRITE) != 0 {
        na_flags |= sys::MEMORY_MAP_WRITE;
    }
    if (prot & PROT_EXEC) != 0 {
        na_flags |= sys::MEMORY_MAP_EXEC;
    }
    if (flags & MAP_JIT) != 0 {
        na_flags |= sys::MEMORY_MAP_JIT;
    }
    let mut frame = sys::MemoryMapFrame {
        struct_size: size_of::<sys::MemoryMapFrame>() as u32,
        flags: na_flags,
        object: sys::HANDLE_INVALID,
        pager: sys::HANDLE_INVALID,
        offset: 0,
        length: len as u64,
        hint: addr as u64,
        address: 0,
        data_offset: 0,
        reserved0: 0,
        reserved1: 0,
    };
    let status = unsafe { sys::_na_memory_map(&mut frame) };
    if status != sys::STATUS_OK {
        record_error(status);
        return MAP_FAILED;
    }
    JIT_STATUS.with(|s| s.set(0));
    JIT_ERRNO.with(|e| e.set(0));
    frame.address as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int {
    const PROT_READ: c_int = 1 << 0;
    const PROT_WRITE: c_int = 1 << 1;
    const PROT_EXEC: c_int = 1 << 2;

    let mut na_flags = 0u32;
    if (prot & PROT_READ) != 0 {
        na_flags |= sys::MEMORY_PROTECT_READ;
    }
    if (prot & PROT_WRITE) != 0 {
        na_flags |= sys::MEMORY_PROTECT_WRITE;
    }
    if (prot & PROT_EXEC) != 0 {
        na_flags |= sys::MEMORY_PROTECT_EXEC;
    }
    let mut frame = sys::MemoryProtectFrame {
        struct_size: size_of::<sys::MemoryProtectFrame>() as u32,
        flags: na_flags,
        address: addr as u64,
        length: len as u64,
        reserved0: 0,
        reserved1: 0,
    };
    let status = unsafe { sys::_na_memory_protect(&mut frame) };
    if status != sys::STATUS_OK {
        record_error(status);
        return -1;
    }
    JIT_STATUS.with(|s| s.set(0));
    JIT_ERRNO.with(|e| e.set(0));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn munmap(addr: *mut c_void, len: usize) -> c_int {
    let mut frame = sys::MemoryUnmapFrame {
        struct_size: size_of::<sys::MemoryUnmapFrame>() as u32,
        flags: 0,
        address: addr as u64,
        length: len as u64,
        reserved0: 0,
        reserved1: 0,
    };
    let status = unsafe { sys::_na_memory_unmap(&mut frame) };
    if status != sys::STATUS_OK {
        record_error(status);
        return -1;
    }
    0
}

// Self-contained C runtime symbols required by bpf_program.cc so libnaos_bpf_agent.so
// has zero dependency on the target application's libc or allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strlen(mut s: *const u8) -> usize {
    let mut n = 0usize;
    while unsafe { *s } != 0 {
        n += 1;
        s = unsafe { s.add(1) };
    }
    n
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcmp(mut a: *const u8, mut b: *const u8) -> c_int {
    loop {
        let ca = unsafe { *a };
        let cb = unsafe { *b };
        if ca != cb || ca == 0 {
            return (ca as c_int) - (cb as c_int);
        }
        a = unsafe { a.add(1) };
        b = unsafe { b.add(1) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    let d = dst.cast::<u8>();
    let s = src.cast::<u8>();
    for i in 0..n {
        unsafe { *d.add(i) = *s.add(i) };
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    let d = dst.cast::<u8>();
    let s = src.cast::<u8>();
    if (d as usize) < (s as usize) {
        for i in 0..n {
            unsafe { *d.add(i) = *s.add(i) };
        }
    } else {
        for i in (0..n).rev() {
            unsafe { *d.add(i) = *s.add(i) };
        }
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(dst: *mut c_void, c: c_int, n: usize) -> *mut c_void {
    let d = dst.cast::<u8>();
    let b = c as u8;
    for i in 0..n {
        unsafe { *d.add(i) = b };
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(nmemb: usize, size: usize) -> *mut c_void {
    let Some(bytes) = nmemb.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let Some(total) = bytes.checked_add(16) else {
        return core::ptr::null_mut();
    };
    let Ok(layout) = std::alloc::Layout::from_size_align(total, 16) else {
        return core::ptr::null_mut();
    };
    let raw = unsafe { std::alloc::alloc_zeroed(layout) };
    if raw.is_null() {
        return core::ptr::null_mut();
    }
    unsafe {
        raw.cast::<usize>().write(total);
        raw.add(16).cast()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let raw = unsafe { ptr.cast::<u8>().sub(16) };
    let total = unsafe { raw.cast::<usize>().read() };
    if let Ok(layout) = std::alloc::Layout::from_size_align(total, 16) {
        unsafe { std::alloc::dealloc(raw, layout) };
    }
}

#[repr(C)]
pub struct AttachStartV1 {
    pub agent_module: u64,
    pub bpf_object: u64,
    pub event_reader: u64,
    pub result_channel: u64,
    pub version: u32,
    pub size: u32,
    pub agent_size: u64,
    pub bpf_size: u64,
    pub section_len: u32,
    pub flags: u32,
    pub section: [u8; 64],
}

fn unmap_region(addr: u64, len: u64) {
    if addr != 0 && len != 0 {
        let mut frame = sys::MemoryUnmapFrame {
            struct_size: size_of::<sys::MemoryUnmapFrame>() as u32,
            flags: 0,
            address: addr,
            length: len,
            reserved0: 0,
            reserved1: 0,
        };
        unsafe {
            let _ = sys::_na_memory_unmap(&mut frame);
        }
    }
}

/// Entry called by `ld-naos` on the target's managed auxiliary thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn naos_bpf_agent_run_naos_v1(args: *const AttachStartV1) -> i32 {
    if args.is_null() || !args.is_aligned() {
        return -1;
    }
    let start = unsafe { &*args };
    if start.version != 1
        || start.size as usize != size_of::<AttachStartV1>()
        || start.bpf_size == 0
        || start.bpf_size > (1 << 20)
        || !(2..=64).contains(&(start.section_len as usize))
    {
        return -1;
    }
    let Ok(section) = CStr::from_bytes_with_nul(&start.section[..start.section_len as usize]) else {
        return -1;
    };

    // Map the sealed BPF object read-only.
    let mut bpf_map = sys::MemoryMapFrame {
        struct_size: size_of::<sys::MemoryMapFrame>() as u32,
        flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_IMMUTABLE,
        object: start.bpf_object,
        pager: sys::HANDLE_INVALID,
        offset: 0,
        length: start.bpf_size,
        hint: 0,
        address: 0,
        data_offset: 0,
        reserved0: 0,
        reserved1: 0,
    };
    if unsafe { sys::_na_memory_map(&mut bpf_map) } != sys::STATUS_OK || bpf_map.address == 0 {
        return -2;
    }
    let bpf_bytes = unsafe {
        std::slice::from_raw_parts(
            (bpf_map.address + bpf_map.data_offset) as *const u8,
            start.bpf_size as usize,
        )
    };

    // Create a 4 KiB scratch MemoryObject for EventReader.read_events().
    let mut scratch_handle = sys::HANDLE_INVALID;
    if unsafe { sys::_na_memory_create(4096, 0, &mut scratch_handle) } != sys::STATUS_OK {
        unmap_region(bpf_map.address, start.bpf_size);
        return -3;
    }
    let mut scratch_map = sys::MemoryMapFrame {
        struct_size: size_of::<sys::MemoryMapFrame>() as u32,
        flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
        object: scratch_handle,
        pager: sys::HANDLE_INVALID,
        offset: 0,
        length: 4096,
        hint: 0,
        address: 0,
        data_offset: 0,
        reserved0: 0,
        reserved1: 0,
    };
    if unsafe { sys::_na_memory_map(&mut scratch_map) } != sys::STATUS_OK || scratch_map.address == 0 {
        unsafe { let _ = sys::_na_handle_close(scratch_handle); }
        unmap_region(bpf_map.address, start.bpf_size);
        return -4;
    }
    let scratch_slice = unsafe { std::slice::from_raw_parts(scratch_map.address as *const u8, 4096) };

    let mut epoll = sys::HANDLE_INVALID;
    if unsafe { sys::_na_epoll_create(&mut epoll) } != sys::STATUS_OK {
        unmap_region(scratch_map.address, 4096);
        unsafe { let _ = sys::_na_handle_close(scratch_handle); }
        unmap_region(bpf_map.address, start.bpf_size);
        return -5;
    }
    let mut inv_epoll = sys::HANDLE_INVALID;
    if unsafe { sys::_na_epoll_create(&mut inv_epoll) } != sys::STATUS_OK {
        unsafe { let _ = sys::_na_handle_close(epoll); }
        unmap_region(scratch_map.address, 4096);
        unsafe { let _ = sys::_na_handle_close(scratch_handle); }
        unmap_region(bpf_map.address, start.bpf_size);
        return -5;
    }

    const TOKEN_READER: u64 = 1;
    const TOKEN_CHANNEL: u64 = 2;
    let ev_reader = sys::EpollEvent {
        events: sys::EPOLL_EVENT_READABLE | sys::EPOLL_EVENT_HANGUP | sys::EPOLL_EVENT_ERROR,
        data: TOKEN_READER,
    };
    let ev_channel = sys::EpollEvent {
        events: sys::EPOLL_EVENT_READABLE | sys::EPOLL_EVENT_HANGUP | sys::EPOLL_EVENT_ERROR,
        data: TOKEN_CHANNEL,
    };
    unsafe {
        let _ = sys::_na_epoll_ctl(epoll, sys::EPOLL_CTL_ADD, start.event_reader, &ev_reader);
        let _ = sys::_na_epoll_ctl(epoll, sys::EPOLL_CTL_ADD, start.result_channel, &ev_channel);
    }

    // Borrow the channel and event reader without taking ownership (ld-naos closes them).
    let ch_endpoint = unsafe { ChannelEndpoint::from_raw(start.result_channel) };
    let reader_endpoint = unsafe { ProtocolClientEndpoint::from_raw(start.event_reader) };
    let scratch_owned = unsafe { OwnedHandle::from_raw(scratch_handle) };

    let mut session = Session::prepare(bpf_bytes, section);
    let mut failed = false;
    let mut wire_buf = [0u8; 512];
    let mut events = [Event::default(); MAX_BATCH];
    let mut status_code = 0i32;

    loop {
        let mut send_fn = |msg: &Message| {
            failed |= matches!(msg, Message::Error { .. });
            channel::send(&ch_endpoint, msg)
        };
        match session.flush(&mut send_fn) {
            Ok(Progress::WaitWritable) => {
                let ev_w = sys::EpollEvent {
                    events: sys::EPOLL_EVENT_READABLE | sys::EPOLL_EVENT_WRITABLE | sys::EPOLL_EVENT_HANGUP | sys::EPOLL_EVENT_ERROR,
                    data: TOKEN_CHANNEL,
                };
                unsafe {
                    let _ = sys::_na_epoll_ctl(epoll, sys::EPOLL_CTL_MOD, start.result_channel, &ev_w);
                }
                let mut ready = [sys::EpollEvent::default(); 4];
                let mut actual = 0u64;
                let st = unsafe {
                    sys::_na_epoll_wait(epoll, ready.as_mut_ptr(), 4, &mut actual, core::ptr::null())
                };
                unsafe {
                    let _ = sys::_na_epoll_ctl(epoll, sys::EPOLL_CTL_MOD, start.result_channel, &ev_channel);
                }
                if st != sys::STATUS_OK {
                    status_code = -6;
                    break;
                }
                continue;
            }
            Ok(Progress::Finished) => {
                status_code = if failed { -1 } else { 0 };
                break;
            }
            Err(_) => {
                status_code = -7;
                break;
            }
            Ok(Progress::ReadEvents) => {}
        }

        // Check for incoming STOP control frame (non-blocking).
        match channel::receive(&ch_endpoint) {
            Ok(Message::Stop) => {
                session.stop();
                continue;
            }
            Ok(_) => {
                session.revoke();
                status_code = -8;
                break;
            }
            Err(sys::STATUS_WOULD_BLOCK) => {}
            Err(_) => {
                session.revoke();
                status_code = -9;
                break;
            }
        }

        // Read a batch of events from EventReader via the scratch MemoryObject.
        let mut resources = ResourceTransferBuilder::new();
        let Ok(buf_idx) = resources.push_duplicate(&scratch_owned) else {
            status_code = -10;
            break;
        };
        let req = er::read_events_request {
            buffer: buf_idx,
            offset: 0,
            capacity_bytes: (MAX_BATCH * 64) as u64,
        };
        let Ok(mut inv) = er::submit_read_events(&reader_endpoint, &req, resources, &mut wire_buf, 0) else {
            session.revoke();
            status_code = -11;
            break;
        };
        let reply = loop {
            match er::take_read_events(&mut inv, &mut wire_buf) {
                Ok(r) => break r,
                Err(naos_idl::CallError::Status(sys::STATUS_WOULD_BLOCK)) => {
                    let ev_inv = sys::EpollEvent {
                        events: sys::EPOLL_EVENT_READABLE | sys::EPOLL_EVENT_HANGUP | sys::EPOLL_EVENT_ERROR,
                        data: 1,
                    };
                    let add_st = unsafe { sys::_na_epoll_ctl(inv_epoll, sys::EPOLL_CTL_ADD, inv.get(), &ev_inv) };
                    if add_st == sys::STATUS_OK {
                        let mut ready = [sys::EpollEvent::default(); 1];
                        let mut actual = 0u64;
                        let wst = unsafe {
                            sys::_na_epoll_wait(inv_epoll, ready.as_mut_ptr(), 1, &mut actual, core::ptr::null())
                        };
                        unsafe {
                            let _ = sys::_na_epoll_ctl(inv_epoll, sys::EPOLL_CTL_DEL, inv.get(), core::ptr::null());
                        }
                        if wst != sys::STATUS_OK {
                            session.revoke();
                            status_code = -(100 + wst as i32);
                            break er::read_events_response {
                                written_bytes: 0,
                                next_record_bytes: 0,
                                dropped_hits: 0,
                                state: 0,
                                end_reason: 0,
                            };
                        }
                    } else {
                        session.revoke();
                        status_code = -(100 + add_st as i32);
                        break er::read_events_response {
                            written_bytes: 0,
                            next_record_bytes: 0,
                            dropped_hits: 0,
                            state: 0,
                            end_reason: 0,
                        };
                    }
                }
                Err(naos_idl::CallError::Status(st)) => {
                    session.revoke();
                    status_code = -(100 + st as i32);
                    break er::read_events_response {
                        written_bytes: 0,
                        next_record_bytes: 0,
                        dropped_hits: 0,
                        state: 0,
                        end_reason: 0,
                    };
                }
                Err(naos_idl::CallError::Outcome { execution, reason, protocol_error }) => {
                    session.revoke();
                    status_code = if protocol_error != 0 {
                        -(300 + protocol_error.abs() as i32)
                    } else {
                        -(200 + (execution * 16 + reason) as i32)
                    };
                    break er::read_events_response {
                        written_bytes: 0,
                        next_record_bytes: 0,
                        dropped_hits: 0,
                        state: 0,
                        end_reason: 0,
                    };
                }
                Err(_) => {
                    session.revoke();
                    status_code = -12;
                    break er::read_events_response {
                        written_bytes: 0,
                        next_record_bytes: 0,
                        dropped_hits: 0,
                        state: 0,
                        end_reason: 0,
                    };
                }
            }
        };
        if status_code != 0 {
            break;
        }
        let n = (reply.written_bytes as usize / 64).min(MAX_BATCH);
        if n > 0 {
            for (i, slot) in events[..n].iter_mut().enumerate() {
                let Some(ev) = Event::decode(&scratch_slice[i * 64..(i + 1) * 64]) else {
                    status_code = -13;
                    break;
                };
                *slot = ev;
            }
            if status_code != 0 {
                break;
            }
            let mut send_batch = |msg: &Message| {
                failed |= matches!(msg, Message::Error { .. });
                channel::send(&ch_endpoint, msg)
            };
            if session.events(&events[..n], reply.dropped_hits, &mut send_batch).is_err() {
                status_code = -14;
                break;
            }
            continue;
        }
        // No records currently queued. If debug session is no longer active (0), finish cleanly!
        if reply.state != 0 {
            session.stop();
            continue;
        }

        // Wait on epoll for readable events, incoming STOP, or peer close.
        let mut ready = [sys::EpollEvent::default(); 4];
        let mut actual = 0u64;
        if unsafe { sys::_na_epoll_wait(epoll, ready.as_mut_ptr(), 4, &mut actual, core::ptr::null()) }
            != sys::STATUS_OK
        {
            status_code = -15;
            break;
        }
        let mut peer_closed = false;
        for ev in &ready[..actual as usize] {
            if ev.data == TOKEN_CHANNEL && (ev.events & (sys::EPOLL_EVENT_HANGUP | sys::EPOLL_EVENT_ERROR)) != 0 {
                peer_closed = true;
            }
        }
        if peer_closed {
            session.revoke();
            break;
        }
    }

    drop(session);
    core::mem::forget(ch_endpoint);
    core::mem::forget(reader_endpoint);
    drop(scratch_owned);
    unsafe {
        let _ = sys::_na_handle_close(inv_epoll);
        let _ = sys::_na_handle_close(epoll);
    }
    unmap_region(scratch_map.address, 4096);
    unmap_region(bpf_map.address, start.bpf_size);
    status_code
}
