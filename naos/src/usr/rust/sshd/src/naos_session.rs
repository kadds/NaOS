//! NaOS `SessionBackend` backed by `authd` (`open_session`), `ttyd` (PTY),
//! and kernel pipes (`_na_pipe_create` / `Stream`) for non-interactive `exec`.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, auth_service,
    directory, process, stream, terminal_job_control, terminal_manager, terminal_master,
    terminal_slave,
};
use naos_memory::{MappedMemory, MemoryObject};
use naos_sys as sys;
use tokio::sync::{mpsc, oneshot};

use crate::backend::{BoxFuture, PtyConfig, SessionBackend, SessionControl, SessionIo, SessionSpawnRequest};

struct SendMappedBuf {
    object: MemoryObject,
    mapping: MappedMemory,
}

// SAFETY: Exclusively owned by a single task; never shared across threads.
unsafe impl Send for SendMappedBuf {}

impl SendMappedBuf {
    fn new(size: usize) -> Option<Self> {
        let object = MemoryObject::new(size).ok()?;
        let mapping = object
            .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
            .ok()?;
        Some(Self { object, mapping })
    }
}

const AUTH_SERVICE_URI: &str = "naos://system/auth";
const TERMINAL_URI: &str = "naos://system/terminal";

const TERMINAL_OPEN_READ_WRITE: u64 = 3;
const TERMINAL_CLONE_SHARED_DESCRIPTION: u64 = 8;
const IO_CHUNK_BYTES: usize = 4096;

pub struct NaosSessionBackend {
    service_dir: sys::Handle,
    root_dir: sys::Handle,
}

// SAFETY: NaOS capability handles are process-global numeric IDs.
unsafe impl Send for NaosSessionBackend {}
unsafe impl Sync for NaosSessionBackend {}

impl NaosSessionBackend {
    pub fn new(service_dir: sys::Handle, root_dir: sys::Handle) -> Self {
        Self {
            service_dir,
            root_dir,
        }
    }

