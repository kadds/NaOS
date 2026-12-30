//! NaOS capability service for vdevd.

use std::sync::{Arc, Mutex};

use naos_idl::entropy_source;
use naos_idl::pseudo_device;
use naos_idl::rtc_clock;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, virtio_device_access};
use servicekit::memory::MemoryObject;
use servicekit::server::{EndpointResource, Request, ServeHandler, Server};
use servicekit::Context;
use naos_sys as sys;

use crate::engine::{DeviceKind, RandomPolicy, VdevdCore};
use crate::rng::SEED_BYTES;
use crate::rtc::{from_unix_seconds, RtcTime};
use crate::{
    DEV_FULL_URI, DEV_NULL_URI, DEV_RANDOM_URI, DEV_RTC0_URI, DEV_RTC_URI, DEV_URANDOM_URI,
    DEV_ZERO_URI,
};

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

struct Ctx<'a> {
    request: &'a Request,
}

struct PseudoHandler {
    core: Arc<Mutex<VdevdCore>>,
    kind: DeviceKind,
}

impl pseudo_device::PseudoDeviceServiceKitHandler<Ctx<'_>> for PseudoHandler {
    type Resource = EndpointResource;

    async fn describe<'s>(
        &'s mut self,
        _context: &mut Ctx<'_>,
        _request: pseudo_device::describe_request,
    ) -> Result<RpcMethodReply<pseudo_device::describe_response, Self::Resource>, RpcOutcome>
    {
        Ok(RpcMethodReply::new(pseudo_device::describe_response {
            kind: self.kind.protocol(),
            flags: 0,
        }))
    }

    async fn read<'s>(
        &'s mut self,
        context: &mut Ctx<'_>,
        request: pseudo_device::read_request,
    ) -> Result<RpcMethodReply<pseudo_device::read_response, Self::Resource>, RpcOutcome> {
        if request.size > 65_536 {
            return Err(failure(-22));
        }
        let size = usize::try_from(request.size).map_err(|_| failure(-22))?;
        if size == 0 {
            return Ok(RpcMethodReply::new(pseudo_device::read_response {
                count: 0,
            }));
        }
        if !context.request.validate_memory(request.buffer, false) {
            return Err(failure(-13));
        }
        let core = self.core.lock().map_err(|_| failure(-5))?;
        let count = context
            .request
            .with_write_memory(request.buffer, 0, size, |data| {
                core.pseudo_read(self.kind, data)
            })
            .map_err(|_| failure(-5))?
            .map_err(failure)?;
        Ok(RpcMethodReply::new(pseudo_device::read_response {
            count,
        }))
    }

    async fn write<'s>(
        &'s mut self,
        context: &mut Ctx<'_>,
        request: pseudo_device::write_request,
    ) -> Result<RpcMethodReply<pseudo_device::write_response, Self::Resource>, RpcOutcome> {
        if request.size > 65_536 {
            return Err(failure(-22));
        }
        let size = usize::try_from(request.size).map_err(|_| failure(-22))?;
        if size == 0 {
            return Ok(RpcMethodReply::new(pseudo_device::write_response {
                count: 0,
            }));
        }
        if !context.request.validate_memory(request.buffer, true) {
            return Err(failure(-13));
        }
        let core = self.core.lock().map_err(|_| failure(-5))?;
        let count = context
            .request
            .with_read_memory(request.buffer, 0, size, |data| {
                core.pseudo_write(self.kind, data)
            })
            .map_err(|_| failure(-5))?
            .map_err(failure)?;
        Ok(RpcMethodReply::new(pseudo_device::write_response {
            count,
        }))
    }
}

struct EntropyHandler {
    core: Arc<Mutex<VdevdCore>>,
    directory: sys::Handle,
}

