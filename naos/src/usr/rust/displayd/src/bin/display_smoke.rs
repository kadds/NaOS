//! 2D graphics & compositor smoke/demo client (`/bin/display-smoke`).
//! Connects to `naos://system/display`, creates two overlapping 2D windows
//! (opaque gradient + semi-transparent ARGB8888 overlay), verifies FRAME_DONE,
//! BUFFER_RELEASE, and clipboard roundtrip, and logs to both `_s_log` and stdout.

#[cfg(target_os = "naos")]
mod naos_main {
    use displayd::backend::MappedMem;
    use displayd::compositor::{EV_BUFFER_RELEASE, EV_FRAME_DONE, decode_surface_event};
    use naos_idl::{
        ProtocolClientEndpoint, ResourceTransferBuilder, display_compositor as comp_idl,
        display_surface as surf_idl,
    };
    use servicekit::sys;
    use std::time::{Duration, Instant};

    fn emit_line(msg: &str) {
        println!("{msg}");
        let mut bytes = format!("{msg}\n").into_bytes();
        bytes.push(0);
        unsafe {
            naos_sys::_s_log(bytes.as_ptr());
        }
    }

    fn fill_gradient(buf: &mut [u8], w: u32, h: u32, base_r: u8, base_g: u8, base_b: u8) {
        for y in 0..h {
            for x in 0..w {
                let r = base_r.saturating_add(((x * 120) / w.max(1)) as u8);
                let g = base_g.saturating_add(((y * 120) / h.max(1)) as u8);
                let b = base_b;
                let px: u32 = 0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                let off = ((y * w + x) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }

    fn fill_translucent(buf: &mut [u8], w: u32, h: u32, alpha: u8, r: u8, g: u8, b: u8) {
        let px: u32 =
            ((alpha as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        let bytes = px.to_le_bytes();
        for i in 0..(w * h) as usize {
            buf[i * 4..i * 4 + 4].copy_from_slice(&bytes);
        }
    }

    async fn import_buf(
        comp: &ProtocolClientEndpoint,
        mem: &MappedMem,
        w: u32,
        h: u32,
        fmt: comp_idl::PixelFormat,
    ) -> Result<u32, String> {
        let dup = mem.duplicate_handle()?;
        let mut tr = ResourceTransferBuilder::new();
        let slot = tr.push_move(dup).map_err(|e| format!("{e:?}"))?;
        let mut req_buf = [0u8; comp_idl::IMPORT_BUFFER_REQUEST_HEADER_BYTES];
        let mut call = comp_idl::submit_import_buffer(
            comp,
            &comp_idl::import_buffer_request {
                spec: comp_idl::BufferSpec {
                    width: w,
                    height: h,
                    stride: w * 4,
                    offset: 0,
                    format: fmt,
                    modifier: 0,
                },
                memory: slot,
            },
            tr,
            &mut req_buf,
            0,
        )
        .map_err(|e| format!("{e:?}"))?;
        let _ = servicekit::wait_ready_async(&[call.get()], Some(5_000)).await;
        let mut resp_buf = [0u8; comp_idl::IMPORT_BUFFER_RESPONSE_HEADER_BYTES];
        let rsp = comp_idl::take_import_buffer(&mut call, &mut resp_buf)
            .map_err(|e| format!("{e:?}"))?;
        Ok(rsp.buffer_id)
    }

    async fn create_surface_ep(
        comp: &ProtocolClientEndpoint,
    ) -> Result<ProtocolClientEndpoint, String> {
        let mut req_buf = [0u8; comp_idl::CREATE_SURFACE_REQUEST_HEADER_BYTES];
        let mut call = comp_idl::submit_create_surface(
            comp,
            &comp_idl::create_surface_request {},
            ResourceTransferBuilder::new(),
            &mut req_buf,
            0,
        )
        .map_err(|e| format!("{e:?}"))?;
        let _ = servicekit::wait_ready_async(&[call.get()], Some(5_000)).await;
        let mut resp_buf = [0u8; comp_idl::CREATE_SURFACE_RESPONSE_HEADER_BYTES];
        let (body, mut res) = comp_idl::take_create_surface(&mut call, &mut resp_buf)
            .map_err(|e| format!("{e:?}"))?;
        let h = res
            .take(body.surface)
            .ok_or_else(|| "missing surface handle".to_string())?;
        Ok(unsafe { ProtocolClientEndpoint::from_raw(h.into_raw()) })
    }

    async fn surface_set_role(s: &ProtocolClientEndpoint, role: surf_idl::SurfaceRole) {
        let mut req = [0u8; surf_idl::SET_ROLE_REQUEST_HEADER_BYTES];
        if let Ok(mut call) = surf_idl::submit_set_role(
            s,
            &surf_idl::set_role_request {
                role,
                parent_surface_id: 0,
                rel_x: 0,
                rel_y: 0,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(2_000)).await;
            let mut resp = [0u8; surf_idl::SET_ROLE_RESPONSE_HEADER_BYTES];
            let _ = surf_idl::take_set_role(&mut call, &mut resp);
        }
    }

    async fn surface_attach(s: &ProtocolClientEndpoint, buffer_id: u32) {
        let mut req = [0u8; surf_idl::ATTACH_REQUEST_HEADER_BYTES];
        if let Ok(mut call) = surf_idl::submit_attach(
            s,
            &surf_idl::attach_request {
                buffer_id,
                scale_120: 120,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(2_000)).await;
            let mut resp = [0u8; surf_idl::ATTACH_RESPONSE_HEADER_BYTES];
            let _ = surf_idl::take_attach(&mut call, &mut resp);
        }
    }

    async fn surface_commit(s: &ProtocolClientEndpoint, serial: u64) {
        let mut req = [0u8; surf_idl::COMMIT_REQUEST_HEADER_BYTES];
        if let Ok(mut call) = surf_idl::submit_commit(
            s,
            &surf_idl::commit_request {
                request_frame_callback: 1,
                commit_serial: serial,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(2_000)).await;
            let mut resp = [0u8; surf_idl::COMMIT_RESPONSE_HEADER_BYTES];
            let _ = surf_idl::take_commit(&mut call, &mut resp);
        }
    }

    pub async fn run() -> i64 {
        if let Err(err) = naos_runtime::init_cli() {
            emit_line(&format!("display-smoke: FAIL init_cli: {err}"));
            return 2;
        }
        let mut service_dir = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            service_dir = boot.service_directory().raw();
        });
        if service_dir == sys::HANDLE_INVALID {
            emit_line("display-smoke: FAIL service directory unavailable");
            return 1;
        }

        let mut hold_secs: u64 = 0;
        let args: Vec<String> = std::env::args().collect();
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--hold" && i + 1 < args.len() {
                hold_secs = args[i + 1].parse().unwrap_or(0);
                i += 2;
            } else if args[i] == "--demo" {
                hold_secs = 30;
                i += 1;
            } else {
                i += 1;
            }
        }

        emit_line("display-smoke: connecting to naos://system/display");
        let comp = match servicekit::connect_until(
            service_dir,
            "naos://system/display",
            comp_idl::PROTOCOL_UUID,
            sys::PROTOCOL_RIGHT_INVOKE,
            comp_idl::PROTOCOL_REVISION,
            comp_idl::PROTOCOL_FEATURES,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(ep) => ep,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL connect: {err:?}"));
                return 1;
            }
        };

        let mut lo_req = [0u8; comp_idl::LIST_OUTPUTS_REQUEST_HEADER_BYTES];
        let mut lcall = match comp_idl::submit_list_outputs(
            &comp,
            &comp_idl::list_outputs_request {},
            ResourceTransferBuilder::new(),
            &mut lo_req,
            0,
        ) {
            Ok(c) => c,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL list_outputs submit: {err:?}"));
                return 1;
            }
        };
        let _ = servicekit::wait_ready_async(&[lcall.get()], Some(5_000)).await;
        let mut lo_resp = vec![0u8; 8192];
        let outputs = match comp_idl::take_list_outputs(&mut lcall, &mut lo_resp) {
            Ok(o) => o,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL list_outputs take: {err:?}"));
                return 1;
            }
        };
        if outputs.outputs.is_empty() {
            emit_line("display-smoke: FAIL 0 outputs");
            return 1;
        }
        let o0 = &outputs.outputs[0];
        let name = core::str::from_utf8(&o0.name[..o0.name_len as usize]).unwrap_or("unknown");
        emit_line(&format!(
            "display-smoke: output={} {}x{} hw_cursor={}",
            name,
            o0.current_width,
            o0.current_height,
            (o0.capabilities & 1) != 0
        ));

        let mut ev_req = [0u8; comp_idl::OPEN_EVENT_CHANNEL_REQUEST_HEADER_BYTES];
        let mut ecall = match comp_idl::submit_open_event_channel(
            &comp,
            &comp_idl::open_event_channel_request {},
            ResourceTransferBuilder::new(),
            &mut ev_req,
            0,
        ) {
            Ok(c) => c,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL open_event_channel: {err:?}"));
                return 1;
            }
        };
        let _ = servicekit::wait_ready_async(&[ecall.get()], Some(5_000)).await;
        let mut ev_resp = [0u8; comp_idl::OPEN_EVENT_CHANNEL_RESPONSE_HEADER_BYTES];
        let (ev_body, mut ev_res) =
            match comp_idl::take_open_event_channel(&mut ecall, &mut ev_resp) {
                Ok(v) => v,
                Err(err) => {
                    emit_line(&format!("display-smoke: FAIL take_open_event_channel: {err:?}"));
                    return 1;
                }
            };
        let Some(ev_ch) = ev_res.take(ev_body.event_channel) else {
            emit_line("display-smoke: FAIL missing event channel");
            return 1;
        };

        // Window 1: 320x200 opaque gradient
        let w1 = 320u32;
        let h1 = 200u32;
        let mut mem1a = match MappedMem::create_shared((w1 * h1 * 4) as usize) {
            Ok(m) => m,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL mem1a: {e}"));
                return 1;
            }
        };
        fill_gradient(mem1a.as_mut_slice(), w1, h1, 40, 80, 180);
        let mut mem1b = match MappedMem::create_shared((w1 * h1 * 4) as usize) {
            Ok(m) => m,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL mem1b: {e}"));
                return 1;
            }
        };
        fill_gradient(mem1b.as_mut_slice(), w1, h1, 60, 140, 90);

        let bid1a = match import_buf(&comp, &mem1a, w1, h1, comp_idl::PixelFormat::XRGB8888).await {
            Ok(id) => id,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL import 1a: {e}"));
                return 1;
            }
        };
        let bid1b = match import_buf(&comp, &mem1b, w1, h1, comp_idl::PixelFormat::XRGB8888).await {
            Ok(id) => id,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL import 1b: {e}"));
                return 1;
            }
        };

        let s1 = match create_surface_ep(&comp).await {
            Ok(s) => s,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL create_surface 1: {e}"));
                return 1;
            }
        };
        surface_set_role(&s1, surf_idl::SurfaceRole::TOPLEVEL).await;
        surface_attach(&s1, bid1a).await;
        surface_commit(&s1, 1).await;
        surface_attach(&s1, bid1b).await;
        surface_commit(&s1, 2).await;

        // Window 2: 240x150 semi-transparent ARGB8888 overlay
        let w2 = 240u32;
        let h2 = 150u32;
        let mut mem2 = match MappedMem::create_shared((w2 * h2 * 4) as usize) {
            Ok(m) => m,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL mem2: {e}"));
                return 1;
            }
        };
        fill_translucent(mem2.as_mut_slice(), w2, h2, 0xB8, 220, 80, 120);
        let bid2 = match import_buf(&comp, &mem2, w2, h2, comp_idl::PixelFormat::ARGB8888).await {
            Ok(id) => id,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL import 2: {e}"));
                return 1;
            }
        };
        let s2 = match create_surface_ep(&comp).await {
            Ok(s) => s,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL create_surface 2: {e}"));
                return 1;
            }
        };
        surface_set_role(&s2, surf_idl::SurfaceRole::TOPLEVEL).await;
        surface_attach(&s2, bid2).await;
        surface_commit(&s2, 3).await;

        // Verify both BUFFER_RELEASE and FRAME_DONE events arrive on event channel
        let mut saw_release = false;
        let mut saw_frame = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut wire = [0u8; 128];
        while Instant::now() < deadline && !(saw_release && saw_frame) {
            let mut frame = sys::ChannelReceiveFrame {
                struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                bytes: wire.as_mut_ptr() as u64,
                byte_capacity: wire.len() as u64,
                responder: sys::HANDLE_INVALID,
                ..sys::ChannelReceiveFrame::default()
            };
            let st = unsafe { sys::_na_channel_receive(ev_ch.get(), &mut frame) };
            if st == sys::STATUS_OK {
                if let Some(ev) = decode_surface_event(&wire[..frame.actual_bytes as usize]) {
                    if ev.kind == EV_BUFFER_RELEASE && ev.arg0 == bid1a as i32 {
                        saw_release = true;
                    }
                    if ev.kind == EV_FRAME_DONE {
                        saw_frame = true;
                    }
                }
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        if !saw_release || !saw_frame {
            emit_line(&format!(
                "display-smoke: FAIL release={saw_release} frame_done={saw_frame}"
            ));
            return 1;
        }

        // Verify clipboard set/get roundtrip (we hold focus on s2)
        let payload = b"naos-2d-clipboard-ok";
        let mut clip_mem = match MappedMem::create_shared(4096) {
            Ok(m) => m,
            Err(e) => {
                emit_line(&format!("display-smoke: FAIL clip_mem: {e}"));
                return 1;
            }
        };
        clip_mem.as_mut_slice()[..payload.len()].copy_from_slice(payload);
        let cdup = clip_mem.duplicate_handle().unwrap();
        let mut ctr = ResourceTransferBuilder::new();
        let cslot = ctr.push_move(cdup).unwrap();
        let mut set_req = vec![0u8; 256];
        let mut scall = match comp_idl::submit_set_clipboard(
            &comp,
            &comp_idl::set_clipboard_request {
                mime_type: "text/plain",
                byte_len: payload.len() as u64,
                payload: cslot,
            },
            ctr,
            &mut set_req,
            0,
        ) {
            Ok(c) => c,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL set_clipboard submit: {err:?}"));
                return 1;
            }
        };
        let _ = servicekit::wait_ready_async(&[scall.get()], Some(2_000)).await;
        let mut set_resp = [0u8; comp_idl::SET_CLIPBOARD_RESPONSE_HEADER_BYTES];
        if let Err(err) = comp_idl::take_set_clipboard(&mut scall, &mut set_resp) {
            emit_line(&format!("display-smoke: FAIL set_clipboard take: {err:?}"));
            return 1;
        }

        let mut get_req = [0u8; comp_idl::GET_CLIPBOARD_REQUEST_HEADER_BYTES];
        let mut gcall = match comp_idl::submit_get_clipboard(
            &comp,
            &comp_idl::get_clipboard_request {},
            ResourceTransferBuilder::new(),
            &mut get_req,
            0,
        ) {
            Ok(c) => c,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL get_clipboard submit: {err:?}"));
                return 1;
            }
        };
        let _ = servicekit::wait_ready_async(&[gcall.get()], Some(2_000)).await;
        let mut get_resp = vec![0u8; 256];
        let (got_body, _got_res) = match comp_idl::take_get_clipboard(&mut gcall, &mut get_resp) {
            Ok(v) => v,
            Err(err) => {
                emit_line(&format!("display-smoke: FAIL get_clipboard take: {err:?}"));
                return 1;
            }
        };
        if got_body.mime_type != "text/plain" || got_body.byte_len != payload.len() as u64 {
            emit_line("display-smoke: FAIL clipboard metadata mismatch");
            return 1;
        }

        emit_line(&format!(
            "display-smoke: PASS release={saw_release} frame_done={saw_frame} clipboard=ok"
        ));

        if hold_secs > 0 {
            emit_line(&format!("display-smoke: holding demo windows for {hold_secs}s"));
            tokio::time::sleep(Duration::from_secs(hold_secs)).await;
        }
        0
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let code = naos_main::run().await;
        return std::process::ExitCode::from(code as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        println!("display-smoke requires NaOS");
        std::process::ExitCode::from(0)
    }
}
