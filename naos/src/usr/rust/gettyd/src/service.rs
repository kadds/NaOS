//! NaOS integration for gettyd: VirtioConsole hvc bytes <-> ttyd PTY <-> shell.
//!
//! The service watches the console port lifecycle and owns the PTY master
//! bridge. Each port launches an unmanaged `/bin/sh` in a fresh session whose
//! controlling terminal is the allocated PTY; closing the PTY master hangs up
//! the foreground shell pgrp, allowing the controller to apply restart backoff
//! and start a fresh session on host reconnect.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, directory, file,
    process, stream, terminal_manager, terminal_master, terminal_slave, virtio_console,
    virtio_device_access,
};
use naos_sys as sys;
use servicekit::Context;
use servicekit::memory::{MEMORY_PAGE_SIZE, MemoryObject};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::{Action, GettyController, PortEvent};

const CONSOLE_BROKER_URI: &str = "naos://system/pci/console";
const SHELL_PATH: &std::ffi::CStr = c"/bin/sh";
const BUSYBOX_PATH: &std::ffi::CStr = c"/bin/busybox";
const IO_PAGE: usize = MEMORY_PAGE_SIZE;
const TERMINAL_OPEN_READ_WRITE: u64 = 3;
const TERMINAL_CLONE_SHARED_DESCRIPTION: u64 = 8;

async fn wait_invocation(handle: sys::Handle) -> Result<(), CallError> {
    let ready = servicekit::wait_ready_async(&[handle], None)
        .await
        .map_err(CallError::Status)?;
    if ready.readable {
        Ok(())
    } else {
        Err(CallError::InvalidInvocation)
    }
}

fn describe(error: CallError) -> String {
    format!("{error:?}")
}

fn endpoint_from_owned(handle: OwnedHandle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

fn endpoint_from_raw(handle: sys::Handle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle) }
}

fn owned_from_raw(handle: sys::Handle) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw(handle) }
}

fn take_handle(slot: Option<OwnedHandle>, name: &str) -> Result<OwnedHandle, String> {
    slot.ok_or_else(|| format!("missing {name} resource"))
}

async fn connect_uri(
    directory_handle: sys::Handle,
    uri: &str,
    uuid: [u8; 16],
    rights: u64,
    revision: u64,
    features: u64,
) -> Result<ProtocolClientEndpoint, String> {
    servicekit::connect_until(
        directory_handle,
        uri,
        uuid,
        rights,
        revision,
        features,
        Duration::from_secs(10),
    )
    .await
    .map_err(describe)
}

fn duplicate_handle(raw: sys::Handle) -> Result<OwnedHandle, String> {
    let mut duplicate = sys::HANDLE_INVALID;
    let status = unsafe { sys::_na_handle_duplicate(raw, 0, &mut duplicate) };
    if status != sys::STATUS_OK || duplicate == sys::HANDLE_INVALID {
        return Err(format!("duplicate handle failed: status={status}"));
    }
    Ok(owned_from_raw(duplicate))
}

async fn clone_directory(directory: &ProtocolClientEndpoint) -> Result<OwnedHandle, String> {
    let mut request_wire = [0u8; 16];
    let mut invocation = directory::submit_clone_binding(
        directory,
        &directory::clone_binding_request {},
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) = directory::take_clone_binding(&mut invocation, &mut response_wire)
        .map_err(describe)?;
    take_handle(resources.take(response.directory), "Directory.clone_binding")
}

