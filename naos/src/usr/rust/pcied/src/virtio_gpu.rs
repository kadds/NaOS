//! Asynchronous modern VirtIO-GPU 2D driver (`DisplayDevice`, PCI 0x1AF4:0x1050).
//! Implements 2D scanout (`controlq`) and hardware cursor (`cursorq`) with IOMMU-isolated DMA.

use naos_idl::display_device as disp_idl;

pub const GPU_URI: &str = "naos://service/pci/gpu";

pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;

pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
pub const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 68;

pub const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;
pub const CTRL_HDR_SIZE: usize = 24;
pub const RESP_DISPLAY_INFO_SIZE: usize = CTRL_HDR_SIZE + VIRTIO_GPU_MAX_SCANOUTS * 24;

pub const CAP_HW_CURSOR: u32 = 1 << 0;
pub const CAP_MODESET: u32 = 1 << 2;

pub const EVENT_KIND_PAGE_FLIP_DONE: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayScanoutInfo {
    pub rect: GpuRect,
    pub enabled: bool,
    pub flags: u32,
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

pub fn encode_ctrl_header(cmd_type: u32, fence_id: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(CTRL_HDR_SIZE);
    push_u32(&mut out, cmd_type);
    push_u32(&mut out, if fence_id != 0 { 1 } else { 0 });
    push_u64(&mut out, fence_id);
    push_u32(&mut out, 0); // ctx_id
    push_u32(&mut out, 0); // padding
    out
}

pub fn decode_resp_type(buf: &[u8]) -> Option<u32> {
    read_u32(buf, 0)
}

pub fn decode_display_info(buf: &[u8]) -> Option<Vec<DisplayScanoutInfo>> {
    if buf.len() < RESP_DISPLAY_INFO_SIZE {
        return None;
    }
    if decode_resp_type(buf)? != VIRTIO_GPU_RESP_OK_DISPLAY_INFO {
        return None;
    }
    let mut out = Vec::with_capacity(VIRTIO_GPU_MAX_SCANOUTS);
    for i in 0..VIRTIO_GPU_MAX_SCANOUTS {
        let base = CTRL_HDR_SIZE + i * 24;
        let x = read_u32(buf, base)?;
        let y = read_u32(buf, base + 4)?;
        let width = read_u32(buf, base + 8)?;
        let height = read_u32(buf, base + 12)?;
        let enabled = read_u32(buf, base + 16)? != 0;
        let flags = read_u32(buf, base + 20)?;
        out.push(DisplayScanoutInfo {
            rect: GpuRect {
                x,
                y,
                width,
                height,
            },
            enabled,
            flags,
        });
    }
    Some(out)
}

pub fn encode_resource_create_2d(
    resource_id: u32,
    format: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, 0);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, format);
    push_u32(&mut out, width);
    push_u32(&mut out, height);
    out
}

pub fn encode_resource_unref(resource_id: u32) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_RESOURCE_UNREF, 0);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, 0);
    out
}

pub fn encode_resource_attach_backing(resource_id: u32, iova: u64, length: u32) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, 0);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, 1); // nr_entries = 1 (contiguous IOVA in DMA domain)
    push_u64(&mut out, iova);
    push_u32(&mut out, length);
    push_u32(&mut out, 0);
    out
}

pub fn encode_resource_detach_backing(resource_id: u32) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING, 0);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, 0);
    out
}

pub fn encode_set_scanout(scanout_id: u32, resource_id: u32, rect: GpuRect) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_SET_SCANOUT, 0);
    push_u32(&mut out, rect.x);
    push_u32(&mut out, rect.y);
    push_u32(&mut out, rect.width);
    push_u32(&mut out, rect.height);
    push_u32(&mut out, scanout_id);
    push_u32(&mut out, resource_id);
    out
}

pub fn encode_transfer_to_host_2d(resource_id: u32, rect: GpuRect, offset: u64) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, 0);
    push_u32(&mut out, rect.x);
    push_u32(&mut out, rect.y);
    push_u32(&mut out, rect.width);
    push_u32(&mut out, rect.height);
    push_u64(&mut out, offset);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, 0);
    out
}

pub fn encode_resource_flush(resource_id: u32, rect: GpuRect) -> Vec<u8> {
    let mut out = encode_ctrl_header(VIRTIO_GPU_CMD_RESOURCE_FLUSH, 0);
    push_u32(&mut out, rect.x);
    push_u32(&mut out, rect.y);
    push_u32(&mut out, rect.width);
    push_u32(&mut out, rect.height);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, 0);
    out
}

pub fn encode_cursor_cmd(
    is_move: bool,
    scanout_id: u32,
    x: u32,
    y: u32,
    resource_id: u32,
    hot_x: u32,
    hot_y: u32,
) -> Vec<u8> {
    let cmd = if is_move {
        VIRTIO_GPU_CMD_MOVE_CURSOR
    } else {
        VIRTIO_GPU_CMD_UPDATE_CURSOR
    };
    let mut out = encode_ctrl_header(cmd, 0);
    push_u32(&mut out, scanout_id);
    push_u32(&mut out, x);
    push_u32(&mut out, y);
    push_u32(&mut out, 0);
    push_u32(&mut out, resource_id);
    push_u32(&mut out, hot_x);
    push_u32(&mut out, hot_y);
    push_u32(&mut out, 0);
    out
}

