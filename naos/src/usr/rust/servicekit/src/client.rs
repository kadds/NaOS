//! Platform-neutral protocol client facade.
//!
//! Generated IDL bindings describe the wire schema. This module owns the
//! transport-specific part: UDS on Linux and capability invocations on NaOS.
//! Daemons use the same request/response and resource ownership API on both.

use alloc::vec::Vec;
use naos_idl::ResourceSlot;

/// Remove a received resource without changing the indices of later wire
/// slots.  Response resource indices are part of the encoded protocol reply;
/// `Vec::remove` would shift slot 1 into slot 0 after slot 0 is consumed.
fn take_resource_slot<T>(resources: &mut Vec<Option<T>>, slot: ResourceSlot) -> Option<T> {
    resources.get_mut(slot.index() as usize)?.take()
}

#[cfg(target_os = "linux")]
mod platform {
    use super::super::linux::{LinuxEndpoint, LinuxUdsTransport, TransportError};
    use crate::memory::MemoryObject;
    use crate::server::ServiceDirectory;
    use naos_idl::ResourceSlot;
    use naos_idl::transport::{
        BulkBuffer, BulkDirection, ResourceDescriptor, RpcRequest, RpcResponseOwned,
    };
    use naos_sys as sys;
    use std::sync::Arc;
    use std::vec;
    use std::vec::Vec;

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum ClientError {
        Io,
        PeerClosed,
        Protocol,
        Status(sys::Status),
    }

    struct ClientResourceInner {
        descriptor: ResourceDescriptor,
        endpoint: LinuxEndpoint,
    }

    impl Drop for ClientResourceInner {
        fn drop(&mut self) {
            crate::linux::release_resource(self.endpoint.path(), self.descriptor.resource_id);
        }
    }

    pub struct ClientResource {
        inner: Arc<ClientResourceInner>,
    }

    impl ClientResource {
        pub fn descriptor(&self) -> ResourceDescriptor {
            self.inner.descriptor
        }
    }

    struct MemoryTransfer {
        pub resource: ClientResource,
        pub bulk: Vec<BulkBuffer>,
    }

    pub struct Response {
        pub protocol_uuid: [u8; 16],
        pub revision: u64,
        pub method_id: u64,
        pub request_id: u64,
        pub protocol_error: i64,
        pub execution: u32,
        pub reason: u32,
        pub payload: Vec<u8>,
        pub resources: Vec<Option<ClientResource>>,
    }

    impl Response {
        pub fn take_resource(&mut self, slot: ResourceSlot) -> Option<ClientResource> {
            super::take_resource_slot(&mut self.resources, slot)
        }

        pub fn is_success(&self) -> bool {
            self.protocol_error == 0 && self.execution == 0 && self.reason == 0
        }
    }

    #[derive(Clone)]
    pub struct Client {
        transport: LinuxUdsTransport,
        endpoint: LinuxEndpoint,
        protocol_uuid: [u8; 16],
        revision: u64,
        // Keeps a dynamic endpoint lease alive when this client is built from
        // a received resource. The transport endpoint itself is stored above;
        // this field exists solely for the lease's Drop implementation.
        #[allow(dead_code)]
        resource: Option<Arc<ClientResourceInner>>,
    }

    impl Client {
        pub async fn connect(
            directory: &ServiceDirectory,
            uri: &str,
            descriptor: &sys::ProtocolDescriptor,
        ) -> Result<Self, ClientError> {
            Self::connect_with_rights(directory, uri, descriptor, descriptor.protocol_rights).await
        }

