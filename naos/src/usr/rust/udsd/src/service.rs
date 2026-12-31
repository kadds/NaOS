//! NaOS capability service for udsd.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use naos_idl::transport::{RpcDispatchResource, RpcMethodReply, RpcOutcome};
use naos_idl::unix_socket_listener;
use naos_idl::unix_socket_manager;
use naos_idl::OwnedHandle;
use naos_sys as sys;
use servicekit::server::{EndpointResource, Request, Response, ServeHandler, Server};
use servicekit::Context;
use tokio::sync::oneshot;

use crate::core::{
    AcceptOutcome, AcceptWaiter, ChannelFactory, ConnectOutcome, PeerCred, UnixSocketTable, EAGAIN,
    ECONNABORTED, EIO, EINVAL,
};

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

fn status_errno(status: sys::Status) -> i64 {
    match status {
        sys::STATUS_OK => 0,
        sys::STATUS_INVALID_HANDLE => -9,
        sys::STATUS_ACCESS_DENIED => -13,
        sys::STATUS_INVALID_ARGUMENT => -22,
        sys::STATUS_RESOURCE_EXHAUSTED => -12,
        _ => EIO,
    }
}

struct RawChannelFactory;

impl ChannelFactory for RawChannelFactory {
    type Channel = OwnedHandle;

    fn create(&mut self) -> Result<(Self::Channel, Self::Channel), i64> {
        let mut left = sys::HANDLE_INVALID;
        let mut right = sys::HANDLE_INVALID;
        let status = unsafe { sys::_na_channel_create(core::ptr::null(), &mut left, &mut right) };
        if status != sys::STATUS_OK
            || left == sys::HANDLE_INVALID
            || right == sys::HANDLE_INVALID
        {
            return Err(status_errno(status));
        }
        Ok((
            unsafe { OwnedHandle::from_raw(left) },
            unsafe { OwnedHandle::from_raw(right) },
        ))
    }
}

type PendingAccepts =
    Arc<Mutex<BTreeMap<u64, oneshot::Sender<Result<(OwnedHandle, PeerCred), i64>>>>>;

struct Shared {
    table: Mutex<UnixSocketTable<RawChannelFactory>>,
    listeners: Mutex<BTreeMap<u64, u64>>, // resource_id -> listener_id
    pending_accepts: PendingAccepts,
}

fn encode_accept_response_payload(peer_cred: PeerCred) -> Vec<u8> {
    let response = unix_socket_listener::accept_response {
        peer_channel: naos_idl::ResourceSlot::new(0).expect("slot 0"),
        peer_pid: peer_cred.pid,
        peer_uid: peer_cred.uid,
        peer_gid: peer_cred.gid,
    };
    let mut wire = [0_u8; 32];
    match unix_socket_listener::encode_accept_response(&response, &mut wire) {
        Ok(length) => wire[..length].to_vec(),
        Err(_) => Vec::new(),
    }
}

async fn respond_accept(request: Request, channel: OwnedHandle, peer_cred: PeerCred) {
    let payload = encode_accept_response_payload(peer_cred);
    let mut response = Response::success(&request, payload);
    match EndpointResource::from_raw_channel(channel) {
        Ok(resource) => response.push_resource(resource),
        Err(_) => {
            let response = Response::error(&request, EIO);
            let _ = request.respond(response).await;
            return;
        }
    }
    let _ = request.respond(response).await;
}

async fn respond_error(request: Request, code: i64) {
    let response = Response::error(&request, code);
    let _ = request.respond(response).await;
}

struct UdsContext<'a> {
    server: &'a mut Server,
    listener_id: Option<u64>,
    caller_cred: PeerCred,
}

struct UdsHandler {
    shared: Arc<Shared>,
}

impl UdsHandler {
    fn deliver_accept(&self, waiter: AcceptWaiter, channel: OwnedHandle, peer_cred: PeerCred) {
        let sender = self
            .shared
            .pending_accepts
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&waiter.request_id));
        if let Some(sender) = sender {
            let _ = sender.send(Ok((channel, peer_cred)));
        }
    }
}