async fn open_executable(
    root: &ProtocolClientEndpoint,
    path: &std::ffi::CStr,
) -> Result<OwnedHandle, String> {
    let mut request_wire = [0u8; 4096];
    let request = directory::open_request {
        mode: 1,
        flags: 0,
        path: path.to_bytes(),
    };
    let mut invocation = directory::submit_open(
        root,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) =
        directory::take_open(&mut invocation, &mut response_wire).map_err(describe)?;
    let file_handle = take_handle(resources.take(response.object), "File")?;
    let file = endpoint_from_owned(file_handle);

    let mut materialize_wire = [0u8; 16];
    let mut materialize = file::submit_materialize(
        &file,
        &file::materialize_request {},
        ResourceTransferBuilder::new(),
        &mut materialize_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(materialize.get()).await.map_err(describe)?;
    let mut snapshot_wire = [0u8; 64];
    let (snapshot, mut snapshot_resources) =
        file::take_materialize(&mut materialize, &mut snapshot_wire).map_err(describe)?;
    take_handle(snapshot_resources.take(snapshot.object), "MemoryObject")
}

async fn open_console_device(context: &Context) -> Result<ProtocolClientEndpoint, String> {
    let broker = connect_uri(
        context.service_directory_handle(),
        CONSOLE_BROKER_URI,
        virtio_device_access::PROTOCOL_UUID,
        virtio_device_access::PROTOCOL_RIGHTS,
        virtio_device_access::PROTOCOL_REVISION,
        virtio_device_access::PROTOCOL_FEATURES,
    )
    .await?;
    let mut request_wire = [0u8; 16];
    let mut invocation = virtio_device_access::submit_open(
        &broker,
        &virtio_device_access::open_request { index: 0 },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) =
        virtio_device_access::take_open(&mut invocation, &mut response_wire).map_err(describe)?;
    let endpoint = take_handle(resources.take(response.endpoint), "VirtioConsole")?;
    Ok(endpoint_from_owned(endpoint))
}

async fn vcon_get_info(
    endpoint: &ProtocolClientEndpoint,
) -> Result<virtio_console::get_info_response, String> {
    let mut request_wire = [0u8; 8];
    let mut invocation = virtio_console::submit_get_info(
        endpoint,
        &virtio_console::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    virtio_console::take_get_info(&mut invocation, &mut response_wire).map_err(describe)
}

async fn vcon_list_ports(
    endpoint: &ProtocolClientEndpoint,
) -> Result<virtio_console::list_ports_response, String> {
    let mut request_wire = [0u8; 32];
    let mut invocation = virtio_console::submit_list_ports(
        endpoint,
        &virtio_console::list_ports_request {
            offset: 0,
            limit: 16,
        },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 2048];
    virtio_console::take_list_ports(&mut invocation, &mut response_wire).map_err(describe)
}

async fn vcon_open_port(
    endpoint: &ProtocolClientEndpoint,
    port_id: u32,
) -> Result<ProtocolClientEndpoint, String> {
    let mut request_wire = [0u8; 32];
    let mut invocation = virtio_console::submit_open_port(
        endpoint,
        &virtio_console::open_port_request {
            port_id,
            flags: 0,
        },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) =
        virtio_console::take_open_port(&mut invocation, &mut response_wire).map_err(describe)?;
    let stream_handle = take_handle(resources.take(response.stream), "Stream")?;
    Ok(endpoint_from_owned(stream_handle))
}

async fn vcon_close_port(endpoint: &ProtocolClientEndpoint, port_id: u32) -> Result<(), String> {
    let mut request_wire = [0u8; 32];
    let mut invocation = virtio_console::submit_close_port(
        endpoint,
        &virtio_console::close_port_request { port_id },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 8];
    virtio_console::take_close_port(&mut invocation, &mut response_wire)
        .map_err(describe)
        .map(|_| ())
}

async fn vcon_watch_event(
    endpoint: &ProtocolClientEndpoint,
    last_seq: u64,
) -> Result<PortEvent, CallError> {
    let mut request_wire = [0u8; 32];
    let mut invocation = virtio_console::submit_watch_port_events(
        endpoint,
        &virtio_console::watch_port_events_request { last_seq },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )?;
    wait_invocation(invocation.get()).await?;
    let mut response_wire = [0u8; 64];
    let response = virtio_console::take_watch_port_events(&mut invocation, &mut response_wire)?;
    Ok(PortEvent {
        port_id: response.port_id,
        flags: response.flags,
        cols: response.cols as u16,
        rows: response.rows as u16,
        seq: response.seq,
    })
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
    attributes.control_chars[0] = 3;
    attributes.control_chars[1] = 28;
    attributes.control_chars[2] = 127;
    attributes.control_chars[3] = 21;
    attributes.control_chars[4] = 4;
    attributes.control_chars[6] = 1;
    attributes.control_chars[10] = 26;
    attributes
}

async fn clone_master(
    master: &ProtocolClientEndpoint,
    flags: u64,
) -> Result<ProtocolClientEndpoint, String> {
    let mut request_wire = [0u8; 32];
    let mut invocation = terminal_master::submit_clone_binding(
        master,
        &terminal_master::clone_binding_request { flags },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) =
        terminal_master::take_clone_binding(&mut invocation, &mut response_wire)
            .map_err(describe)?;
    let handle = take_handle(resources.take(response.endpoint), "TerminalMaster clone")?;
    Ok(endpoint_from_owned(handle))
}

async fn clone_slave_handle(
    slave: &ProtocolClientEndpoint,
    flags: u64,
) -> Result<OwnedHandle, String> {
    let mut request_wire = [0u8; 32];
    let mut invocation = terminal_slave::submit_clone_binding(
        slave,
        &terminal_slave::clone_binding_request { flags },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let (response, mut resources) =
        terminal_slave::take_clone_binding(&mut invocation, &mut response_wire)
            .map_err(describe)?;
    take_handle(resources.take(response.endpoint), "TerminalSlave clone")
}

struct PtyBundle {
    io_master: ProtocolClientEndpoint,
    ctl_master: ProtocolClientEndpoint,
    shell_terminal: OwnedHandle,
    number: u64,
}

async fn create_pty_bundle(
    manager: &ProtocolClientEndpoint,
    columns: u16,
    rows: u16,
) -> Result<PtyBundle, String> {
    let mut request_wire = [0u8; 256];
    let request = terminal_manager::create_pty_request {
        attributes: default_termios(),
        size: terminal_manager::Winsize {
            rows,
            columns,
            x_pixels: 0,
            y_pixels: 0,
        },
        locked: 0,
        mode: TERMINAL_OPEN_READ_WRITE,
    };
    let mut invocation = terminal_manager::submit_create_pty(
        manager,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 128];
    let (pair, mut resources) =
        terminal_manager::take_create_pty(&mut invocation, &mut response_wire)
            .map_err(describe)?;
    let master = endpoint_from_owned(take_handle(resources.take(pair.master), "TerminalMaster")?);
    let _ = resources.take(pair.job_control);

    let mut grant_wire = [0u8; 8];
    let mut grant = terminal_master::submit_grant_slave(
        &master,
        &terminal_master::grant_slave_request {},
        ResourceTransferBuilder::new(),
        &mut grant_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(grant.get()).await.map_err(describe)?;
    let mut grant_reply = [0u8; 8];
    terminal_master::take_grant_slave(&mut grant, &mut grant_reply)
        .map_err(describe)?;

    let ctl_master = clone_master(&master, 0).await?;
    let io_master = master;

    let mut open_wire = [0u8; 128];
    let open_request = terminal_manager::open_pty_slave_request {
        locator: pair.slave_locator,
        mode: TERMINAL_OPEN_READ_WRITE,
    };
    let mut open = terminal_manager::submit_open_pty_slave(
        manager,
        &open_request,
        ResourceTransferBuilder::new(),
        &mut open_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(open.get()).await.map_err(describe)?;
    let mut open_reply = [0u8; 64];
    let (opened, mut open_resources) =
        terminal_manager::take_open_pty_slave(&mut open, &mut open_reply).map_err(describe)?;
    let slave = endpoint_from_owned(take_handle(open_resources.take(opened.slave), "TerminalSlave")?);
    let _job_handle = open_resources.take(opened.job_control);
    let shell_terminal = clone_slave_handle(&slave, TERMINAL_CLONE_SHARED_DESCRIPTION).await?;
    drop(slave);
    Ok(PtyBundle {
        io_master,
        ctl_master,
        shell_terminal,
        number: pair.number,
    })
}

async fn master_set_winsize(
    master: &ProtocolClientEndpoint,
    columns: u16,
    rows: u16,
) -> Result<(), String> {
    let mut request_wire = [0u8; 32];
    let request = terminal_master::set_winsize_request {
        size: terminal_master::Winsize {
            rows,
            columns,
            x_pixels: 0,
            y_pixels: 0,
        },
    };
    let mut invocation = terminal_master::submit_set_winsize(
        master,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut reply = [0u8; 8];
    terminal_master::take_set_winsize(&mut invocation, &mut reply)
        .map_err(describe)
        .map(|_| ())
}

async fn stream_read_once(
    stream: &ProtocolClientEndpoint,
    buffer: &MemoryObject,
) -> Result<usize, String> {
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buffer.as_handle())
        .map_err(|_| "stream read buffer duplicate failed".to_string())?;
    let mut request_wire = [0u8; 64];
    let request = stream::read_request {
        size: IO_PAGE as u64,
        flags: 0,
        buffer: slot,
    };
    let mut invocation = stream::submit_read(
        stream,
        &request,
        resources,
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let response = stream::take_read(&mut invocation, &mut response_wire).map_err(describe)?;
    Ok(response.count as usize)
}

async fn stream_write_once(
    stream: &ProtocolClientEndpoint,
    buffer: &MemoryObject,
    size: usize,
) -> Result<usize, String> {
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buffer.as_handle())
        .map_err(|_| "stream write buffer duplicate failed".to_string())?;
    let mut request_wire = [0u8; 64];
    let request = stream::write_request {
        size: size as u64,
        flags: 0,
        buffer: slot,
    };
    let mut invocation = stream::submit_write(stream, &request, resources, &mut request_wire, 0)
        .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let reply = stream::take_write(&mut invocation, &mut response_wire).map_err(describe)?;
    Ok(reply.count as usize)
}

async fn master_read_once(
    master: &ProtocolClientEndpoint,
    buffer: &MemoryObject,
) -> Result<usize, String> {
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buffer.as_handle())
        .map_err(|_| "master read buffer duplicate failed".to_string())?;
    let mut request_wire = [0u8; 64];
    let request = terminal_master::read_request {
        size: IO_PAGE as u64,
        flags: 0,
        buffer: slot,
    };
    let mut invocation = terminal_master::submit_read(
        master,
        &request,
        resources,
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let response = terminal_master::take_read(&mut invocation, &mut response_wire)
        .map_err(describe)?;
    Ok(response.count as usize)
}

async fn master_write_once(
    master: &ProtocolClientEndpoint,
    buffer: &MemoryObject,
    size: usize,
) -> Result<usize, String> {
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buffer.as_handle())
        .map_err(|_| "master write buffer duplicate failed".to_string())?;
    let mut request_wire = [0u8; 64];
    let request = terminal_master::write_request {
        size: size as u64,
        flags: 0,
        buffer: slot,
    };
    let mut invocation = terminal_master::submit_write(
        master,
        &request,
        resources,
        &mut request_wire,
        0,
    )
    .map_err(describe)?;
    wait_invocation(invocation.get()).await.map_err(describe)?;
    let mut response_wire = [0u8; 64];
    let reply = terminal_master::take_write(&mut invocation, &mut response_wire)
        .map_err(describe)?;
    Ok(reply.count as usize)
}

async fn write_master_all(
    master: &ProtocolClientEndpoint,
    tx_buffer: &MemoryObject,
    tx_map: &mut servicekit::memory::MappedMemory,
    data: &[u8],
) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < data.len() {
        let remaining = data.len() - offset;
        tx_map.as_mut_slice()[..remaining].copy_from_slice(&data[offset..]);
        let count = master_write_once(master, tx_buffer, remaining).await?;
        if count == 0 {
            return Err("terminal master closed".to_string());
        }
        offset += count;
    }
    Ok(())
}

async fn write_stream_all(
    stream: &ProtocolClientEndpoint,
    tx_buffer: &MemoryObject,
    tx_map: &mut servicekit::memory::MappedMemory,
    data: &[u8],
) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < data.len() {
        let remaining = data.len() - offset;
        tx_map.as_mut_slice()[..remaining].copy_from_slice(&data[offset..]);
        let count = stream_write_once(stream, tx_buffer, remaining).await?;
        if count == 0 {
            return Err("console stream closed".to_string());
        }
        offset += count;
    }
    Ok(())
}

async fn forward_console_to_master(
    stream: &ProtocolClientEndpoint,
    master: &ProtocolClientEndpoint,
) -> Result<(), String> {
    let console_rx = MemoryObject::new(IO_PAGE).map_err(|e| format!("console rx: {e:?}"))?;
    let console_rx_map = console_rx
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("map console rx: {e:?}"))?;
    let master_tx = MemoryObject::new(IO_PAGE).map_err(|e| format!("master tx: {e:?}"))?;
    let mut master_tx_map = master_tx
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("map master tx: {e:?}"))?;
    loop {
        let count = stream_read_once(stream, &console_rx).await?;
        if count == 0 {
            return Ok(());
        }
        let count = count.min(console_rx_map.as_slice().len());
        write_master_all(
            master,
            &master_tx,
            &mut master_tx_map,
            &console_rx_map.as_slice()[..count],
        )
        .await?;
    }
}

