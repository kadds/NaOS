//! NaOS capability service for fifod.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use naos_idl::fifo_manager;
use naos_idl::stream;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::OwnedHandle;
use naos_sys as sys;
use servicekit::server::{EndpointResource, Request, Response, ServeHandler, Server};
use servicekit::Context;
use tokio::sync::oneshot;

use crate::core::{
    FifoTable, OpenAction, PipeFactory, Ready, EINVAL, EIO,
};

const META_RIGHTS: u64 =
    sys::RIGHT_DUPLICATE | sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT;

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

struct RawPipeFactory;

impl PipeFactory for RawPipeFactory {
    type Endpoint = OwnedHandle;

    fn create(&mut self) -> Result<(Self::Endpoint, Self::Endpoint), i64> {
        let mut frame = sys::PipeCreateFrame::default();
        let status = unsafe { sys::_na_pipe_create(&mut frame) };
        if status != sys::STATUS_OK
            || frame.read_end == sys::HANDLE_INVALID
            || frame.write_end == sys::HANDLE_INVALID
        {
            return Err(status_errno(status));
        }
        Ok((
            unsafe { OwnedHandle::from_raw(frame.read_end) },
            unsafe { OwnedHandle::from_raw(frame.write_end) },
        ))
    }

    fn duplicate_read(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64> {
        endpoint.duplicate(0).map_err(status_errno)
    }

    fn duplicate_write(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64> {
        endpoint.duplicate(0).map_err(status_errno)
    }
}

fn stream_resource(handle: OwnedHandle) -> Result<EndpointResource, ()> {
    EndpointResource::from_owned_capability(
        handle,
        &stream::protocol_descriptor(),
        META_RIGHTS,
        sys::PROTOCOL_RIGHT_INVOKE,
    )
    .map_err(|_| ())
}

fn duplicate_handle(handle: &OwnedHandle) -> Result<OwnedHandle, i64> {
    handle.duplicate(0).map_err(status_errno)
}

fn encode_open_response_payload() -> Vec<u8> {
    let response = fifo_manager::open_response {
        endpoint: naos_idl::ResourceSlot::new(0).expect("slot 0"),
        write_end: naos_idl::ResourceSlot::new(1).expect("slot 1"),
    };
    let mut wire = [0_u8; 32];
    match fifo_manager::encode_open_response(&response, &mut wire) {
        Ok(length) => wire[..length].to_vec(),
        Err(_) => Vec::new(),
    }
}

async fn respond_open(request: Request, primary: OwnedHandle, secondary: OwnedHandle) {
    let payload = encode_open_response_payload();
    let mut response = Response::success(&request, payload);
    match stream_resource(primary) {
        Ok(resource) => response.push_resource(resource),
        Err(()) => {
            let response = Response::error(&request, EIO);
            let _ = request.respond(response).await;
            return;
        }
    }
    match stream_resource(secondary) {
        Ok(resource) => response.push_resource(resource),
        Err(()) => {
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

type Pending = Arc<Mutex<BTreeMap<u64, oneshot::Sender<Result<(OwnedHandle, OwnedHandle), i64>>>>>;

struct FifoServer {
    table: Arc<Mutex<FifoTable<RawPipeFactory>>>,
    pending: Pending,
    handler: FifoHandler,
}

struct FifoHandler {
    table: Arc<Mutex<FifoTable<RawPipeFactory>>>,
}

impl fifo_manager::FifoManagerServiceKitHandler<naos_dac::Credentials> for FifoHandler {
    type Resource = EndpointResource;

    async fn mkfifo<'s>(
        &'s mut self,
        cred: &mut naos_dac::Credentials,
        request: fifo_manager::mkfifo_request<'_>,
    ) -> Result<RpcMethodReply<fifo_manager::mkfifo_response, Self::Resource>, RpcOutcome>
    {
        let mut table = self.table.lock().map_err(|_| failure(EIO))?;
        table
            .mkfifo_with_cred(request.name, request.mode, cred)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(fifo_manager::mkfifo_response {}))
    }

    async fn open<'s>(
        &'s mut self,
        _ctx: &mut naos_dac::Credentials,
        _request: fifo_manager::open_request<'_>,
    ) -> Result<RpcMethodReply<fifo_manager::open_response, Self::Resource>, RpcOutcome>
    {
        Err(failure(EINVAL))
    }

    async fn unlink<'s>(
        &'s mut self,
        cred: &mut naos_dac::Credentials,
        request: fifo_manager::unlink_request<'_>,
    ) -> Result<RpcMethodReply<fifo_manager::unlink_response, Self::Resource>, RpcOutcome>
    {
        let mut table = self.table.lock().map_err(|_| failure(EIO))?;
        table.unlink_with_cred(request.name, cred).map_err(failure)?;
        Ok(RpcMethodReply::new(fifo_manager::unlink_response {}))
    }

    async fn stat<'s>(
        &'s mut self,
        _ctx: &mut naos_dac::Credentials,
        request: fifo_manager::stat_request<'_>,
    ) -> Result<RpcMethodReply<fifo_manager::stat_response, Self::Resource>, RpcOutcome>
    {
        let table = self.table.lock().map_err(|_| failure(EIO))?;
        let (mode, flags) = table.stat(request.name).map_err(failure)?;
        Ok(RpcMethodReply::new(fifo_manager::stat_response { mode, flags }))
    }
}