    async fn spawn_pty_session(
        &self,
        req: SessionSpawnRequest,
        pty: PtyConfig,
    ) -> io::Result<SessionIo> {
        let term_mgr = connect_endpoint(
            self.service_dir,
            TERMINAL_URI,
            &terminal_manager::protocol_descriptor(),
        )
        .await?;

        // 1. Create PTY pair + grant_slave + clone control master + open slave.
        let mut create_wire = [0u8; 256];
        let mut create_inv = terminal_manager::submit_create_pty(
            &term_mgr,
            &terminal_manager::create_pty_request {
                attributes: default_termios(),
                size: terminal_manager::Winsize {
                    rows: pty.rows.max(1),
                    columns: pty.cols.max(1),
                    x_pixels: pty.pix_width,
                    y_pixels: pty.pix_height,
                },
                locked: 0,
                mode: TERMINAL_OPEN_READ_WRITE,
            },
            ResourceTransferBuilder::new(),
            &mut create_wire,
            0,
        )
        .map_err(idl_err)?;
        wait_inv(create_inv.get()).await?;
        let mut create_resp = [0u8; 128];
        let (pair, mut create_res) =
            terminal_manager::take_create_pty(&mut create_inv, &mut create_resp).map_err(idl_err)?;
        let master_h = create_res
            .take(pair.master)
            .ok_or_else(|| io::Error::other("create_pty missing master"))?;
        let job_control_h = create_res.take(pair.job_control);
        let io_master = unsafe { ProtocolClientEndpoint::from_raw(master_h.into_raw()) };

        let mut grant_wire = [0u8; 8];
        let mut grant_inv = terminal_master::submit_grant_slave(
            &io_master,
            &terminal_master::grant_slave_request {},
            ResourceTransferBuilder::new(),
            &mut grant_wire,
            0,
        )
        .map_err(idl_err)?;
        wait_inv(grant_inv.get()).await?;
        let mut grant_resp = [0u8; 8];
        terminal_master::take_grant_slave(&mut grant_inv, &mut grant_resp).map_err(idl_err)?;

        let write_master = clone_master(&io_master).await?;
        let ctl_master = clone_master(&io_master).await?;

        let mut open_wire = [0u8; 128];
        let mut open_inv = terminal_manager::submit_open_pty_slave(
            &term_mgr,
            &terminal_manager::open_pty_slave_request {
                locator: pair.slave_locator,
                mode: TERMINAL_OPEN_READ_WRITE,
            },
            ResourceTransferBuilder::new(),
            &mut open_wire,
            0,
        )
        .map_err(idl_err)?;
        wait_inv(open_inv.get()).await?;
        let mut open_resp = [0u8; 64];
        let (opened, mut open_res) =
            terminal_manager::take_open_pty_slave(&mut open_inv, &mut open_resp).map_err(idl_err)?;
        let slave_raw = open_res
            .take(opened.slave)
            .ok_or_else(|| io::Error::other("open_pty_slave missing slave"))?;
        let _slave_jc = open_res.take(opened.job_control);
        let slave_ep = unsafe { ProtocolClientEndpoint::from_raw(slave_raw.into_raw()) };
        let slave_in = clone_slave(&slave_ep).await?;
        let slave_out = clone_slave(&slave_ep).await?;
        let slave_err = clone_slave(&slave_ep).await?;
        drop(slave_ep);

        // 2. Spawn user shell/command via authd::open_session.
        let mut env = req.env;
        if !pty.term.is_empty()
            && pty.term != "xterm-256color"
            && !env.iter().any(|(k, _)| k == "TERM")
        {
            env.push(("TERM".to_string(), pty.term));
        }
        let (exec_path, argv_bytes) = build_launch_args(&req.user.shell, req.command.as_deref(), &env);
        let cwd = open_user_cwd(self.root_dir, &req.user.home).await?;
        let child_proc = open_auth_session(
            self.service_dir,
            &req.user.name,
            1, // INTERACTIVE_LOGIN
            &exec_path,
            &argv_bytes,
            [slave_in, slave_out, slave_err],
            cwd,
        )
        .await?;

        // Bind the child session leader as the PTY foreground process group so
        // Ctrl+C (SIGINT) and master hangup (SIGHUP) reach the shell and its jobs.
        if let Some(jc_h) = job_control_h {
            let jc_ep = unsafe { ProtocolClientEndpoint::from_raw(jc_h.into_raw()) };
            let child_ep = core::mem::ManuallyDrop::new(unsafe {
                ProtocolClientEndpoint::from_raw(child_proc.get())
            });
            let mut info_wire = [0u8; 32];
            if let Ok(mut info_inv) = process::submit_get_info(
                &child_ep,
                &process::get_info_request {},
                ResourceTransferBuilder::new(),
                &mut info_wire,
                0,
            ) {
                if wait_inv(info_inv.get()).await.is_ok() {
                    let mut info_resp = [0u8; 128];
                    if let Ok(info) = process::take_get_info(&mut info_inv, &mut info_resp) {
                        let mut pgrp_wire = [0u8; 32];
                        if let Ok(mut pgrp_inv) = terminal_job_control::submit_set_pgrp(
                            &jc_ep,
                            &terminal_job_control::set_pgrp_request { group: info.pid },
                            ResourceTransferBuilder::new(),
                            &mut pgrp_wire,
                            0,
                        ) {
                            let _ = wait_inv(pgrp_inv.get()).await;
                            let mut pgrp_resp = [0u8; 32];
                            let _ =
                                terminal_job_control::take_set_pgrp(&mut pgrp_inv, &mut pgrp_resp);
                        }
                    }
                }
            }
        }

        // 3. Wire async I/O pumps, resize/terminate control, and exit waiter.
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(64);
        let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(64);
        let (exit_tx, exit_rx) = oneshot::channel::<u32>();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<PtyControlCmd>();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        // PTY master -> SSH stdout pump
        tokio::spawn(async move {
            let Some(rx_buf) = SendMappedBuf::new(IO_CHUNK_BYTES) else {
                return;
            };
            loop {
                let mut resources = ResourceTransferBuilder::new();
                let Ok(slot) = resources.push_duplicate(rx_buf.object.as_handle()) else {
                    break;
                };
                let mut req_wire = [0u8; 64];
                let Ok(mut inv) = terminal_master::submit_read(
                    &io_master,
                    &terminal_master::read_request {
                        size: IO_CHUNK_BYTES as u64,
                        flags: 0,
                        buffer: slot,
                    },
                    resources,
                    &mut req_wire,
                    0,
                ) else {
                    break;
                };
                let waited = tokio::select! {
                    _ = &mut stop_rx => break,
                    res = wait_inv(inv.get()) => res,
                };
                if waited.is_err() {
                    break;
                }
                let mut resp_wire = [0u8; 64];
                match terminal_master::take_read(&mut inv, &mut resp_wire) {
                    Ok(resp) if resp.count > 0 => {
                        let n = (resp.count as usize).min(IO_CHUNK_BYTES);
                        let chunk = rx_buf.mapping.as_slice()[..n].to_vec();
                        if stdout_tx.send(chunk).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) => break,
                    Err(err) => {
                        log::debug!("sshd: pty master read ended: {err:?}");
                        break;
                    }
                }
            }
        });

        // SSH stdin -> PTY master pump
        tokio::spawn(async move {
            let Some(mut tx_buf) = SendMappedBuf::new(IO_CHUNK_BYTES) else {
                return;
            };
            while let Some(bytes) = stdin_rx.recv().await {
                let mut off = 0usize;
                while off < bytes.len() {
                    let n = (bytes.len() - off).min(IO_CHUNK_BYTES);
                    tx_buf.mapping.as_mut_slice()[..n].copy_from_slice(&bytes[off..off + n]);
                    let mut resources = ResourceTransferBuilder::new();
                    let Ok(slot) = resources.push_duplicate(tx_buf.object.as_handle()) else {
                        return;
                    };
                    let mut req_wire = [0u8; 64];
                    let Ok(mut inv) = terminal_master::submit_write(
                        &write_master,
                        &terminal_master::write_request {
                            size: n as u64,
                            flags: 0,
                            buffer: slot,
                        },
                        resources,
                        &mut req_wire,
                        0,
                    ) else {
                        return;
                    };
                    if wait_inv(inv.get()).await.is_err() {
                        return;
                    }
                    let mut resp_wire = [0u8; 64];
                    match terminal_master::take_write(&mut inv, &mut resp_wire) {
                        Ok(resp) if resp.count > 0 => off += (resp.count as usize).min(n),
                        Ok(_) => return,
                        Err(err) => {
                            log::debug!("sshd: pty master write ended: {err:?}");
                            return;
                        }
                    }
                }
            }
            // Input closed: notify PTY master.
            let mut wire = [0u8; 16];
            if let Ok(mut inv) = terminal_master::submit_shutdown_input(
                &write_master,
                &terminal_master::shutdown_input_request {},
                ResourceTransferBuilder::new(),
                &mut wire,
                0,
            ) {
                let _ = wait_inv(inv.get()).await;
            }
        });

        // Control task (winsize + terminate)
        let stop_tx = std::sync::Mutex::new(Some(stop_tx));
        tokio::spawn(async move {
            while let Some(cmd) = ctl_rx.recv().await {
                match cmd {
                    PtyControlCmd::Resize(cols, rows) => {
                        let mut wire = [0u8; 32];
                        if let Ok(mut inv) = terminal_master::submit_set_winsize(
                            &ctl_master,
                            &terminal_master::set_winsize_request {
                                size: terminal_master::Winsize {
                                    rows: rows.max(1),
                                    columns: cols.max(1),
                                    x_pixels: 0,
                                    y_pixels: 0,
                                },
                            },
                            ResourceTransferBuilder::new(),
                            &mut wire,
                            0,
                        ) {
                            let _ = wait_inv(inv.get()).await;
                            let mut resp = [0u8; 16];
                            let _ = terminal_master::take_set_winsize(&mut inv, &mut resp);
                        }
                    }
                    PtyControlCmd::Terminate => {
                        if let Some(tx) = stop_tx.lock().ok().and_then(|mut g| g.take()) {
                            let _ = tx.send(());
                        }
                        // Dropping ctl_master + io_master + write_master causes ttyd
                        // to hang up the PTY and deliver SIGHUP to the child pgrp.
                        break;
                    }
                }
            }
        });

        // Process exit waiter task
        tokio::spawn(async move {
            let code = wait_process_exit(child_proc).await;
            let _ = exit_tx.send(code);
        });

        Ok(SessionIo {
            stdin: stdin_tx,
            stdout: stdout_rx,
            stderr: None,
            exit_rx,
            control: Arc::new(NaosPtyControl { ctl_tx }),
        })
    }