async fn forward_master_to_console(
    master: &ProtocolClientEndpoint,
    stream: &ProtocolClientEndpoint,
) -> Result<(), String> {
    let master_rx = MemoryObject::new(IO_PAGE).map_err(|e| format!("master rx: {e:?}"))?;
    let master_rx_map = master_rx
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("map master rx: {e:?}"))?;
    let console_tx = MemoryObject::new(IO_PAGE).map_err(|e| format!("console tx: {e:?}"))?;
    let mut console_tx_map = console_tx
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("map console tx: {e:?}"))?;
    loop {
        let count = master_read_once(master, &master_rx).await?;
        if count == 0 {
            return Ok(());
        }
        let count = count.min(master_rx_map.as_slice().len());
        write_stream_all(
            stream,
            &console_tx,
            &mut console_tx_map,
            &master_rx_map.as_slice()[..count],
        )
        .await?;
    }
}

#[derive(Clone, Copy, Debug)]
enum SessionEvent {
    ShellExited { success: bool },
    StreamClosed,
    Closed,
}

struct SessionMessage {
    session_id: u64,
    port_id: u32,
    event: SessionEvent,
}

async fn reap_child(child: &ProtocolClientEndpoint) {
    if tokio::time::timeout(
        Duration::from_millis(800),
        servicekit::managed_boot::wait_exit(child),
    )
    .await
    .is_ok()
    {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    let _ = servicekit::managed_boot::terminate(child, true, deadline).await;
    let _ = tokio::time::timeout(
        Duration::from_millis(800),
        servicekit::managed_boot::wait_exit(child),
    )
    .await;
}

async fn run_session(
    session_id: u64,
    port_id: u32,
    stream: ProtocolClientEndpoint,
    master: ProtocolClientEndpoint,
    shell: ProtocolClientEndpoint,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    events: mpsc::Sender<SessionMessage>,
) {
    enum Outcome {
        Shutdown,
        Shell(Result<process::wait_response, CallError>),
        Bridge(Result<(), String>),
    }

    let outcome = {
        let console_to_master = forward_console_to_master(&stream, &master);
        let master_to_console = forward_master_to_console(&master, &stream);
        let shell_wait = servicekit::managed_boot::wait_exit(&shell);
        tokio::pin!(console_to_master);
        tokio::pin!(master_to_console);
        tokio::pin!(shell_wait);
        tokio::select! {
            biased;
            _ = &mut shutdown => Outcome::Shutdown,
            result = &mut shell_wait => Outcome::Shell(result),
            result = &mut console_to_master => Outcome::Bridge(result),
            result = &mut master_to_console => Outcome::Bridge(result),
        }
    };

    drop(stream);
    drop(master);

    match outcome {
        Outcome::Shell(Ok(response)) => {
            let event = SessionEvent::ShellExited {
                success: response.status == 0,
            };
            let _ = events
                .send(SessionMessage {
                    session_id,
                    port_id,
                    event,
                })
                .await;
        }
        Outcome::Shell(Err(error)) => {
            log::warn!("gettyd: session wait failed port={port_id} error={error:?}");
            reap_child(&shell).await;
            let _ = events
                .send(SessionMessage {
                    session_id,
                    port_id,
                    event: SessionEvent::ShellExited { success: false },
                })
                .await;
        }
        Outcome::Bridge(result) => {
            if let Err(error) = result {
                log::warn!("gettyd: bridge ended port={port_id} error={error}");
            }
            reap_child(&shell).await;
            let _ = events
                .send(SessionMessage {
                    session_id,
                    port_id,
                    event: SessionEvent::StreamClosed,
                })
                .await;
        }
        Outcome::Shutdown => {
            reap_child(&shell).await;
            let _ = events
                .send(SessionMessage {
                    session_id,
                    port_id,
                    event: SessionEvent::Closed,
                })
                .await;
        }
    }
}

#[derive(Default)]
struct PendingPort {
    stream: Option<ProtocolClientEndpoint>,
    pty: Option<PtyBundle>,
}

struct ActiveSession {
    id: u64,
    ctl_master: ProtocolClientEndpoint,
    shutdown: tokio::sync::oneshot::Sender<()>,
    join: JoinHandle<()>,
}

struct ServiceState {
    context_directory: sys::Handle,
    root: ProtocolClientEndpoint,
    cwd: ProtocolClientEndpoint,
    terminal_manager: ProtocolClientEndpoint,
    vcon: Rc<ProtocolClientEndpoint>,
    controller: GettyController,
    pending: BTreeMap<u32, PendingPort>,
    active: BTreeMap<u32, ActiveSession>,
    retry_at: BTreeMap<u32, u64>,
    session_tx: mpsc::Sender<SessionMessage>,
    next_session_id: u64,
}

impl ServiceState {
    fn now_ms() -> u64 {
        servicekit::monotonic_ticks() / 1000
    }

    async fn cleanup_active(&mut self, port_id: u32, wait: bool) {
        let Some(mut active) = self.active.remove(&port_id) else {
            return;
        };
        drop(active.ctl_master);
        let _ = active.shutdown.send(());
        if wait {
            tokio::select! {
                _ = &mut active.join => {}
                _ = tokio::time::sleep(Duration::from_millis(2000)) => {
                    active.join.abort();
                }
            }
        }
    }

    async fn handle_actions(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::OpenPort { port_id } => {
                    let pending = self.pending.entry(port_id).or_default();
                    if pending.stream.is_none() {
                        match vcon_open_port(&self.vcon, port_id).await {
                            Ok(stream) => pending.stream = Some(stream),
                            Err(error) => {
                                log::warn!("gettyd: open_port failed port={port_id}: {error}");
                            }
                        }
                    }
                }
                Action::CreatePty {
                    port_id,
                    cols,
                    rows,
                } => {
                    let pending = self.pending.entry(port_id).or_default();
                    if pending.pty.is_none() {
                        match create_pty_bundle(&self.terminal_manager, cols, rows).await {
                            Ok(pty) => pending.pty = Some(pty),
                            Err(error) => {
                                log::warn!("gettyd: create_pty failed port={port_id}: {error}");
                            }
                        }
                    }
                }
                Action::SetWinsize {
                    port_id,
                    cols,
                    rows,
                } => {
                    if let Some(active) = self.active.get(&port_id) {
                        if let Err(error) = master_set_winsize(&active.ctl_master, cols, rows).await
                        {
                            log::warn!("gettyd: set_winsize failed port={port_id}: {error}");
                        }
                    }
                }
                Action::SpawnShell { port_id } => {
                    let pending = self.pending.remove(&port_id).unwrap_or_default();
                    let (Some(stream), Some(pty)) = (pending.stream, pending.pty) else {
                        log::warn!("gettyd: spawn missing resources port={port_id}");
                        continue;
                    };
                    let PtyBundle {
                        io_master,
                        ctl_master,
                        shell_terminal,
                        number,
                    } = pty;
                    match self.spawn_shell_process(shell_terminal).await {
                        Ok((pid, shell)) => {
                            let session_id = self.next_session_id;
                            self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
                            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
                            let events = self.session_tx.clone();
                            let join = tokio::task::spawn_local(async move {
                                run_session(
                                    session_id,
                                    port_id,
                                    stream,
                                    io_master,
                                    shell,
                                    shutdown_rx,
                                    events,
                                )
                                .await;
                            });
                            self.active.insert(
                                port_id,
                                ActiveSession {
                                    id: session_id,
                                    ctl_master,
                                    shutdown: shutdown_tx,
                                    join,
                                },
                            );
                            log::info!(
                                "gettyd: session started port={port_id} session={session_id} pty={number} shell_pid={pid}"
                            );
                        }
                        Err(error) => {
                            log::warn!(
                                "gettyd: spawn shell failed port={port_id}: {error}"
                            );
                            drop((io_master, ctl_master, stream));
                        }
                    }
                }
                Action::CloseTerminalMaster { port_id } => {
                    if let Some(mut pending) = self.pending.remove(&port_id) {
                        pending.pty.take();
                        pending.stream.take();
                    }
                    self.cleanup_active(port_id, true).await;
                }
                Action::ReapChild { .. } => {}
                Action::ClosePort { port_id } => {
                    if let Err(error) = vcon_close_port(&self.vcon, port_id).await {
                        log::debug!("gettyd: close_port port={port_id}: {error}");
                    }
                }
                Action::LogBackoff {
                    port_id,
                    delay_ms,
                    failures,
                } => {
                    log::warn!(
                        "gettyd: shell restart backoff port={port_id} delay_ms={delay_ms} failures={failures}"
                    );
                }
                Action::ScheduleRestart {
                    port_id,
                    at_ms,
                    ..
                } => {
                    self.retry_at.insert(port_id, at_ms);
                }
            }
        }
    }

    async fn spawn_shell_process(
        &self,
        terminal: OwnedHandle,
    ) -> Result<(u64, ProtocolClientEndpoint), String> {
        let use_login = std::env::var("NAOS_GETTY_LOGIN").ok().as_deref() == Some("1");
        let (image, shell_path, args_vec): (
            OwnedHandle,
            &std::ffi::CStr,
            Vec<&std::ffi::CStr>,
        ) = if use_login {
            match open_executable(&self.root, c"/bin/login").await {
                Ok(image) => (image, c"/bin/login", vec![c"login"]),
                Err(login_err) => {
                    log::warn!("gettyd: /bin/login unavailable ({login_err}); falling back to shell");
                    match open_executable(&self.root, SHELL_PATH).await {
                        Ok(image) => (image, SHELL_PATH, vec![c"sh", c"-i"]),
                        Err(primary) => match open_executable(&self.root, BUSYBOX_PATH).await {
                            Ok(image) => (image, BUSYBOX_PATH, vec![c"sh", c"-i"]),
                            Err(fallback) => {
                                return Err(format!(
                                    "open shell failed primary={primary} fallback={fallback}"
                                ));
                            }
                        },
                    }
                }
            }
        } else {
            match open_executable(&self.root, SHELL_PATH).await {
                Ok(image) => (image, SHELL_PATH, vec![c"sh", c"-i"]),
                Err(primary) => match open_executable(&self.root, BUSYBOX_PATH).await {
                    Ok(image) => (image, BUSYBOX_PATH, vec![c"sh", c"-i"]),
                    Err(fallback) => {
                        return Err(format!(
                            "open shell failed primary={primary} fallback={fallback}"
                        ));
                    }
                },
            }
        };
        let root_clone = clone_directory(&self.root).await?;
        let cwd_clone = clone_directory(&self.cwd).await?;
        let service_directory = duplicate_handle(self.context_directory)?;
        let env = [c"PATH=/bin:/bin/sys", c"HOME=/"];
        let (pid, shell_handle) = servicekit::boot::prepare_unmanaged_session_process(
            image,
            shell_path,
            &args_vec,
            &env,
            [root_clone, cwd_clone],
            service_directory,
            terminal,
        )
        .map_err(|error| format!("prepare shell: {error:?}"))?;
        let shell = endpoint_from_owned(shell_handle);

        let mut session_wire = [0u8; 32];
        let mut set_session = process::submit_set_session(
            &shell,
            &process::set_session_request {},
            ResourceTransferBuilder::new(),
            &mut session_wire,
            0,
        )
        .map_err(describe)?;
        wait_invocation(set_session.get()).await.map_err(describe)?;
        let mut session_reply = [0u8; 64];
        let response =
            process::take_set_session(&mut set_session, &mut session_reply).map_err(describe)?;
        if response.session != pid as i64 {
            return Err(format!(
                "shell session mismatch pid={pid} session={}",
                response.session
            ));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        if let Err(error) = servicekit::managed_boot::start(&shell, deadline).await {
            log::warn!("gettyd: shell start failed pid={pid}: {error:?}");
            return Err(format!("start shell: {error:?}"));
        }
        Ok((pid, shell))
    }

    async fn handle_session_message(&mut self, message: SessionMessage) {
        let matches = self
            .active
            .get(&message.port_id)
            .is_some_and(|active| active.id == message.session_id);
        if !matches {
            return;
        }
        if let Some(mut active) = self.active.remove(&message.port_id) {
            drop(active.ctl_master);
            let _ = active.shutdown.send(());
            tokio::select! {
                _ = &mut active.join => {}
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {
                    active.join.abort();
                }
            }
        }
        let now = Self::now_ms();
        match message.event {
            SessionEvent::ShellExited { success } => {
                let actions = self.controller.shell_exited(message.port_id, now, success);
                self.handle_actions(actions).await;
            }
            SessionEvent::StreamClosed => {
                self.retry_at.remove(&message.port_id);
                let actions = self.controller.stream_eof(message.port_id);
                self.handle_actions(actions).await;
                let retry = self.controller.retry_timer(message.port_id, now);
                self.handle_actions(retry).await;
            }
            SessionEvent::Closed => {}
        }
    }
}

