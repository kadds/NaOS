#![allow(dead_code, unused_imports)]

#[cfg(target_os = "naos")]
mod naos_bench {
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::mem::ManuallyDrop;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Instant;

    use naos_idl::{
        Decoder, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, system_status,
    };
    use naos_memory::MemoryObject as RawMemoryObject;
    use naos_sys as sys;
    use servicekit::client::Client;
    use servicekit::memory::{MemoryDirection, MemoryObject as SkMemoryObject};
    use servicekit::server::{Response, Server, ServiceDirectory};

    const SYSTEM_STATUS_URI: &str = "naos://service/system/status";
    const BENCH_UUID: [u8; 16] = [
        0x49, 0x50, 0x43, 0x42, 0x45, 0x4e, 0x43, 0x48, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01,
    ];
    const BENCH_SCOPE: u64 = 0x4245_4e43_4800_0001;
    const BENCH_METHOD_PING: u64 = 1;
    const BENCH_METHOD_MEM_READ: u64 = 2;

    fn bench_descriptor() -> sys::ProtocolDescriptor {
        let mut desc = sys::ProtocolDescriptor {
            struct_size: core::mem::size_of::<sys::ProtocolDescriptor>() as u32,
            ..sys::ProtocolDescriptor::default()
        };
        desc.uuid = sys::Uuid { bytes: BENCH_UUID };
        desc.revision = 1;
        desc.scope = BENCH_SCOPE;
        desc.protocol_rights = sys::PROTOCOL_RIGHT_INVOKE;
        desc.method_count = 2;
        desc.method_bitmap = [0b11, 0, 0, 0];
        desc.method_rights[0] = sys::PROTOCOL_RIGHT_INVOKE;
        desc.method_rights[1] = sys::PROTOCOL_RIGHT_INVOKE;
        desc.max_request_bytes = 65536;
        desc.max_response_bytes = 65536;
        desc.max_resources = 4;
        desc
    }

    #[derive(Clone, Copy, Default)]
    pub struct KernelSnapshot {
        pub syscalls: u64,
        pub context_switches: u64,
        pub voluntary_switches: u64,
        pub page_faults: u64,
        pub tlb_shootdowns: u64,
        pub ipc_calls: u64,
        pub ipc_replies: u64,
        pub ipc_bytes_copied: u64,
    }

    impl KernelSnapshot {
        pub fn delta(self, before: Self) -> Self {
            Self {
                syscalls: self.syscalls.saturating_sub(before.syscalls),
                context_switches: self.context_switches.saturating_sub(before.context_switches),
                voluntary_switches: self
                    .voluntary_switches
                    .saturating_sub(before.voluntary_switches),
                page_faults: self.page_faults.saturating_sub(before.page_faults),
                tlb_shootdowns: self.tlb_shootdowns.saturating_sub(before.tlb_shootdowns),
                ipc_calls: self.ipc_calls.saturating_sub(before.ipc_calls),
                ipc_replies: self.ipc_replies.saturating_sub(before.ipc_replies),
                ipc_bytes_copied: self.ipc_bytes_copied.saturating_sub(before.ipc_bytes_copied),
            }
        }
    }