impl entropy_source::EntropySourceServiceKitHandler<Ctx<'_>> for EntropyHandler {
    type Resource = EndpointResource;

    async fn read<'s>(
        &'s mut self,
        context: &mut Ctx<'_>,
        request: entropy_source::read_request,
    ) -> Result<RpcMethodReply<entropy_source::read_response, Self::Resource>, RpcOutcome> {
        if request.size == 0 || request.size > 65_536 {
            return Err(failure(-22));
        }
        let size = usize::try_from(request.size).map_err(|_| failure(-22))?;
        if !context.request.validate_memory(request.buffer, false) {
            return Err(failure(-13));
        }
        let mut bytes = vec![0_u8; size];
        let needs_reseed = {
            let mut core = self.core.lock().map_err(|_| failure(-5))?;
            core.random_fill(&mut bytes).map_err(failure)?;
            core.needs_reseed()
        };
        if needs_reseed {
            if let Some(seed) = read_seed(self.directory).await {
                if let Ok(mut core) = self.core.lock() {
                    let _ = core.reseed(&seed);
                }
            }
        }
        context
            .request
            .with_write_memory(request.buffer, 0, size, |data| {
                data.copy_from_slice(&bytes);
                Ok(())
            })
            .map_err(|_| failure(-5))?
            .map_err(failure)?;
        Ok(RpcMethodReply::new(entropy_source::read_response {
            source_id: 1,
            count: request.size,
        }))
    }
}

struct RtcHandler {
    core: Arc<Mutex<VdevdCore>>,
}

fn to_core_time(value: rtc_clock::RtcTime) -> RtcTime {
    RtcTime {
        year: value.year,
        month: value.month,
        day: value.day,
        hour: value.hour,
        minute: value.minute,
        second: value.second,
        weekday: value.weekday,
    }
}

fn from_core_time(value: RtcTime) -> rtc_clock::RtcTime {
    rtc_clock::RtcTime {
        year: value.year,
        month: value.month,
        day: value.day,
        hour: value.hour,
        minute: value.minute,
        second: value.second,
        weekday: value.weekday,
    }
}

impl rtc_clock::RtcClockServiceKitHandler<Ctx<'_>> for RtcHandler {
    type Resource = EndpointResource;

    async fn read_time<'s>(
        &'s mut self,
        _context: &mut Ctx<'_>,
        _request: rtc_clock::read_time_request,
    ) -> Result<RpcMethodReply<rtc_clock::read_time_response, Self::Resource>, RpcOutcome> {
        let core = self.core.lock().map_err(|_| failure(-5))?;
        let time = core.read_rtc().map_err(failure)?;
        Ok(RpcMethodReply::new(rtc_clock::read_time_response {
            time: from_core_time(time),
        }))
    }

    async fn set_time<'s>(
        &'s mut self,
        _context: &mut Ctx<'_>,
        request: rtc_clock::set_time_request,
    ) -> Result<RpcMethodReply<rtc_clock::set_time_response, Self::Resource>, RpcOutcome> {
        let rtc_time = to_core_time(request.time);
        {
            let mut core = self.core.lock().map_err(|_| failure(-5))?;
            core.set_rtc(rtc_time, true).map_err(failure)?;
        }
        #[cfg(target_os = "naos")]
        {
            let days = crate::rtc::days_from_civil(
                i64::from(rtc_time.year),
                i64::from(rtc_time.month),
                i64::from(rtc_time.day),
            );
            let secs = days * 86_400
                + i64::from(rtc_time.hour) * 3_600
                + i64::from(rtc_time.minute) * 60
                + i64::from(rtc_time.second);
            if secs >= 0 {
                let ts = naos_sys::TimeClock {
                    tv_sec: secs,
                    tv_nsec: 0,
                };
                let rc = unsafe { naos_sys::_s_clock_set(0, &ts) };
                if rc != 0 {
                    log::warn!("vdevd: _s_clock_set(CLOCK_REALTIME, {secs}) failed rc={rc}");
                }
            }
        }
        Ok(RpcMethodReply::new(rtc_clock::set_time_response {}))
    }

    async fn get_alarm<'s>(
        &'s mut self,
        _context: &mut Ctx<'_>,
        _request: rtc_clock::get_alarm_request,
    ) -> Result<RpcMethodReply<rtc_clock::get_alarm_response, Self::Resource>, RpcOutcome> {
        let core = self.core.lock().map_err(|_| failure(-5))?;
        let (enabled, time) = core.get_alarm().map_err(failure)?;
        Ok(RpcMethodReply::new(rtc_clock::get_alarm_response {
            enabled: u8::from(enabled),
            time: from_core_time(time),
        }))
    }

    async fn set_alarm<'s>(
        &'s mut self,
        _context: &mut Ctx<'_>,
        request: rtc_clock::set_alarm_request,
    ) -> Result<RpcMethodReply<rtc_clock::set_alarm_response, Self::Resource>, RpcOutcome> {
        let mut core = self.core.lock().map_err(|_| failure(-5))?;
        core.set_alarm(
            request.enabled != 0,
            to_core_time(request.time),
            true,
        )
        .map_err(failure)?;
        Ok(RpcMethodReply::new(rtc_clock::set_alarm_response {}))
    }
}