impl FifoServer {
    fn dispatch_wake(&self, ready: Ready<OwnedHandle>) {
        for (wake, endpoint) in ready.wake {
            let entry = self
                .pending
                .lock()
                .ok()
                .and_then(|mut pending| pending.remove(&wake.request_id));
            let Some(sender) = entry else {
                continue;
            };
            let secondary = match duplicate_handle(&endpoint) {
                Ok(secondary) => secondary,
                Err(code) => {
                    let _ = sender.send(Err(code));
                    continue;
                }
            };
            let _ = sender.send(Ok((endpoint, secondary)));
        }
    }
}

impl ServeHandler for FifoServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        if request.protocol_uuid == fifo_manager::PROTOCOL_UUID
            && request.method_id == fifo_manager::METHOD_OPEN
        {
            let Ok(value) = fifo_manager::decode_open_request(&request.payload) else {
                let _ = server
                    .respond_dispatch(request, naos_idl::transport::RpcDispatchResult::failure(fifo_manager::METHOD_OPEN, EINVAL))
                    .await;
                return;
            };
            let cred = naos_dac::Credentials::from_ids(
                request.caller_ruid,
                request.caller_euid,
                request.caller_rgid,
                request.caller_egid,
            );
            let action = {
                let Ok(mut table) = self.table.lock() else {
                    let _ = server
                        .respond_dispatch(request, naos_idl::transport::RpcDispatchResult::failure(fifo_manager::METHOD_OPEN, EIO))
                        .await;
                    return;
                };
                table.open_with_cred(value.name, value.flags, 0, 0, &cred)
            };
            match action {
                Ok(OpenAction::Ready(ready)) => {
                    self.dispatch_wake(Ready {
                        primary: OwnedHandle::invalid(),
                        write_end: OwnedHandle::invalid(),
                        is_read: ready.is_read,
                        wake: ready.wake,
                        read_count: ready.read_count,
                        write_count: ready.write_count,
                    });
                    respond_open(request, ready.primary, ready.write_end).await;
                }
                Ok(OpenAction::Wait { request_id, .. }) => {
                    let (sender, receiver) = oneshot::channel();
                    if let Ok(mut pending) = self.pending.lock() {
                        pending.insert(request_id, sender);
                    }
                    let table = Arc::clone(&self.table);
                    let pending = Arc::clone(&self.pending);
                    let name = value.name.to_vec();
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
                                        Ok(Ok((primary, secondary))) => {
                                            respond_open(request, primary, secondary).await
                                        }
                                        Ok(Err(code)) => respond_error(request, code).await,
                                        Err(_) => {
                                            let response = Response::error(&request, EIO);
                                            let _ = request.respond(response).await;
                                        }
                                    }
                                    break;
                                }
                                _ = &mut cancel_wait, if !signal_done => {
                                    signal_done = true;
                                    if request.responder_cancelled() {
                                        if let Ok(mut pending) = pending.lock() {
                                            pending.remove(&request_id);
                                        }
                                        if let Ok(mut table) = table.lock() {
                                            let _ = table.cancel_wait(&name, request_id);
                                        }
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                                    if request.responder_cancelled() {
                                        if let Ok(mut pending) = pending.lock() {
                                            pending.remove(&request_id);
                                        }
                                        if let Ok(mut table) = table.lock() {
                                            let _ = table.cancel_wait(&name, request_id);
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
        let mut cred = naos_dac::Credentials::from_ids(
            request.caller_ruid,
            request.caller_euid,
            request.caller_rgid,
            request.caller_egid,
        );
        let rpc = request.rpc_request();
        let result = fifo_manager::dispatch_servicekit(&rpc, &mut cred, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

pub async fn run(context: Context) -> i64 {
    let directory = context.service_directory();
    let mut server = match Server::publish(
        &directory,
        crate::FIFO_URI,
        &fifo_manager::protocol_descriptor(),
        fifo_manager::validate_request_transport_resources,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            log::error!("fifod: publish failed: {error:?}");
            return 1;
        }
    };
    let table = Arc::new(Mutex::new(FifoTable::new(RawPipeFactory)));
    let pending: Pending = Arc::new(Mutex::new(BTreeMap::new()));
    let mut handler = FifoServer {
        table: table.clone(),
        pending,
        handler: FifoHandler { table },
    };
    log::info!("fifod ready uri={}", crate::FIFO_URI);
    server.serve(&mut handler).await as i64
}