    fn take_kernel_snapshot(sd_raw: sys::Handle) -> KernelSnapshot {
        let mut snap = KernelSnapshot::default();
        let Ok(ss_handle) = servicekit::resolve_resource(sd_raw, SYSTEM_STATUS_URI) else {
            return snap;
        };
        let ep = ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(ss_handle.get()) });
        let mut req_wire = [0u8; 64];
        let Ok(mut inv) = system_status::submit_get(
            &ep,
            &system_status::get_request {},
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) else {
            return snap;
        };
        if !servicekit::wait_for_completion(inv.get(), 1_000_000) {
            return snap;
        }
        let mut resp_wire = vec![0u8; 8192];
        if let Ok(resp) = system_status::take_get(&mut inv, &mut resp_wire) {
            snap.page_faults = resp.value.page_faults;
            snap.tlb_shootdowns = resp.value.tlb_shootdowns;
            snap.ipc_calls = resp.value.ipc_calls;
            snap.ipc_replies = resp.value.ipc_replies;
            snap.ipc_bytes_copied = resp.value.ipc_bytes_copied;
        }

        let est_size = 16 * 1024usize;
        if let Ok(mem) = RawMemoryObject::new(est_size) {
            let mut creq = [0u8; 64];
            let mut resources = ResourceTransferBuilder::new();
            if let Ok(slot) = resources.push_duplicate(mem.as_handle()) {
                if let Ok(mut cinv) = system_status::submit_read_cpus(
                    &ep,
                    &system_status::read_cpus_request {
                        buffer: slot,
                        size: est_size as u64,
                    },
                    resources,
                    &mut creq,
                    0,
                ) {
                    if servicekit::wait_for_completion(cinv.get(), 1_000_000) {
                        let mut cresp = [0u8; 256];
                        if let Ok(resp) = system_status::take_read_cpus(&mut cinv, &mut cresp) {
                            if resp.count > 0
                                && resp.required_bytes > 0
                                && resp.required_bytes <= est_size as u64
                            {
                                if let Ok(mapped) = naos_memory::map_read(
                                    mem.as_handle(),
                                    resp.required_bytes as usize,
                                ) {
                                    let mut decoder = Decoder::new(mapped.as_slice());
                                    for _ in 0..resp.count {
                                        let Ok(c) = system_status::CpuStatus::decode(&mut decoder)
                                        else {
                                            break;
                                        };
                                        snap.syscalls = snap.syscalls.saturating_add(c.syscalls);
                                        snap.context_switches = snap
                                            .context_switches
                                            .saturating_add(c.context_switches);
                                        snap.voluntary_switches = snap
                                            .voluntary_switches
                                            .saturating_add(c.voluntary_switches);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        snap
    }

    fn percentiles_us(samples_ns: &mut [u64]) -> (f64, f64, f64) {
        if samples_ns.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        samples_ns.sort_unstable();
        let n = samples_ns.len();
        let p50 = samples_ns[n * 50 / 100] as f64 / 1000.0;
        let p95 = samples_ns[n * 95 / 100] as f64 / 1000.0;
        let p99 = samples_ns[(n * 99 / 100).min(n - 1)] as f64 / 1000.0;
        (p50, p95, p99)
    }

    fn create_bench_endpoint_pair() -> (OwnedHandle, OwnedHandle) {
        let desc = bench_descriptor();
        let mut desc_h = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_protocol_descriptor_create(&desc, &mut desc_h) };
        assert_eq!(st, sys::STATUS_OK, "protocol_descriptor_create failed: {st}");

        let mut client = sys::HANDLE_INVALID;
        let mut server = sys::HANDLE_INVALID;
        let status = unsafe {
            sys::_na_protocol_endpoint_create(desc_h, core::ptr::null(), &mut client, &mut server)
        };
        unsafe {
            let _ = sys::_na_handle_close(desc_h);
        }
        assert_eq!(
            status,
            sys::STATUS_OK,
            "protocol_endpoint_create failed: {status}"
        );
        unsafe { (OwnedHandle::from_raw(client), OwnedHandle::from_raw(server)) }
    }

    fn send_server_to_listener(tx: &servicekit::Channel, server_h: OwnedHandle) {
        let disp = sys::ResourceDisposition {
            handle: server_h.get(),
            operation: sys::RESOURCE_MOVE,
            rights: 0,
            ..sys::ResourceDisposition::default()
        };
        let frame = sys::ChannelSendFrame {
            struct_size: core::mem::size_of::<sys::ChannelSendFrame>() as u32,
            flags: 0,
            bytes: 0,
            byte_count: 0,
            resources: &disp as *const sys::ResourceDisposition as u64,
            resource_count: 1,
            reserved0: 0,
            reserved1: 0,
        };
        let st = unsafe { sys::_na_channel_send(tx.get(), &frame) };
        assert_eq!(st, sys::STATUS_OK, "send_server_to_listener failed: {st}");
        core::mem::forget(server_h);
    }

    pub fn run_b1(sd_raw: sys::Handle, iters: usize, warmup: usize, histograms: bool) {
        for &payload_len in &[0usize, 64, 1024] {
            let (client_h, server_h) = create_bench_endpoint_pair();
            if histograms {
                unsafe {
                    let _ = sys::_na_protocol_endpoint_metrics_control(server_h.get(), 1);
                }
            }
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let server_raw = server_h.get();
            let srv_handle = thread::spawn(move || {
                let mut rx_buf = vec![0u8; 4096];
                let mut rx_res = [sys::HANDLE_INVALID; 4];
                while !stop_srv.load(Ordering::Relaxed) {
                    let mut frame = sys::ChannelReceiveFrame {
                        struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                        bytes: rx_buf.as_mut_ptr() as u64,
                        byte_capacity: rx_buf.len() as u64,
                        resources: rx_res.as_mut_ptr() as u64,
                        resource_capacity: rx_res.len() as u64,
                        ..sys::ChannelReceiveFrame::default()
                    };
                    let st = unsafe { sys::_na_channel_receive(server_raw, &mut frame) };
                    if st == sys::STATUS_WOULD_BLOCK {
                        let _ = servicekit::wait_ready(&[server_raw], Some(50_000));
                        continue;
                    }
                    if st != sys::STATUS_OK {
                        break;
                    }
                    let responder = frame.responder;
                    let n = frame.actual_bytes as usize;
                    let reply_frame = sys::ReplyFrame {
                        struct_size: core::mem::size_of::<sys::ReplyFrame>() as u32,
                        flags: 0,
                        bytes: rx_buf.as_ptr() as u64,
                        byte_count: n as u64,
                        resources: 0,
                        resource_count: 0,
                        ..sys::ReplyFrame::default()
                    };
                    unsafe {
                        let _ = sys::_na_responder_reply(responder, &reply_frame);
                        let _ = sys::_na_handle_close(responder);
                    }
                }
            });

            let req_data = vec![0x5Au8; payload_len];
            let mut resp_buf = vec![0u8; payload_len.max(64)];
            let do_one = |resp_buf: &mut [u8]| {
                let mut call = sys::InvokeCallFrame {
                    struct_size: core::mem::size_of::<sys::InvokeCallFrame>() as u32,
                    flags: 0,
                    method_id: BENCH_METHOD_PING,
                    request_bytes_ptr: if req_data.is_empty() {
                        0
                    } else {
                        req_data.as_ptr() as u64
                    },
                    request_bytes_len: req_data.len() as u64,
                    response_bytes_ptr: resp_buf.as_mut_ptr() as u64,
                    response_byte_capacity: resp_buf.len() as u64,
                    ..sys::InvokeCallFrame::default()
                };
                let st = unsafe { sys::_na_invoke_call(client_h.get(), &mut call) };
                assert_eq!(st, sys::STATUS_OK, "invoke_call failed: {st}");
            };

            for _ in 0..warmup {
                do_one(&mut resp_buf);
            }
            let snap_before = take_kernel_snapshot(sd_raw);
            let mut samples = Vec::with_capacity(iters);
            let t0 = Instant::now();
            for _ in 0..iters {
                let s = Instant::now();
                do_one(&mut resp_buf);
                samples.push(s.elapsed().as_nanos() as u64);
            }
            let elapsed = t0.elapsed();
            let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

            stop.store(true, Ordering::Relaxed);
            drop(client_h);
            let _ = srv_handle.join();
            drop(server_h);

            let (p50, p95, p99) = percentiles_us(&mut samples);
            let calls_per_sec = iters as f64 / elapsed.as_secs_f64();
            let syscalls_per_call = snap_delta.syscalls as f64 / iters as f64;
            let csw_per_call = snap_delta.context_switches as f64 / iters as f64;
            println!(
                "BENCH B1 payload={}B iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} calls_s={:.1} syscalls_call={:.2} csw_call={:.2}",
                payload_len, iters, p50, p95, p99, calls_per_sec, syscalls_per_call, csw_per_call
            );
        }
    }

    pub fn run_b2(sd_raw: sys::Handle, iters: usize, warmup: usize) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async move {
            let desc = bench_descriptor();
            let (listener_rx, listener_tx) =
                servicekit::Channel::create(None).expect("Channel::create b2");
            let mut server = Server::from_listener(listener_rx.into_owned(), &desc);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);

            let srv_task = tokio::task::spawn_local(async move {
                while !stop_srv.load(Ordering::Relaxed) {
                    match server.next().await {
                        Ok(req) => {
                            let payload = req.rpc_request().payload.to_vec();
                            let resp = Response::success(&req, payload);
                            let _ = server.respond(req, resp).await;
                        }
                        Err(_) => break,
                    }
                }
            });

            for &payload_len in &[0usize, 64] {
                for &qd in &[1usize, 4, 16] {
                    let (client_h, server_h) = create_bench_endpoint_pair();
                    send_server_to_listener(&listener_tx, server_h);
                    let client = Client::from_owned_endpoint(client_h, &desc);
                    let req_payload = vec![0xA5u8; payload_len];

                    for _ in 0..warmup.min(100) {
                        let _ = client
                            .invoke(BENCH_METHOD_PING, &req_payload, &[], &[])
                            .await
                            .expect("b2 warmup");
                    }

                    let snap_before = take_kernel_snapshot(sd_raw);
                    let t0 = Instant::now();
                    let mut samples = Vec::with_capacity(iters);
                    if qd == 1 {
                        for _ in 0..iters {
                            let s = Instant::now();
                            let _ = client
                                .invoke(BENCH_METHOD_PING, &req_payload, &[], &[])
                                .await
                                .expect("b2 invoke");
                            samples.push(s.elapsed().as_nanos() as u64);
                        }
                    } else {
                        let per_worker = (iters / qd).max(1);
                        let mut handles = Vec::with_capacity(qd);
                        for _ in 0..qd {
                            let c = client.clone();
                            let p = req_payload.clone();
                            handles.push(tokio::task::spawn_local(async move {
                                let mut local_s = Vec::with_capacity(per_worker);
                                for _ in 0..per_worker {
                                    let s = Instant::now();
                                    let _ = c
                                        .invoke(BENCH_METHOD_PING, &p, &[], &[])
                                        .await
                                        .expect("b2 qd invoke");
                                    local_s.push(s.elapsed().as_nanos() as u64);
                                }
                                local_s
                            }));
                        }
                        for h in handles {
                            if let Ok(local_s) = h.await {
                                samples.extend(local_s);
                            }
                        }
                    }
                    let elapsed = t0.elapsed();
                    let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

                    let total = samples.len().max(1);
                    let (p50, p95, p99) = percentiles_us(&mut samples);
                    let calls_per_sec = total as f64 / elapsed.as_secs_f64();
                    let syscalls_per_call = snap_delta.syscalls as f64 / total as f64;
                    println!(
                        "BENCH B2 payload={}B qd={} iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} calls_s={:.1} syscalls_call={:.2}",
                        payload_len, qd, total, p50, p95, p99, calls_per_sec, syscalls_per_call
                    );
                }
            }

            stop.store(true, Ordering::Relaxed);
            srv_task.abort();
        });
    }

    pub fn run_b3(sd_raw: sys::Handle, iters: usize, warmup: usize) {
        let desc = bench_descriptor();
        let (listener_rx, listener_tx) =
            servicekit::Channel::create(None).expect("Channel::create b3");
        let (client_h, server_h) = create_bench_endpoint_pair();
        send_server_to_listener(&listener_tx, server_h);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener_raw = listener_rx.into_owned().into_raw();
        let srv_thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime b3 srv");
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let listener_owned = unsafe { OwnedHandle::from_raw(listener_raw) };
                let mut server = Server::from_listener(listener_owned, &desc);
                while !stop_srv.load(Ordering::Relaxed) {
                    match server.next().await {
                        Ok(req) => {
                            let sz = u32::from_le_bytes(
                                req.rpc_request().payload[..4].try_into().unwrap_or([0; 4]),
                            ) as usize;
                            let _ = req.with_write_memory(
                                naos_idl::ResourceSlot::new(0).unwrap(),
                                0,
                                sz,
                                |buf| {
                                    buf[0] = 0x42;
                                    buf[buf.len() - 1] = 0x24;
                                    Ok(())
                                },
                            );
                            let resp = Response::success(&req, Vec::new());
                            let _ = req.respond(resp).await;
                        }
                        Err(_) => break,
                    }
                }
            });
        });

        let client = Client::from_owned_endpoint(client_h, &desc);
        for &size in &[4096usize, 65536] {
            let mem = SkMemoryObject::new(size).expect("MemoryObject::new");
            mem.map_persistent(size, true).expect("map_persistent");
            let sz_bytes = (size as u32).to_le_bytes();
            let rights = sys::MEMORY_RIGHT_READ
                | sys::MEMORY_RIGHT_WRITE
                | sys::MEMORY_RIGHT_MAP
                | sys::RIGHT_TRANSFER;

            let b3_iters = iters.min(500);
            let b3_warm = warmup.min(50);
            for _ in 0..b3_warm {
                let _ = client
                    .invoke_memory_blocking(
                        BENCH_METHOD_MEM_READ,
                        &sz_bytes,
                        &mem,
                        0,
                        size as u64,
                        MemoryDirection::Out,
                        rights,
                    )
                    .expect("b3 warmup");
            }

            let snap_before = take_kernel_snapshot(sd_raw);
            let t0 = Instant::now();
            let mut samples = Vec::with_capacity(b3_iters);
            for _ in 0..b3_iters {
                let s = Instant::now();
                let _ = client
                    .invoke_memory_blocking(
                        BENCH_METHOD_MEM_READ,
                        &sz_bytes,
                        &mem,
                        0,
                        size as u64,
                        MemoryDirection::Out,
                        rights,
                    )
                    .expect("b3 invoke");
                samples.push(s.elapsed().as_nanos() as u64);
            }
            let elapsed = t0.elapsed();
            let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

            let (p50, p95, p99) = percentiles_us(&mut samples);
            let mib_s =
                (b3_iters as f64 * size as f64) / (1024.0 * 1024.0 * elapsed.as_secs_f64());
            let pf_req = snap_delta.page_faults as f64 / b3_iters as f64;
            let tlb_req = snap_delta.tlb_shootdowns as f64 / b3_iters as f64;
            let sc_req = snap_delta.syscalls as f64 / b3_iters as f64;
            println!(
                "BENCH B3 size={}B iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} mib_s={:.2} pf_req={:.2} tlb_req={:.2} syscalls_req={:.2}",
                size, b3_iters, p50, p95, p99, mib_s, pf_req, tlb_req, sc_req
            );
        }

        stop.store(true, Ordering::Relaxed);
        drop(client);
        drop(listener_tx);
        let _ = srv_thread.join();
    }

    pub fn run_b3_session(sd_raw: sys::Handle, iters: usize, warmup: usize) {
        use servicekit::session_region::{RegisteredRegionTable, SessionRegionPool};

        let desc = bench_descriptor();
        let (client_h, server_h) = create_bench_endpoint_pair();

        for &size in &[4096usize, 65536] {
            let mut pool = SessionRegionPool::new(size, 4).expect("SessionRegionPool::new");
            let dup_h = {
                let mut h = sys::HANDLE_INVALID;
                let rights = sys::MEMORY_RIGHT_READ
                    | sys::MEMORY_RIGHT_WRITE
                    | sys::MEMORY_RIGHT_MAP
                    | sys::RIGHT_TRANSFER;
                let st = unsafe {
                    sys::_na_handle_duplicate(
                        pool.memory().native_handle().unwrap().get(),
                        rights,
                        &mut h,
                    )
                };
                assert_eq!(st, sys::STATUS_OK, "dup session memory failed: {st}");
                unsafe { OwnedHandle::from_raw(h) }
            };

            let dup_raw = dup_h.into_raw();
            let total_size = pool.total_size();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let server_raw = server_h.get();
            let srv_thread = thread::spawn(move || {
                let mut table = RegisteredRegionTable::default();
                let srv_mem = SkMemoryObject::from_owned(unsafe { OwnedHandle::from_raw(dup_raw) });
                let region_id = table
                    .register(
                        srv_mem,
                        total_size,
                        sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP,
                    )
                    .expect("table.register");
                let region = table.get(region_id).expect("table.get");

                let mut rx_buf = [0u8; 64];
                let mut rx_res = [sys::HANDLE_INVALID; 4];
                let scratch = vec![0x77u8; size];
                while !stop_srv.load(Ordering::Relaxed) {
                    let mut frame = sys::ChannelReceiveFrame {
                        struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                        bytes: rx_buf.as_mut_ptr() as u64,
                        byte_capacity: rx_buf.len() as u64,
                        resources: rx_res.as_mut_ptr() as u64,
                        resource_capacity: rx_res.len() as u64,
                        ..sys::ChannelReceiveFrame::default()
                    };
                    let st = unsafe { sys::_na_channel_receive(server_raw, &mut frame) };
                    if st == sys::STATUS_WOULD_BLOCK {
                        let _ = servicekit::wait_ready(&[server_raw], Some(50_000));
                        continue;
                    }
                    if st != sys::STATUS_OK {
                        break;
                    }
                    let offset = u64::from_le_bytes(rx_buf[0..8].try_into().unwrap());
                    let _ = region.write_from(offset, &scratch);
                    let reply_frame = sys::ReplyFrame {
                        struct_size: core::mem::size_of::<sys::ReplyFrame>() as u32,
                        flags: 0,
                        bytes: 0,
                        byte_count: 0,
                        resources: 0,
                        resource_count: 0,
                        ..sys::ReplyFrame::default()
                    };
                    unsafe {
                        let _ = sys::_na_responder_reply(frame.responder, &reply_frame);
                        let _ = sys::_na_handle_close(frame.responder);
                    }
                }
                let _ = table.unregister(region_id);
            });

            let slot = pool.acquire_slot().expect("slot");
            let off_bytes = pool.slot_offset(slot).to_le_bytes();
            let do_one = || {
                let mut call = sys::InvokeCallFrame {
                    struct_size: core::mem::size_of::<sys::InvokeCallFrame>() as u32,
                    flags: 0,
                    method_id: BENCH_METHOD_MEM_READ,
                    request_bytes_ptr: off_bytes.as_ptr() as u64,
                    request_bytes_len: off_bytes.len() as u64,
                    ..sys::InvokeCallFrame::default()
                };
                let st = unsafe { sys::_na_invoke_call(client_h.get(), &mut call) };
                assert_eq!(st, sys::STATUS_OK, "b3-session invoke_call failed: {st}");
            };

            let b3_iters = iters.min(1000);
            let b3_warm = warmup.min(100);
            for _ in 0..b3_warm {
                do_one();
            }
            let snap_before = take_kernel_snapshot(sd_raw);
            let t0 = Instant::now();
            let mut samples = Vec::with_capacity(b3_iters);
            for _ in 0..b3_iters {
                let s = Instant::now();
                do_one();
                samples.push(s.elapsed().as_nanos() as u64);
            }
            let elapsed = t0.elapsed();
            let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

            stop.store(true, Ordering::Relaxed);
            let _ = srv_thread.join();
            pool.release_slot(slot);

            let (p50, p95, p99) = percentiles_us(&mut samples);
            let mib_s =
                (b3_iters as f64 * size as f64) / (1024.0 * 1024.0 * elapsed.as_secs_f64());
            let pf_req = snap_delta.page_faults as f64 / b3_iters as f64;
            let tlb_req = snap_delta.tlb_shootdowns as f64 / b3_iters as f64;
            let sc_req = snap_delta.syscalls as f64 / b3_iters as f64;
            println!(
                "BENCH B3-SESSION size={}B iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} mib_s={:.2} pf_req={:.2} tlb_req={:.2} syscalls_req={:.2}",
                size, b3_iters, p50, p95, p99, mib_s, pf_req, tlb_req, sc_req
            );
        }
        drop(client_h);
        drop(server_h);
        let _ = desc;
    }

    pub fn run_b1_sync(sd_raw: sys::Handle, iters: usize, warmup: usize) {
        for &payload_size in &[0usize, 64] {
            let (client_h, server_h) = create_bench_endpoint_pair();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let server_raw = server_h.get();
            let srv = thread::spawn(move || {
                let mut rx_buf = vec![0u8; 4096];
                let mut rx_res = [sys::HANDLE_INVALID; 4];
                let reply_buf = vec![0xA5u8; payload_size];
                let mut pending_responder = sys::HANDLE_INVALID;
                while !stop_srv.load(Ordering::Relaxed) {
                    let mut frame = sys::ReplyRecvFrame {
                        struct_size: core::mem::size_of::<sys::ReplyRecvFrame>() as u32,
                        flags: sys::REPLY_RECV_FLAG_CLOSE_RESPONDER | sys::REPLY_RECV_FLAG_BLOCKING,
                        reply_responder: pending_responder,
                        reply_bytes: if reply_buf.is_empty() {
                            0
                        } else {
                            reply_buf.as_ptr() as u64
                        },
                        reply_byte_count: reply_buf.len() as u64,
                        recv_timeout_us: 20_000,
                        recv_bytes: rx_buf.as_mut_ptr() as u64,
                        recv_byte_capacity: rx_buf.len() as u64,
                        recv_resources: rx_res.as_mut_ptr() as u64,
                        recv_resource_capacity: rx_res.len() as u64,
                        recv_responder: sys::HANDLE_INVALID,
                        ..sys::ReplyRecvFrame::default()
                    };
                    let st = unsafe { sys::_na_channel_reply_recv(server_raw, &mut frame) };
                    pending_responder = sys::HANDLE_INVALID;
                    if st == sys::STATUS_OK {
                        pending_responder = frame.recv_responder;
                    } else if st == sys::STATUS_WAIT_TIMED_OUT || st == sys::STATUS_WOULD_BLOCK {
                        continue;
                    } else {
                        break;
                    }
                }
                if pending_responder != sys::HANDLE_INVALID {
                    let rf = sys::ReplyFrame {
                        struct_size: core::mem::size_of::<sys::ReplyFrame>() as u32,
                        bytes: if reply_buf.is_empty() {
                            0
                        } else {
                            reply_buf.as_ptr() as u64
                        },
                        byte_count: reply_buf.len() as u64,
                        ..sys::ReplyFrame::default()
                    };
                    unsafe {
                        let _ = sys::_na_responder_reply(pending_responder, &rf);
                    }
                }
            });

            let req_buf = vec![0x5Au8; payload_size];
            let mut resp_buf = vec![0u8; 4096];
            let client_raw = client_h.get();
            let do_call = |resp_buf: &mut [u8]| {
                let mut call = sys::InvokeCallFrame {
                    struct_size: core::mem::size_of::<sys::InvokeCallFrame>() as u32,
                    flags: 0,
                    method_id: BENCH_METHOD_PING,
                    request_bytes_ptr: if req_buf.is_empty() {
                        0
                    } else {
                        req_buf.as_ptr() as u64
                    },
                    request_bytes_len: req_buf.len() as u64,
                    response_bytes_ptr: resp_buf.as_mut_ptr() as u64,
                    response_byte_capacity: resp_buf.len() as u64,
                    ..sys::InvokeCallFrame::default()
                };
                let st = unsafe { sys::_na_invoke_call(client_raw, &mut call) };
                assert_eq!(st, sys::STATUS_OK);
                assert_eq!(call.actual_bytes as usize, payload_size);
            };

            for _ in 0..warmup {
                do_call(&mut resp_buf);
            }
            let snap_before = take_kernel_snapshot(sd_raw);
            let mut samples = Vec::with_capacity(iters);
            let t0 = Instant::now();
            for _ in 0..iters {
                let s = Instant::now();
                do_call(&mut resp_buf);
                samples.push(s.elapsed().as_nanos() as u64);
            }
            let elapsed = t0.elapsed();
            let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

            stop.store(true, Ordering::Relaxed);
            drop(client_h);
            let _ = srv.join();
            drop(server_h);

            let (p50, p95, p99) = percentiles_us(&mut samples);
            let calls_s = iters as f64 / elapsed.as_secs_f64();
            let syscalls_call = snap_delta.syscalls as f64 / iters as f64;
            let csw_call = snap_delta.context_switches as f64 / iters as f64;
            println!(
                "BENCH B1-SYNC payload={}B iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} calls_s={:.1} syscalls_call={:.2} csw_call={:.2}",
                payload_size, iters, p50, p95, p99, calls_s, syscalls_call, csw_call
            );
        }
    }

    pub fn run_syscall_bench(iters: usize, warmup: usize) {
        let total_iters = iters.max(10_000);
        let warmup_iters = warmup.max(1_000);
        for _ in 0..warmup_iters {
            unsafe {
                let _ = sys::_s_current_tid();
            }
        }
        const BATCH: usize = 200;
        let batches = (total_iters / BATCH).max(1);
        let actual_iters = batches * BATCH;
        let mut batch_ns = Vec::with_capacity(batches);
        let t0 = Instant::now();
        for _ in 0..batches {
            let b0 = Instant::now();
            for _ in 0..BATCH {
                unsafe {
                    let _ = sys::_s_current_tid();
                }
            }
            batch_ns.push(b0.elapsed().as_nanos() as u64 / BATCH as u64);
        }
        let elapsed = t0.elapsed();
        batch_ns.sort_unstable();
        let p50 = batch_ns[batch_ns.len() / 2];
        let p95 = batch_ns[(batch_ns.len() * 95) / 100];
        let p99 = batch_ns[((batch_ns.len() * 99) / 100).min(batch_ns.len() - 1)];
        let avg_ns = elapsed.as_nanos() as f64 / actual_iters as f64;
        let syscalls_s = actual_iters as f64 / elapsed.as_secs_f64();
        println!(
            "BENCH M1 op=current_tid iters={} avg_ns={:.1} p50_ns={} p95_ns={} p99_ns={} syscalls_s={:.1}",
            actual_iters, avg_ns, p50, p95, p99, syscalls_s
        );
    }

    pub fn run_fpu_stress() {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            handles.push(thread::spawn(move || {
                let mut acc = 1.0f64 + tid as f64 * 0.125;
                let mut vec4 = [1.5f64 + tid as f64, 2.5, 3.5, 4.5];
                for iter in 0..5000u64 {
                    for v in &mut vec4 {
                        *v = (*v * 1.000123456789) + 0.000987654321;
                    }
                    acc += vec4[0] * 0.001 - vec4[1] * 0.0005;
                    if iter % 10 == 0 {
                        unsafe {
                            let _ = sys::_s_current_tid();
                        }
                    }
                    if iter % 50 == 0 {
                        thread::yield_now();
                    }
                }
                (acc, vec4)
            }));
        }
        for (tid, h) in handles.into_iter().enumerate() {
            let (acc, vec4) = h.join().expect("fpu worker");
            let mut exp_acc = 1.0f64 + tid as f64 * 0.125;
            let mut exp_vec = [1.5f64 + tid as f64, 2.5, 3.5, 4.5];
            for _ in 0..5000u64 {
                for v in &mut exp_vec {
                    *v = (*v * 1.000123456789) + 0.000987654321;
                }
                exp_acc += exp_vec[0] * 0.001 - exp_vec[1] * 0.0005;
            }
            assert_eq!(acc.to_bits(), exp_acc.to_bits(), "FPU acc mismatch tid={tid}");
            for i in 0..4 {
                assert_eq!(
                    vec4[i].to_bits(),
                    exp_vec[i].to_bits(),
                    "FPU vec4[{i}] mismatch tid={tid}"
                );
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("STRESS fpu-stress PASS elapsed_ms={:.2}", elapsed_ms);
    }

    #[target_feature(enable = "avx2")]
    unsafe fn avx2_step_and_check(tid: u64, iter: u64) {
        let base = tid.wrapping_mul(0x0101_0101_0101_0101u64).wrapping_add(iter);
        let init: [u64; 4] = [
            base ^ 0x1111_2222_3333_4444u64,
            base ^ 0x5555_6666_7777_8888u64,
            base ^ 0x9999_aaaa_bbbb_ccccu64,
            base ^ 0xdddd_eeee_ffff_0123u64,
        ];
        let delta: [u64; 4] = [1, 2, 3, 4];
        let mut out = [0u64; 4];
        // Hold distinct values in both lower and upper 128-bit lanes of YMM6/YMM7
        // across a direct syscall (yield on every 4th iter, current_tid otherwise)
        // to prove XSAVEOPT/XRSTOR preserves the full 256-bit YMM register state.
        let syscall_nr: u64 = if iter % 4 == 0 {
            14 // NA_SYSCALL_YIELD
        } else {
            8 // NA_SYSCALL_CURRENT_TID
        };
        unsafe {
            core::arch::asm!(
                "vmovdqu ymm6, [{init}]",
                "vmovdqu ymm7, [{delta}]",
                "vpaddq ymm6, ymm6, ymm7",
                "mov r10, rsp",
                "syscall",
                "vpaddq ymm6, ymm6, ymm7",
                "vmovdqu [{out}], ymm6",
                "vzeroupper",
                init = in(reg) init.as_ptr(),
                delta = in(reg) delta.as_ptr(),
                out = in(reg) out.as_mut_ptr(),
                inout("rax") syscall_nr => _,
                out("rcx") _,
                out("r10") _,
                out("r11") _,
                out("ymm6") _,
                out("ymm7") _,
            );
        }
        for lane in 0..4 {
            let expected = init[lane].wrapping_add(delta[lane].wrapping_mul(2));
            assert_eq!(
                out[lane], expected,
                "AVX2 YMM lane {lane} corrupted tid={tid} iter={iter}: got={:#x} expected={:#x}",
                out[lane], expected
            );
        }
    }

    pub fn run_avx2_stress() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            println!("STRESS avx2-stress SKIP (no avx2)");
            return;
        }
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            handles.push(thread::spawn(move || {
                for iter in 0..2000u64 {
                    unsafe {
                        avx2_step_and_check(tid, iter);
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("avx2 worker");
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("STRESS avx2-stress PASS elapsed_ms={:.2}", elapsed_ms);
    }

    pub fn run_pcid_tlb_stress() {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            handles.push(thread::spawn(move || {
                for iter in 0..200u64 {
                    let mem = RawMemoryObject::new(8192).expect("pcid mem");
                    let mut mapped = naos_memory::map_write(mem.as_handle(), 8192).expect("map_write");
                    let pattern = ((tid as u8).wrapping_mul(31)).wrapping_add(iter as u8);
                    mapped.as_mut_slice().fill(pattern);
                    drop(mapped);
                    let ro = naos_memory::map_read(mem.as_handle(), 8192).expect("map_read");
                    assert_eq!(ro.as_slice()[0], pattern);
                    assert_eq!(ro.as_slice()[4096], pattern);
                    assert_eq!(ro.as_slice()[8191], pattern);
                    drop(ro);
                }
            }));
        }
        for h in handles {
            h.join().expect("pcid worker");
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("STRESS pcid-tlb-stress PASS elapsed_ms={:.2}", elapsed_ms);
    }

    pub fn run_ipc_call_stress() {
        let (client_h, server_h) = create_bench_endpoint_pair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server_raw = server_h.get();
        let srv = thread::spawn(move || {
            let mut rx_buf = vec![0u8; 4096];
            let mut rx_res = [sys::HANDLE_INVALID; 4];
            let reply_512 = vec![0xCDu8; 512];
            while !stop_srv.load(Ordering::Relaxed) {
                let mut frame = sys::ChannelReceiveFrame {
                    struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                    bytes: rx_buf.as_mut_ptr() as u64,
                    byte_capacity: rx_buf.len() as u64,
                    resources: rx_res.as_mut_ptr() as u64,
                    resource_capacity: rx_res.len() as u64,
                    ..sys::ChannelReceiveFrame::default()
                };
                let st = unsafe { sys::_na_channel_receive(server_raw, &mut frame) };
                if st == sys::STATUS_WOULD_BLOCK {
                    let _ = servicekit::wait_ready(&[server_raw], Some(20_000));
                    continue;
                }
                if st != sys::STATUS_OK {
                    break;
                }
                let reply_frame = sys::ReplyFrame {
                    struct_size: core::mem::size_of::<sys::ReplyFrame>() as u32,
                    flags: 0,
                    bytes: reply_512.as_ptr() as u64,
                    byte_count: reply_512.len() as u64,
                    resources: 0,
                    resource_count: 0,
                    ..sys::ReplyFrame::default()
                };
                unsafe {
                    let _ = sys::_na_responder_reply(frame.responder, &reply_frame);
                    let _ = sys::_na_handle_close(frame.responder);
                }
            }
        });

        // Test BUFFER_TOO_SMALL + MATERIALIZE_ON_SMALL recovery
        let mut small = [0u8; 16];
        let mut call = sys::InvokeCallFrame {
            struct_size: core::mem::size_of::<sys::InvokeCallFrame>() as u32,
            flags: sys::INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL,
            method_id: BENCH_METHOD_PING,
            response_bytes_ptr: small.as_mut_ptr() as u64,
            response_byte_capacity: small.len() as u64,
            ..sys::InvokeCallFrame::default()
        };
        let st = unsafe { sys::_na_invoke_call(client_h.get(), &mut call) };
        assert_eq!(st, sys::STATUS_BUFFER_TOO_SMALL);
        assert_eq!(call.required_bytes, 512);
        assert_ne!(call.materialized_invocation, sys::HANDLE_INVALID);

        let mut big = vec![0u8; 512];
        let mut res = sys::ResultFrame {
            struct_size: core::mem::size_of::<sys::ResultFrame>() as u32,
            bytes: big.as_mut_ptr() as u64,
            byte_capacity: big.len() as u64,
            ..sys::ResultFrame::default()
        };
        let st2 = unsafe { sys::_na_invocation_take_result(call.materialized_invocation, &mut res) };
        assert_eq!(st2, sys::STATUS_OK);
        assert_eq!(res.actual_bytes, 512);
        assert!(big.iter().all(|&b| b == 0xCD));
        unsafe {
            let _ = sys::_na_handle_close(call.materialized_invocation);
        }

        stop.store(true, Ordering::Relaxed);
        drop(client_h);
        let _ = srv.join();
        drop(server_h);
        println!("STRESS ipc-call-stress PASS");
    }

    pub fn run_b4(sd_raw: sys::Handle, iters: usize) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async move {
            let desc = bench_descriptor();
            for &num_clients in &[1usize, 16, 64] {
                let (listener_rx, listener_tx) =
                    servicekit::Channel::create(None).expect("Channel::create b4");
                let mut server = Server::from_listener(listener_rx.into_owned(), &desc);
                server.set_max_in_flight(128);
                let stop = Arc::new(AtomicBool::new(false));
                let stop_srv = Arc::clone(&stop);

                let srv_task = tokio::task::spawn_local(async move {
                    while !stop_srv.load(Ordering::Relaxed) {
                        match server.next().await {
                            Ok(req) => {
                                let resp = Response::success(&req, Vec::new());
                                let _ = req.respond(resp).await;
                            }
                            Err(_) => break,
                        }
                    }
                });

                let mut clients = Vec::with_capacity(num_clients);
                for _ in 0..num_clients {
                    let (client_h, server_h) = create_bench_endpoint_pair();
                    send_server_to_listener(&listener_tx, server_h);
                    clients.push(Client::from_owned_endpoint(client_h, &desc));
                }

                let per_client = (iters / num_clients).max(4).min(64);
                let snap_before = take_kernel_snapshot(sd_raw);
                let t0 = Instant::now();
                let mut tasks = Vec::with_capacity(num_clients);
                for c in clients {
                    tasks.push(tokio::task::spawn_local(async move {
                        let mut local_s = Vec::with_capacity(per_client);
                        for _ in 0..per_client {
                            let s = Instant::now();
                            let _ = c
                                .invoke(BENCH_METHOD_PING, &[], &[], &[])
                                .await
                                .expect("b4 invoke");
                            local_s.push(s.elapsed().as_nanos() as u64);
                        }
                        local_s
                    }));
                }
                let mut samples = Vec::new();
                for t in tasks {
                    if let Ok(local_s) = t.await {
                        samples.extend(local_s);
                    }
                }
                let elapsed = t0.elapsed();
                let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);

                stop.store(true, Ordering::Relaxed);
                srv_task.abort();

                let total = samples.len().max(1);
                let (p50, p95, p99) = percentiles_us(&mut samples);
                let calls_per_sec = total as f64 / elapsed.as_secs_f64();
                let syscalls_per_call = snap_delta.syscalls as f64 / total as f64;
                println!(
                    "BENCH B4 clients={} total={} p50_us={:.2} p95_us={:.2} p99_us={:.2} calls_s={:.1} syscalls_call={:.2}",
                    num_clients, total, p50, p95, p99, calls_per_sec, syscalls_per_call
                );
            }
        });
    }

    pub fn run_b5(sd_raw: sys::Handle, iters: usize, warmup: usize) {
        let ep = ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(sd_raw) });
        let mut req_wire = [0u8; 256];
        let mut resp_wire = [0u8; 256];
        let do_resolve = |req_wire: &mut [u8], resp_wire: &mut [u8]| {
            let mut inv = naos_idl::service_directory::submit_resolve(
                &ep,
                &naos_idl::service_directory::resolve_request {
                    uri: SYSTEM_STATUS_URI,
                },
                ResourceTransferBuilder::new(),
                req_wire,
                0,
            )
            .expect("resolve submit");
            assert!(servicekit::wait_for_completion(inv.get(), 5_000_000));
            let (resp, mut res) = naos_idl::service_directory::take_resolve(&mut inv, resp_wire)
                .expect("resolve take");
            let _h = res.take(resp.service);
        };

        for _ in 0..warmup.min(200) {
            do_resolve(&mut req_wire, &mut resp_wire);
        }
        let snap_before = take_kernel_snapshot(sd_raw);
        let mut samples = Vec::with_capacity(iters);
        let t0 = Instant::now();
        for _ in 0..iters {
            let s = Instant::now();
            do_resolve(&mut req_wire, &mut resp_wire);
            samples.push(s.elapsed().as_nanos() as u64);
        }
        let elapsed = t0.elapsed();
        let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);
        let (p50, p95, p99) = percentiles_us(&mut samples);
        let calls_per_sec = iters as f64 / elapsed.as_secs_f64();
        let csw_per_call = snap_delta.context_switches as f64 / iters as f64;
        println!(
            "BENCH B5 op=ServiceDirectory.resolve iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} calls_s={:.1} csw_call={:.2}",
            iters, p50, p95, p99, calls_per_sec, csw_per_call
        );
    }

    pub fn run_b6(sd_raw: sys::Handle, iters: usize) {
        for &(label, path) in &[("tmpfs", "/tmp/.ipc_bench_b6"), ("rootfs", "/.ipc_bench_b6")] {
            for &size in &[4096usize, 65536] {
                let mut f = match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(true)
                    .open(path)
                {
                    Ok(f) => f,
                    Err(e) => {
                        println!("BENCH B6 fs={} size={} SKIP ({})", label, size, e);
                        continue;
                    }
                };
                let wbuf = vec![0x33u8; size];
                let mut rbuf = vec![0u8; size];
                let _ = f.write_all(&wbuf);
                let _ = f.seek(SeekFrom::Start(0));

                let n = iters.min(500);
                let snap_before = take_kernel_snapshot(sd_raw);
                let t0 = Instant::now();
                let mut samples = Vec::with_capacity(n);
                for _ in 0..n {
                    let s = Instant::now();
                    let _ = f.seek(SeekFrom::Start(0));
                    let _ = f.read_exact(&mut rbuf);
                    samples.push(s.elapsed().as_nanos() as u64);
                }
                let elapsed = t0.elapsed();
                let snap_delta = take_kernel_snapshot(sd_raw).delta(snap_before);
                let _ = std::fs::remove_file(path);

                let (p50, p95, p99) = percentiles_us(&mut samples);
                let mib_s = (n as f64 * size as f64) / (1024.0 * 1024.0 * elapsed.as_secs_f64());
                println!(
                    "BENCH B6 fs={} size={}B iters={} p50_us={:.2} p95_us={:.2} p99_us={:.2} mib_s={:.2} pf_req={:.2} tlb_req={:.2}",
                    label,
                    size,
                    n,
                    p50,
                    p95,
                    p99,
                    mib_s,
                    snap_delta.page_faults as f64 / n as f64,
                    snap_delta.tlb_shootdowns as f64 / n as f64
                );
            }
        }
    }

    pub fn entry() {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("ipc-bench: init_cli failed: {err:?}");
            std::process::exit(1);
        }
        let mut sd_raw = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sd_raw = boot.service_directory().raw();
        });

        let mut mode = String::from("all");
        let mut iters: usize = 2000;
        let mut warmup: usize = 200;
        let mut histograms = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--iters" => {
                    if let Some(v) = args.next() {
                        iters = v.parse().unwrap_or(iters);
                    }
                }
                "--warmup" => {
                    if let Some(v) = args.next() {
                        warmup = v.parse().unwrap_or(warmup);
                    }
                }
                "--histograms" => histograms = true,
                other => mode = other.to_string(),
            }
        }

        println!("ipc-bench: mode={} iters={} warmup={}", mode, iters, warmup);
        match mode.as_str() {
            "all" => {
                run_b1(sd_raw, iters, warmup, histograms);
                run_b2(sd_raw, iters, warmup);
                run_b3(sd_raw, iters, warmup);
                run_b3_session(sd_raw, iters, warmup);
                run_b4(sd_raw, iters);
                run_b5(sd_raw, iters, warmup);
                run_b6(sd_raw, iters);
            }
            "stress" => {
                run_fpu_stress();
                run_avx2_stress();
                run_pcid_tlb_stress();
                run_ipc_call_stress();
            }
            "b1" => run_b1(sd_raw, iters, warmup, histograms),
            "b2" => run_b2(sd_raw, iters, warmup),
            "b3" => {
                run_b3(sd_raw, iters, warmup);
                run_b3_session(sd_raw, iters, warmup);
            }
            "b4" => run_b4(sd_raw, iters),
            "b5" => run_b5(sd_raw, iters, warmup),
            "b6" => run_b6(sd_raw, iters),
            "syscall" => run_syscall_bench(iters, warmup),
            "b1-sync" => run_b1_sync(sd_raw, iters, warmup),
            "patch-bench" => {
                run_syscall_bench(200_000, 10_000);
                run_b1_sync(sd_raw, 5000, 500);
                run_b5(sd_raw, 5000, 500);
                run_b2(sd_raw, 2000, 200);
                run_fpu_stress();
                run_pcid_tlb_stress();
            }
            other => {
                eprintln!("unknown mode: {other}");
                std::process::exit(2);
            }
        }
    }
}

fn main() {
    #[cfg(target_os = "naos")]
    {
        naos_bench::entry();
    }
    #[cfg(not(target_os = "naos"))]
    {
        println!("ipc-bench: host build ok (run inside NaOS guest)");
    }
}
