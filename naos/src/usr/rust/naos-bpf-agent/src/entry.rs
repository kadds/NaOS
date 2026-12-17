//! Synchronous entry on the target's dedicated thread. A platform adapter
//! supplies the authorized event reader and the result endpoint. No pointers
//! to the program or to generated machine code cross the channel.
use crate::{Event, MAX_BATCH, Message, Progress, SendError, Session};
use std::ffi::{CStr, c_void};

#[repr(C)]
pub struct Start {
    pub version: u32,
    pub size: u32,
    pub object: *const u8,
    pub length: usize,
    pub section: *const u8,
    pub section_length: usize,
    pub context: *mut c_void,
    pub send: unsafe extern "C" fn(*mut c_void, *const u8, usize) -> i32,
    pub wait_writable: unsafe extern "C" fn(*mut c_void) -> i32,
    pub next: unsafe extern "C" fn(*mut c_void, *mut u8, usize, *mut u64) -> i32,
}

/// # Safety
/// The trusted loader supplies live callbacks, immutable authorized object
/// bytes, and a NUL-terminated section name for the duration of this call.
/// next() returns a record count, 0 after STOP and drain, or -1 on revocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn naos_bpf_agent_run_v1(start: *const Start) -> i32 {
    if start.is_null() || !start.is_aligned() {
        return -1;
    }
    let args = unsafe { &*start };
    if args.version != 1
        || args.size as usize != size_of::<Start>()
        || args.object.is_null()
        || args.section.is_null()
        || !(1..=1 << 20).contains(&args.length)
        || !(2..=256).contains(&args.section_length)
    {
        return -1;
    }
    let object = unsafe { std::slice::from_raw_parts(args.object, args.length) };
    let section = unsafe { std::slice::from_raw_parts(args.section, args.section_length) };
    let Ok(section) = CStr::from_bytes_with_nul(section) else {
        return -1;
    };
    let mut session = Session::prepare(object, section);
    let mut failed = false;
    let mut output = |msg: &Message| {
        failed |= matches!(msg, Message::Error { .. });
        let frame = msg.encode().ok_or(SendError::InvalidBatch)?;
        match unsafe { (args.send)(args.context, frame.as_ptr(), frame.len()) } {
            0 => Ok(()),
            1 => Err(SendError::Full),
            _ => Err(SendError::Closed),
        }
    };
    let mut events = [Event::default(); MAX_BATCH];
    let mut raw = [[0u8; 64]; MAX_BATCH];
    let mut dropped = 0;
    loop {
        match session.flush(&mut output) {
            Ok(Progress::WaitWritable) => {
                if unsafe { (args.wait_writable)(args.context) } != 0 {
                    return -1;
                }
                continue;
            }
            Ok(Progress::Finished) => return if failed { -1 } else { 0 },
            Err(_) => return -1,
            Ok(Progress::ReadEvents) => (),
        }
        let count = unsafe {
            (args.next)(
                args.context,
                raw.as_mut_ptr().cast(),
                MAX_BATCH,
                &mut dropped,
            )
        };
        if count < 0 || count as usize > MAX_BATCH {
            session.revoke();
            return -1;
        }
        let n = count as usize;
        for (row, bytes) in events[..n].iter_mut().zip(&raw) {
            let Some(event) = Event::decode(bytes) else {
                return -1;
            };
            *row = event;
        }
        if session.events(&events[..n], dropped, &mut output).is_err() {
            return -1;
        }
        if n == 0 {
            session.stop();
        }
    }
}
