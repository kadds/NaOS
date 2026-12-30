//! Optional PCI function driver. The device task is the only DMA owner.
use crate::virtio_dma::{DmaDirection, DmaRegion};
use crate::virtio_pool::Pool;
use crate::virtio_session::{DeviceQueue, Session};
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::{ProtocolClientEndpoint, entropy_source as entropy};
use servicekit::{
    Context,
    server::{EndpointResource, Request, ServeHandler, Server},
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Duration, Instant},
};
use virtio_drivers::device::rng;

pub const RNG_URI: &str = "naos://service/pci/rng";
const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
const DEPTH: u16 = 8;
type Reply = oneshot::Sender<Result<Vec<u8>, i64>>;
struct Read {
    size: u32,
    reply: Reply,
}
struct EntropyClient {
    source_id: u64,
    sender: mpsc::Sender<Read>,
}

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

impl ServeHandler for EntropyClient {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let result =
            entropy::dispatch_servicekit(&request.rpc_request(), &mut &request, self).await;
        if let Err(error) = server.respond_dispatch(request, result).await {
            log::debug!("entropy client closed: {error:?}");
        }
    }
}

impl entropy::EntropySourceServiceKitHandler<&Request> for EntropyClient {
    type Resource = EndpointResource;
    async fn read<'s>(
        &'s mut self,
        request: &mut &Request,
        value: entropy::read_request,
    ) -> Result<RpcMethodReply<entropy::read_response, Self::Resource>, RpcOutcome> {
        if value.size == 0 || value.size > PAGE as u64 {
            return Err(failure(-22));
        }
        if !request.validate_memory(value.buffer, false) {
            return Err(failure(-13));
        }
        let (reply, result) = oneshot::channel();
        self.sender
            .send(Read {
                size: value.size as u32,
                reply,
            })
            .await
            .map_err(|_| failure(-5))?;
        let bytes = result.await.map_err(|_| failure(-5))?.map_err(failure)?;
        request
            .with_write_memory(value.buffer, 0, bytes.len(), |out| {
                out.copy_from_slice(&bytes);
                Ok(())
            })
            .map_err(|_| failure(-13))?
            .map_err(failure)?;
        Ok(RpcMethodReply::new(entropy::read_response {
            source_id: self.source_id,
            count: bytes.len() as u64,
        }))
    }
}

async fn entropy_task(
    session: &mut Session,
    queue: &mut DeviceQueue,
    pool: &mut Pool<DmaRegion, Reply>,
    mut receiver: mpsc::Receiver<Read>,
) -> Result<(), String> {
    let mut next_request = Instant::now();
    loop {
        if !session.transport.running() {
            return Err("device requires reset".into());
        }
        let mut completed = None;
        while queue
            .ring
            .complete(&mut |head, n| {
                if !pool.validate(head, n, rng::valid_completion) {
                    return false;
                }
                completed = Some((head, n));
                true
            })
            .map_err(|e| format!("invalid entropy completion: {e:?}"))?
        {
            let (head, n) = completed.take().unwrap();
            if session.take_dma_faults_if_ready().await? {
                return Err("entropy DMA fault".into());
            }
            pool.finish(head, |buffer, reply| {
                if !reply.is_closed() {
                    let mut bytes = vec![0; n as usize];
                    let result = buffer
                        .read_volatile_into(0, &mut bytes)
                        .map(|_| bytes)
                        .map_err(|_| -5);
                    let _ = reply.send(result);
                }
            });
        }
        let deadline = pool.deadline();
        let available = pool.available() && queue.ring.available() != 0;
        let limited = next_request > Instant::now();
        tokio::select! {
            biased;
            _=tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),if deadline.is_some()=>return Err("entropy timeout".into()),
            event=session.wait()=>session.acknowledge(event).await?,
            _=tokio::time::sleep_until(next_request),if available && limited=>{},
            item=receiver.recv(),if available && !limited=>{
                let Some(Read{size,reply})=item else{return Ok(())};
                if reply.is_closed(){continue}
                pool.submit(size,reply,Instant::now()+Duration::from_secs(10),|buffer|{
                    if buffer.direction()!=DmaDirection::DeviceWrites || size as usize>buffer.size(){
                        return Err(virtio_drivers::Error::InvalidParam)
                    }
                    // SAFETY: the private lease stays in the token table
                    // until completion. Client memory is never DMA-mapped.
                    unsafe{rng::submit_mapped(queue.ring.as_mut(),buffer.iova(),size)}
                }).map_err(|e|format!("submit entropy: {e:?}"))?;
                queue.kick(&mut session.transport).map_err(|e|format!("notify: {e:?}"))?;
                // At most one page per 10 ms per function, no burst on idle.
                next_request=Instant::now()+Duration::from_millis(10);
            }
        }
    }
}