async fn watcher(
    vcon: Rc<ProtocolClientEndpoint>,
    events: mpsc::Sender<Result<PortEvent, String>>,
) {
    let mut last_seq = 0u64;
    loop {
        match vcon_watch_event(&vcon, last_seq).await {
            Ok(event) => {
                last_seq = event.seq;
                if events.send(Ok(event)).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                if events
                    .send(Err(format!("watch_port_events: {error:?}")))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                last_seq = 0;
            }
        }
    }
}

async fn service_main(context: Context) -> i64 {
    let (root_raw, cwd_raw) = match servicekit::take_root_and_current() {
        Some(pair) => pair,
        None => {
            log::error!("gettyd: root/cwd bootstrap unavailable");
            return 1;
        }
    };
    let root = endpoint_from_raw(root_raw);
    let cwd = endpoint_from_raw(cwd_raw);
    if !root.is_valid() || !cwd.is_valid() {
        log::error!("gettyd: invalid root/cwd bootstrap handles");
        return 1;
    }
    let context_directory = context.service_directory_handle();

    let terminal_manager = match connect_uri(
        context_directory,
        crate::TERMINAL_URI,
        terminal_manager::PROTOCOL_UUID,
        sys::PROTOCOL_RIGHT_INVOKE,
        terminal_manager::PROTOCOL_REVISION,
        terminal_manager::PROTOCOL_FEATURES,
    )
    .await
    {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::error!("gettyd: connect TerminalManager failed: {error}");
            return 1;
        }
    };

    let vcon = loop {
        match open_console_device(&context).await {
            Ok(endpoint) => break endpoint,
            Err(error) => {
                log::warn!("gettyd: console device unavailable: {error}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let mut initial_cols = 80u16;
    let mut initial_rows = 24u16;
    if let Ok(info) = vcon_get_info(&vcon).await {
        initial_cols = info.cols as u16;
        initial_rows = info.rows as u16;
        log::info!(
            "gettyd: console device online multiport={} max_ports={} cols={} rows={}",
            info.multiport,
            info.max_ports,
            info.cols,
            info.rows
        );
    }
    let mut initial_events = Vec::new();
    if let Ok(ports) = vcon_list_ports(&vcon).await {
        for port in ports.ports.iter() {
            let name_len = (port.name_len as usize).min(port.name.len());
            let name = core::str::from_utf8(&port.name[..name_len]).unwrap_or("");
            log::info!(
                "gettyd: console port id={} flags={:#x} name={}",
                port.port_id,
                port.flags,
                name
            );
            if (port.flags & crate::PORT_FLAG_KERNEL_LOG) == 0
                && (port.flags & crate::PORT_FLAG_CONSOLE_PORT) != 0
                && (port.flags & crate::PORT_FLAG_HOST_CONNECTED) != 0
            {
                initial_events.push(PortEvent {
                    port_id: port.port_id,
                    flags: port.flags,
                    cols: initial_cols,
                    rows: initial_rows,
                    seq: 0,
                });
            }
        }
    }
    let vcon = Rc::new(vcon);

    let (watch_tx, mut watch_rx) = mpsc::channel::<Result<PortEvent, String>>(32);
    let _watcher = tokio::task::spawn_local(watcher(vcon.clone(), watch_tx));
    let (session_tx, mut session_rx) = mpsc::channel::<SessionMessage>(32);

    let mut state = ServiceState {
        context_directory,
        root,
        cwd,
        terminal_manager,
        vcon,
        controller: GettyController::new(),
        pending: BTreeMap::new(),
        active: BTreeMap::new(),
        retry_at: BTreeMap::new(),
        session_tx,
        next_session_id: 1,
    };

    let initial_now = ServiceState::now_ms();
    for event in initial_events {
        let actions = state.controller.port_event(event, initial_now);
        state.handle_actions(actions).await;
    }

    loop {
        let now = ServiceState::now_ms();
        let due: Vec<u32> = state
            .retry_at
            .iter()
            .filter(|(_, at_ms)| now >= **at_ms)
            .map(|(port_id, _)| *port_id)
            .collect();
        for port_id in due {
            state.retry_at.remove(&port_id);
            let actions = state.controller.retry_timer(port_id, now);
            state.handle_actions(actions).await;
        }

        let next_retry_delay = state
            .retry_at
            .values()
            .copied()
            .min()
            .map(|at_ms| Duration::from_millis(at_ms.saturating_sub(ServiceState::now_ms())));

        tokio::select! {
            message = watch_rx.recv() => {
                match message {
                    Some(Ok(event)) => {
                        let port_id = event.port_id;
                        log::info!(
                            "gettyd: port event port={} flags={:#x} cols={} rows={} seq={}",
                            event.port_id,
                            event.flags,
                            event.cols,
                            event.rows,
                            event.seq
                        );
                        state.retry_at.remove(&port_id);
                        let now = ServiceState::now_ms();
                        let actions = state.controller.port_event(event, now);
                        state.handle_actions(actions).await;
                    }
                    Some(Err(error)) => {
                        log::warn!("gettyd: {error}");
                    }
                    None => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            message = session_rx.recv() => {
                if let Some(message) = message {
                    state.handle_session_message(message).await;
                }
            }
            _ = async {
                match next_retry_delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => core::future::pending::<()>().await,
                }
            } => {}
        }
    }
}

pub async fn run(context: Context) -> i64 {
    let local = tokio::task::LocalSet::new();
    local.run_until(service_main(context)).await
}
