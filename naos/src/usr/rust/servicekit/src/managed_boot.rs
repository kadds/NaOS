//! Native loader and service-supervision operations shared by vfsd and initd.

use std::collections::BTreeSet;
use std::time::Duration;

use naos_idl::{
    CallError, Invocation, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, file,
    managed_service_launcher, memory_object, process, service_directory,
};
use naos_sys as sys;
use tokio::time::Instant;

pub const MAX_DEPENDENCIES: usize = 128;
pub const MAX_URI_BYTES: usize = 255;
pub const MAX_GRANTS: usize = 512;
pub const MAX_GRANT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum GrantOperation {
    Observe = 1,
    Resolve = 2,
    Connect = 3,
    Listen = 4,
    Register = 5,
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub uri: String,
    pub operation: GrantOperation,
    pub binding: u8,
    pub protocol_uuid: [u8; 16],
    pub min_revision: u64,
    pub max_revision: u64,
    pub features: u64,
    pub protocol_rights: u64,
    pub meta_rights: u64,
}

pub fn encode_grants(entries: &[Grant]) -> Result<Vec<u8>, CallError> {
    let invalid = CallError::Status(sys::STATUS_INVALID_ARGUMENT);
    if entries.len() > MAX_GRANTS {
        return Err(invalid);
    }
    let mut bytes = Vec::new();
    let mut unique = BTreeSet::new();
    for grant in entries {
        if grant.uri.is_empty()
            || grant.uri.len() > MAX_URI_BYTES
            || grant.min_revision > grant.max_revision
            || !unique.insert((grant.uri.as_str(), grant.operation))
        {
            return Err(invalid);
        }
        bytes.extend_from_slice(&(grant.uri.len() as u16).to_le_bytes());
        bytes.push(grant.operation as u8);
        bytes.push(grant.binding);
        bytes.extend_from_slice(&grant.protocol_uuid);
        bytes.extend_from_slice(&grant.min_revision.to_le_bytes());
        bytes.extend_from_slice(&grant.max_revision.to_le_bytes());
        bytes.extend_from_slice(&grant.features.to_le_bytes());
        bytes.extend_from_slice(&grant.protocol_rights.to_le_bytes());
        bytes.extend_from_slice(&grant.meta_rights.to_le_bytes());
        bytes.extend_from_slice(grant.uri.as_bytes());
    }
    if bytes.len() > MAX_GRANT_BYTES {
        return Err(invalid);
    }
    Ok(bytes)
}