async fn serve_entropy(context: Context, session: &mut Session) -> Result<(), String> {
    let mut queue = DeviceQueue::create(
        &mut session.transport,
        &session.dma_domain,
        0,
        DEPTH,
        0x10000000,
        0x10002000,
    )
    .await?;
    let mut buffers = Vec::new();
    for slot in 0..DEPTH {
        let iova = 0x10003000 + u64::from(slot) * PAGE as u64;
        buffers.push(
            DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceWrites)
                .await
                .map_err(|e| format!("map entropy: {e:?}"))?,
        );
    }
    let mut pool = Pool::new(DEPTH.into(), buffers);
    session.enable().await?;
    let result = async {
        let mut server = Server::publish(
            &context.service_directory(),
            RNG_URI,
            &entropy::protocol_descriptor(),
            entropy::validate_request_transport_resources,
        )
        .await
        .map_err(|e| format!("publish RNG: {e:?}"))?;
        let (sender, receiver) = mpsc::channel(DEPTH.into());
        let mut handler = EntropyClient {
            source_id: session.source_id,
            sender,
        };
        log::info!(
            "Virtio RNG online source_id={} queue_size={DEPTH}",
            session.source_id
        );
        tokio::select! {
            result=entropy_task(session,&mut queue,&mut pool,receiver)=>result,
            status=server.serve(&mut handler)=>Err(format!("entropy server stopped: {status}")),
        }
    }
    .await;
    session.stop().await;
    result
}

pub async fn run(context: Context) -> i64 {
    let result = async {
        let handle = servicekit::resolve_resource(
            context.service_directory_handle(),
            servicekit::PCI_FUNCTION_URI,
        )
        .map_err(|e| format!("resolve PCI function: {e:?}"))?;
        // SAFETY: the private directory grants exactly this typed PCI endpoint.
        let function = unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) };
        let mut session = Session::open_matching(function, |id| match id {
            0x1044 => Some(0),
            0x1000 | 0x1041 => {
                Some(virtio_drivers::device::net::FEATURE_MAC | virtio_drivers::device::net::FEATURE_STATUS)
            }
            0x1003 | 0x1043 => Some(
                virtio_drivers::device::console::FEATURE_SIZE
                    | virtio_drivers::device::console::FEATURE_MULTIPORT,
            ),
            0x1050 => Some(0),
            0x1052 => Some(0),
            _ => None,
        })
        .await?;
        match session.pci_device_id {
            0x1044 => serve_entropy(context, &mut session).await,
            0x1000 | 0x1041 => crate::virtio_net::serve(context, &mut session).await,
            0x1003 | 0x1043 => crate::virtio_console::serve(context, &mut session).await,
            0x1050 => crate::virtio_gpu::serve(context, &mut session).await,
            0x1052 => crate::virtio_input::serve(context, &mut session).await,
            other => Err(format!("unsupported optional VirtIO PCI device {other:#x}")),
        }
    }
    .await;
    if let Err(error) = result {
        log::error!("Virtio optional device: {error}");
        return 1;
    }
    0
}
