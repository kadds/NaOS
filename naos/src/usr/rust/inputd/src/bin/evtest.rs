//! Native NaOS evdev diagnostic tool (`/bin/evtest`).
//! Usage:
//!   evtest [--ring | --channel] [--list] [--count N]

#[cfg(target_os = "naos")]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, input_seat, input_session};
    use naos_sys::input as abi;
    use servicekit::{sys, uri};
    use std::io::Write;
    use std::time::Duration;

    if let Err(err) = naos_runtime::init_cli() {
        eprintln!("evtest: init_cli failed: {err}");
        std::process::exit(2);
    }

    let mut use_ring = true;
    let mut list_only = false;
    let mut max_events: Option<usize> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ring" => use_ring = true,
            "--channel" => use_ring = false,
            "--list" => list_only = true,
            "--count" => {
                if let Some(v) = args.next() {
                    max_events = v.parse().ok();
                }
            }
            _ => {}
        }
    }

    let mut service_dir = sys::HANDLE_INVALID;
    naos_runtime::with_context(|_, boot| {
        service_dir = boot.service_directory().raw();
    });
    if service_dir == sys::HANDLE_INVALID {
        eprintln!("evtest: service directory unavailable");
        return;
    }
    let seat = match servicekit::connect_until(
        service_dir,
        uri::INPUT_SEAT,
        input_seat::PROTOCOL_UUID,
        sys::PROTOCOL_RIGHT_INVOKE | sys::INPUT_RIGHT_MONITOR,
        input_seat::PROTOCOL_REVISION,
        input_seat::PROTOCOL_FEATURES,
        Duration::from_secs(5),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("evtest: connect {} failed: {e:?}", uri::INPUT_SEAT);
            return;
        }
    };

    let mut name = [0u8; 64];
    name[..6].copy_from_slice(b"evtest");
    let mut open_req = [0u8; input_seat::OPEN_MONITOR_SESSION_REQUEST_HEADER_BYTES];
    let mut call = match input_seat::submit_open_monitor_session(
        &seat,
        &input_seat::open_monitor_session_request {
            client_name: name,
            client_name_len: 6,
        },
        ResourceTransferBuilder::new(),
        &mut open_req,
        0,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("evtest: open_monitor_session submit failed: {e:?}");
            return;
        }
    };
    let _ = servicekit::wait_ready_async(&[call.get()], Some(5_000)).await;
    let mut open_resp = [0u8; input_seat::OPEN_MONITOR_SESSION_RESPONSE_HEADER_BYTES];
    let (reply, mut resources) =
        match input_seat::take_open_monitor_session(&mut call, &mut open_resp) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("evtest: open_monitor_session reply failed: {e:?}");
                return;
            }
        };
    let Some(session_handle) = resources.take(reply.session) else {
        eprintln!("evtest: missing session handle in reply");
        return;
    };
    let session = unsafe { ProtocolClientEndpoint::from_raw(session_handle.into_raw()) };

    // List devices.
    let mut list_req = [0u8; input_session::LIST_DEVICES_REQUEST_HEADER_BYTES];
    let mut lcall = match input_session::submit_list_devices(
        &session,
        &input_session::list_devices_request {},
        ResourceTransferBuilder::new(),
        &mut list_req,
        0,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("evtest: submit_list_devices failed: {e:?}");
            return;
        }
    };
    let _ = servicekit::wait_ready_async(&[lcall.get()], Some(5_000)).await;
    let mut list_resp = vec![0u8; 8192];
    let lreply = match input_session::take_list_devices(&mut lcall, &mut list_resp) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("evtest: list_devices reply failed: {e:?}");
            return;
        }
    };
    println!("Input devices ({}):", lreply.count);
    for dev in lreply.devices.iter().take(lreply.count as usize) {
        let dname = String::from_utf8_lossy(&dev.name[..dev.name_len as usize]);
        println!(
            "  id={} bus={} ev_bits={:#x} name='{}'",
            dev.device_id, dev.bus_type, dev.ev_bits, dname
        );
    }
    if list_only {
        return;
    }

    let mut seen = 0usize;
    let print_ev = |ev: &abi::InputEvent| {
        println!(
            "ts={} dev={} type={:#04x} code={:#06x} value={} flags={:#x}",
            ev.timestamp_ns, ev.device_id, ev.event_type, ev.code, ev.value, ev.flags
        );
        let _ = std::io::stdout().flush();
    };

    if use_ring {
        let mut req = [0u8; input_session::OPEN_RING_STREAM_REQUEST_HEADER_BYTES];
        let mut rcall = input_session::submit_open_ring_stream(
            &session,
            &input_session::open_ring_stream_request {
                capacity: 256,
                ev_mask: 0,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .expect("open_ring_stream");
        let _ = servicekit::wait_ready_async(&[rcall.get()], Some(5_000)).await;
        let mut resp = [0u8; input_session::OPEN_RING_STREAM_RESPONSE_HEADER_BYTES];
        let (rreply, mut res) =
            input_session::take_open_ring_stream(&mut rcall, &mut resp).expect("ring reply");
        let ctrl = res.take(rreply.control_channel).expect("control_channel");
        let mem_h = res.take(rreply.ring_memory).expect("ring_memory");
        let bytes = abi::ring_byte_size(rreply.negotiated_capacity).expect("ring size");
        let mut map_frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
            hint: 0,
            object: mem_h.get(),
            pager: sys::HANDLE_INVALID,
            offset: 0,
            length: bytes as u64,
            address: 0,
            data_offset: 0,
            reserved0: 0,
            reserved1: 0,
        };
        assert_eq!(
            unsafe { sys::_na_memory_map(&mut map_frame) },
            sys::STATUS_OK,
            "map ring"
        );
        let ring_ptr = map_frame.address as *mut u8;
        println!(
            "evtest listening via MEMORY_RING (capacity={})",
            rreply.negotiated_capacity
        );

        let mut batch = [abi::InputEvent::default(); abi::INPUT_BATCH_MAX_EVENTS];
        let mut wire = [0u8; 256];
        loop {
            let n = unsafe { abi::ring_pop_batch(ring_ptr, &mut batch) };
            if n > 0 {
                for ev in &batch[..n] {
                    print_ev(ev);
                    seen += 1;
                    if max_events.is_some_and(|m| seen >= m) {
                        return;
                    }
                }
                continue;
            }
            if !unsafe { abi::ring_arm_notify(ring_ptr) } {
                continue;
            }
            let Ok(ready) = servicekit::wait_ready_async(&[ctrl.get()], None).await else {
                break;
            };
            if ready.readable {
                loop {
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
                    let st = unsafe { sys::_na_channel_receive(ctrl.get(), &mut frame) };
                    if st != sys::STATUS_OK {
                        break;
                    }
                }
            }
            if ready.read_closed || ready.write_closed || ready.error {
                break;
            }
        }
    } else {
        let mut req = [0u8; input_session::OPEN_CHANNEL_STREAM_REQUEST_HEADER_BYTES];
        let mut ccall = input_session::submit_open_channel_stream(
            &session,
            &input_session::open_channel_stream_request {
                max_frames: 64,
                ev_mask: 0,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .expect("open_channel_stream");
        let _ = servicekit::wait_ready_async(&[ccall.get()], Some(5_000)).await;
        let mut resp = [0u8; input_session::OPEN_CHANNEL_STREAM_RESPONSE_HEADER_BYTES];
        let (creply, mut res) =
            input_session::take_open_channel_stream(&mut ccall, &mut resp).expect("channel reply");
        let ch = res.take(creply.stream_channel).expect("stream_channel");
        println!(
            "evtest listening via BATCHED_CHANNEL (frames={})",
            creply.negotiated_frames
        );
        let mut wire = [0u8; 8 + abi::INPUT_BATCH_MAX_EVENTS * 24];
        let mut events = [abi::InputEvent::default(); abi::INPUT_BATCH_MAX_EVENTS];
        loop {
            let Ok(ready) = servicekit::wait_ready_async(&[ch.get()], None).await else {
                break;
            };
            if ready.readable {
                loop {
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
                    let st = unsafe { sys::_na_channel_receive(ch.get(), &mut frame) };
                    if st != sys::STATUS_OK {
                        break;
                    }
                    if let Some(abi::DecodedFrame::Events(n)) =
                        abi::decode_wire_frame(&wire[..frame.actual_bytes as usize], &mut events)
                    {
                        for ev in &events[..n] {
                            print_ev(ev);
                            seen += 1;
                            if max_events.is_some_and(|m| seen >= m) {
                                return;
                            }
                        }
                    }
                }
            }
            if ready.read_closed || ready.write_closed || ready.error {
                break;
            }
        }
    }
}

#[cfg(not(target_os = "naos"))]
fn main() {
    eprintln!("evtest is a NaOS binary");
}
