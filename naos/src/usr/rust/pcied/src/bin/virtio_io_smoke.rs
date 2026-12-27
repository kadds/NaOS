#[cfg(target_os = "naos")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(servicekit::run("virtio-io-smoke", run_smoke).await as u8)
}

#[cfg(not(target_os = "naos"))]
fn main() {
    println!("virtio-io-smoke: Virtio PCI access requires NaOS");
}

#[cfg(target_os = "naos")]
async fn run_smoke(context: servicekit::Context) -> i64 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("rng");
    let result = match mode {
        "rng" => check_rng(&context).await.map(|()| {
            report("Virtio RNG verified short reads and bounds");
        }),
        "net" => check_net(&context).await.map(|()| {
            report("Virtio net verified bidirectional frames and congestion recovery");
        }),
        "console" => check_console(&context).await.map(|()| {
            report("Virtio console verified bidirectional stream and backpressure recovery");
        }),
        "input" => check_input(&context).await.map(|()| {
            report("Virtio input verified keyboard press, release, and modifiers");
        }),
        "all" => check_all(&context).await.map(|()| {
            report("Virtio P0 all 5 devices verified concurrently");
        }),
        other => Err(format!("unknown virtio-io-smoke mode: {other}")),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            report(&format!("Virtio IO smoke failed: {e}"));
            1
        }
    }
}

#[cfg(target_os = "naos")]
async fn open_broker_endpoint(
    context: &servicekit::Context,
    uri: &str,
    expected_uuid: [u8; 16],
    expected_scope: u64,
    expected_rights: u64,
) -> Result<naos_idl::ProtocolClientEndpoint, String> {
    use naos_idl::{
        ProtocolClientEndpoint, ResourceTransferBuilder, virtio_device_access as access,
    };
    use servicekit::sys;
    if servicekit::resolve_resource(
        context.service_directory_handle(),
        servicekit::PCI_FUNCTION_URI,
    )
    .is_ok()
    {
        return Err("unexpected PCI authority".into());
    }
    let catalog = servicekit::connect_until(
        context.service_directory_handle(),
        uri,
        access::PROTOCOL_UUID,
        access::PROTOCOL_RIGHTS,
        access::PROTOCOL_REVISION,
        access::PROTOCOL_FEATURES,
        std::time::Duration::from_secs(6),
    )
    .await
    .map_err(|e| format!("connect {uri}: {e:?}"))?;
    let mut call = access::submit_open(
        &catalog,
        &access::open_request { index: 0 },
        ResourceTransferBuilder::new(),
        &mut [0; access::OPEN_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("open {uri}: {e:?}"))?;
    wait_for_call(call.get(), "open").await?;
    let (reply, mut resources) =
        access::take_open(&mut call, &mut [0; access::OPEN_RESPONSE_HEADER_BYTES])
            .map_err(|e| format!("open reply {uri}: {e:?}"))?;
    let handle = resources.take(reply.endpoint).ok_or("missing endpoint")?;
    let info = naos_idl::handle_info(handle.get()).map_err(|e| format!("inspect: {e:?}"))?;
    if reply.generation == 0
        || info.binding != sys::BINDING_CLIENT_END
        || info.protocol_uuid.bytes != expected_uuid
        || info.scope != expected_scope
        || info.protocol_rights != expected_rights
    {
        return Err(format!("invalid endpoint metadata for {uri}"));
    }
    // SAFETY: the transferred handle was inspected above.
    Ok(unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) })
}