pub fn pixel_format_to_virtio(format: disp_idl::PixelFormat) -> Option<u32> {
    match format {
        disp_idl::PixelFormat::XRGB8888 => Some(VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM),
        disp_idl::PixelFormat::ARGB8888 => Some(VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM),
        disp_idl::PixelFormat::XBGR8888 => Some(VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM),
        disp_idl::PixelFormat::ABGR8888 => Some(VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM),
        _ => None,
    }
}

pub fn clamp_damage_rects(
    damage: &[disp_idl::DisplayRect],
    width: u32,
    height: u32,
) -> Vec<GpuRect> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    if damage.is_empty() {
        return vec![GpuRect {
            x: 0,
            y: 0,
            width,
            height,
        }];
    }
    let mut out = Vec::with_capacity(damage.len());
    for rect in damage {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let x0 = rect.x.max(0) as u64;
        let y0 = rect.y.max(0) as u64;
        let x1 = (rect.x as i64 + rect.width as i64).clamp(0, width as i64) as u64;
        let y1 = (rect.y as i64 + rect.height as i64).clamp(0, height as i64) as u64;
        if x1 > x0 && y1 > y0 {
            out.push(GpuRect {
                x: x0 as u32,
                y: y0 as u32,
                width: (x1 - x0) as u32,
                height: (y1 - y0) as u32,
            });
        }
    }
    if out.is_empty() {
        out.push(GpuRect {
            x: 0,
            y: 0,
            width,
            height,
        });
    }
    out
}

pub fn standard_modes(current_w: u32, current_h: u32) -> Vec<disp_idl::DisplayMode> {
    let presets: &[(u32, u32)] = &[
        (640, 480),
        (800, 600),
        (1024, 768),
        (1280, 720),
        (1280, 800),
        (1920, 1080),
    ];
    let mut modes = Vec::new();
    let mut seen_current = false;
    for (idx, &(w, h)) in presets.iter().enumerate() {
        let is_cur = w == current_w && h == current_h;
        if is_cur {
            seen_current = true;
        }
        modes.push(disp_idl::DisplayMode {
            mode_id: (idx + 1) as u32,
            width: w,
            height: h,
            refresh_mhz: 60_000,
            flags: if is_cur { 0b11 } else { 0 },
        });
    }
    if !seen_current && current_w > 0 && current_h > 0 {
        modes.insert(
            0,
            disp_idl::DisplayMode {
                mode_id: 0,
                width: current_w,
                height: current_h,
                refresh_mhz: 60_000,
                flags: 0b11,
            },
        );
    }
    modes
}

#[cfg(target_os = "naos")]
mod naos_driver {
    use super::*;
    use crate::virtio_dma::{DmaDirection, DmaRegion};
    use crate::virtio_session::{DeviceQueue, Session};
    use naos_idl::{
        OwnedHandle, ResourceSlot, ResourceTransferBuilder, display_device as disp_idl,
        transport::{RpcMethodReply, RpcOutcome},
    };
    use servicekit::{
        Channel, Context,
        server::{EndpointResource, Request, ServeHandler, Server},
        sys,
    };
    use std::collections::BTreeMap;
    use tokio::{
        sync::{mpsc, oneshot},
        time::{Duration, Instant},
    };
    use virtio_drivers::queue::mapped::Segment;

    const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
    const QUEUE_DEPTH: u16 = 16;
    const CONTROLQ_INDEX: u16 = 0;
    const CURSORQ_INDEX: u16 = 1;
    const MAX_SCANOUT_BUFFERS: usize = 16;
    const MAX_DIMENSION: u32 = 4096;
    const CURSOR_DIM: u32 = 64;
    const CURSOR_BYTES: usize = (CURSOR_DIM * CURSOR_DIM * 4) as usize;
    const RESOURCE_ID_CURSOR: u32 = 1;
    const IOVA_SCANOUT_BASE: u64 = 0x1020_0000;
    const IOVA_CURSOR_BASE: u64 = 0x1010_0000;

    const EINVAL: i64 = -22;
    const ENOENT: i64 = -2;
    const EBUSY: i64 = -16;
    const ENOMEM: i64 = -12;
    const EIO: i64 = -5;

    fn failure(protocol_error: i64) -> RpcOutcome {
        RpcOutcome {
            execution: 0,
            reason: 0,
            protocol_error,
        }
    }

