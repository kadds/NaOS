//! NaOS capability service for shmd.

use std::sync::Mutex;

use naos_idl::memory_object;
use naos_idl::shared_memory_manager;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::OwnedHandle;
use servicekit::server::{EndpointResource, Request, ServeHandler, Server};
use servicekit::Context;

use crate::core::{Quota, SharedMemoryManager, SharedRegion, EIO};

const META_RIGHTS: u64 =
    naos_sys::RIGHT_DUPLICATE | naos_sys::RIGHT_TRANSFER | naos_sys::RIGHT_WAIT | naos_sys::RIGHT_INSPECT;

fn status_errno(status: naos_sys::Status) -> i64 {
    match status {
        naos_sys::STATUS_OK => 0,
        naos_sys::STATUS_INVALID_HANDLE => -9,
        naos_sys::STATUS_ACCESS_DENIED => -13,
        naos_sys::STATUS_INVALID_ARGUMENT => -22,
        naos_sys::STATUS_WOULD_BLOCK => -11,
        naos_sys::STATUS_RESOURCE_EXHAUSTED => -12,
        _ => EIO,
    }
}

struct KernelRegion {
    handle: Option<OwnedHandle>,
    writable: bool,
}

impl KernelRegion {
    fn into_handle(mut self) -> OwnedHandle {
        self.handle.take().expect("kernel region handle")
    }

    fn handle(&self) -> &OwnedHandle {
        self.handle.as_ref().expect("kernel region handle")
    }
}

impl SharedRegion for KernelRegion {
    fn create(size: u64) -> Result<Self, i64> {
        let mut raw = naos_sys::HANDLE_INVALID;
        let status = unsafe {
            naos_sys::_na_memory_create(
                size,
                naos_sys::MEMORY_FLAG_RESIZABLE as u64,
                &mut raw,
            )
        };
        if status != naos_sys::STATUS_OK || raw == naos_sys::HANDLE_INVALID {
            return Err(status_errno(status));
        }
        Ok(Self {
            handle: Some(unsafe { OwnedHandle::from_raw(raw) }),
            writable: true,
        })
    }

    fn resize(&self, size: u64) -> Result<(), i64> {
        let status = unsafe { naos_sys::_na_memory_resize(self.handle().get(), size) };
        if status == naos_sys::STATUS_OK {
            Ok(())
        } else {
            Err(status_errno(status))
        }
    }

    fn size(&self) -> u64 {
        let mut info = naos_sys::HandleInfo::default();
        info.struct_size = core::mem::size_of::<naos_sys::HandleInfo>() as u32;
        if unsafe { naos_sys::_na_handle_get_info(self.handle().get(), &mut info) }
            != naos_sys::STATUS_OK
        {
            return 0;
        }
        let duplicate = match self.handle().duplicate(0) {
            Ok(handle) => handle,
            Err(_) => return info.view_length,
        };
        let endpoint = unsafe { naos_idl::ProtocolClientEndpoint::from_raw(duplicate.into_raw()) };
        let mut wire = [0_u8; 8];
        let mut invocation = match memory_object::submit_get_info(
            &endpoint,
            &memory_object::get_info_request {},
            naos_idl::ResourceTransferBuilder::new(),
            &mut wire,
            0,
        ) {
            Ok(invocation) => invocation,
            Err(_) => return info.view_length,
        };
        let completed = servicekit::wait_for_completion(invocation.get(), u64::MAX);
        let size = if completed {
            let mut response_wire = [0_u8; 64];
            memory_object::take_get_info(&mut invocation, &mut response_wire)
                .map(|response| response.size)
                .unwrap_or(info.view_length)
        } else {
            let _ = unsafe { naos_sys::_na_invocation_cancel(invocation.get()) };
            info.view_length
        };
        size
    }