impl unix_socket_manager::UnixSocketManagerServiceKitHandler<UdsContext<'_>> for UdsHandler {
    type Resource = EndpointResource;

    async fn bind<'s>(
        &'s mut self,
        context: &mut UdsContext<'_>,
        request: unix_socket_manager::bind_request<'_>,
    ) -> Result<RpcMethodReply<unix_socket_manager::bind_response, Self::Resource>, RpcOutcome>
    {
        let listener_id = {
            let mut table = self.shared.table.lock().map_err(|_| failure(EIO))?;
            table
                .bind(
                    request.sock_type,
                    request.addr_kind,
                    request.address,
                    context.caller_cred,
                )
                .map_err(failure)?
        };
        let endpoint = context
            .server
            .create_endpoint(
                &unix_socket_listener::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                unix_socket_listener::PROTOCOL_SCOPE,
                unix_socket_listener::PROTOCOL_RIGHTS,
                unix_socket_listener::validate_request_transport_resources,
            )
            .map_err(|_| failure(-12))?;
        let resource_id = endpoint.descriptor().resource_id;
        self.shared
            .listeners
            .lock()
            .map_err(|_| failure(EIO))?
            .insert(resource_id, listener_id);
        let mut reply = RpcMethodReply::new(unix_socket_manager::bind_response {
            listener: naos_idl::ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }

    async fn connect<'s>(
        &'s mut self,
        context: &mut UdsContext<'_>,
        request: unix_socket_manager::connect_request<'_>,
    ) -> Result<RpcMethodReply<unix_socket_manager::connect_response, Self::Resource>, RpcOutcome>
    {
        let outcome = {
            let mut table = self.shared.table.lock().map_err(|_| failure(EIO))?;
            table
                .connect(
                    request.sock_type,
                    request.addr_kind,
                    request.address,
                    context.caller_cred,
                )
                .map_err(failure)?
        };
        let ConnectOutcome::Connected {
            client,
            peer_cred,
            accepted,
        } = outcome;
        if let Some(wake) = accepted {
            self.deliver_accept(wake.waiter, wake.channel, wake.peer_cred);
        }
        let resource = EndpointResource::from_raw_channel(client).map_err(|_| failure(EIO))?;
        let mut reply = RpcMethodReply::new(unix_socket_manager::connect_response {
            peer_channel: naos_idl::ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            peer_pid: peer_cred.pid,
            peer_uid: peer_cred.uid,
            peer_gid: peer_cred.gid,
        });
        reply.resources.push(resource);
        Ok(reply)
    }
}

impl unix_socket_listener::UnixSocketListenerServiceKitHandler<UdsContext<'_>> for UdsHandler {
    type Resource = EndpointResource;

    async fn listen<'s>(
        &'s mut self,
        context: &mut UdsContext<'_>,
        request: unix_socket_listener::listen_request,
    ) -> Result<RpcMethodReply<unix_socket_listener::listen_response, Self::Resource>, RpcOutcome>
    {
        let listener_id = context.listener_id.ok_or_else(|| failure(EINVAL))?;
        let mut table = self.shared.table.lock().map_err(|_| failure(EIO))?;
        table.listen(listener_id, request.backlog).map_err(failure)?;
        Ok(RpcMethodReply::new(unix_socket_listener::listen_response {}))
    }

    async fn accept<'s>(
        &'s mut self,
        _context: &mut UdsContext<'_>,
        _request: unix_socket_listener::accept_request,
    ) -> Result<RpcMethodReply<unix_socket_listener::accept_response, Self::Resource>, RpcOutcome>
    {
        Err(failure(EINVAL))
    }
}

struct UdsServer {
    shared: Arc<Shared>,
    handler: UdsHandler,
}

impl UdsServer {
    fn cleanup_closed(&self, server: &mut Server) {
        let closed = server.take_closed_resources();
        if closed.is_empty() {
            return;
        }
        let mut listeners = match self.shared.listeners.lock() {
            Ok(listeners) => listeners,
            Err(_) => return,
        };
        let mut table = match self.shared.table.lock() {
            Ok(table) => table,
            Err(_) => return,
        };
        for resource in closed {
            if let Some(listener_id) = listeners.remove(&resource.resource_id) {
                let waiters = table.close_listener(listener_id);
                if let Ok(mut pending) = self.shared.pending_accepts.lock() {
                    for waiter in waiters {
                        if let Some(sender) = pending.remove(&waiter.request_id) {
                            let _ = sender.send(Err(ECONNABORTED));
                        }
                    }
                }
            }
        }
    }
}

