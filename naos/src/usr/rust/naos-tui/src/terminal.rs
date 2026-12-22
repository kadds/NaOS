//! RAII terminal raw-mode, alternate screen, winsize, and timed key polling.

use std::io::{self, Write};
use std::time::Duration;

use crate::input::{KeyEvent, KeyParser};

#[cfg(unix)]
mod imp {
    use super::*;
    use std::mem::MaybeUninit;

    pub struct PlatformTerminal {
        orig_termios: Option<libc::termios>,
    }

    impl PlatformTerminal {
        pub fn enter_raw() -> io::Result<Self> {
            let mut orig = MaybeUninit::<libc::termios>::uninit();
            let orig_termios = unsafe {
                if libc::tcgetattr(0, orig.as_mut_ptr()) == 0 {
                    let saved = orig.assume_init();
                    let mut raw = saved;
                    libc::cfmakeraw(&mut raw);
                    raw.c_oflag |= libc::OPOST | libc::ONLCR;
                    raw.c_cc[libc::VMIN] = 0;
                    raw.c_cc[libc::VTIME] = 0;
                    let _ = libc::tcsetattr(0, libc::TCSANOW, &raw);
                    Some(saved)
                } else {
                    None
                }
            };
            Ok(Self { orig_termios })
        }

        pub fn size(&self) -> (u16, u16) {
            let mut ws = MaybeUninit::<libc::winsize>::zeroed();
            unsafe {
                if libc::ioctl(1, libc::TIOCGWINSZ, ws.as_mut_ptr()) == 0 {
                    let ws = ws.assume_init();
                    if ws.ws_col > 0 && ws.ws_row > 0 {
                        return (ws.ws_col, ws.ws_row);
                    }
                }
            }
            (80, 24)
        }

        pub fn poll_read(&self, timeout: Duration, out: &mut [u8]) -> usize {
            let mut pfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc <= 0 || (pfd.revents & libc::POLLIN) == 0 {
                return 0;
            }
            let n = unsafe { libc::read(0, out.as_mut_ptr().cast(), out.len()) };
            if n > 0 { n as usize } else { 0 }
        }
    }

    impl Drop for PlatformTerminal {
        fn drop(&mut self) {
            if let Some(orig) = self.orig_termios {
                unsafe {
                    let _ = libc::tcsetattr(0, libc::TCSANOW, &orig);
                }
            }
        }
    }
}