    fn read_only(&self) -> Result<Self, i64> {
        let duplicate = self.handle().duplicate(0).map_err(status_errno)?;
        let restriction = naos_sys::HandleRestriction {
            struct_size: core::mem::size_of::<naos_sys::HandleRestriction>() as u32,
            flags: naos_sys::RESTRICTION_PROTOCOL_RIGHTS,
            protocol_rights: naos_sys::PROTOCOL_RIGHT_INVOKE
                | naos_sys::MEMORY_RIGHT_READ
                | naos_sys::MEMORY_RIGHT_MAP
                | naos_sys::MEMORY_RIGHT_INFO,
            ..naos_sys::HandleRestriction::default()
        };
        let restricted = duplicate.restrict(&restriction).map_err(status_errno)?;
        Ok(Self {
            handle: Some(restricted),
            writable: false,
        })
    }

    fn duplicate(&self) -> Result<Self, i64> {
        let duplicate = self.handle().duplicate(0).map_err(status_errno)?;
        Ok(Self {
            handle: Some(duplicate),
            writable: self.writable,
        })
    }
}

struct ShmHandler {
    manager: Mutex<SharedMemoryManager<KernelRegion>>,
}

impl SharedMemoryManager<KernelRegion> {
    fn open_region(
        &mut self,
        name: &[u8],
        flags: u32,
        mode: u32,
        cred: &naos_dac::Credentials,
    ) -> Result<(KernelRegion, u64), i64> {
        let result = self.open_with_cred(name, flags, mode, cred)?;
        Ok((result.object, result.size))
    }
}

impl shared_memory_manager::SharedMemoryManagerServiceKitHandler<naos_dac::Credentials>
    for ShmHandler
{
    type Resource = EndpointResource;

    async fn open<'s>(
        &'s mut self,
        cred: &mut naos_dac::Credentials,
        request: shared_memory_manager::open_request<'_>,
    ) -> Result<
        RpcMethodReply<shared_memory_manager::open_response, Self::Resource>,
        RpcOutcome,
    > {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| failure(EIO))?;
        let (region, size) = manager
            .open_region(request.name, request.open_flags, request.mode, cred)
            .map_err(failure)?;
        let writable = region.writable;
        let handle = region.into_handle();
        let protocol_rights = naos_sys::PROTOCOL_RIGHT_INVOKE
            | naos_sys::MEMORY_RIGHT_READ
            | naos_sys::MEMORY_RIGHT_MAP
            | naos_sys::MEMORY_RIGHT_INFO
            | if writable { naos_sys::MEMORY_RIGHT_WRITE } else { 0 };
        let endpoint = EndpointResource::from_owned_capability(
            handle,
            &memory_object::protocol_descriptor(),
            META_RIGHTS,
            protocol_rights,
        )
        .map_err(|_| failure(EIO))?;
        let mut response = RpcMethodReply::new(shared_memory_manager::open_response {
            object: naos_idl::ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            size,
        });
        response.resources.push(endpoint);
        Ok(response)
    }

    async fn unlink<'s>(
        &'s mut self,
        cred: &mut naos_dac::Credentials,
        request: shared_memory_manager::unlink_request<'_>,
    ) -> Result<
        RpcMethodReply<shared_memory_manager::unlink_response, Self::Resource>,
        RpcOutcome,
    > {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| failure(EIO))?;
        manager.unlink_with_cred(request.name, cred).map_err(failure)?;
        Ok(RpcMethodReply::new(
            shared_memory_manager::unlink_response {},
        ))
    }
}

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

struct ShmServer {
    handler: ShmHandler,
}

impl ServeHandler for ShmServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let mut cred = naos_dac::Credentials::from_ids(
            request.caller_ruid,
            request.caller_euid,
            request.caller_rgid,
            request.caller_egid,
        );
        let rpc = request.rpc_request();
        let result =
            shared_memory_manager::dispatch_servicekit(&rpc, &mut cred, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

pub async fn run(context: Context) -> i64 {
    let directory = context.service_directory();
    let mut server = match Server::publish(
        &directory,
        crate::SHM_URI,
        &shared_memory_manager::protocol_descriptor(),
        shared_memory_manager::validate_request_transport_resources,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            log::error!("shmd: publish failed: {error:?}");
            return 1;
        }
    };
    let mut handler = ShmServer {
        handler: ShmHandler {
            manager: Mutex::new(SharedMemoryManager::new(Quota::default())),
        },
    };
    log::info!("shmd ready uri={}", crate::SHM_URI);
    server.serve(&mut handler).await as i64
}