pub async fn derive_view(
    directory: &ProtocolClientEndpoint,
    grants: &[Grant],
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let bytes = encode_grants(grants)?;
    let table_bytes = bytes.len() as u32;
    let table = if bytes.is_empty() {
        None
    } else {
        Some(
            crate::memory::create_and_fill_read_only_async(&bytes)
                .await
                .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?,
        )
    };
    let mut resources = ResourceTransferBuilder::new();
    let references = match table.as_ref() {
        Some(table) => vec![service_directory::UriGrantTable {
            object: resources
                .push_duplicate(table)
                .map_err(CallError::Resource)?,
        }],
        None => Vec::new(),
    };
    let (reply, mut resources) = crate::managed_boot_call!(
        service_directory::submit_derive_view,
        service_directory::take_derive_view,
        directory,
        service_directory::derive_view_request {
            entry_count: grants.len() as u32,
            table_bytes,
            table: references,
        },
        deadline,
        service_directory::DERIVE_VIEW_REQUEST_HEADER_BYTES + 16,
        service_directory::DERIVE_VIEW_RESPONSE_HEADER_BYTES,
        resources
    )?;
    resources.take(reply.view).ok_or(CallError::InvalidHandle)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dependency {
    pub uri: String,
    pub publication_id: u64,
}

pub fn encode_dependencies(entries: &[Dependency]) -> Result<Vec<u8>, CallError> {
    if entries.len() > MAX_DEPENDENCIES {
        return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
    }
    let mut bytes = Vec::new();
    for entry in entries {
        if entry.uri.is_empty() || entry.uri.len() > MAX_URI_BYTES || entry.publication_id == 0 {
            return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
        }
        bytes.extend_from_slice(&(entry.uri.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&entry.publication_id.to_le_bytes());
        bytes.extend_from_slice(entry.uri.as_bytes());
    }
    Ok(bytes)
}

pub fn decode_dependencies(count: u32, mut wire: &[u8]) -> Result<Vec<Dependency>, CallError> {
    let invalid = CallError::Status(sys::STATUS_INVALID_ARGUMENT);
    if count as usize > MAX_DEPENDENCIES {
        return Err(invalid);
    }
    let mut entries = Vec::<Dependency>::with_capacity(count as usize);
    for _ in 0..count {
        let (header, rest) = wire.split_at_checked(10).ok_or(invalid)?;
        let size = u16::from_le_bytes([header[0], header[1]]) as usize;
        let mut id = [0; 8];
        id.copy_from_slice(&header[2..]);
        let publication_id = u64::from_le_bytes(id);
        if size == 0 || size > MAX_URI_BYTES || publication_id == 0 {
            return Err(invalid);
        }
        let (uri, rest) = rest.split_at_checked(size).ok_or(invalid)?;
        let uri = std::str::from_utf8(uri).map_err(|_| invalid)?;
        if entries.iter().any(|entry| entry.uri == uri) {
            return Err(invalid);
        }
        entries.push(Dependency {
            uri: uri.into(),
            publication_id,
        });
        wire = rest;
    }
    if !wire.is_empty() {
        return Err(invalid);
    }
    Ok(entries)
}

pub fn budget(deadline: Instant) -> Result<u64, CallError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CallError::Status(sys::STATUS_WAIT_TIMED_OUT));
    }
    Ok(remaining.as_micros().min(u128::from(u64::MAX)).max(1) as u64)
}

pub fn deadline_ticks(deadline: Instant) -> Result<u64, CallError> {
    Ok(crate::monotonic_ticks().saturating_add(budget(deadline)?))
}

pub fn operation_deadline(error: CallError) -> bool {
    matches!(
        error,
        CallError::Status(sys::STATUS_WAIT_TIMED_OUT)
            | CallError::Outcome {
                reason: sys::OUTCOME_REASON_OPERATION_DEADLINE,
                ..
            }
    )
}

pub fn start_rejected(error: CallError) -> bool {
    matches!(error, CallError::Outcome { execution, reason, protocol_error }
        if crate::boot::start_outcome_is_definitive_rejection(execution, reason, protocol_error))
}

pub fn stale_publication(error: CallError) -> bool {
    matches!(
        error,
        CallError::Outcome {
            protocol_error: -116,
            ..
        }
    )
}

pub async fn completed(handle: sys::Handle, duration: Option<u64>) -> Result<(), CallError> {
    let event = crate::wait_ready_async(&[handle], duration)
        .await
        .map_err(CallError::Status)?;
    if event.readable {
        return Ok(());
    }
    Err(CallError::InvalidInvocation)
}

pub async fn invoke<T>(
    deadline: Instant,
    submit: impl FnOnce(u64) -> Result<Invocation, CallError>,
    take: impl FnOnce(&mut Invocation) -> Result<T, CallError>,
) -> Result<T, CallError> {
    let mut invocation = submit(budget(deadline)?)?;
    completed(invocation.get(), Some(budget(deadline)?)).await?;
    take(&mut invocation)
}

#[macro_export]
macro_rules! managed_boot_call {
    ($submit:path, $take:path, $endpoint:expr, $request:expr, $deadline:expr, $request_bytes:expr, $reply_bytes:expr $(, $resources:expr)?) => {
        $crate::managed_boot::invoke(
            $deadline,
            |budget| {
                let mut wire = vec![0; $request_bytes];
                $submit(
                    $endpoint,
                    &$request,
                    $crate::managed_boot_call!(@resources $($resources)?),
                    &mut wire,
                    budget,
                )
            },
            |invocation| {
                let mut wire = vec![0; $reply_bytes];
                $take(invocation, &mut wire)
            },
        ).await
    };
    (@resources $resources:expr) => { $resources };
    (@resources) => { naos_idl::ResourceTransferBuilder::new() };
}