    async fn spawn_exec_session(&self, req: SessionSpawnRequest) -> io::Result<SessionIo> {
        let (stdin_r, stdin_w) = create_pipe_pair()?;
        let (stdout_r, stdout_w) = create_pipe_pair()?;
        let (stderr_r, stderr_w) = create_pipe_pair()?;

        let (exec_path, argv_bytes) =
            build_launch_args(&req.user.shell, req.command.as_deref(), &req.env);
        let cwd = open_user_cwd(self.root_dir, &req.user.home).await?;
        let child_proc = open_auth_session(
            self.service_dir,
            &req.user.name,
            0,
            &exec_path,
            &argv_bytes,
            [stdin_r, stdout_w, stderr_w],
            cwd,
        )
        .await?;

        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(64);
        let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(64);
        let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>(64);
        let (exit_tx, exit_rx) = oneshot::channel::<u32>();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

        // stdin -> stdin_w pipe
        let stdin_ep = unsafe { ProtocolClientEndpoint::from_raw(stdin_w.into_raw()) };
        let mut stdin_stop = stop_rx.clone();
        tokio::spawn(async move {
            let Some(mut tx_buf) = SendMappedBuf::new(IO_CHUNK_BYTES) else {
                return;
            };
            loop {
                let next = tokio::select! {
                    _ = stdin_stop.changed() => None,
                    chunk = stdin_rx.recv() => chunk,
                };
                let Some(bytes) = next else {
                    break;
                };
                let mut off = 0usize;
                while off < bytes.len() {
                    let n = (bytes.len() - off).min(IO_CHUNK_BYTES);
                    tx_buf.mapping.as_mut_slice()[..n].copy_from_slice(&bytes[off..off + n]);
                    let mut resources = ResourceTransferBuilder::new();
                    let Ok(slot) = resources.push_duplicate(tx_buf.object.as_handle()) else {
                        return;
                    };
                    let mut req_wire = [0u8; 64];
                    let Ok(mut inv) = stream::submit_write(
                        &stdin_ep,
                        &stream::write_request {
                            size: n as u64,
                            flags: 0,
                            buffer: slot,
                        },
                        resources,
                        &mut req_wire,
                        0,
                    ) else {
                        return;
                    };
                    if wait_inv(inv.get()).await.is_err() {
                        return;
                    }
                    let mut resp_wire = [0u8; 64];
                    match stream::take_write(&mut inv, &mut resp_wire) {
                        Ok(resp) if resp.count > 0 => off += (resp.count as usize).min(n),
                        _ => return,
                    }
                }
            }
        });

        // stdout_r -> stdout_tx
        spawn_pipe_reader(stdout_r, stdout_tx, stop_rx.clone());
        // stderr_r -> stderr_tx
        spawn_pipe_reader(stderr_r, stderr_tx, stop_rx);

        // Process waiter
        tokio::spawn(async move {
            let code = wait_process_exit(child_proc).await;
            let _ = exit_tx.send(code);
        });

        Ok(SessionIo {
            stdin: stdin_tx,
            stdout: stdout_rx,
            stderr: Some(stderr_rx),
            exit_rx,
            control: Arc::new(NaosExecControl { stop_tx }),
        })
    }
}