struct PseudoServer {
    handler: PseudoHandler,
}

impl ServeHandler for PseudoServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let rpc = request.rpc_request();
        let mut context = Ctx { request: &request };
        let result =
            pseudo_device::dispatch_servicekit(&rpc, &mut context, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

struct EntropyServer {
    handler: EntropyHandler,
}

impl ServeHandler for EntropyServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let rpc = request.rpc_request();
        let mut context = Ctx { request: &request };
        let result =
            entropy_source::dispatch_servicekit(&rpc, &mut context, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

struct RtcServer {
    handler: RtcHandler,
}

impl ServeHandler for RtcServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let rpc = request.rpc_request();
        let mut context = Ctx { request: &request };
        let result = rtc_clock::dispatch_servicekit(&rpc, &mut context, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

async fn wait_call(handle: sys::Handle) -> Option<()> {
    let event = servicekit::wait_ready_async(&[handle], None).await.ok()?;
    event.readable.then_some(())
}

async fn read_hw_seed(directory: sys::Handle) -> Option<[u8; SEED_BYTES]> {
    let broker = servicekit::connect_until(
        directory,
        "naos://system/pci/rng",
        virtio_device_access::PROTOCOL_UUID,
        virtio_device_access::PROTOCOL_RIGHTS,
        virtio_device_access::PROTOCOL_REVISION,
        virtio_device_access::PROTOCOL_FEATURES,
        core::time::Duration::from_millis(500),
    )
    .await
    .ok()?;
    let mut open_wire = [0_u8; virtio_device_access::OPEN_REQUEST_HEADER_BYTES];
    let mut open = virtio_device_access::submit_open(
        &broker,
        &virtio_device_access::open_request { index: 0 },
        ResourceTransferBuilder::new(),
        &mut open_wire,
        0,
    )
    .ok()?;
    wait_call(open.get()).await?;
    let (reply, mut resources) = virtio_device_access::take_open(
        &mut open,
        &mut [0_u8; virtio_device_access::OPEN_RESPONSE_HEADER_BYTES],
    )
    .ok()?;
    let handle = resources.take(reply.endpoint)?;
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) };
    read_hw_seed_sync(&endpoint)
}

fn wait_call_blocking(handle: sys::Handle) -> bool {
    servicekit::wait_ready(&[handle], Some(5_000_000))
        .map(|event| event.readable)
        .unwrap_or(false)
}

fn read_hw_seed_sync(endpoint: &ProtocolClientEndpoint) -> Option<[u8; SEED_BYTES]> {
    let buffer = MemoryObject::new(64).ok()?;
    let mapping = buffer
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .ok()?;
    let mut seed = [0_u8; SEED_BYTES];
    let mut collected = 0usize;
    for _ in 0..4 {
        if collected >= SEED_BYTES {
            break;
        }
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_duplicate(buffer.as_handle()).ok()?;
        let mut call = entropy_source::submit_read(
            endpoint,
            &entropy_source::read_request {
                size: SEED_BYTES as u64,
                buffer: slot,
            },
            resources,
            &mut [0_u8; entropy_source::READ_REQUEST_HEADER_BYTES],
            0,
        )
        .ok()?;
        if !wait_call_blocking(call.get()) {
            return None;
        }
        let response = entropy_source::take_read(
            &mut call,
            &mut [0_u8; entropy_source::READ_RESPONSE_HEADER_BYTES],
        )
        .ok()?;
        let take = (response.count as usize).min(SEED_BYTES - collected).min(64);
        if take == 0 {
            break;
        }
        seed[collected..collected + take].copy_from_slice(&mapping.as_slice()[..take]);
        collected += take;
    }
    (collected != 0).then_some(seed)
}

async fn read_seed(directory: sys::Handle) -> Option<[u8; SEED_BYTES]> {
    let mut seed = [0_u8; SEED_BYTES];
    let mut available = false;
    if unsafe { naos_sys::_s_getrandom(seed.as_mut_ptr(), seed.len(), 0) } == 0 {
        available = true;
    }
    if let Some(hardware) = read_hw_seed(directory).await {
        for index in 0..SEED_BYTES {
            seed[index] ^= hardware[index];
        }
        available = true;
    }
    available.then_some(seed)
}

pub async fn run(context: Context) -> i64 {
    let seed = read_seed(context.service_directory_handle()).await;
    if seed.is_none() {
        log::error!(
            "vdevd: no kernel/hardware entropy source available; /dev/urandom will fail EIO"
        );
    }
    let mut clock = naos_sys::TimeClock::default();
    let mut rtc_time = crate::rtc::from_unix_seconds(0);
    if unsafe { naos_sys::_s_clock(0, &mut clock) } == 0 {
        rtc_time = from_unix_seconds(clock.tv_sec);
    }
    let core = Arc::new(Mutex::new(VdevdCore::new(
        seed,
        RandomPolicy::FailWithoutSeed,
        rtc_time,
        true,
    )));
    let directory = context.service_directory();
    let mut tasks = Vec::new();

    for (uri, kind) in [
        (DEV_NULL_URI, DeviceKind::Null),
        (DEV_ZERO_URI, DeviceKind::Zero),
        (DEV_FULL_URI, DeviceKind::Full),
    ] {
        let mut server = match Server::publish(
            &directory,
            uri,
            &pseudo_device::protocol_descriptor(),
            pseudo_device::validate_request_transport_resources,
        )
        .await
        {
            Ok(server) => server,
            Err(error) => {
                log::error!("vdevd: publish {uri} failed: {error:?}");
                continue;
            }
        };
        let handler = PseudoServer {
            handler: PseudoHandler {
                core: core.clone(),
                kind,
            },
        };
        tasks.push(tokio::spawn(async move {
            server.set_max_in_flight(1);
            let mut handler = handler;
            let status = server.serve(&mut handler).await;
            log::error!("vdevd: pseudo server {uri} stopped status={status}");
        }));
    }
    for uri in [DEV_URANDOM_URI, DEV_RANDOM_URI] {
        let mut server = match Server::publish(
            &directory,
            uri,
            &entropy_source::protocol_descriptor(),
            entropy_source::validate_request_transport_resources,
        )
        .await
        {
            Ok(server) => server,
            Err(error) => {
                log::error!("vdevd: publish {uri} failed: {error:?}");
                continue;
            }
        };
        let handler = EntropyServer {
            handler: EntropyHandler {
                core: core.clone(),
                directory: context.service_directory_handle(),
            },
        };
        tasks.push(tokio::spawn(async move {
            server.set_max_in_flight(1);
            let mut handler = handler;
            let status = server.serve(&mut handler).await;
            log::error!("vdevd: entropy server {uri} stopped status={status}");
        }));
    }
    for uri in [DEV_RTC_URI, DEV_RTC0_URI] {
        let mut server = match Server::publish(
            &directory,
            uri,
            &rtc_clock::protocol_descriptor(),
            rtc_clock::validate_request_transport_resources,
        )
        .await
        {
            Ok(server) => server,
            Err(error) => {
                log::error!("vdevd: publish {uri} failed: {error:?}");
                continue;
            }
        };
        let handler = RtcServer {
            handler: RtcHandler { core: core.clone() },
        };
        tasks.push(tokio::spawn(async move {
            server.set_max_in_flight(1);
            let mut handler = handler;
            let status = server.serve(&mut handler).await;
            log::error!("vdevd: rtc server {uri} stopped status={status}");
        }));
    }
    log::info!("vdevd ready devices=null,zero,full,urandom,random,rtc,rtc0");
    for task in tasks {
        let _ = task.await;
    }
    0
}