impl ServeHandler for UdsServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        self.cleanup_closed(server);
        if request.protocol_uuid == unix_socket_listener::PROTOCOL_UUID
            && request.method_id == unix_socket_listener::METHOD_ACCEPT
        {
            let Ok(value) = unix_socket_listener::decode_accept_request(&request.payload) else {
                let _ = server
                    .respond_dispatch(
                        request,
                        naos_idl::transport::RpcDispatchResult::failure(
                            unix_socket_listener::METHOD_ACCEPT,
                            EINVAL,
                        ),
                    )
                    .await;
                return;
            };
            let resource_id = request.target.map_or(0, |target| target.resource_id);
            let listener_id = self
                .shared
                .listeners
                .lock()
                .ok()
                .and_then(|listeners| listeners.get(&resource_id).copied());
            let Some(listener_id) = listener_id else {
                respond_error(request, EINVAL).await;
                return;
            };
            let nonblock = value.flags != 0;
            let action = {
                let mut table = match self.shared.table.lock() {
                    Ok(table) => table,
                    Err(_) => {
                        respond_error(request, EIO).await;
                        return;
                    }
                };
                table.accept(listener_id, nonblock, 0, 0)
            };
            match action {
                Ok(AcceptOutcome::Accepted(channel, peer_cred)) => {
                    respond_accept(request, channel, peer_cred).await;
                }
                Ok(AcceptOutcome::WouldBlock) => {
                    respond_error(request, EAGAIN).await;
                }
                Ok(AcceptOutcome::Wait { request_id, .. }) => {
                    let (sender, receiver) = oneshot::channel();
                    if let Ok(mut pending) = self.shared.pending_accepts.lock() {
                        pending.insert(request_id, sender);
                    }
                    let shared = Arc::clone(&self.shared);
                    let responder = request.responder_handle();
                    tokio::spawn(async move {
                        let mut receiver = receiver;
                        let cancel_wait = async move {
                            match responder {
                                Some(handle) => {
                                    let _ = servicekit::wait_ready_async(&[handle], None).await;
                                }
                                None => core::future::pending::<()>().await,
                            }
                        };
                        tokio::pin!(cancel_wait);
                        let mut signal_done = false;
                        loop {
                            tokio::select! {
                                result = &mut receiver => {
                                    match result {
                                        Ok(Ok((channel, peer_cred))) => respond_accept(request, channel, peer_cred).await,
                                        Ok(Err(code)) => respond_error(request, code).await,
                                        Err(_) => respond_error(request, ECONNABORTED).await,
                                    }
                                    break;
                                }
                                _ = &mut cancel_wait, if !signal_done => {
                                    signal_done = true;
                                    if request.responder_cancelled() {
                                        if let Ok(mut pending) = shared.pending_accepts.lock() {
                                            pending.remove(&request_id);
                                        }
                                        if let Ok(mut table) = shared.table.lock() {
                                            let _ = table.cancel_accept(listener_id, request_id);
                                        }
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                                    if request.responder_cancelled() {
                                        if let Ok(mut pending) = shared.pending_accepts.lock() {
                                            pending.remove(&request_id);
                                        }
                                        if let Ok(mut table) = shared.table.lock() {
                                            let _ = table.cancel_accept(listener_id, request_id);
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
                Err(code) => {
                    respond_error(request, code).await;
                }
            }
            return;
        }

        let listener_id = request.target.and_then(|target| {
            self.shared
                .listeners
                .lock()
                .ok()
                .and_then(|listeners| listeners.get(&target.resource_id).copied())
        });
        let caller_cred = PeerCred {
            pid: request.caller_pid as u32,
            uid: request.caller_euid,
            gid: request.caller_egid,
        };
        let rpc = request.rpc_request();
        let result = if request.protocol_uuid == unix_socket_manager::PROTOCOL_UUID {
            let mut context = UdsContext {
                server,
                listener_id,
                caller_cred,
            };
            unix_socket_manager::dispatch_servicekit(&rpc, &mut context, &mut self.handler).await
        } else if request.protocol_uuid == unix_socket_listener::PROTOCOL_UUID {
            let mut context = UdsContext {
                server,
                listener_id,
                caller_cred,
            };
            unix_socket_listener::dispatch_servicekit(&rpc, &mut context, &mut self.handler).await
        } else {
            naos_idl::transport::RpcDispatchResult::failure(
                request.method_id,
                -95,
            )
        };
        let _ = server.respond_dispatch(request, result).await;
    }
}

pub async fn run(context: Context) -> i64 {
    let directory = context.service_directory();
    let mut server = match Server::publish(
        &directory,
        crate::UDS_URI,
        &unix_socket_manager::protocol_descriptor(),
        unix_socket_manager::validate_request_transport_resources,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            log::error!("udsd: publish failed: {error:?}");
            return 1;
        }
    };
    let shared = Arc::new(Shared {
        table: Mutex::new(UnixSocketTable::new(RawChannelFactory)),
        listeners: Mutex::new(BTreeMap::new()),
        pending_accepts: Arc::new(Mutex::new(BTreeMap::new())),
    });
    let mut handler = UdsServer {
        shared: shared.clone(),
        handler: UdsHandler {
            shared: shared.clone(),
        },
    };
    log::info!("udsd ready uri={}", crate::UDS_URI);
    server.serve(&mut handler).await as i64
}