#[cfg(target_os = "naos")]
mod imp {
    use super::*;
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicU64, Ordering};

    use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, terminal_slave};
    use naos_memory::MemoryObject;
    use naos_sys as sys;

    static STDIN_TERMINAL_HANDLE: AtomicU64 = AtomicU64::new(sys::HANDLE_INVALID);

    const ICANON: u32 = 0x0002;
    const ECHO: u32 = 0x0008;
    const ISIG: u32 = 0x0001;
    const IEXTEN: u32 = 0x8000;
    const VMIN_IDX: usize = 6;
    const VTIME_IDX: usize = 5;

    pub fn register_naos_stdin_handle(raw: sys::Handle) {
        STDIN_TERMINAL_HANDLE.store(raw, Ordering::Release);
    }

    fn endpoint(raw: sys::Handle) -> ManuallyDrop<ProtocolClientEndpoint> {
        ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(raw) })
    }

    pub struct PlatformTerminal {
        tty_raw: sys::Handle,
        owns_handle: bool,
        orig_termios: Option<terminal_slave::Termios>,
    }

    impl PlatformTerminal {
        pub fn enter_raw() -> io::Result<Self> {
            let raw = STDIN_TERMINAL_HANDLE.load(Ordering::Acquire);
            if raw == sys::HANDLE_INVALID {
                return Ok(Self {
                    tty_raw: sys::HANDLE_INVALID,
                    owns_handle: false,
                    orig_termios: None,
                });
            }
            let mut dup = sys::HANDLE_INVALID;
            let status = unsafe { sys::_na_handle_duplicate(raw, 0, &mut dup) };
            let (tty_raw, owns_handle) = if status == sys::STATUS_OK && dup != sys::HANDLE_INVALID {
                (dup, true)
            } else {
                // Fall back to borrowing the live fd-0 handle owned by std's fd table.
                (raw, false)
            };
            let ep = endpoint(tty_raw);
            let mut req_wire = [0u8; 32];
            let orig_termios = terminal_slave::submit_get_attributes(
                &ep,
                &terminal_slave::get_attributes_request {},
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .ok()
            .and_then(|mut inv| {
                if !servicekit::wait_for_completion(inv.get(), 200_000) {
                    return None;
                }
                let mut resp_wire = [0u8; 256];
                terminal_slave::take_get_attributes(&mut inv, &mut resp_wire)
                    .ok()
                    .map(|r| r.attributes)
            });

            if let Some(orig) = orig_termios {
                let mut raw_t = orig;
                raw_t.local_flags &= !(ICANON | ECHO | ISIG | IEXTEN);
                raw_t.control_chars[VMIN_IDX] = 0;
                raw_t.control_chars[VTIME_IDX] = 0;
                let mut set_wire = [0u8; 256];
                if let Ok(mut inv) = terminal_slave::submit_set_attributes(
                    &ep,
                    &terminal_slave::set_attributes_request {
                        attributes: raw_t,
                        action: 0,
                    },
                    ResourceTransferBuilder::new(),
                    &mut set_wire,
                    0,
                ) {
                    if servicekit::wait_for_completion(inv.get(), 200_000) {
                        let mut resp_wire = [0u8; 64];
                        let _ = terminal_slave::take_set_attributes(&mut inv, &mut resp_wire);
                    }
                }
            }

            Ok(Self {
                tty_raw,
                owns_handle,
                orig_termios,
            })
        }

        pub fn size(&self) -> (u16, u16) {
            if self.tty_raw != sys::HANDLE_INVALID {
                let ep = endpoint(self.tty_raw);
                let mut req_wire = [0u8; 32];
                if let Ok(mut inv) = terminal_slave::submit_get_winsize(
                    &ep,
                    &terminal_slave::get_winsize_request {},
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) {
                    if servicekit::wait_for_completion(inv.get(), 200_000) {
                        let mut resp_wire = [0u8; 64];
                        if let Ok(resp) =
                            terminal_slave::take_get_winsize(&mut inv, &mut resp_wire)
                        {
                            if resp.size.columns > 0 && resp.size.rows > 0 {
                                return (resp.size.columns, resp.size.rows);
                            }
                        }
                    }
                }
            }
            (80, 24)
        }

        pub fn poll_read(&self, timeout: Duration, out: &mut [u8]) -> usize {
            if self.tty_raw == sys::HANDLE_INVALID {
                std::thread::sleep(timeout);
                return 0;
            }
            let ep = endpoint(self.tty_raw);
            let timeout_us = timeout.as_micros().min(u64::MAX as u128) as u64;

            // Query readiness first so we never block on read when no input is queued.
            let mut q_wire = [0u8; 32];
            let observed_gen = if let Ok(mut q_inv) = terminal_slave::submit_query(
                &ep,
                &terminal_slave::query_request { mask: 1 },
                ResourceTransferBuilder::new(),
                &mut q_wire,
                0,
            ) {
                if servicekit::wait_for_completion(q_inv.get(), 100_000) {
                    let mut q_resp = [0u8; 64];
                    if let Ok(resp) = terminal_slave::take_query(&mut q_inv, &mut q_resp) {
                        if (resp.readiness.ready_mask & 1) != 0 {
                            return try_nonblock_read(&ep, out).unwrap_or(0);
                        }
                        resp.readiness.generation
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };

            if timeout_us == 0 {
                return 0;
            }
            let mut w_wire = [0u8; 64];
            if let Ok(mut inv) = terminal_slave::submit_watch(
                &ep,
                &terminal_slave::watch_request {
                    mask: 1, // READABLE
                    observed_generation: observed_gen,
                },
                ResourceTransferBuilder::new(),
                &mut w_wire,
                0,
            ) {
                if servicekit::wait_for_completion(inv.get(), timeout_us) {
                    let mut resp_wire = [0u8; 64];
                    if let Ok(resp) = terminal_slave::take_watch(&mut inv, &mut resp_wire) {
                        if (resp.readiness.ready_mask & 1) != 0 {
                            return try_nonblock_read(&ep, out).unwrap_or(0);
                        }
                    }
                }
            } else {
                std::thread::sleep(timeout);
            }
            0
        }
    }

    fn try_nonblock_read(ep: &ProtocolClientEndpoint, out: &mut [u8]) -> Option<usize> {
        let len = out.len().min(256);
        if len == 0 {
            return Some(0);
        }
        let mem = MemoryObject::new(4096).ok()?;
        let mut req_wire = [0u8; 64];
        let mut res = ResourceTransferBuilder::new();
        let slot = res.push_duplicate(mem.as_handle()).ok()?;
        let mut inv = terminal_slave::submit_read(
            ep,
            &terminal_slave::read_request {
                size: len as u64,
                flags: 0,
                buffer: slot,
            },
            res,
            &mut req_wire,
            0,
        )
        .ok()?;
        if !servicekit::wait_for_completion(inv.get(), 100_000) {
            return None;
        }
        let mut resp_wire = [0u8; 64];
        let resp = terminal_slave::take_read(&mut inv, &mut resp_wire).ok()?;
        let count = (resp.count as usize).min(len);
        if count > 0 {
            let mapped = naos_memory::map_read(mem.as_handle(), count).ok()?;
            out[..count].copy_from_slice(mapped.as_slice());
        }
        Some(count)
    }

    impl Drop for PlatformTerminal {
        fn drop(&mut self) {
            if self.tty_raw != sys::HANDLE_INVALID {
                if let Some(orig) = self.orig_termios {
                    let ep = endpoint(self.tty_raw);
                    let mut set_wire = [0u8; 256];
                    if let Ok(mut inv) = terminal_slave::submit_set_attributes(
                        &ep,
                        &terminal_slave::set_attributes_request {
                            attributes: orig,
                            action: 0,
                        },
                        ResourceTransferBuilder::new(),
                        &mut set_wire,
                        0,
                    ) {
                        if servicekit::wait_for_completion(inv.get(), 200_000) {
                            let mut resp_wire = [0u8; 64];
                            let _ = terminal_slave::take_set_attributes(&mut inv, &mut resp_wire);
                        }
                    }
                }
                if self.owns_handle {
                    unsafe {
                        let _ = sys::_na_handle_close(self.tty_raw);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "naos")]
pub use imp::register_naos_stdin_handle;

pub struct TerminalGuard {
    platform: imp::PlatformTerminal,
    parser: KeyParser,
    alt_screen: bool,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        let platform = imp::PlatformTerminal::enter_raw()?;
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        let _ = stdout.flush();
        Ok(Self {
            platform,
            parser: KeyParser::new(),
            alt_screen: true,
        })
    }

    pub fn size(&self) -> (u16, u16) {
        self.platform.size()
    }

    pub fn poll_keys(&mut self, timeout: Duration) -> Vec<KeyEvent> {
        let mut buf = [0u8; 64];
        let n = self.platform.poll_read(timeout, &mut buf);
        if n == 0 {
            Vec::new()
        } else {
            self.parser.push_bytes(&buf[..n])
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.alt_screen {
            let mut stdout = io::stdout();
            let _ = stdout.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
            let _ = stdout.flush();
        }
    }
}