#[cfg(target_os = "naos")]
async fn check_rng(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, entropy_source as entropy};
    use servicekit::{memory::MemoryObject, sys};
    let endpoint = open_broker_endpoint(
        context,
        "naos://system/pci/rng",
        entropy::PROTOCOL_UUID,
        entropy::PROTOCOL_SCOPE,
        entropy::PROTOCOL_RIGHTS,
    )
    .await?;
    let buffer = MemoryObject::new(4096).map_err(|e| format!("buffer: {e:?}"))?;
    let mut mapping = buffer
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("map: {e:?}"))?;
    let mut source = None;
    for size in [0, 64, 64, 64] {
        mapping.as_mut_slice().fill(0xa5);
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(buffer.as_handle())
            .map_err(|e| format!("duplicate: {e:?}"))?;
        let mut call = entropy::submit_read(
            &endpoint,
            &entropy::read_request { size, buffer: slot },
            resources,
            &mut [0; entropy::READ_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("read: {e:?}"))?;
        wait_for_call(call.get(), "read").await?;
        let result = entropy::take_read(&mut call, &mut [0; entropy::READ_RESPONSE_HEADER_BYTES]);
        if size == 0 && result.is_err() {
            continue;
        }
        let response = result.map_err(|e| format!("read reply: {e:?}"))?;
        if response.count == 0
            || response.count >= size
            || response.count > 16
            || source
                .replace(response.source_id)
                .is_some_and(|id| id != response.source_id)
            || mapping.as_slice()[response.count as usize..]
                .iter()
                .any(|b| *b != 0xa5)
        {
            return Err("invalid entropy completion".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_net(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, network_device as net_idl};
    use servicekit::{memory::MemoryObject, sys};
    let endpoint = open_broker_endpoint(
        context,
        "naos://system/pci/net",
        net_idl::PROTOCOL_UUID,
        net_idl::PROTOCOL_SCOPE,
        net_idl::PROTOCOL_RIGHTS,
    )
    .await?;

    let mut info_call = net_idl::submit_get_info(
        &endpoint,
        &net_idl::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut [],
        0,
    )
    .map_err(|e| format!("get_info: {e:?}"))?;
    wait_for_call(info_call.get(), "get_info").await?;
    let info = net_idl::take_get_info(
        &mut info_call,
        &mut [0; net_idl::GET_INFO_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("get_info reply: {e:?}"))?;
    if info.mtu != 1500 || info.link_up != 1 || info.mac == [0; 6] {
        return Err(format!(
            "unexpected net info mac={:02x?} mtu={} link_up={}",
            info.mac, info.mtu, info.link_up
        ));
    }

    let tx_buf = MemoryObject::new(4096).map_err(|e| format!("tx buffer: {e:?}"))?;
    let mut tx_map = tx_buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("tx map: {e:?}"))?;
    let rx_buf = MemoryObject::new(4096).map_err(|e| format!("rx buffer: {e:?}"))?;
    let mut rx_map = rx_buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("rx map: {e:?}"))?;

    for bad_size in [0_u64, 13, 1515] {
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(tx_buf.as_handle())
            .map_err(|e| format!("dup tx: {e:?}"))?;
        let mut call = net_idl::submit_transmit(
            &endpoint,
            &net_idl::transmit_request {
                size: bad_size,
                buffer: slot,
            },
            resources,
            &mut [0; net_idl::TRANSMIT_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("bad tx: {e:?}"))?;
        wait_for_call(call.get(), "bad tx").await?;
        if net_idl::take_transmit(&mut call, &mut [0; net_idl::TRANSMIT_RESPONSE_HEADER_BYTES])
            .is_ok()
        {
            return Err(format!("accepted invalid TX frame size {bad_size}"));
        }
    }

    {
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(rx_buf.as_handle())
            .map_err(|e| format!("dup rx: {e:?}"))?;
        let mut call = net_idl::submit_receive(
            &endpoint,
            &net_idl::receive_request {
                size: 1514,
                flags: 1,
                buffer: slot,
            },
            resources,
            &mut [0; net_idl::RECEIVE_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("nb rx: {e:?}"))?;
        wait_for_call(call.get(), "nb rx").await?;
        if net_idl::take_receive(&mut call, &mut [0; net_idl::RECEIVE_RESPONSE_HEADER_BYTES])
            .is_ok()
        {
            return Err("unexpected frame on idle non-blocking receive".into());
        }
    }

    const BURST: u32 = 24;
    let peer_mac = [0x52_u8, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
    for seq in 0..BURST {
        let payload = format!("NAOS-NET-PING-{seq:02}");
        let frame_len = 14 + payload.len();
        let dst = tx_map.as_mut_slice();
        dst[0..6].copy_from_slice(&peer_mac);
        dst[6..12].copy_from_slice(&info.mac);
        dst[12..14].copy_from_slice(&0x88b5_u16.to_be_bytes());
        dst[14..frame_len].copy_from_slice(payload.as_bytes());
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(tx_buf.as_handle())
            .map_err(|e| format!("dup tx: {e:?}"))?;
        let mut call = net_idl::submit_transmit(
            &endpoint,
            &net_idl::transmit_request {
                size: frame_len as u64,
                buffer: slot,
            },
            resources,
            &mut [0; net_idl::TRANSMIT_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("tx {seq}: {e:?}"))?;
        wait_for_call(call.get(), "tx").await?;
        let reply = net_idl::take_transmit(
            &mut call,
            &mut [0; net_idl::TRANSMIT_RESPONSE_HEADER_BYTES],
        )
        .map_err(|e| format!("tx reply {seq}: {e:?}"))?;
        if reply.count != frame_len as u64 {
            return Err(format!("tx {seq} count mismatch: {}", reply.count));
        }
    }

    for seq in 0..BURST {
        rx_map.as_mut_slice().fill(0);
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(rx_buf.as_handle())
            .map_err(|e| format!("dup rx: {e:?}"))?;
        let mut call = net_idl::submit_receive(
            &endpoint,
            &net_idl::receive_request {
                size: 1514,
                flags: 0,
                buffer: slot,
            },
            resources,
            &mut [0; net_idl::RECEIVE_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("rx {seq}: {e:?}"))?;
        wait_for_call(call.get(), "rx").await?;
        let reply = net_idl::take_receive(
            &mut call,
            &mut [0; net_idl::RECEIVE_RESPONSE_HEADER_BYTES],
        )
        .map_err(|e| format!("rx reply {seq}: {e:?}"))?;
        let expected_payload = format!("NAOS-NET-PONG-{seq:02}");
        let expected_len = 14 + expected_payload.len();
        let got = &rx_map.as_slice()[..reply.count as usize];
        if got.len() != expected_len
            || got[0..6] != info.mac
            || got[6..12] != peer_mac
            || got[12..14] != 0x88b5_u16.to_be_bytes()
            || &got[14..] != expected_payload.as_bytes()
        {
            return Err(format!("rx frame {seq} mismatch: len={}", got.len()));
        }
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn stream_write_all(
    endpoint: &naos_idl::ProtocolClientEndpoint,
    buf: &servicekit::memory::MemoryObject,
    map: &mut servicekit::memory::MappedMemory,
    data: &[u8],
) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, stream};
    let mut offset = 0;
    while offset < data.len() {
        let chunk = (data.len() - offset).min(4096);
        map.as_mut_slice()[..chunk].copy_from_slice(&data[offset..offset + chunk]);
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(buf.as_handle())
            .map_err(|e| format!("dup console tx: {e:?}"))?;
        let mut call = stream::submit_write(
            endpoint,
            &stream::write_request {
                size: chunk as u64,
                flags: 0,
                buffer: slot,
            },
            resources,
            &mut [0; stream::WRITE_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("console write: {e:?}"))?;
        wait_for_call(call.get(), "console write").await?;
        let reply = stream::take_write(&mut call, &mut [0; stream::WRITE_RESPONSE_HEADER_BYTES])
            .map_err(|e| format!("console write reply: {e:?}"))?;
        if reply.count == 0 {
            return Err("console write returned 0 bytes".into());
        }
        offset += reply.count as usize;
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn stream_read_exact(
    endpoint: &naos_idl::ProtocolClientEndpoint,
    buf: &servicekit::memory::MemoryObject,
    map: &servicekit::memory::MappedMemory,
    total: usize,
    chunk_limit: usize,
) -> Result<Vec<u8>, String> {
    use naos_idl::{ResourceTransferBuilder, stream};
    let mut out = Vec::with_capacity(total);
    while out.len() < total {
        let want = (total - out.len()).min(chunk_limit);
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(buf.as_handle())
            .map_err(|e| format!("dup console rx: {e:?}"))?;
        let mut call = stream::submit_read(
            endpoint,
            &stream::read_request {
                size: want as u64,
                flags: 0,
                buffer: slot,
            },
            resources,
            &mut [0; stream::READ_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("console read: {e:?}"))?;
        wait_for_call(call.get(), "console read").await?;
        let reply = stream::take_read(&mut call, &mut [0; stream::READ_RESPONSE_HEADER_BYTES])
            .map_err(|e| format!("console read reply: {e:?}"))?;
        if reply.count == 0 || reply.count as usize > want {
            return Err(format!("console read invalid count {}", reply.count));
        }
        out.extend_from_slice(&map.as_slice()[..reply.count as usize]);
    }
    Ok(out)
}

#[cfg(target_os = "naos")]
async fn check_console(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{
        ProtocolClientEndpoint, ResourceTransferBuilder, stream, virtio_console as vcon_idl,
    };
    use servicekit::{memory::MemoryObject, sys};
    let vcon = open_broker_endpoint(
        context,
        "naos://system/pci/console",
        vcon_idl::PROTOCOL_UUID,
        vcon_idl::PROTOCOL_SCOPE,
        vcon_idl::PROTOCOL_RIGHTS,
    )
    .await?;

    let mut info_call = vcon_idl::submit_get_info(
        &vcon,
        &vcon_idl::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut [],
        0,
    )
    .map_err(|e| format!("vcon get_info: {e:?}"))?;
    wait_for_call(info_call.get(), "vcon get_info").await?;
    let info = vcon_idl::take_get_info(
        &mut info_call,
        &mut [0; vcon_idl::GET_INFO_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("vcon get_info reply: {e:?}"))?;
    if info.max_ports == 0 {
        return Err("VirtioConsole reported 0 max_ports".into());
    }

    let mut list_call = vcon_idl::submit_list_ports(
        &vcon,
        &vcon_idl::list_ports_request {
            offset: 0,
            limit: 16,
        },
        ResourceTransferBuilder::new(),
        &mut [0; vcon_idl::LIST_PORTS_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("vcon list_ports: {e:?}"))?;
    wait_for_call(list_call.get(), "vcon list_ports").await?;
    let mut list_wire = [0_u8; vcon_idl::LIST_PORTS_RESPONSE_HEADER_BYTES + 1024];
    let listed = vcon_idl::take_list_ports(&mut list_call, &mut list_wire)
        .map_err(|e| format!("vcon list_ports reply: {e:?}"))?;
    if !listed.ports.iter().any(|p| p.port_id == 0) {
        return Err("VirtioConsole port 0 missing from list_ports".into());
    }

    let mut open_call = vcon_idl::submit_open_port(
        &vcon,
        &vcon_idl::open_port_request {
            port_id: 0,
            flags: 0,
        },
        ResourceTransferBuilder::new(),
        &mut [0; vcon_idl::OPEN_PORT_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("vcon open_port: {e:?}"))?;
    wait_for_call(open_call.get(), "vcon open_port").await?;
    let (opened, mut open_res) = vcon_idl::take_open_port(
        &mut open_call,
        &mut [0; vcon_idl::OPEN_PORT_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("vcon open_port reply: {e:?}"))?;
    let stream_handle = open_res.take(opened.stream).ok_or("missing port stream")?;
    // SAFETY: VirtioConsole.open_port transferred a validated Stream endpoint.
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(stream_handle.into_raw()) };

    let tx_buf = MemoryObject::new(4096).map_err(|e| format!("con tx buf: {e:?}"))?;
    let mut tx_map = tx_buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("con tx map: {e:?}"))?;
    let rx_buf = MemoryObject::new(4096).map_err(|e| format!("con rx buf: {e:?}"))?;
    let rx_map = rx_buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("con rx map: {e:?}"))?;

    // Idle non-blocking read must fail with EAGAIN.
    {
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(rx_buf.as_handle())
            .map_err(|e| format!("dup con nb: {e:?}"))?;
        let mut call = stream::submit_read(
            &endpoint,
            &stream::read_request {
                size: 64,
                flags: 1,
                buffer: slot,
            },
            resources,
            &mut [0; stream::READ_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("con nb read: {e:?}"))?;
        wait_for_call(call.get(), "con nb read").await?;
        if stream::take_read(&mut call, &mut [0; stream::READ_RESPONSE_HEADER_BYTES]).is_ok() {
            return Err("unexpected console data on idle non-blocking read".into());
        }
    }

    // Bidirectional loopback check.
    stream_write_all(&endpoint, &tx_buf, &mut tx_map, b"NAOS-CON-HELLO\n").await?;
    let ack = stream_read_exact(&endpoint, &rx_buf, &rx_map, b"HOST-CON-ACK\n".len(), 64).await?;
    if ack != b"HOST-CON-ACK\n" {
        return Err(format!("console ack mismatch: {ack:?}"));
    }

    // Slow-reader backpressure test: ask host to send 16 KiB (> 8 KiB driver RX
    // buffer), pause 250 ms before draining, then verify all 16 KiB intact.
    stream_write_all(&endpoint, &tx_buf, &mut tx_map, b"NAOS-CON-BURST\n").await?;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    const BURST_BYTES: usize = 16 * 1024;
    let burst = stream_read_exact(&endpoint, &rx_buf, &rx_map, BURST_BYTES, 512).await?;
    for (idx, &byte) in burst.iter().enumerate() {
        let expected = ((idx * 31 + 7) & 0xff) as u8;
        if byte != expected {
            return Err(format!(
                "console burst mismatch at offset {idx}: got {byte:#x}, expected {expected:#x}"
            ));
        }
    }

    if info.multiport != 0 {
        let mut ctrl_call = vcon_idl::submit_send_control(
            &vcon,
            &vcon_idl::send_control_request {
                port_id: 0,
                event: 3, // CTRL_PORT_READY
                value: 1,
            },
            ResourceTransferBuilder::new(),
            &mut [0; vcon_idl::SEND_CONTROL_REQUEST_HEADER_BYTES],
            0,
        )
        .map_err(|e| format!("vcon send_control: {e:?}"))?;
        wait_for_call(ctrl_call.get(), "vcon send_control").await?;
        vcon_idl::take_send_control(&mut ctrl_call, &mut [])
            .map_err(|e| format!("vcon send_control reply: {e:?}"))?;
    }

    let mut close_call = vcon_idl::submit_close_port(
        &vcon,
        &vcon_idl::close_port_request { port_id: 0 },
        ResourceTransferBuilder::new(),
        &mut [0; vcon_idl::CLOSE_PORT_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("vcon close_port: {e:?}"))?;
    wait_for_call(close_call.get(), "vcon close_port").await?;
    vcon_idl::take_close_port(&mut close_call, &mut [])
        .map_err(|e| format!("vcon close_port reply: {e:?}"))?;
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_input(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, input_device as input_idl};
    use naos_sys::input as abi;
    use servicekit::sys;
    let endpoint = open_broker_endpoint(
        context,
        "naos://system/pci/input",
        input_idl::PROTOCOL_UUID,
        input_idl::PROTOCOL_SCOPE,
        input_idl::PROTOCOL_RIGHTS,
    )
    .await?;

    let mut call = input_idl::submit_open_channel_stream(
        &endpoint,
        &input_idl::open_channel_stream_request { max_frames: 32 },
        ResourceTransferBuilder::new(),
        &mut [0; input_idl::OPEN_CHANNEL_STREAM_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("open input channel: {e:?}"))?;
    wait_for_call(call.get(), "open input channel").await?;
    let (reply, mut resources) = input_idl::take_open_channel_stream(
        &mut call,
        &mut [0; input_idl::OPEN_CHANNEL_STREAM_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("open input channel reply: {e:?}"))?;
    let receiver = resources
        .take(reply.stream_channel)
        .ok_or("missing input stream_channel")?;

    report("Virtio input subscriber ready");

    // Expect Shift+A (press/release) followed by Ctrl+Right (press/release):
    // 8 raw Linux evdev EV_KEY events total.
    let expected: &[(u16, i32)] = &[
        (abi::KEY_LEFTSHIFT, 1),
        (abi::KEY_A, 1),
        (abi::KEY_A, 0),
        (abi::KEY_LEFTSHIFT, 0),
        (abi::KEY_LEFTCTRL, 1),
        (abi::KEY_RIGHT, 1),
        (abi::KEY_RIGHT, 0),
        (abi::KEY_LEFTCTRL, 0),
    ];

    let mut received = Vec::with_capacity(expected.len());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while received.len() < expected.len() {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .ok_or_else(|| format!("input timeout after {}/{} events", received.len(), expected.len()))?;
        let ready = tokio::time::timeout(
            remaining,
            servicekit::wait_ready_async(&[receiver.get()], None),
        )
        .await
        .map_err(|_| format!("input timeout after {}/{} events", received.len(), expected.len()))?
        .map_err(|s| format!("input receiver wait: {s}"))?;
        if !ready.readable {
            return Err("input receiver closed before all events arrived".into());
        }
        loop {
            let mut wire = [0_u8; 8 + abi::INPUT_BATCH_MAX_EVENTS * 24];
            let mut frame = sys::ChannelReceiveFrame {
                struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                flags: 0,
                method_id: 0,
                bytes: wire.as_mut_ptr() as u64,
                byte_capacity: wire.len() as u64,
                resources: 0,
                resource_capacity: 0,
                responder: sys::HANDLE_INVALID,
                actual_bytes: 0,
                actual_resources: 0,
                required_bytes: 0,
                required_resources: 0,
                caller_pid: 0,
            };
            let status = unsafe { sys::_na_channel_receive(receiver.get(), &mut frame) };
            if status == sys::STATUS_WOULD_BLOCK {
                break;
            }
            if status != sys::STATUS_OK {
                return Err(format!("input channel receive failed: {status}"));
            }
            let mut events = [abi::InputEvent::default(); abi::INPUT_BATCH_MAX_EVENTS];
            if let Some(abi::DecodedFrame::Events(n)) =
                abi::decode_wire_frame(&wire[..frame.actual_bytes as usize], &mut events)
            {
                for ev in &events[..n] {
                    if ev.event_type == abi::EV_KEY {
                        received.push((ev.code, ev.value));
                        if received.len() == expected.len() {
                            break;
                        }
                    }
                }
            }
            if received.len() == expected.len() {
                break;
            }
        }
    }

    if received.as_slice() != expected {
        return Err(format!(
            "input event sequence mismatch: got {received:?}, expected {expected:?}"
        ));
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_root_disk_read(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{
        ProtocolClientEndpoint, ResourceTransferBuilder, block_device as blk,
        block_device_factory as factory, pci_block_device_catalog as catalog_idl,
    };
    use servicekit::{memory::MemoryObject, sys};
    let catalog = servicekit::connect_until(
        context.service_directory_handle(),
        "naos://system/pci/block-device-catalog",
        catalog_idl::PROTOCOL_UUID,
        catalog_idl::PROTOCOL_RIGHTS,
        catalog_idl::PROTOCOL_REVISION,
        catalog_idl::PROTOCOL_FEATURES,
        std::time::Duration::from_secs(6),
    )
    .await
    .map_err(|e| format!("connect block catalog: {e:?}"))?;
    let mut list_call = catalog_idl::submit_list(
        &catalog,
        &catalog_idl::list_request {
            firmware_version: "",
            pci_fabric_generation: 0,
            cursor: 0,
        },
        ResourceTransferBuilder::new(),
        &mut [0; catalog_idl::LIST_REQUEST_HEADER_BYTES + 16],
        0,
    )
    .map_err(|e| format!("list block providers: {e:?}"))?;
    wait_for_call(list_call.get(), "list block providers").await?;
    let mut list_wire = [0_u8; catalog_idl::LIST_RESPONSE_HEADER_BYTES + 128];
    let list = catalog_idl::take_list(&mut list_call, &mut list_wire)
        .map_err(|e| format!("list block providers reply: {e:?}"))?;
    if list.value.count == 0 {
        return Err("no Virtio block provider in catalog".into());
    }
    let provider = list.value.factories[0];

    let mut open_req_wire = [0_u8; catalog_idl::OPEN_FACTORY_REQUEST_HEADER_BYTES + 64];
    let mut open_call = catalog_idl::submit_open_factory(
        &catalog,
        &catalog_idl::open_factory_request {
            firmware_version: list.firmware_version,
            pci_fabric_generation: list.value.pci_fabric_generation,
            factory_id: provider.factory_id,
        },
        ResourceTransferBuilder::new(),
        &mut open_req_wire,
        0,
    )
    .map_err(|e| format!("open block provider: {e:?}"))?;
    wait_for_call(open_call.get(), "open block provider").await?;
    let (opened, mut open_res) = catalog_idl::take_open_factory(
        &mut open_call,
        &mut [0; catalog_idl::OPEN_FACTORY_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("open block provider reply: {e:?}"))?;
    let factory_handle = open_res
        .take(opened.factory)
        .ok_or("missing block factory")?;
    let factory_ep = unsafe { ProtocolClientEndpoint::from_raw(factory_handle.into_raw()) };

    let mut dev_call = factory::submit_acquire(
        &factory_ep,
        &factory::acquire_request {
            start_lba: 0,
            block_count: 8,
            flags: 1, // READ_ONLY
        },
        ResourceTransferBuilder::new(),
        &mut [0; factory::ACQUIRE_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("acquire block device: {e:?}"))?;
    wait_for_call(dev_call.get(), "acquire block device").await?;
    let (dev_reply, mut dev_res) = factory::take_acquire(
        &mut dev_call,
        &mut [0; factory::ACQUIRE_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("acquire block device reply: {e:?}"))?;
    let dev_handle = dev_res
        .take(dev_reply.device)
        .ok_or("missing block device")?;
    let dev_ep = unsafe { ProtocolClientEndpoint::from_raw(dev_handle.into_raw()) };

    let buf = MemoryObject::new(4096).map_err(|e| format!("blk buf: {e:?}"))?;
    let map = buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("blk map: {e:?}"))?;
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buf.as_handle())
        .map_err(|e| format!("dup blk buf: {e:?}"))?;
    let mut read_call = blk::submit_read(
        &dev_ep,
        &blk::read_request {
            lba: 0,
            block_count: 8,
            buffer: slot,
            flags: 0,
        },
        resources,
        &mut [0; blk::READ_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("blk read: {e:?}"))?;
    wait_for_call(read_call.get(), "blk read").await?;
    blk::take_read(&mut read_call, &mut [])
        .map_err(|e| format!("blk read reply: {e:?}"))?;
    if map.as_slice()[510] != 0x55 || map.as_slice()[511] != 0xaa {
        return Err("root disk MBR signature mismatch".into());
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn kill_optional_driver(context: &servicekit::Context, uri: &str) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, virtio_device_access as access};
    let catalog = servicekit::connect_until(
        context.service_directory_handle(),
        uri,
        access::PROTOCOL_UUID,
        access::PROTOCOL_RIGHTS,
        access::PROTOCOL_REVISION,
        access::PROTOCOL_FEATURES,
        std::time::Duration::from_secs(4),
    )
    .await
    .map_err(|e| format!("connect {uri} for kill: {e:?}"))?;
    let mut call = access::submit_open(
        &catalog,
        &access::open_request { index: 0x8000_0000 },
        ResourceTransferBuilder::new(),
        &mut [0; access::OPEN_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("kill {uri}: {e:?}"))?;
    let _ = wait_for_call(call.get(), "kill").await;
    let _ = access::take_open(&mut call, &mut [0; access::OPEN_RESPONSE_HEADER_BYTES]);
    Ok(())
}

#[cfg(target_os = "naos")]
async fn wait_broker_revoked(context: &servicekit::Context, uri: &str) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, virtio_device_access as access};
    for _ in 0..40 {
        let conn = servicekit::connect_until(
            context.service_directory_handle(),
            uri,
            access::PROTOCOL_UUID,
            access::PROTOCOL_RIGHTS,
            access::PROTOCOL_REVISION,
            access::PROTOCOL_FEATURES,
            std::time::Duration::from_millis(50),
        )
        .await;
        match conn {
            Err(_) => return Ok(()),
            Ok(catalog) => {
                if let Ok(mut call) = access::submit_open(
                    &catalog,
                    &access::open_request { index: 0 },
                    ResourceTransferBuilder::new(),
                    &mut [0; access::OPEN_REQUEST_HEADER_BYTES],
                    0,
                ) {
                    let _ = wait_for_call(call.get(), "probe revoked").await;
                    if access::take_open(&mut call, &mut [0; access::OPEN_RESPONSE_HEADER_BYTES])
                        .is_err()
                    {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(format!("broker {uri} was not revoked after driver exit"))
}

#[cfg(target_os = "naos")]
async fn check_rng_once(endpoint: &naos_idl::ProtocolClientEndpoint) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, entropy_source as entropy};
    use servicekit::{memory::MemoryObject, sys};
    let buf = MemoryObject::new(4096).map_err(|e| format!("rng buf: {e:?}"))?;
    let _map = buf
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
        .map_err(|e| format!("rng map: {e:?}"))?;
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources
        .push_duplicate(buf.as_handle())
        .map_err(|e| format!("dup rng: {e:?}"))?;
    let mut call = entropy::submit_read(
        endpoint,
        &entropy::read_request { size: 32, buffer: slot },
        resources,
        &mut [0; entropy::READ_REQUEST_HEADER_BYTES],
        0,
    )
    .map_err(|e| format!("rng read: {e:?}"))?;
    wait_for_call(call.get(), "rng read").await?;
    let reply = entropy::take_read(&mut call, &mut [0; entropy::READ_RESPONSE_HEADER_BYTES])
        .map_err(|e| format!("rng reply: {e:?}"))?;
    if reply.count == 0 {
        return Err("rng returned 0 bytes".into());
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_net_info_once(endpoint: &naos_idl::ProtocolClientEndpoint) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, network_device as net_idl};
    let mut call = net_idl::submit_get_info(
        endpoint,
        &net_idl::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut [],
        0,
    )
    .map_err(|e| format!("net get_info: {e:?}"))?;
    wait_for_call(call.get(), "net get_info").await?;
    let info = net_idl::take_get_info(
        &mut call,
        &mut [0; net_idl::GET_INFO_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("net get_info reply: {e:?}"))?;
    if info.mtu != 1500 {
        return Err("net mtu mismatch".into());
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_console_info_once(endpoint: &naos_idl::ProtocolClientEndpoint) -> Result<(), String> {
    use naos_idl::{ResourceTransferBuilder, virtio_console as vcon_idl};
    let mut call = vcon_idl::submit_get_info(
        endpoint,
        &vcon_idl::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut [],
        0,
    )
    .map_err(|e| format!("vcon get_info: {e:?}"))?;
    wait_for_call(call.get(), "vcon get_info").await?;
    let info = vcon_idl::take_get_info(
        &mut call,
        &mut [0; vcon_idl::GET_INFO_RESPONSE_HEADER_BYTES],
    )
    .map_err(|e| format!("vcon get_info reply: {e:?}"))?;
    if info.max_ports == 0 {
        return Err("vcon max_ports == 0".into());
    }
    Ok(())
}

#[cfg(target_os = "naos")]
async fn check_all(context: &servicekit::Context) -> Result<(), String> {
    use naos_idl::{
        entropy_source as entropy, input_device as input_idl, network_device as net_idl,
        virtio_console as vcon_idl,
    };

    tokio::try_join!(
        check_root_disk_read(context),
        check_rng(context),
        check_net(context),
        check_console(context),
        check_input(context),
    )?;
    report("Virtio P0 concurrent 5-device IO verified");

    // Hold open client endpoints before per-class abnormal termination to prove
    // old endpoints fail and registration is revoked while remaining devices live.
    let rng_ep = open_broker_endpoint(
        context,
        "naos://system/pci/rng",
        entropy::PROTOCOL_UUID,
        entropy::PROTOCOL_SCOPE,
        entropy::PROTOCOL_RIGHTS,
    )
    .await?;
    let net_ep = open_broker_endpoint(
        context,
        "naos://system/pci/net",
        net_idl::PROTOCOL_UUID,
        net_idl::PROTOCOL_SCOPE,
        net_idl::PROTOCOL_RIGHTS,
    )
    .await?;
    let con_ep = open_broker_endpoint(
        context,
        "naos://system/pci/console",
        vcon_idl::PROTOCOL_UUID,
        vcon_idl::PROTOCOL_SCOPE,
        vcon_idl::PROTOCOL_RIGHTS,
    )
    .await?;
    let inp_ep = open_broker_endpoint(
        context,
        "naos://system/pci/input",
        input_idl::PROTOCOL_UUID,
        input_idl::PROTOCOL_SCOPE,
        input_idl::PROTOCOL_RIGHTS,
    )
    .await?;

    // 1. Kill input -> verify input revoked + old endpoint fails; blk/rng/net/console alive.
    kill_optional_driver(context, "naos://system/pci/input").await?;
    wait_broker_revoked(context, "naos://system/pci/input").await?;
    {
        let call = input_idl::submit_subscribe(
            &inp_ep,
            &input_idl::subscribe_request { max_events: 8 },
            naos_idl::ResourceTransferBuilder::new(),
            &mut [0; input_idl::SUBSCRIBE_REQUEST_HEADER_BYTES],
            0,
        );
        if let Ok(mut c) = call {
            let _ = wait_for_call(c.get(), "dead input").await;
            if input_idl::take_subscribe(&mut c, &mut [0; input_idl::SUBSCRIBE_RESPONSE_HEADER_BYTES])
                .is_ok()
            {
                return Err("dead input endpoint unexpectedly succeeded".into());
            }
        }
    }
    check_root_disk_read(context).await?;
    check_rng_once(&rng_ep).await?;
    check_net_info_once(&net_ep).await?;
    check_console_info_once(&con_ep).await?;

    // 2. Kill console -> verify console revoked + old endpoint fails; blk/rng/net alive.
    kill_optional_driver(context, "naos://system/pci/console").await?;
    wait_broker_revoked(context, "naos://system/pci/console").await?;
    if check_console_info_once(&con_ep).await.is_ok() {
        return Err("dead console endpoint unexpectedly succeeded".into());
    }
    check_root_disk_read(context).await?;
    check_rng_once(&rng_ep).await?;
    check_net_info_once(&net_ep).await?;

    // 3. Kill net -> verify net revoked + old endpoint fails; blk/rng alive.
    kill_optional_driver(context, "naos://system/pci/net").await?;
    wait_broker_revoked(context, "naos://system/pci/net").await?;
    if check_net_info_once(&net_ep).await.is_ok() {
        return Err("dead net endpoint unexpectedly succeeded".into());
    }
    check_root_disk_read(context).await?;
    check_rng_once(&rng_ep).await?;

    // 4. Kill rng -> verify rng revoked + old endpoint fails; root blk still alive.
    kill_optional_driver(context, "naos://system/pci/rng").await?;
    wait_broker_revoked(context, "naos://system/pci/rng").await?;
    if check_rng_once(&rng_ep).await.is_ok() {
        return Err("dead rng endpoint unexpectedly succeeded".into());
    }
    check_root_disk_read(context).await?;

    report("Virtio P0 verified per-class fault isolation for input, console, net, and rng");
    Ok(())
}

#[cfg(target_os = "naos")]
async fn wait_for_call(handle: naos_sys::Handle, operation: &str) -> Result<(), String> {
    let ready = servicekit::wait_ready_async(&[handle], None)
        .await
        .map_err(|status| format!("{operation} readiness failed: {status}"))?;
    if !ready.readable {
        return Err(format!("{operation} completed without a readable result"));
    }
    Ok(())
}

#[cfg(target_os = "naos")]
fn report(message: &str) {
    let mut native_message = message.as_bytes().to_vec();
    native_message.push(0);
    // SAFETY: the byte vector is NUL-terminated and remains alive for the syscall.
    unsafe { naos_sys::_s_log(native_message.as_ptr()) };
    println!("{message}");
}