pub fn endpoint(handle: OwnedHandle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

pub fn duplicate(handle: sys::Handle) -> Result<OwnedHandle, CallError> {
    let mut result = sys::HANDLE_INVALID;
    let status = unsafe { sys::_na_handle_duplicate(handle, 0, &mut result) };
    if status != sys::STATUS_OK {
        return Err(CallError::Status(status));
    }
    if result == sys::HANDLE_INVALID {
        return Err(CallError::InvalidHandle);
    }
    Ok(unsafe { OwnedHandle::from_raw(result) })
}

pub async fn resolve(
    directory: &ProtocolClientEndpoint,
    uri: &str,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let (reply, mut resources) = managed_boot_call!(
        service_directory::submit_resolve,
        service_directory::take_resolve,
        directory,
        service_directory::resolve_request { uri },
        deadline,
        service_directory::RESOLVE_REQUEST_HEADER_BYTES + uri.len(),
        service_directory::RESOLVE_RESPONSE_HEADER_BYTES
    )?;
    resources
        .take(reply.service)
        .ok_or(CallError::InvalidHandle)
}

pub async fn map_configset(
    directory: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Result<crate::memory::MappedMemory, CallError> {
    let configset = resolve(directory, crate::uri::BOOT_CONFIGSET, deadline).await?;
    let configset = crate::memory::MemoryObject::from_owned(configset);
    let size = configset
        .size()
        .filter(|size| *size > 0 && *size <= 65536)
        .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
    crate::memory::map_read_at(configset.as_handle(), 0, size as usize)
        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))
}

pub async fn connect(
    directory: &ProtocolClientEndpoint,
    uri: &str,
    protocol: &sys::ProtocolDescriptor,
    rights: u64,
    deadline: Instant,
) -> Result<ProtocolClientEndpoint, CallError> {
    let (reply, mut resources) = managed_boot_call!(
        service_directory::submit_connect,
        service_directory::take_connect,
        directory,
        service_directory::connect_request {
            expected_uuid: protocol.uuid.bytes,
            requested_rights: rights,
            requested_revision: protocol.revision,
            requested_features: protocol.features,
            uri,
        },
        deadline,
        service_directory::CONNECT_REQUEST_HEADER_BYTES + uri.len(),
        service_directory::CONNECT_RESPONSE_HEADER_BYTES
    )?;
    Ok(endpoint(
        resources
            .take(reply.client)
            .ok_or(CallError::InvalidHandle)?,
    ))
}