        /// Connect with only the protocol rights this caller needs.
        pub async fn connect_with_rights(
            directory: &ServiceDirectory,
            uri: &str,
            descriptor: &sys::ProtocolDescriptor,
            requested_rights: u64,
        ) -> Result<Self, ClientError> {
            if requested_rights & !descriptor.protocol_rights != 0 {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let endpoint = directory
                .endpoint_for(uri)
                .map_err(|_| ClientError::Protocol)?;
            Ok(Self {
                transport: LinuxUdsTransport::new(),
                endpoint,
                protocol_uuid: descriptor.uuid.bytes,
                revision: descriptor.revision,
                resource: None,
            })
        }

        pub fn from_resource(
            resource: ClientResource,
            descriptor: &sys::ProtocolDescriptor,
        ) -> Result<Self, ClientError> {
            let resource_descriptor = resource.descriptor();
            if resource_descriptor.rights & sys::RIGHT_TRANSFER == 0 {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let inner = resource.inner;
            Ok(Self {
                transport: LinuxUdsTransport::new(),
                endpoint: inner.endpoint.with_target(resource_descriptor),
                protocol_uuid: descriptor.uuid.bytes,
                revision: descriptor.revision,
                resource: Some(inner),
            })
        }

        /// Build the descriptor transfer for one region.
        ///
        /// The resource carries the descriptor bits and the bulk entry carries
        /// the window; both are admitted through the same shared contract the
        /// NaOS capability path uses, so equal requests get equal status codes.
        fn memory_transfer(
            &self,
            memory: &MemoryObject,
            offset: u64,
            length: u64,
            direction: crate::memory::MemoryDirection,
            rights: u64,
        ) -> Result<MemoryTransfer, ClientError> {
            crate::memory::check_direction_rights(direction, rights, offset, length, memory.size())
                .map_err(|error| match error {
                    crate::memory::MemoryError::AccessDenied => {
                        ClientError::Status(sys::STATUS_ACCESS_DENIED)
                    }
                    _ => ClientError::Protocol,
                })?;
            let direction = match direction {
                crate::memory::MemoryDirection::In => BulkDirection::In,
                crate::memory::MemoryDirection::Out => BulkDirection::Out,
                crate::memory::MemoryDirection::InOut => BulkDirection::InOut,
            };
            let view = memory
                .subspan(offset, length)
                .map_err(|_| ClientError::Status(sys::STATUS_ACCESS_DENIED))?;
            view.register(&self.endpoint).map_err(|_| ClientError::Io)?;
            let descriptor = view
                .descriptor(0, length, direction, rights)
                .map_err(|_| ClientError::Protocol)?;
            Ok(MemoryTransfer {
                resource: ClientResource {
                    inner: Arc::new(ClientResourceInner {
                        descriptor: ResourceDescriptor {
                            resource_id: descriptor.region_id,
                            binding: sys::BINDING_MEMORY_OBJECT,
                            scope: naos_idl::memory_object::PROTOCOL_SCOPE,
                            rights,
                            view_offset: descriptor.offset,
                            view_length: descriptor.length,
                            ..ResourceDescriptor::default()
                        },
                        endpoint: self.endpoint.without_target(),
                    }),
                },
                bulk: vec![descriptor],
            })
        }

        pub fn invoke_memory_blocking(
            &self,
            method_id: u64,
            payload: &[u8],
            memory: &MemoryObject,
            offset: u64,
            length: u64,
            direction: crate::memory::MemoryDirection,
            rights: u64,
        ) -> Result<Response, ClientError> {
            let transfer = self.memory_transfer(memory, offset, length, direction, rights)?;
            self.invoke_blocking(
                method_id,
                payload,
                std::slice::from_ref(&transfer.resource),
                &transfer.bulk,
            )
        }

        pub async fn invoke(
            &self,
            method_id: u64,
            payload: &[u8],
            resources: &[ClientResource],
            bulk: &[BulkBuffer],
        ) -> Result<Response, ClientError> {
            let descriptors: Vec<_> = resources.iter().map(ClientResource::descriptor).collect();
            if descriptors
                .iter()
                .any(|resource| resource.rights & sys::RIGHT_TRANSFER == 0)
            {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let request = RpcRequest {
                protocol_uuid: self.protocol_uuid,
                revision: self.revision,
                method_id,
                request_id: 0,
                target: None,
                payload,
                resources: &descriptors,
                bulk,
            };
            let response = self
                .transport
                .invoke_async(&self.endpoint, request)
                .await
                .map_err(map_error)?;
            Ok(response_from_owned(response, &self.endpoint))
        }

        pub fn invoke_blocking(
            &self,
            method_id: u64,
            payload: &[u8],
            resources: &[ClientResource],
            bulk: &[BulkBuffer],
        ) -> Result<Response, ClientError> {
            let descriptors: Vec<_> = resources.iter().map(ClientResource::descriptor).collect();
            if descriptors
                .iter()
                .any(|resource| resource.rights & sys::RIGHT_TRANSFER == 0)
            {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let request = RpcRequest {
                protocol_uuid: self.protocol_uuid,
                revision: self.revision,
                method_id,
                request_id: 0,
                target: None,
                payload,
                resources: &descriptors,
                bulk,
            };
            let response = self
                .transport
                .invoke_blocking(&self.endpoint, request)
                .map_err(map_error)?;
            Ok(response_from_owned(response, &self.endpoint))
        }
    }

    fn map_error(error: TransportError) -> ClientError {
        match error {
            TransportError::Io => ClientError::Io,
            TransportError::PeerClosed => ClientError::PeerClosed,
            TransportError::Protocol | TransportError::FrameTooLarge | TransportError::Bulk => {
                ClientError::Protocol
            }
        }
    }

    fn response_from_owned(response: RpcResponseOwned, endpoint: &LinuxEndpoint) -> Response {
        Response {
            protocol_uuid: response.protocol_uuid,
            revision: response.revision,
            method_id: response.method_id,
            request_id: response.request_id,
            protocol_error: response.outcome.protocol_error,
            execution: response.outcome.execution,
            reason: response.outcome.reason,
            payload: response.payload,
            resources: response
                .resources
                .into_iter()
                .map(|descriptor| {
                    Some(ClientResource {
                        inner: Arc::new(ClientResourceInner {
                            descriptor,
                            endpoint: endpoint.without_target(),
                        }),
                    })
                })
                .collect(),
        }
    }
}

#[cfg(target_os = "naos")]
mod platform {
    use crate::naos;
    use crate::server::ServiceDirectory;
    use crate::sys;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::time::Duration;
    use naos_idl::transport::{BulkBuffer, BulkDirection, ResourceDescriptor};
    use naos_idl::{
        CallError, OwnedHandle, ProtocolClientEndpoint, ResourceSlot, ResourceTransferBuilder,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum ClientError {
        Io,
        PeerClosed,
        Protocol,
        Status(sys::Status),
    }

    pub struct ClientResource {
        descriptor: ResourceDescriptor,
        handle: Option<OwnedHandle>,
    }

    impl ClientResource {
        pub fn descriptor(&self) -> ResourceDescriptor {
            self.descriptor
        }

        /// Consume a received NaOS resource when the caller owns the
        /// endpoint role represented by its descriptor. Linux UDS descriptors
        /// are intentionally not exposed through this API because they are
        /// not kernel handles or server endpoints.
        pub fn into_owned_handle(mut self) -> Result<OwnedHandle, ClientError> {
            self.handle.take().ok_or(ClientError::Protocol)
        }

        fn handle(&self) -> Option<&OwnedHandle> {
            self.handle.as_ref()
        }
    }

    struct MemoryTransfer {
        pub resource: ClientResource,
        pub bulk: Vec<BulkBuffer>,
    }

    pub struct Response {
        pub protocol_uuid: [u8; 16],
        pub revision: u64,
        pub method_id: u64,
        pub request_id: u64,
        pub protocol_error: i64,
        pub execution: u32,
        pub reason: u32,
        pub payload: Vec<u8>,
        pub resources: Vec<Option<ClientResource>>,
    }

    impl Response {
        pub fn take_resource(&mut self, slot: ResourceSlot) -> Option<ClientResource> {
            super::take_resource_slot(&mut self.resources, slot)
        }

        pub fn is_success(&self) -> bool {
            self.protocol_error == 0 && self.execution == 0 && self.reason == 0
        }
    }

    struct AsyncCompletionState {
        readiness: Option<alloc::rc::Rc<naos::Readiness>>,
        next_token: u64,
        waiters: std::collections::HashMap<
            u64,
            tokio::sync::oneshot::Sender<Result<Response, ClientError>>,
        >,
        completed: std::collections::HashMap<u64, Result<Response, ClientError>>,
        draining: bool,
    }

    impl AsyncCompletionState {
        fn new() -> Self {
            Self {
                readiness: None,
                next_token: 1,
                waiters: std::collections::HashMap::new(),
                completed: std::collections::HashMap::new(),
                draining: false,
            }
        }
    }

    #[derive(Clone)]
    pub struct Client {
        endpoint: alloc::rc::Rc<ProtocolClientEndpoint>,
        protocol_uuid: [u8; 16],
        revision: u64,
        /// Byte capacity of one response envelope, from the descriptor the
        /// caller connected with.  Bulk payloads travel in the caller's
        /// region, so the reply is only a header plus small inline fields.
        response_bytes: usize,
        /// Result wire reused by every invocation of this client.  Sizing it
        /// once from the descriptor's declared response bound keeps a fixed
        /// scratch out of the per-call path; `Response` copies the reply
        /// bytes out because its payload is owned.
        wire: alloc::rc::Rc<RefCell<Vec<u8>>>,
        /// Blocking calls reuse one epoll object and remove their invocation
        /// watcher after each wait. Clones share the waiter with the result
        /// wire, matching the client's existing single-threaded ownership.
        blocking_waiter: alloc::rc::Rc<RefCell<Option<crate::naos_runtime::BlockingWaiter>>>,
        /// Persistent ClientEnd completion router for zero-epoll_ctl async RPCs.
        async_completions: alloc::rc::Rc<RefCell<AsyncCompletionState>>,
    }

    impl Client {
        pub async fn connect(
            directory: &ServiceDirectory,
            uri: &str,
            descriptor: &sys::ProtocolDescriptor,
        ) -> Result<Self, ClientError> {
            Self::connect_with_rights(directory, uri, descriptor, descriptor.protocol_rights).await
        }

        /// Connect with only the protocol rights this caller needs.
        pub async fn connect_with_rights(
            directory: &ServiceDirectory,
            uri: &str,
            descriptor: &sys::ProtocolDescriptor,
            requested_rights: u64,
        ) -> Result<Self, ClientError> {
            if requested_rights & !descriptor.protocol_rights != 0 {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let endpoint = naos::connect_until(
                directory.raw(),
                uri,
                descriptor.uuid.bytes,
                requested_rights,
                descriptor.revision,
                descriptor.features,
                Duration::from_secs(30),
            )
            .await
            .map_err(map_call_error)?;
            Ok(Self {
                endpoint: alloc::rc::Rc::new(endpoint),
                protocol_uuid: descriptor.uuid.bytes,
                revision: descriptor.revision,
                response_bytes: response_bytes(descriptor),
                wire: alloc::rc::Rc::new(RefCell::new(Vec::new())),
                blocking_waiter: alloc::rc::Rc::new(RefCell::new(None)),
                async_completions: alloc::rc::Rc::new(RefCell::new(AsyncCompletionState::new())),
            })
        }

        /// Wait for the server end of this capability to close or be revoked.
        pub async fn wait_peer_closed(&self) -> Result<(), ClientError> {
            let ready = naos::wait_ready_async(&[self.endpoint.get()], None)
                .await
                .map_err(ClientError::Status)?;
            if ready.read_closed || ready.write_closed || ready.error {
                Ok(())
            } else {
                Err(ClientError::Protocol)
            }
        }

        pub fn from_owned_endpoint(
            handle: OwnedHandle,
            descriptor: &sys::ProtocolDescriptor,
        ) -> Self {
            Self {
                endpoint: alloc::rc::Rc::new(unsafe {
                    ProtocolClientEndpoint::from_raw(handle.into_raw())
                }),
                protocol_uuid: descriptor.uuid.bytes,
                revision: descriptor.revision,
                response_bytes: response_bytes(descriptor),
                wire: alloc::rc::Rc::new(RefCell::new(Vec::new())),
                blocking_waiter: alloc::rc::Rc::new(RefCell::new(None)),
                async_completions: alloc::rc::Rc::new(RefCell::new(AsyncCompletionState::new())),
            }
        }

        pub fn from_resource(
            resource: ClientResource,
            descriptor: &sys::ProtocolDescriptor,
        ) -> Result<Self, ClientError> {
            if resource.descriptor.rights & sys::RIGHT_TRANSFER == 0 {
                return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
            }
            let handle = resource.handle.ok_or(ClientError::Protocol)?;
            Ok(Self {
                endpoint: alloc::rc::Rc::new(unsafe {
                    ProtocolClientEndpoint::from_raw(handle.into_raw())
                }),
                protocol_uuid: descriptor.uuid.bytes,
                revision: descriptor.revision,
                response_bytes: response_bytes(descriptor),
                wire: alloc::rc::Rc::new(RefCell::new(Vec::new())),
                blocking_waiter: alloc::rc::Rc::new(RefCell::new(None)),
                async_completions: alloc::rc::Rc::new(RefCell::new(AsyncCompletionState::new())),
            })
        }

        /// Build the capability transfer for one region.
        ///
        /// Both transports turn the requested range into a bounded
        /// MemoryView. NaOS transfers that restricted capability; Linux puts
        /// the same absolute range into its authoritative descriptor. The
        /// direction decides which `MEMORY_RIGHT_*` set must be carried, so a
        /// caller that asks to read a region it only holds WRITE for is
        /// rejected here instead of at the service boundary.
        fn memory_transfer(
            &self,
            memory: &crate::memory::MemoryObject,
            offset: u64,
            length: u64,
            direction: crate::memory::MemoryDirection,
            rights: u64,
        ) -> Result<MemoryTransfer, ClientError> {
            crate::memory::check_direction_rights(direction, rights, offset, length, memory.size())
                .map_err(|_| ClientError::Status(sys::STATUS_ACCESS_DENIED))?;
            let view = memory
                .subspan(offset, length)
                .map_err(|_| ClientError::Status(sys::STATUS_ACCESS_DENIED))?;
            let handle = view.into_handle();
            let info = naos_idl::handle_info(handle.get()).map_err(map_call_error)?;
            Ok(MemoryTransfer {
                resource: ClientResource {
                    descriptor: ResourceDescriptor {
                        resource_id: info.object_id,
                        binding: sys::BINDING_MEMORY_OBJECT,
                        scope: naos_idl::memory_object::PROTOCOL_SCOPE,
                        rights,
                        view_offset: info.view_offset,
                        view_length: info.view_length,
                        ..ResourceDescriptor::default()
                    },
                    handle: Some(handle),
                },
                bulk: Vec::new(),
            })
        }

        pub fn invoke_memory_blocking(
            &self,
            method_id: u64,
            payload: &[u8],
            memory: &crate::memory::MemoryObject,
            offset: u64,
            length: u64,
            direction: crate::memory::MemoryDirection,
            rights: u64,
        ) -> Result<Response, ClientError> {
            let transfer = self.memory_transfer(memory, offset, length, direction, rights)?;
            self.invoke_blocking(
                method_id,
                payload,
                core::slice::from_ref(&transfer.resource),
                &transfer.bulk,
            )
        }

        /// Translate wire bulk descriptors onto the capability transfers.
        ///
        /// NaOS carries bulk as a transferred MemoryObject capability rather
        /// than as a separate descriptor, so each descriptor is admitted
        /// against the resource it names and then dropped from the wire: the
        /// capability is the authority.  Every check the Linux descriptor
        /// path performs on a descriptor is performed here, so a request that
        /// Linux rejects for rights, direction, identity or range is rejected
        /// by NaOS too.
        fn admit_bulk(
            &self,
            resources: &[ClientResource],
            bulk: &[BulkBuffer],
        ) -> Result<(), ClientError> {
            let mut matched = 0usize;
            for descriptor in bulk {
                if !descriptor.is_valid() {
                    return Err(ClientError::Protocol);
                }
                let mut found = None;
                for resource in resources {
                    if resource.descriptor.resource_id == descriptor.region_id {
                        found = Some(resource);
                        break;
                    }
                }
                let Some(resource) = found else {
                    return Err(ClientError::Protocol);
                };
                // The descriptor must describe the capability that is actually
                // transferred; a wire right set wider or narrower than the
                // resource is a contract violation, not an attenuated view.
                if resource.descriptor.rights != descriptor.rights {
                    return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
                }
                if resource.descriptor.view_offset != descriptor.offset
                    || resource.descriptor.view_length != descriptor.length
                {
                    return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
                }
                let direction = match descriptor.direction {
                    BulkDirection::In => crate::memory::MemoryDirection::In,
                    BulkDirection::Out => crate::memory::MemoryDirection::Out,
                    BulkDirection::InOut => crate::memory::MemoryDirection::InOut,
                };
                crate::memory::check_direction_rights(
                    direction,
                    descriptor.rights,
                    descriptor.offset,
                    descriptor.length,
                    None,
                )
                .map_err(|_| ClientError::Status(sys::STATUS_ACCESS_DENIED))?;
                matched += 1;
            }
            if matched != bulk.len() {
                return Err(ClientError::Protocol);
            }
            Ok(())
        }

        fn drain_completed(&self) {
            let mut wire = self.wire.borrow_mut();
            if wire.len() < self.response_bytes.max(256) {
                wire.resize(self.response_bytes.max(256), 0);
            }
            let mut res_handles = [sys::HANDLE_INVALID; 64];
            loop {
                let mut frame = sys::ResultFrame {
                    struct_size: core::mem::size_of::<sys::ResultFrame>() as u32,
                    bytes: wire.as_mut_ptr() as u64,
                    byte_capacity: wire.len() as u64,
                    resources: res_handles.as_mut_ptr() as u64,
                    resource_capacity: res_handles.len() as u64,
                    ..sys::ResultFrame::default()
                };
                let mut token = 0u64;
                let status = unsafe {
                    sys::_na_client_take_completed(self.endpoint.get(), &mut frame, &mut token)
                };
                if status == sys::STATUS_WOULD_BLOCK {
                    break;
                }
                if status == sys::STATUS_BUFFER_TOO_SMALL && frame.required_bytes as usize > wire.len()
                {
                    wire.resize(frame.required_bytes as usize, 0);
                    continue;
                }
                let item = if status == sys::STATUS_OK {
                    let payload = wire[..frame.actual_bytes as usize].to_vec();
                    let mut response_resources = Vec::with_capacity(frame.actual_resources as usize);
                    for &raw in &res_handles[..frame.actual_resources as usize] {
                        let handle = unsafe { OwnedHandle::from_raw(raw) };
                        let descriptor = descriptor_for(&handle);
                        response_resources.push(Some(ClientResource {
                            descriptor,
                            handle: Some(handle),
                        }));
                    }
                    Ok(Response {
                        protocol_uuid: self.protocol_uuid,
                        revision: self.revision,
                        method_id: frame.method_id,
                        request_id: 0,
                        protocol_error: frame.protocol_error,
                        execution: frame.execution_outcome,
                        reason: frame.outcome_reason,
                        payload,
                        resources: response_resources,
                    })
                } else {
                    Err(ClientError::Status(status))
                };
                let mut state = self.async_completions.borrow_mut();
                if let Some(tx) = state.waiters.remove(&token) {
                    let _ = tx.send(item);
                } else {
                    state.completed.insert(token, item);
                }
            }
        }

        pub async fn invoke(
            &self,
            method_id: u64,
            payload: &[u8],
            resources: &[ClientResource],
            bulk: &[BulkBuffer],
        ) -> Result<Response, ClientError> {
            self.admit_bulk(resources, bulk)?;
            let mut dispositions = Vec::with_capacity(resources.len());
            for resource in resources {
                if resource.descriptor.rights & sys::RIGHT_TRANSFER == 0 {
                    return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
                }
                let handle = resource.handle().ok_or(ClientError::Protocol)?;
                dispositions.push(sys::ResourceDisposition {
                    handle: handle.get(),
                    operation: sys::RESOURCE_DUPLICATE,
                    rights: 0,
                    ..sys::ResourceDisposition::default()
                });
            }

            let (token, readiness) = {
                let mut state = self.async_completions.borrow_mut();
                if state.readiness.is_none() {
                    let r = naos::Readiness::new(self.endpoint.get())
                        .map_err(|_| ClientError::Io)?;
                    state.readiness = Some(alloc::rc::Rc::new(r));
                }
                let token = state.next_token;
                state.next_token = state.next_token.wrapping_add(1).max(1);
                (token, alloc::rc::Rc::clone(state.readiness.as_ref().unwrap()))
            };

            let submit = sys::SubmitFrame {
                struct_size: core::mem::size_of::<sys::SubmitFrame>() as u32,
                flags: sys::CALL_FLAG_COMPLETE_ON_CLIENT,
                method_id,
                request: if payload.is_empty() {
                    0
                } else {
                    payload.as_ptr() as u64
                },
                request_bytes: payload.len() as u64,
                resources: if dispositions.is_empty() {
                    0
                } else {
                    dispositions.as_ptr() as u64
                },
                resource_count: dispositions.len() as u64,
                operation_budget: 0,
                reserved0: token,
                reserved1: 0,
            };
            let status = unsafe {
                sys::_na_invoke_submit(self.endpoint.get(), &submit, core::ptr::null_mut())
            };
            if status != sys::STATUS_OK {
                return Err(ClientError::Status(status));
            }

            self.drain_completed();
            if let Some(res) = self.async_completions.borrow_mut().completed.remove(&token) {
                return res;
            }

            let (tx, mut rx) = tokio::sync::oneshot::channel();
            self.async_completions
                .borrow_mut()
                .waiters
                .insert(token, tx);

            struct DrainingGuard {
                state: alloc::rc::Rc<RefCell<AsyncCompletionState>>,
            }
            impl Drop for DrainingGuard {
                fn drop(&mut self) {
                    self.state.borrow_mut().draining = false;
                }
            }

            loop {
                match rx.try_recv() {
                    Ok(res) => return res,
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        return Err(ClientError::Io);
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }

                let become_drainer = {
                    let mut state = self.async_completions.borrow_mut();
                    if !state.draining {
                        state.draining = true;
                        true
                    } else {
                        false
                    }
                };

                if become_drainer {
                    let _guard = DrainingGuard {
                        state: alloc::rc::Rc::clone(&self.async_completions),
                    };
                    self.drain_completed();
                    if let Ok(res) = rx.try_recv() {
                        return res;
                    }
                    let event = core::future::poll_fn(|cx| readiness.poll_readable(cx))
                        .await
                        .map_err(|_| ClientError::Io)?;
                    self.drain_completed();
                    readiness.clear_readiness(event);
                    if event.ready.is_read_closed() || event.ready.is_write_closed() {
                        let mut state = self.async_completions.borrow_mut();
                        if state.waiters.remove(&token).is_some() {
                            return Err(ClientError::Status(sys::STATUS_PEER_CLOSED));
                        }
                    }
                } else {
                    return rx.await.map_err(|_| ClientError::Io)?;
                }
            }
        }

        pub fn invoke_blocking(
            &self,
            method_id: u64,
            payload: &[u8],
            resources: &[ClientResource],
            bulk: &[BulkBuffer],
        ) -> Result<Response, ClientError> {
            self.admit_bulk(resources, bulk)?;
            let mut dispositions = Vec::with_capacity(resources.len());
            for resource in resources {
                if resource.descriptor.rights & sys::RIGHT_TRANSFER == 0 {
                    return Err(ClientError::Status(sys::STATUS_ACCESS_DENIED));
                }
                let handle = resource.handle().ok_or(ClientError::Protocol)?;
                dispositions.push(sys::ResourceDisposition {
                    handle: handle.get(),
                    operation: sys::RESOURCE_DUPLICATE,
                    rights: 0,
                    ..sys::ResourceDisposition::default()
                });
            }

            let mut wire = self.wire.borrow_mut();
            if wire.len() < self.response_bytes.max(256) {
                wire.resize(self.response_bytes.max(256), 0);
            }
            let mut res_handles = [sys::HANDLE_INVALID; 64];
            let mut frame = sys::InvokeCallFrame {
                struct_size: core::mem::size_of::<sys::InvokeCallFrame>() as u32,
                flags: sys::INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL,
                method_id,
                request_bytes_ptr: if payload.is_empty() {
                    0
                } else {
                    payload.as_ptr() as u64
                },
                request_bytes_len: payload.len() as u64,
                request_resources_ptr: if dispositions.is_empty() {
                    0
                } else {
                    dispositions.as_ptr() as u64
                },
                request_resource_count: dispositions.len() as u64,
                operation_budget_us: 0,
                response_bytes_ptr: wire.as_mut_ptr() as u64,
                response_byte_capacity: wire.len() as u64,
                response_resources_ptr: res_handles.as_mut_ptr() as u64,
                response_resource_capacity: res_handles.len() as u64,
                ..sys::InvokeCallFrame::default()
            };
            let status = unsafe { sys::_na_invoke_call(self.endpoint.get(), &mut frame) };
            if status == sys::STATUS_BUFFER_TOO_SMALL
                && frame.materialized_invocation != sys::HANDLE_INVALID
            {
                let needed = frame.required_bytes as usize;
                if needed > wire.len() {
                    wire.resize(needed, 0);
                }
                drop(wire);
                let mut inv =
                    unsafe { naos_idl::Invocation::from_raw(frame.materialized_invocation) };
                return self.take_response(&mut inv);
            }
            if status != sys::STATUS_OK {
                return Err(ClientError::Status(status));
            }
            let resp_payload = wire[..frame.actual_bytes as usize].to_vec();
            let mut response_resources = Vec::with_capacity(frame.actual_resources as usize);
            for &raw in &res_handles[..frame.actual_resources as usize] {
                let handle = unsafe { OwnedHandle::from_raw(raw) };
                let descriptor = descriptor_for(&handle);
                response_resources.push(Some(ClientResource {
                    descriptor,
                    handle: Some(handle),
                }));
            }
            Ok(Response {
                protocol_uuid: self.protocol_uuid,
                revision: self.revision,
                method_id,
                request_id: 0,
                protocol_error: frame.protocol_error,
                execution: frame.execution_outcome,
                reason: frame.outcome_reason,
                payload: resp_payload,
                resources: response_resources,
            })
        }

        /// Take one invocation result and copy its envelope out of the
        /// reusable wire.
        ///
        /// Every migrated reply carries its bulk payload in the caller's
        /// region, so the inline reply is bounded by the descriptor's
        /// declared response size.  The wire grows to that bound on first use
        /// and is never shrunk; the exact reply bytes are copied out because
        /// `Response.payload` is owned by the caller.
        fn take_response(
            &self,
            invocation: &mut naos_idl::Invocation,
        ) -> Result<Response, ClientError> {
            let mut wire = self.wire.borrow_mut();
            if wire.len() < self.response_bytes {
                wire.resize(self.response_bytes, 0);
            }
            let mut result = naos_idl::take_invocation_result(invocation, wire.as_mut_slice())
                .map_err(map_call_error)?;
            let payload = wire[..result.bytes].to_vec();
            let mut response_resources = Vec::new();
            for index in 0..result.resources.len() {
                let slot = ResourceSlot::new(index as u32).ok_or(ClientError::Protocol)?;
                let handle = result.resources.take(slot).ok_or(ClientError::Protocol)?;
                let descriptor = descriptor_for(&handle);
                response_resources.push(Some(ClientResource {
                    descriptor,
                    handle: Some(handle),
                }));
            }
            Ok(Response {
                protocol_uuid: self.protocol_uuid,
                revision: self.revision,
                method_id: result.method_id,
                request_id: 0,
                protocol_error: result.protocol_error,
                execution: result.execution,
                reason: result.reason,
                payload,
                resources: response_resources,
            })
        }
    }

    /// Envelope capacity one client needs for a reply, taken from the
    /// descriptor's declared bound.  `usize` is 64-bit on both targets, so the
    /// conversion always succeeds; a zero bound would fail the take loudly
    /// instead of allocating an unbounded scratch.
    fn response_bytes(descriptor: &sys::ProtocolDescriptor) -> usize {
        usize::try_from(descriptor.max_response_bytes).unwrap_or(0)
    }

    fn descriptor_for(handle: &OwnedHandle) -> ResourceDescriptor {
        let mut info = sys::HandleInfo {
            struct_size: core::mem::size_of::<sys::HandleInfo>() as u32,
            ..sys::HandleInfo::default()
        };
        if unsafe { sys::_na_handle_get_info(handle.get(), &mut info) } == sys::STATUS_OK {
            ResourceDescriptor {
                resource_id: info.object_id,
                binding: info.binding,
                scope: info.scope,
                rights: info.meta_rights | info.protocol_rights,
                view_offset: info.view_offset,
                view_length: info.view_length,
            }
        } else {
            ResourceDescriptor {
                resource_id: handle.get(),
                binding: sys::BINDING_NONE,
                scope: 0,
                rights: sys::RIGHT_TRANSFER,
                ..ResourceDescriptor::default()
            }
        }
    }

    fn map_call_error(error: CallError) -> ClientError {
        match error {
            CallError::Status(status) => ClientError::Status(status),
            CallError::Outcome { protocol_error, .. } => {
                if protocol_error == 0 {
                    ClientError::Io
                } else {
                    ClientError::Protocol
                }
            }
            _ => ClientError::Protocol,
        }
    }
}

pub use platform::{Client, ClientError, ClientResource, Response};

#[cfg(test)]
mod tests {
    use super::take_resource_slot;
    use naos_idl::ResourceSlot;

    #[test]
    fn response_resource_slots_remain_stable_after_consumption() {
        let mut resources = vec![Some("control"), Some("ticket")];
        assert_eq!(
            take_resource_slot(&mut resources, ResourceSlot::new(0).unwrap()),
            Some("control")
        );
        assert_eq!(
            take_resource_slot(&mut resources, ResourceSlot::new(1).unwrap()),
            Some("ticket")
        );
        assert!(take_resource_slot(&mut resources, ResourceSlot::new(0).unwrap()).is_none());
    }
}