impl SessionBackend for NaosSessionBackend {
    fn spawn<'a>(&'a self, req: SessionSpawnRequest) -> BoxFuture<'a, io::Result<SessionIo>> {
        Box::pin(async move {
            if let Some(pty) = req.pty.clone() {
                self.spawn_pty_session(req, pty).await
            } else {
                self.spawn_exec_session(req).await
            }
        })
    }
}

enum PtyControlCmd {
    Resize(u16, u16),
    Terminate,
}

struct NaosPtyControl {
    ctl_tx: mpsc::UnboundedSender<PtyControlCmd>,
}

impl SessionControl for NaosPtyControl {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let _ = self.ctl_tx.send(PtyControlCmd::Resize(cols, rows));
        Ok(())
    }

    fn terminate(&self) {
        let _ = self.ctl_tx.send(PtyControlCmd::Terminate);
    }
}

struct NaosExecControl {
    stop_tx: tokio::sync::watch::Sender<bool>,
}

impl SessionControl for NaosExecControl {
    fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
        Ok(())
    }

    fn terminate(&self) {
        let _ = self.stop_tx.send(true);
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn spawn_pipe_reader(
    read_end: OwnedHandle,
    out_tx: mpsc::Sender<Vec<u8>>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    let ep = unsafe { ProtocolClientEndpoint::from_raw(read_end.into_raw()) };
    tokio::spawn(async move {
        let Some(rx_buf) = SendMappedBuf::new(IO_CHUNK_BYTES) else {
            return;
        };
        loop {
            let mut resources = ResourceTransferBuilder::new();
            let Ok(slot) = resources.push_duplicate(rx_buf.object.as_handle()) else {
                break;
            };
            let mut req_wire = [0u8; 64];
            let Ok(mut inv) = stream::submit_read(
                &ep,
                &stream::read_request {
                    size: IO_CHUNK_BYTES as u64,
                    flags: 0,
                    buffer: slot,
                },
                resources,
                &mut req_wire,
                0,
            ) else {
                break;
            };
            let waited = tokio::select! {
                _ = stop_rx.changed() => break,
                res = wait_inv(inv.get()) => res,
            };
            if waited.is_err() {
                break;
            }
            let mut resp_wire = [0u8; 64];
            match stream::take_read(&mut inv, &mut resp_wire) {
                Ok(resp) if resp.count > 0 => {
                    let n = (resp.count as usize).min(IO_CHUNK_BYTES);
                    if out_tx.send(rx_buf.mapping.as_slice()[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });
}

fn create_pipe_pair() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut frame = sys::PipeCreateFrame::default();
    let status = unsafe { sys::_na_pipe_create(&mut frame) };
    if status != sys::STATUS_OK
        || frame.read_end == sys::HANDLE_INVALID
        || frame.write_end == sys::HANDLE_INVALID
    {
        return Err(io::Error::other(format!("_na_pipe_create failed: {status}")));
    }
    let read_end = unsafe { OwnedHandle::from_raw(frame.read_end) };
    let write_end = unsafe { OwnedHandle::from_raw(frame.write_end) };
    Ok((read_end, write_end))
}

async fn clone_slave(slave: &ProtocolClientEndpoint) -> io::Result<OwnedHandle> {
    let mut req_wire = [0u8; 32];
    let mut inv = terminal_slave::submit_clone_binding(
        slave,
        &terminal_slave::clone_binding_request {
            flags: TERMINAL_CLONE_SHARED_DESCRIPTION,
        },
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    )
    .map_err(idl_err)?;
    wait_inv(inv.get()).await?;
    let mut resp_wire = [0u8; 64];
    let (resp, mut res) =
        terminal_slave::take_clone_binding(&mut inv, &mut resp_wire).map_err(idl_err)?;
    res.take(resp.endpoint)
        .ok_or_else(|| io::Error::other("terminal_slave clone_binding missing endpoint"))
}

async fn connect_endpoint(
    service_dir: sys::Handle,
    uri: &str,
    descriptor: &sys::ProtocolDescriptor,
) -> io::Result<ProtocolClientEndpoint> {
    servicekit::connect_until(
        service_dir,
        uri,
        descriptor.uuid.bytes,
        sys::PROTOCOL_RIGHT_INVOKE,
        descriptor.revision,
        descriptor.features,
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| io::Error::other(format!("connect {uri} failed: {e:?}")))
}

async fn wait_inv(handle: sys::Handle) -> io::Result<()> {
    servicekit::wait_ready_async(&[handle], None)
        .await
        .map(|_| ())
        .map_err(|st| io::Error::other(format!("wait_ready_async failed: {st}")))
}

fn idl_err(err: CallError) -> io::Error {
    io::Error::other(format!("NaOS IDL error: {err:?}"))
}

async fn clone_master(master: &ProtocolClientEndpoint) -> io::Result<ProtocolClientEndpoint> {
    let mut req_wire = [0u8; 32];
    let mut inv = terminal_master::submit_clone_binding(
        master,
        &terminal_master::clone_binding_request { flags: 0 },
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    )
    .map_err(idl_err)?;
    wait_inv(inv.get()).await?;
    let mut resp_wire = [0u8; 64];
    let (resp, mut res) =
        terminal_master::take_clone_binding(&mut inv, &mut resp_wire).map_err(idl_err)?;
    let h = res
        .take(resp.endpoint)
        .ok_or_else(|| io::Error::other("clone_binding missing endpoint"))?;
    Ok(unsafe { ProtocolClientEndpoint::from_raw(h.into_raw()) })
}

async fn open_user_cwd(root_dir: sys::Handle, home: &str) -> io::Result<OwnedHandle> {
    let root_ep =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(root_dir) });
    if !home.is_empty() && home != "/" {
        let mut req_wire = [0u8; 512];
        if let Ok(mut inv) = directory::submit_open(
            &root_ep,
            &directory::open_request {
                mode: 1,
                flags: 0,
                path: home.as_bytes(),
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            if wait_inv(inv.get()).await.is_ok() {
                let mut resp_wire = [0u8; 64];
                if let Ok((resp, mut res)) = directory::take_open(&mut inv, &mut resp_wire) {
                    if let Some(h) = res.take(resp.object) {
                        return Ok(h);
                    }
                }
            }
        }
    }
    let mut clone_wire = [0u8; 32];
    let mut inv = directory::submit_clone_binding(
        &root_ep,
        &directory::clone_binding_request {},
        ResourceTransferBuilder::new(),
        &mut clone_wire,
        0,
    )
    .map_err(idl_err)?;
    wait_inv(inv.get()).await?;
    let mut resp_wire = [0u8; 64];
    let (resp, mut res) =
        directory::take_clone_binding(&mut inv, &mut resp_wire).map_err(idl_err)?;
    res.take(resp.directory)
        .ok_or_else(|| io::Error::other("clone_binding root_dir missing handle"))
}

async fn open_auth_session(
    service_dir: sys::Handle,
    username: &str,
    flags: u32,
    exec_path: &str,
    argv_bytes: &[u8],
    stdio: [OwnedHandle; 3],
    cwd: OwnedHandle,
) -> io::Result<OwnedHandle> {
    let auth_ep = connect_endpoint(
        service_dir,
        AUTH_SERVICE_URI,
        &auth_service::protocol_descriptor(),
    )
    .await?;
    let name_bytes = username.as_bytes();
    let mut name_arr = [0u8; 64];
    let n = name_bytes.len().min(64);
    name_arr[..n].copy_from_slice(&name_bytes[..n]);

    let [stdin_h, stdout_h, stderr_h] = stdio;
    let mut resources = ResourceTransferBuilder::new();
    let stdin_slot = resources
        .push_move(stdin_h)
        .map_err(|_| io::Error::other("push stdin"))?;
    let stdout_slot = resources
        .push_move(stdout_h)
        .map_err(|_| io::Error::other("push stdout"))?;
    let stderr_slot = resources
        .push_move(stderr_h)
        .map_err(|_| io::Error::other("push stderr"))?;
    let cwd_slot = resources
        .push_move(cwd)
        .map_err(|_| io::Error::other("push cwd"))?;

    let mut req_wire = vec![0u8; 8192];
    let mut inv = auth_service::submit_open_session(
        &auth_ep,
        &auth_service::open_session_request {
            flags,
            target_name_len: n as u32,
            target_name: name_arr,
            secret_kind: 0, // NONE (sshd runs as root euid == 0)
            secret_len: 0,
            exec_path_len: exec_path.len() as u32,
            argv_bytes_len: argv_bytes.len() as u32,
            stdin_handle: stdin_slot,
            stdout_handle: stdout_slot,
            stderr_handle: stderr_slot,
            cwd: cwd_slot,
            secret: &[],
            exec_path: exec_path.as_bytes(),
            argv_bytes,
        },
        resources,
        &mut req_wire,
        0,
    )
    .map_err(idl_err)?;
    wait_inv(inv.get()).await?;

    let mut resp_wire = [0u8; 128];
    let (resp, mut res) =
        auth_service::take_open_session(&mut inv, &mut resp_wire).map_err(idl_err)?;
    res.take(resp.process)
        .ok_or_else(|| io::Error::other("open_session missing process handle"))
}

async fn wait_process_exit(proc_h: OwnedHandle) -> u32 {
    let ep = unsafe { ProtocolClientEndpoint::from_raw(proc_h.into_raw()) };
    if let Err(st) = servicekit::wait_ready_async(&[ep.get()], None).await {
        log::warn!("sshd: process readiness wait failed: {st}");
        return 1;
    }
    let mut req_wire = [0u8; 32];
    let Ok(mut inv) = process::submit_get_info(
        &ep,
        &process::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    ) else {
        return 1;
    };
    if wait_inv(inv.get()).await.is_err() {
        return 1;
    }
    let mut resp_wire = [0u8; 128];
    match process::take_get_info(&mut inv, &mut resp_wire) {
        Ok(resp) => (resp.return_value & 0xff) as u32,
        Err(err) => {
            log::warn!("sshd: process get_info failed: {err:?}");
            1
        }
    }
}

/// Builds `(exec_path, nul_separated_argv_bytes)` for `authd::open_session`.
/// When accepted environment variables are present, wraps execution safely with
/// positional parameters so no shell injection is possible.
fn build_launch_args(
    shell: &str,
    command: Option<&str>,
    env: &[(String, String)],
) -> (String, Vec<u8>) {
    let shell_path = if shell.is_empty() { "/bin/sh" } else { shell };
    let mut args: Vec<String> = Vec::new();
    let exec_path;

    if env.is_empty() {
        match command {
            None => {
                exec_path = shell_path.to_string();
                let argv0 = shell_path.rsplit('/').next().unwrap_or("sh");
                args.push(argv0.to_string());
                args.push("-i".to_string());
            }
            Some(cmd) => {
                exec_path = "/bin/sh".to_string();
                args.push("sh".to_string());
                args.push("-c".to_string());
                args.push(cmd.to_string());
            }
        }
    } else {
        exec_path = "/bin/sh".to_string();
        let mut script = String::new();
        for (idx, (k, _)) in env.iter().enumerate() {
            let pos = idx + 1;
            script.push_str(&format!("export {k}=\"${pos}\"; "));
        }
        match command {
            None => {
                let shell_pos = env.len() + 1;
                script.push_str(&format!("exec \"${shell_pos}\" -i"));
                args.push("sh".to_string());
                args.push("-c".to_string());
                args.push(script);
                args.push("sh".to_string());
                for (_, v) in env {
                    args.push(v.clone());
                }
                args.push(shell_path.to_string());
            }
            Some(cmd) => {
                let cmd_pos = env.len() + 1;
                script.push_str(&format!("exec /bin/sh -c \"${cmd_pos}\""));
                args.push("sh".to_string());
                args.push("-c".to_string());
                args.push(script);
                args.push("sh".to_string());
                for (_, v) in env {
                    args.push(v.clone());
                }
                args.push(cmd.to_string());
            }
        }
    }

    let mut argv_bytes = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            argv_bytes.push(0);
        }
        argv_bytes.extend_from_slice(arg.as_bytes());
    }
    (exec_path, argv_bytes)
}

fn default_termios() -> terminal_manager::Termios {
    let mut attributes = terminal_manager::Termios {
        input_flags: 0o400 | 0o2000,
        output_flags: 0o1 | 0o4,
        control_flags: 0o60 | 0o200,
        local_flags: 0o1 | 0o2 | 0o10 | 0o20 | 0o40 | 0o100000,
        line: 0,
        control_chars: [0; 32],
        padding0: 0,
        padding1: 0,
        padding2: 0,
        input_baud: 15,
        output_baud: 15,
    };
    attributes.control_chars[0] = 3; // VINTR (^C)
    attributes.control_chars[1] = 28; // VQUIT (^\)
    attributes.control_chars[2] = 127; // VERASE (DEL)
    attributes.control_chars[3] = 21; // VKILL (^U)
    attributes.control_chars[4] = 4; // VEOF (^D)
    attributes.control_chars[6] = 1; // VMIN
    attributes.control_chars[10] = 26; // VSUSP (^Z)
    attributes
}