pub async fn materialize(
    file: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Result<(OwnedHandle, u64), CallError> {
    let (reply, mut resources) = managed_boot_call!(
        file::submit_materialize,
        file::take_materialize,
        file,
        file::materialize_request {},
        deadline,
        file::MATERIALIZE_REQUEST_HEADER_BYTES,
        file::MATERIALIZE_RESPONSE_HEADER_BYTES
    )?;
    let image = resources
        .take(reply.object)
        .ok_or(CallError::InvalidHandle)?;
    let image = endpoint(image);
    let info = managed_boot_call!(
        memory_object::submit_get_info,
        memory_object::take_get_info,
        &image,
        memory_object::get_info_request {},
        deadline,
        memory_object::GET_INFO_REQUEST_HEADER_BYTES,
        memory_object::GET_INFO_RESPONSE_HEADER_BYTES
    )?;
    if info.flags & u64::from(sys::MEMORY_FLAG_IMMUTABLE) == 0
        || info.size == 0
        || info.size != reply.length
    {
        return Err(CallError::Status(sys::STATUS_INVALID_MESSAGE));
    }
    Ok((
        unsafe { OwnedHandle::from_raw(image.into_raw()) },
        reply.length,
    ))
}

pub async fn prepare(
    launcher: &ProtocolClientEndpoint,
    name: &str,
    dependencies: &[Dependency],
    deadline: Instant,
) -> Result<(OwnedHandle, u64), CallError> {
    let wire = encode_dependencies(dependencies)?;
    let (reply, mut resources) = managed_boot_call!(
        managed_service_launcher::submit_prepare,
        managed_service_launcher::take_prepare,
        launcher,
        managed_service_launcher::prepare_request {
            name,
            dependency_count: dependencies.len() as u32,
            dependencies: &wire,
            deadline_ticks: deadline_ticks(deadline)?,
        },
        deadline,
        managed_service_launcher::PREPARE_REQUEST_HEADER_BYTES + name.len() + wire.len(),
        managed_service_launcher::PREPARE_RESPONSE_HEADER_BYTES
    )?;
    Ok((
        resources
            .take(reply.process)
            .ok_or(CallError::InvalidHandle)?,
        reply.pid,
    ))
}

pub async fn start(process: &ProtocolClientEndpoint, deadline: Instant) -> Result<(), CallError> {
    loop {
        let attempt_deadline = deadline.min(Instant::now() + Duration::from_millis(500));
        match managed_boot_call!(
            process::submit_start,
            process::take_start,
            process,
            process::start_request {},
            attempt_deadline,
            process::START_REQUEST_HEADER_BYTES,
            process::START_RESPONSE_HEADER_BYTES
        ) {
            Ok(_) => return Ok(()),
            Err(error) if operation_deadline(error) && Instant::now() < deadline => {}
            Err(error @ CallError::Outcome { .. })
                if !start_rejected(error) && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub async fn wait_exit(
    process: &ProtocolClientEndpoint,
) -> Result<process::wait_response, CallError> {
    completed(process.get(), None).await?;
    let mut request = [0; process::WAIT_REQUEST_HEADER_BYTES];
    let mut invocation = process::submit_wait(
        process,
        &process::wait_request {
            flags: sys::PROCESS_WAIT_FLAG_NOHANG,
        },
        ResourceTransferBuilder::new(),
        &mut request,
        0,
    )?;
    completed(invocation.get(), None).await?;
    let mut reply = [0; process::WAIT_RESPONSE_HEADER_BYTES];
    let outcome = process::take_wait(&mut invocation, &mut reply)?;
    if outcome.pid == 0 {
        return Err(CallError::InvalidInvocation);
    }
    Ok(outcome)
}

pub async fn process_identity(
    endpoint: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Result<process::get_info_response, CallError> {
    managed_boot_call!(
        process::submit_get_info,
        process::take_get_info,
        endpoint,
        process::get_info_request {},
        deadline,
        process::GET_INFO_REQUEST_HEADER_BYTES,
        process::GET_INFO_RESPONSE_HEADER_BYTES
    )
}

pub async fn terminate(
    endpoint: &ProtocolClientEndpoint,
    force: bool,
    deadline: Instant,
) -> Result<(), CallError> {
    managed_boot_call!(
        process::submit_terminate,
        process::take_terminate,
        endpoint,
        process::terminate_request {
            mode: if force { 2 } else { 1 }
        },
        deadline,
        process::TERMINATE_REQUEST_HEADER_BYTES,
        process::TERMINATE_RESPONSE_HEADER_BYTES
    )
    .map(|_| ())
}

pub async fn set_oom_score_adj(
    endpoint: &ProtocolClientEndpoint,
    score_adj: i32,
    deadline: Instant,
) -> Result<i32, CallError> {
    managed_boot_call!(
        process::submit_set_oom_score_adj,
        process::take_set_oom_score_adj,
        endpoint,
        process::set_oom_score_adj_request { score_adj },
        deadline,
        process::SET_OOM_SCORE_ADJ_REQUEST_HEADER_BYTES,
        process::SET_OOM_SCORE_ADJ_RESPONSE_HEADER_BYTES
    )
    .map(|resp| resp.effective_score_adj)
}

pub async fn set_credentials(
    endpoint: &ProtocolClientEndpoint,
    uid: u32,
    gid: u32,
    deadline: Instant,
) -> Result<(), CallError> {
    managed_boot_call!(
        process::submit_set_credentials,
        process::take_set_credentials,
        endpoint,
        process::set_credentials_request {
            mask: sys::PROCESS_CRED_MASK_RUID
                | sys::PROCESS_CRED_MASK_EUID
                | sys::PROCESS_CRED_MASK_SUID
                | sys::PROCESS_CRED_MASK_RGID
                | sys::PROCESS_CRED_MASK_EGID
                | sys::PROCESS_CRED_MASK_SGID,
            ruid: uid,
            euid: uid,
            suid: uid,
            rgid: gid,
            egid: gid,
            sgid: gid,
            flags: 0,
            groups: Vec::new(),
        },
        deadline,
        process::SET_CREDENTIALS_REQUEST_HEADER_BYTES,
        process::SET_CREDENTIALS_RESPONSE_HEADER_BYTES
    )
    .map(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryPressureLevel {
    Normal,
    Low,
    Critical,
}

struct SendMemoryObject(crate::memory::MemoryObject);
unsafe impl Send for SendMemoryObject {}

pub async fn read_pressure_level(
    endpoint: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Option<MemoryPressureLevel> {
    let mem = SendMemoryObject(crate::memory::MemoryObject::new(64).ok()?);
    let mut resources = ResourceTransferBuilder::new();
    let buffer = resources.push_duplicate(mem.0.native_handle()?).ok()?;
    let resp = managed_boot_call!(
        naos_idl::stream::submit_read,
        naos_idl::stream::take_read,
        endpoint,
        naos_idl::stream::read_request {
            size: 64,
            flags: 0,
            buffer,
        },
        deadline,
        naos_idl::stream::READ_REQUEST_HEADER_BYTES,
        naos_idl::stream::READ_RESPONSE_HEADER_BYTES,
        resources
    )
    .ok()?;
    let n = (resp.count as usize).min(64);
    let mut buf = [0u8; 64];
    mem.0.read_at(0, &mut buf[..n]).ok()?;
    Some(match core::str::from_utf8(&buf[..n]).unwrap_or("").trim() {
        "critical" => MemoryPressureLevel::Critical,
        "low" => MemoryPressureLevel::Low,
        _ => MemoryPressureLevel::Normal,
    })
}

pub async fn open_process_control(
    status: &ProtocolClientEndpoint,
    pid: u64,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let (reply, mut resources) = managed_boot_call!(
        naos_idl::system_status::submit_open_process_control,
        naos_idl::system_status::take_open_process_control,
        status,
        naos_idl::system_status::open_process_control_request { pid },
        deadline,
        naos_idl::system_status::OPEN_PROCESS_CONTROL_REQUEST_HEADER_BYTES,
        naos_idl::system_status::OPEN_PROCESS_CONTROL_RESPONSE_HEADER_BYTES
    )?;
    resources
        .take(reply.process)
        .ok_or(CallError::InvalidHandle)
}

pub async fn read_process_snapshot_bytes(
    status: &ProtocolClientEndpoint,
    size: usize,
    deadline: Instant,
) -> Result<(u64, Vec<u8>), CallError> {
    let mobj = SendMemoryObject(
        crate::memory::MemoryObject::new(size).map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?,
    );
    let handle = mobj.0.native_handle().ok_or(CallError::InvalidHandle)?;
    let mut resources = ResourceTransferBuilder::new();
    let buffer = resources
        .push_duplicate(handle)
        .map_err(|_| CallError::InvalidHandle)?;
    let resp = managed_boot_call!(
        naos_idl::system_status::submit_read_process_snapshot,
        naos_idl::system_status::take_read_process_snapshot,
        status,
        naos_idl::system_status::read_process_snapshot_request {
            size: size as u64,
            buffer,
        },
        deadline,
        naos_idl::system_status::READ_PROCESS_SNAPSHOT_REQUEST_HEADER_BYTES,
        naos_idl::system_status::READ_PROCESS_SNAPSHOT_RESPONSE_HEADER_BYTES,
        resources
    )?;
    let mut bytes = vec![0u8; size];
    mobj.0
        .read_at(0, &mut bytes)
        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?;
    Ok((resp.count, bytes))
}

pub async fn wait_memory_pressure_change(
    pressure_ep: &ProtocolClientEndpoint,
    last_level: MemoryPressureLevel,
) -> Option<MemoryPressureLevel> {
    if last_level == MemoryPressureLevel::Normal {
        // Zero-polling readiness wait: kernel signals NA_SIGNAL_READABLE only when
        // pressure transitions above Normal.
        if crate::wait_ready_async(&[pressure_ep.get()], None)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    } else {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    read_pressure_level(pressure_ep, Instant::now() + Duration::from_millis(200)).await
}

pub async fn watch_memory_pressure<F>(
    directory: std::sync::Arc<ProtocolClientEndpoint>,
    mut on_change: F,
) where
    F: FnMut(MemoryPressureLevel) + Send + 'static,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    let Ok(pressure_handle) = resolve(&directory, "naos://kernel/memory/pressure", deadline).await
    else {
        return;
    };
    let pressure_ep = endpoint(pressure_handle);

    let mut last_level = MemoryPressureLevel::Normal;
    loop {
        if let Some(level) = wait_memory_pressure_change(&pressure_ep, last_level).await {
            if level != last_level {
                last_level = level;
                on_change(level);
            }
        }
    }
}

pub async fn inspect(
    directory: &ProtocolClientEndpoint,
    uri: &str,
    deadline: Instant,
) -> Result<service_directory::PublicationSnapshot, CallError> {
    let reply = managed_boot_call!(
        service_directory::submit_inspect_publication,
        service_directory::take_inspect_publication,
        directory,
        service_directory::inspect_publication_request { uri },
        deadline,
        service_directory::INSPECT_PUBLICATION_REQUEST_HEADER_BYTES + uri.len(),
        service_directory::INSPECT_PUBLICATION_RESPONSE_HEADER_BYTES
    )?;
    Ok(reply.value)
}

pub async fn watch(
    directory: &ProtocolClientEndpoint,
    uri: &str,
    observed_id: u64,
) -> Result<service_directory::PublicationSnapshot, CallError> {
    let mut request =
        vec![0; service_directory::WATCH_PUBLICATION_REQUEST_HEADER_BYTES + uri.len()];
    let mut invocation = service_directory::submit_watch_publication(
        directory,
        &service_directory::watch_publication_request {
            uri,
            observed_publication_id: observed_id,
        },
        ResourceTransferBuilder::new(),
        &mut request,
        0,
    )?;
    completed(invocation.get(), None).await?;
    let mut wire = [0; service_directory::WATCH_PUBLICATION_RESPONSE_HEADER_BYTES];
    Ok(service_directory::take_watch_publication(&mut invocation, &mut wire)?.value)
}

pub async fn connect_expected(
    directory: &ProtocolClientEndpoint,
    dependency: &Dependency,
    protocol: &sys::ProtocolDescriptor,
    rights: u64,
    deadline: Instant,
) -> Result<ProtocolClientEndpoint, CallError> {
    let (reply, mut resources) = managed_boot_call!(
        service_directory::submit_connect_expected,
        service_directory::take_connect_expected,
        directory,
        service_directory::connect_expected_request {
            expected_uuid: protocol.uuid.bytes,
            requested_rights: rights,
            requested_revision: protocol.revision,
            requested_features: protocol.features,
            uri: &dependency.uri,
            expected_publication_id: dependency.publication_id,
        },
        deadline,
        service_directory::CONNECT_EXPECTED_REQUEST_HEADER_BYTES + dependency.uri.len(),
        service_directory::CONNECT_EXPECTED_RESPONSE_HEADER_BYTES
    )?;
    Ok(endpoint(
        resources
            .take(reply.client)
            .ok_or(CallError::InvalidHandle)?,
    ))
}