    fn monotonic_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }

    struct MappedReadOnlyMem {
        _handle: OwnedHandle,
        ptr: *const u8,
        len: usize,
    }

    unsafe impl Send for MappedReadOnlyMem {}

    impl MappedReadOnlyMem {
        fn map(handle: OwnedHandle, len: usize) -> Option<Self> {
            let map_len = len.next_multiple_of(PAGE);
            let mut frame = sys::MemoryMapFrame {
                struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
                flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED,
                hint: 0,
                object: handle.get(),
                pager: sys::HANDLE_INVALID,
                offset: 0,
                length: map_len as u64,
                address: 0,
                data_offset: 0,
                reserved0: 0,
                reserved1: 0,
            };
            if unsafe { sys::_na_memory_map(&mut frame) } != sys::STATUS_OK {
                return None;
            }
            Some(Self {
                _handle: handle,
                ptr: frame.address as *const u8,
                len: map_len,
            })
        }

        fn as_slice(&self) -> &[u8] {
            unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    impl Drop for MappedReadOnlyMem {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.len != 0 {
                let mut frame = sys::MemoryUnmapFrame {
                    struct_size: core::mem::size_of::<sys::MemoryUnmapFrame>() as u32,
                    flags: 0,
                    address: self.ptr as u64,
                    length: self.len as u64,
                    reserved0: 0,
                    reserved1: 0,
                };
                unsafe {
                    let _ = sys::_na_memory_unmap(&mut frame);
                }
            }
        }
    }

    struct ImportedBuffer {
        spec: disp_idl::BufferSpec,
        mem: MappedReadOnlyMem,
    }

    enum GpuCommand {
        ListOutputs {
            reply: oneshot::Sender<Result<Vec<disp_idl::DisplayOutputInfo>, i64>>,
        },
        ListModes {
            output_id: u32,
            reply: oneshot::Sender<Result<Vec<disp_idl::DisplayMode>, i64>>,
        },
        SubscribeEvents {
            reply: oneshot::Sender<Result<EndpointResource, i64>>,
        },
        ImportBuffer {
            spec: disp_idl::BufferSpec,
            handle: OwnedHandle,
            reply: oneshot::Sender<Result<u32, i64>>,
        },
        DestroyBuffer {
            buffer_id: u32,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        SetMode {
            output_id: u32,
            width: u32,
            height: u32,
            refresh_mhz: u32,
            reply: oneshot::Sender<Result<disp_idl::DisplayMode, i64>>,
        },
        CommitFrame {
            output_id: u32,
            buffer_id: u32,
            flip_token: u64,
            damage: Vec<disp_idl::DisplayRect>,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        SetCursor {
            output_id: u32,
            visible: bool,
            width: u32,
            height: u32,
            hotspot_x: i32,
            hotspot_y: i32,
            image: Option<OwnedHandle>,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        MoveCursor {
            output_id: u32,
            x: i32,
            y: i32,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        SetActive {
            active: bool,
            reply: oneshot::Sender<Result<(), i64>>,
        },
    }

    struct GpuClient {
        sender: mpsc::Sender<GpuCommand>,
    }

    impl ServeHandler for GpuClient {
        async fn handle(&mut self, server: &mut Server, mut request: Request) {
            let payload = request.payload.clone();
            let resources = request.resources.clone();
            let rpc = naos_idl::transport::RpcRequest {
                protocol_uuid: request.protocol_uuid,
                revision: request.revision,
                method_id: request.method_id,
                request_id: request.request_id,
                target: request.target,
                payload: &payload,
                resources: &resources,
                bulk: &[],
            };
            let result = disp_idl::dispatch_servicekit(&rpc, &mut request, self).await;
            if let Err(error) = server.respond_dispatch(request, result).await {
                log::debug!("virtio-gpu client closed: {error:?}");
            }
        }
    }

    impl disp_idl::DisplayDeviceServiceKitHandler<Request> for GpuClient {
        type Resource = EndpointResource;

        async fn list_outputs<'s>(
            &'s mut self,
            _request: &mut Request,
            _value: disp_idl::list_outputs_request,
        ) -> Result<RpcMethodReply<disp_idl::list_outputs_response, Self::Resource>, RpcOutcome>
        {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::ListOutputs { reply })
                .await
                .map_err(|_| failure(EIO))?;
            let outputs = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::list_outputs_response {
                outputs,
            }))
        }

        async fn list_modes<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::list_modes_request,
        ) -> Result<RpcMethodReply<disp_idl::list_modes_response, Self::Resource>, RpcOutcome>
        {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::ListModes {
                    output_id: value.output_id,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let modes = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::list_modes_response { modes }))
        }

        async fn subscribe_events<'s>(
            &'s mut self,
            _request: &mut Request,
            _value: disp_idl::subscribe_events_request,
        ) -> Result<RpcMethodReply<disp_idl::subscribe_events_response, Self::Resource>, RpcOutcome>
        {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::SubscribeEvents { reply })
                .await
                .map_err(|_| failure(EIO))?;
            let event_channel = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            let mut reply = RpcMethodReply::new(disp_idl::subscribe_events_response {
                event_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            });
            reply.resources.push(event_channel);
            Ok(reply)
        }

        async fn import_scanout_buffer<'s>(
            &'s mut self,
            request: &mut Request,
            value: disp_idl::import_scanout_buffer_request,
        ) -> Result<
            RpcMethodReply<disp_idl::import_scanout_buffer_response, Self::Resource>,
            RpcOutcome,
        > {
            let handle = request
                .take_resource(value.memory)
                .ok_or_else(|| failure(EINVAL))?;
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::ImportBuffer {
                    spec: value.spec,
                    handle,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let buffer_id = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(
                disp_idl::import_scanout_buffer_response { buffer_id },
            ))
        }

        async fn destroy_scanout_buffer<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::destroy_scanout_buffer_request,
        ) -> Result<RpcMethodReply<disp_idl::destroy_scanout_buffer_response, Self::Resource>, RpcOutcome> {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::DestroyBuffer {
                    buffer_id: value.buffer_id,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::destroy_scanout_buffer_response {}))
        }

        async fn set_mode<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::set_mode_request,
        ) -> Result<RpcMethodReply<disp_idl::set_mode_response, Self::Resource>, RpcOutcome>
        {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::SetMode {
                    output_id: value.output_id,
                    width: value.width,
                    height: value.height,
                    refresh_mhz: value.refresh_mhz,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let applied = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::set_mode_response { applied }))
        }

        async fn commit_frame<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::commit_frame_request,
        ) -> Result<RpcMethodReply<disp_idl::commit_frame_response, Self::Resource>, RpcOutcome> {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::CommitFrame {
                    output_id: value.output_id,
                    buffer_id: value.buffer_id,
                    flip_token: value.flip_token,
                    damage: value.damage,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::commit_frame_response {}))
        }

        async fn set_cursor<'s>(
            &'s mut self,
            request: &mut Request,
            value: disp_idl::set_cursor_request,
        ) -> Result<RpcMethodReply<disp_idl::set_cursor_response, Self::Resource>, RpcOutcome> {
            let image = request.take_resource(value.image);
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::SetCursor {
                    output_id: value.output_id,
                    visible: value.visible != 0,
                    width: value.width,
                    height: value.height,
                    hotspot_x: value.hotspot_x,
                    hotspot_y: value.hotspot_y,
                    image,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::set_cursor_response {}))
        }

        async fn move_cursor<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::move_cursor_request,
        ) -> Result<RpcMethodReply<disp_idl::move_cursor_response, Self::Resource>, RpcOutcome> {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::MoveCursor {
                    output_id: value.output_id,
                    x: value.x,
                    y: value.y,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::move_cursor_response {}))
        }

        async fn set_active<'s>(
            &'s mut self,
            _request: &mut Request,
            value: disp_idl::set_active_request,
        ) -> Result<RpcMethodReply<disp_idl::set_active_response, Self::Resource>, RpcOutcome> {
            let (reply, rx) = oneshot::channel();
            self.sender
                .send(GpuCommand::SetActive {
                    active: value.active != 0,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(disp_idl::set_active_response {}))
        }
    }

    struct GpuDeviceState {
        controlq: DeviceQueue,
        cursorq: DeviceQueue,
        ctrl_req_dma: DmaRegion,
        ctrl_rsp_dma: DmaRegion,
        cursor_req_dma: DmaRegion,
        cursor_backing_dma: DmaRegion,
        cursor_resource_created: bool,
        cursor_visible: bool,
        cursor_x: u32,
        cursor_y: u32,
        cursor_hot_x: u32,
        cursor_hot_y: u32,
        scanout_width: u32,
        scanout_height: u32,
        scanout_resource_id: u32,
        next_resource_id: u32,
        scanout_dma: Option<DmaRegion>,
        active: bool,
        buffers: BTreeMap<u32, ImportedBuffer>,
        next_buffer_id: u32,
        event_producer: Option<Channel>,
    }

    impl GpuDeviceState {
        async fn send_control(
            &mut self,
            session: &mut Session,
            req: &[u8],
            rsp_len: usize,
        ) -> Result<Vec<u8>, String> {
            if !session.transport.running() {
                return Err("virtio-gpu requires reset".into());
            }
            if req.len() > self.ctrl_req_dma.size() || rsp_len > self.ctrl_rsp_dma.size() {
                return Err("virtio-gpu control buffer overflow".into());
            }
            self.ctrl_req_dma.as_mut_slice()[..req.len()].copy_from_slice(req);
            self.ctrl_rsp_dma.as_mut_slice()[..rsp_len].fill(0);
            let segments = [
                Segment {
                    iova: self.ctrl_req_dma.iova(),
                    len: req.len() as u32,
                    writable: false,
                },
                Segment {
                    iova: self.ctrl_rsp_dma.iova(),
                    len: rsp_len as u32,
                    writable: true,
                },
            ];
            let submitted_head = unsafe { self.controlq.ring.submit(&segments) }
                .map_err(|e| format!("controlq submit: {e:?}"))?;
            self.controlq
                .kick(&mut session.transport)
                .map_err(|e| format!("controlq kick: {e:?}"))?;

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut done = false;
                while self
                    .controlq
                    .ring
                    .complete(&mut |head, _n| {
                        if head == submitted_head {
                            done = true;
                        }
                        true
                    })
                    .map_err(|e| format!("controlq complete: {e:?}"))?
                {
                    if session.take_dma_faults_if_ready().await? {
                        return Err("virtio-gpu DMA fault".into());
                    }
                    if done {
                        let mut out = vec![0u8; rsp_len];
                        self.ctrl_rsp_dma
                            .read_volatile_into(0, &mut out)
                            .map_err(|e| format!("controlq read rsp: {e:?}"))?;
                        return Ok(out);
                    }
                }
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err("virtio-gpu controlq timeout".into());
                    }
                    event = session.wait() => {
                        session.acknowledge(event).await?;
                    }
                }
            }
        }

        async fn send_control_nodata(
            &mut self,
            session: &mut Session,
            req: &[u8],
        ) -> Result<(), String> {
            let rsp = self.send_control(session, req, CTRL_HDR_SIZE).await?;
            let rsp_type = decode_resp_type(&rsp).unwrap_or(0);
            if rsp_type != VIRTIO_GPU_RESP_OK_NODATA {
                return Err(format!("virtio-gpu error response {rsp_type:#x}"));
            }
            Ok(())
        }

        async fn send_cursor(&mut self, session: &mut Session, req: &[u8]) -> Result<(), String> {
            if !session.transport.running() {
                return Err("virtio-gpu requires reset".into());
            }
            if req.len() > self.cursor_req_dma.size() {
                return Err("virtio-gpu cursor buffer overflow".into());
            }
            self.cursor_req_dma.as_mut_slice()[..req.len()].copy_from_slice(req);
            let segments = [Segment {
                iova: self.cursor_req_dma.iova(),
                len: req.len() as u32,
                writable: false,
            }];
            let submitted_head = unsafe { self.cursorq.ring.submit(&segments) }
                .map_err(|e| format!("cursorq submit: {e:?}"))?;
            self.cursorq
                .kick(&mut session.transport)
                .map_err(|e| format!("cursorq kick: {e:?}"))?;

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let mut done = false;
                while self
                    .cursorq
                    .ring
                    .complete(&mut |head, _n| {
                        if head == submitted_head {
                            done = true;
                        }
                        true
                    })
                    .map_err(|e| format!("cursorq complete: {e:?}"))?
                {
                    if session.take_dma_faults_if_ready().await? {
                        return Err("virtio-gpu cursor DMA fault".into());
                    }
                    if done {
                        return Ok(());
                    }
                }
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err("virtio-gpu cursorq timeout".into());
                    }
                    event = session.wait() => {
                        session.acknowledge(event).await?;
                    }
                }
            }
        }

        async fn setup_scanout(
            &mut self,
            session: &mut Session,
            width: u32,
            height: u32,
        ) -> Result<(), String> {
            if self.scanout_resource_id != 0 {
                let old_id = self.scanout_resource_id;
                let _ = self
                    .send_control_nodata(
                        session,
                        &encode_set_scanout(
                            0,
                            0,
                            GpuRect {
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            },
                        ),
                    )
                    .await;
                let _ = self
                    .send_control_nodata(session, &encode_resource_detach_backing(old_id))
                    .await;
                let _ = self
                    .send_control_nodata(session, &encode_resource_unref(old_id))
                    .await;
                self.scanout_resource_id = 0;
                self.scanout_dma = None;
            }

            let byte_size = (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| "scanout size overflow".to_string())?;
            let aligned_size = byte_size.next_multiple_of(PAGE);
            let dma = DmaRegion::create(
                &session.dma_domain,
                IOVA_SCANOUT_BASE,
                aligned_size,
                DmaDirection::DeviceReads,
            )
            .await
            .map_err(|e| format!("allocate scanout DMA: {e:?}"))?;

            let res_id = self.next_resource_id;
            self.next_resource_id = self.next_resource_id.wrapping_add(1).max(2);

            self.send_control_nodata(
                session,
                &encode_resource_create_2d(res_id, VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM, width, height),
            )
            .await?;
            self.send_control_nodata(
                session,
                &encode_resource_attach_backing(res_id, dma.iova(), byte_size as u32),
            )
            .await?;
            let rect = GpuRect {
                x: 0,
                y: 0,
                width,
                height,
            };
            self.send_control_nodata(session, &encode_set_scanout(0, res_id, rect))
                .await?;
            self.send_control_nodata(session, &encode_transfer_to_host_2d(res_id, rect, 0))
                .await?;
            self.send_control_nodata(session, &encode_resource_flush(res_id, rect))
                .await?;

            self.scanout_width = width;
            self.scanout_height = height;
            self.scanout_resource_id = res_id;
            self.scanout_dma = Some(dma);
            Ok(())
        }

        fn emit_event(&mut self, event: disp_idl::DisplayDeviceEvent) {
            let Some(producer) = self.event_producer.as_ref() else {
                return;
            };
            let mut bytes = [0u8; 24];
            bytes[0..4].copy_from_slice(&event.kind.to_le_bytes());
            bytes[4..8].copy_from_slice(&event.output_id.to_le_bytes());
            bytes[8..16].copy_from_slice(&event.seq.to_le_bytes());
            bytes[16..24].copy_from_slice(&event.timestamp_ns.to_le_bytes());
            if producer.send(&bytes, ResourceTransferBuilder::new()).is_err() {
                self.event_producer = None;
            }
        }
    }

    pub async fn serve(context: Context, session: &mut Session) -> Result<(), String> {
        let controlq = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            CONTROLQ_INDEX,
            QUEUE_DEPTH,
            0x1000_0000,
            0x1000_2000,
        )
        .await?;
        let cursorq = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            CURSORQ_INDEX,
            QUEUE_DEPTH,
            0x1000_4000,
            0x1000_6000,
        )
        .await?;
        let ctrl_req_dma = DmaRegion::create(
            &session.dma_domain,
            0x1000_8000,
            PAGE,
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|e| format!("map ctrl req DMA: {e:?}"))?;
        let ctrl_rsp_dma = DmaRegion::create(
            &session.dma_domain,
            0x1000_9000,
            PAGE,
            DmaDirection::DeviceWrites,
        )
        .await
        .map_err(|e| format!("map ctrl rsp DMA: {e:?}"))?;
        let cursor_req_dma = DmaRegion::create(
            &session.dma_domain,
            0x1000_A000,
            PAGE,
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|e| format!("map cursor req DMA: {e:?}"))?;
        let cursor_backing_dma = DmaRegion::create(
            &session.dma_domain,
            IOVA_CURSOR_BASE,
            CURSOR_BYTES.next_multiple_of(PAGE),
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|e| format!("map cursor image DMA: {e:?}"))?;

        session.enable().await?;

        let mut state = GpuDeviceState {
            controlq,
            cursorq,
            ctrl_req_dma,
            ctrl_rsp_dma,
            cursor_req_dma,
            cursor_backing_dma,
            cursor_resource_created: false,
            cursor_visible: false,
            cursor_x: 0,
            cursor_y: 0,
            cursor_hot_x: 0,
            cursor_hot_y: 0,
            scanout_width: 1024,
            scanout_height: 768,
            scanout_resource_id: 0,
            next_resource_id: 2,
            scanout_dma: None,
            active: true,
            buffers: BTreeMap::new(),
            next_buffer_id: 1,
            event_producer: None,
        };

        // Query host display dimensions.
        let disp_rsp = state
            .send_control(
                session,
                &encode_ctrl_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0),
                RESP_DISPLAY_INFO_SIZE,
            )
            .await?;
        let (init_w, init_h) = decode_display_info(&disp_rsp)
            .and_then(|list| {
                list.into_iter()
                    .find(|d| d.enabled && d.rect.width > 0 && d.rect.height > 0)
            })
            .map(|d| (d.rect.width.min(MAX_DIMENSION), d.rect.height.min(MAX_DIMENSION)))
            .unwrap_or((1024, 768));

        state.setup_scanout(session, init_w, init_h).await?;

        let result = async {
            let mut server = Server::publish(
                &context.service_directory(),
                GPU_URI,
                &disp_idl::protocol_descriptor(),
                disp_idl::validate_request_transport_resources,
            )
            .await
            .map_err(|e| format!("publish virtio-gpu: {e:?}"))?;
            let (sender, mut receiver) = mpsc::channel::<GpuCommand>(32);
            let mut handler = GpuClient { sender };
            log::info!(
                "VirtIO-GPU 2D online source_id={} resolution={}x{}",
                session.source_id,
                state.scanout_width,
                state.scanout_height
            );

            let device_loop = async {
                while let Some(cmd) = receiver.recv().await {
                    match cmd {
                        GpuCommand::ListOutputs { reply } => {
                            let mut name = [0u8; 64];
                            let label = b"virtio-gpu-0";
                            name[..label.len()].copy_from_slice(label);
                            let info = disp_idl::DisplayOutputInfo {
                                output_id: 0,
                                connected: 1,
                                current_width: state.scanout_width,
                                current_height: state.scanout_height,
                                refresh_mhz: 60_000,
                                physical_width_mm: 340,
                                physical_height_mm: 255,
                                scale_120: 120,
                                capabilities: CAP_HW_CURSOR | CAP_MODESET,
                                name,
                                name_len: label.len() as u32,
                            };
                            let _ = reply.send(Ok(vec![info]));
                        }
                        GpuCommand::ListModes { output_id, reply } => {
                            if output_id != 0 {
                                let _ = reply.send(Err(ENOENT));
                            } else {
                                let _ = reply.send(Ok(standard_modes(
                                    state.scanout_width,
                                    state.scanout_height,
                                )));
                            }
                        }
                        GpuCommand::SubscribeEvents { reply } => {
                            let options = sys::ChannelOptions {
                                struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
                                flags: 0,
                                max_messages: 32,
                                max_bytes: 32 * 128,
                                max_resources: 0,
                                reserved0: 0,
                            };
                            match Channel::create(Some(&options)) {
                                Ok((producer, consumer)) => {
                                    match EndpointResource::from_raw_channel(consumer.into_owned()) {
                                        Ok(res) => {
                                            state.event_producer = Some(producer);
                                            let _ = reply.send(Ok(res));
                                        }
                                        Err(_) => {
                                            let _ = reply.send(Err(ENOMEM));
                                        }
                                    }
                                }
                                Err(_) => {
                                    let _ = reply.send(Err(ENOMEM));
                                }
                            }
                        }
                        GpuCommand::ImportBuffer {
                            spec,
                            handle,
                            reply,
                        } => {
                            if state.buffers.len() >= MAX_SCANOUT_BUFFERS
                                || spec.width == 0
                                || spec.height == 0
                                || spec.width > MAX_DIMENSION
                                || spec.height > MAX_DIMENSION
                                || pixel_format_to_virtio(spec.format).is_none()
                            {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            let min_stride = spec.width.saturating_mul(4);
                            if spec.stride < min_stride {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            let total = (spec.offset as usize)
                                .saturating_add((spec.stride as usize).saturating_mul(spec.height as usize));
                            let Some(mem) = MappedReadOnlyMem::map(handle, total) else {
                                let _ = reply.send(Err(ENOMEM));
                                continue;
                            };
                            let id = state.next_buffer_id;
                            state.next_buffer_id = state.next_buffer_id.wrapping_add(1).max(1);
                            state.buffers.insert(id, ImportedBuffer { spec, mem });
                            let _ = reply.send(Ok(id));
                        }
                        GpuCommand::DestroyBuffer { buffer_id, reply } => {
                            if state.buffers.remove(&buffer_id).is_some() {
                                let _ = reply.send(Ok(()));
                            } else {
                                let _ = reply.send(Err(ENOENT));
                            }
                        }
                        GpuCommand::SetMode {
                            output_id,
                            width,
                            height,
                            refresh_mhz,
                            reply,
                        } => {
                            if output_id != 0 {
                                let _ = reply.send(Err(ENOENT));
                                continue;
                            }
                            if width == 0
                                || height == 0
                                || width > MAX_DIMENSION
                                || height > MAX_DIMENSION
                            {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            match state.setup_scanout(session, width, height).await {
                                Ok(()) => {
                                    let _ = reply.send(Ok(disp_idl::DisplayMode {
                                        mode_id: 0,
                                        width,
                                        height,
                                        refresh_mhz: if refresh_mhz == 0 {
                                            60_000
                                        } else {
                                            refresh_mhz
                                        },
                                        flags: 0b11,
                                    }));
                                }
                                Err(err) => {
                                    log::error!("virtio-gpu set_mode failed: {err}");
                                    let _ = reply.send(Err(EIO));
                                }
                            }
                        }
                        GpuCommand::CommitFrame {
                            output_id,
                            buffer_id,
                            flip_token,
                            damage,
                            reply,
                        } => {
                            if output_id != 0 {
                                let _ = reply.send(Err(ENOENT));
                                continue;
                            }
                            if !state.active {
                                let _ = reply.send(Ok(()));
                                continue;
                            }
                            let Some(buf) = state.buffers.get(&buffer_id) else {
                                let _ = reply.send(Err(ENOENT));
                                continue;
                            };
                            let Some(scanout_dma) = state.scanout_dma.as_mut() else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let rects = clamp_damage_rects(
                                &damage,
                                state.scanout_width,
                                state.scanout_height,
                            );
                            let dst_stride = (state.scanout_width as usize) * 4;
                            let src_stride = buf.spec.stride as usize;
                            let src_off = buf.spec.offset as usize;
                            let src_bytes = buf.mem.as_slice();
                            let dst_bytes = scanout_dma.as_mut_slice();
                            let copy_w_limit = buf.spec.width.min(state.scanout_width) as usize;
                            let copy_h_limit = buf.spec.height.min(state.scanout_height) as usize;

                            for r in &rects {
                                let rx = r.x as usize;
                                let ry = r.y as usize;
                                let rw = (r.width as usize).min(copy_w_limit.saturating_sub(rx));
                                let rh = (r.height as usize).min(copy_h_limit.saturating_sub(ry));
                                if rw == 0 || rh == 0 {
                                    continue;
                                }
                                let row_bytes = rw * 4;
                                for row in 0..rh {
                                    let y = ry + row;
                                    let s0 = src_off + y * src_stride + rx * 4;
                                    let d0 = y * dst_stride + rx * 4;
                                    if s0 + row_bytes <= src_bytes.len()
                                        && d0 + row_bytes <= dst_bytes.len()
                                    {
                                        dst_bytes[d0..d0 + row_bytes]
                                            .copy_from_slice(&src_bytes[s0..s0 + row_bytes]);
                                    }
                                }
                            }

                            let res_id = state.scanout_resource_id;
                            let mut err_flag = false;
                            for r in &rects {
                                let offset =
                                    (r.y as u64) * (dst_stride as u64) + (r.x as u64) * 4;
                                if state
                                    .send_control_nodata(
                                        session,
                                        &encode_transfer_to_host_2d(res_id, *r, offset),
                                    )
                                    .await
                                    .is_err()
                                    || state
                                        .send_control_nodata(
                                            session,
                                            &encode_resource_flush(res_id, *r),
                                        )
                                        .await
                                        .is_err()
                                {
                                    err_flag = true;
                                    break;
                                }
                            }
                            if err_flag {
                                let _ = reply.send(Err(EIO));
                            } else {
                                state.emit_event(disp_idl::DisplayDeviceEvent {
                                    kind: EVENT_KIND_PAGE_FLIP_DONE,
                                    output_id: 0,
                                    seq: flip_token,
                                    timestamp_ns: monotonic_ns(),
                                });
                                let _ = reply.send(Ok(()));
                            }
                        }
                        GpuCommand::SetCursor {
                            output_id,
                            visible,
                            width,
                            height,
                            hotspot_x,
                            hotspot_y,
                            image,
                            reply,
                        } => {
                            if output_id != 0 {
                                let _ = reply.send(Err(ENOENT));
                                continue;
                            }
                            if !visible {
                                state.cursor_visible = false;
                                let cmd = encode_cursor_cmd(
                                    false,
                                    0,
                                    state.cursor_x,
                                    state.cursor_y,
                                    0,
                                    0,
                                    0,
                                );
                                let res = state.send_cursor(session, &cmd).await.map_err(|_| EIO);
                                let _ = reply.send(res);
                                continue;
                            }
                            if width == 0
                                || height == 0
                                || width > CURSOR_DIM
                                || height > CURSOR_DIM
                            {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            let Some(handle) = image else {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            };
                            let byte_len = (width as usize) * (height as usize) * 4;
                            let Some(mapped) = MappedReadOnlyMem::map(handle, byte_len) else {
                                let _ = reply.send(Err(ENOMEM));
                                continue;
                            };
                            // Copy into 64x64 RGBA cursor DMA backing.
                            let dst = state.cursor_backing_dma.as_mut_slice();
                            dst[..CURSOR_BYTES].fill(0);
                            let src = mapped.as_slice();
                            let w_bytes = (width as usize) * 4;
                            for row in 0..(height as usize) {
                                let s0 = row * w_bytes;
                                let d0 = row * (CURSOR_DIM as usize) * 4;
                                if s0 + w_bytes <= src.len() && d0 + w_bytes <= CURSOR_BYTES {
                                    dst[d0..d0 + w_bytes].copy_from_slice(&src[s0..s0 + w_bytes]);
                                }
                            }
                            if !state.cursor_resource_created {
                                if state
                                    .send_control_nodata(
                                        session,
                                        &encode_resource_create_2d(
                                            RESOURCE_ID_CURSOR,
                                            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
                                            CURSOR_DIM,
                                            CURSOR_DIM,
                                        ),
                                    )
                                    .await
                                    .is_err()
                                    || state
                                        .send_control_nodata(
                                            session,
                                            &encode_resource_attach_backing(
                                                RESOURCE_ID_CURSOR,
                                                state.cursor_backing_dma.iova(),
                                                CURSOR_BYTES as u32,
                                            ),
                                        )
                                        .await
                                        .is_err()
                                {
                                    let _ = reply.send(Err(EIO));
                                    continue;
                                }
                                state.cursor_resource_created = true;
                            }
                            let cursor_rect = GpuRect {
                                x: 0,
                                y: 0,
                                width: CURSOR_DIM,
                                height: CURSOR_DIM,
                            };
                            if state
                                .send_control_nodata(
                                    session,
                                    &encode_transfer_to_host_2d(RESOURCE_ID_CURSOR, cursor_rect, 0),
                                )
                                .await
                                .is_err()
                            {
                                let _ = reply.send(Err(EIO));
                                continue;
                            }
                            state.cursor_visible = true;
                            state.cursor_hot_x = hotspot_x.max(0) as u32;
                            state.cursor_hot_y = hotspot_y.max(0) as u32;
                            let cmd = encode_cursor_cmd(
                                false,
                                0,
                                state.cursor_x,
                                state.cursor_y,
                                RESOURCE_ID_CURSOR,
                                state.cursor_hot_x,
                                state.cursor_hot_y,
                            );
                            let res = state.send_cursor(session, &cmd).await.map_err(|_| EIO);
                            let _ = reply.send(res);
                        }
                        GpuCommand::MoveCursor {
                            output_id,
                            x,
                            y,
                            reply,
                        } => {
                            if output_id != 0 {
                                let _ = reply.send(Err(ENOENT));
                                continue;
                            }
                            state.cursor_x = x.max(0) as u32;
                            state.cursor_y = y.max(0) as u32;
                            if !state.cursor_visible {
                                let _ = reply.send(Ok(()));
                                continue;
                            }
                            let cmd = encode_cursor_cmd(
                                true,
                                0,
                                state.cursor_x,
                                state.cursor_y,
                                RESOURCE_ID_CURSOR,
                                state.cursor_hot_x,
                                state.cursor_hot_y,
                            );
                            let res = state.send_cursor(session, &cmd).await.map_err(|_| EIO);
                            let _ = reply.send(res);
                        }
                        GpuCommand::SetActive { active, reply } => {
                            state.active = active;
                            if active && state.scanout_resource_id != 0 {
                                let rect = GpuRect {
                                    x: 0,
                                    y: 0,
                                    width: state.scanout_width,
                                    height: state.scanout_height,
                                };
                                let _ = state
                                    .send_control_nodata(
                                        session,
                                        &encode_set_scanout(0, state.scanout_resource_id, rect),
                                    )
                                    .await;
                                let _ = state
                                    .send_control_nodata(
                                        session,
                                        &encode_resource_flush(state.scanout_resource_id, rect),
                                    )
                                    .await;
                            }
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
                Ok::<(), String>(())
            };

            tokio::select! {
                res = device_loop => res,
                status = server.serve(&mut handler) => Err(format!("virtio-gpu server stopped: {status}")),
            }
        }
        .await;
        session.stop().await;
        result
    }
}

#[cfg(target_os = "naos")]
pub use naos_driver::serve;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_display_info_roundtrip() {
        let mut raw = vec![0u8; RESP_DISPLAY_INFO_SIZE];
        raw[0..4].copy_from_slice(&VIRTIO_GPU_RESP_OK_DISPLAY_INFO.to_le_bytes());
        // Scanout 0: 1280x720 enabled
        let base = CTRL_HDR_SIZE;
        raw[base + 8..base + 12].copy_from_slice(&1280u32.to_le_bytes());
        raw[base + 12..base + 16].copy_from_slice(&720u32.to_le_bytes());
        raw[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());

        let infos = decode_display_info(&raw).expect("decode display info");
        assert_eq!(infos.len(), VIRTIO_GPU_MAX_SCANOUTS);
        assert!(infos[0].enabled);
        assert_eq!(infos[0].rect.width, 1280);
        assert_eq!(infos[0].rect.height, 720);
        assert!(!infos[1].enabled);
    }

    #[test]
    fn encode_2d_and_cursor_commands_have_spec_sizes() {
        assert_eq!(encode_ctrl_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0).len(), 24);
        assert_eq!(encode_resource_create_2d(2, VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM, 800, 600).len(), 40);
        assert_eq!(encode_resource_attach_backing(2, 0x1020_0000, 800 * 600 * 4).len(), 48);
        assert_eq!(encode_set_scanout(0, 2, GpuRect { x: 0, y: 0, width: 800, height: 600 }).len(), 48);
        assert_eq!(encode_transfer_to_host_2d(2, GpuRect { x: 10, y: 20, width: 100, height: 50 }, 0).len(), 56);
        assert_eq!(encode_resource_flush(2, GpuRect { x: 10, y: 20, width: 100, height: 50 }).len(), 48);
        assert_eq!(encode_cursor_cmd(false, 0, 100, 200, 1, 0, 0).len(), 56);
        assert_eq!(encode_cursor_cmd(true, 0, 120, 220, 1, 0, 0).len(), 56);
    }

    #[test]
    fn clamp_damage_rects_handles_empty_and_out_of_bounds() {
        let full = clamp_damage_rects(&[], 1024, 768);
        assert_eq!(full, vec![GpuRect { x: 0, y: 0, width: 1024, height: 768 }]);

        let clipped = clamp_damage_rects(
            &[
                disp_idl::DisplayRect { x: -10, y: -5, width: 50, height: 30 },
                disp_idl::DisplayRect { x: 1000, y: 750, width: 100, height: 100 },
                disp_idl::DisplayRect { x: 2000, y: 2000, width: 10, height: 10 },
            ],
            1024,
            768,
        );
        assert_eq!(
            clipped,
            vec![
                GpuRect { x: 0, y: 0, width: 40, height: 25 },
                GpuRect { x: 1000, y: 750, width: 24, height: 18 },
            ]
        );
    }
}
