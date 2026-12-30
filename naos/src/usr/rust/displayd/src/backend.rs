//! Display output backends for `displayd` on NaOS:
//! 1. `VirtioGpuBackend` via `naos://system/pci/gpu` (`VirtioDeviceAccess` -> `DisplayDevice`),
//!    supporting 2D scanout + hardware cursor (`set_cursor` / `move_cursor`).
//! 2. `SimpleFbBackend` via `naos://service/framebuffer` (`Framebuffer`) with PAT Write-Combining
//!    mapping and software mouse cursor fallback.

use crate::compositor::Rect;
use crate::cursor::{
    DEFAULT_CURSOR_HEIGHT, DEFAULT_CURSOR_HOTSPOT_X, DEFAULT_CURSOR_HOTSPOT_Y,
    DEFAULT_CURSOR_WIDTH, cursor_pixels_to_bytes, default_cursor_argb,
};
use naos_idl::{
    OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, display_device as disp_idl,
    framebuffer as fb_idl, virtio_device_access as vda_idl,
};
use servicekit::{Context, sys};
use std::time::Duration;

const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
const VIRTIO_GPU_URI: &str = "naos://system/pci/gpu";
const FRAMEBUFFER_URI: &str = "naos://service/framebuffer";

pub struct MappedMem {
    pub handle: OwnedHandle,
    pub ptr: *mut u8,
    pub len: usize,
}

unsafe impl Send for MappedMem {}

impl MappedMem {
    pub fn create_shared(len: usize) -> Result<Self, String> {
        let aligned = len.next_multiple_of(PAGE);
        let mut raw = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_memory_create(aligned as u64, 0, &mut raw) };
        if st != sys::STATUS_OK {
            return Err(format!("_na_memory_create failed: {st:?}"));
        }
        let handle = unsafe { OwnedHandle::from_raw(raw) };
        Self::map_existing(
            handle,
            aligned,
            sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
        )
    }

    pub fn map_existing(handle: OwnedHandle, len: usize, flags: u32) -> Result<Self, String> {
        let aligned = len.next_multiple_of(PAGE);
        let mut frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags,
            hint: 0,
            object: handle.get(),
            pager: sys::HANDLE_INVALID,
            offset: 0,
            length: aligned as u64,
            address: 0,
            data_offset: 0,
            reserved0: 0,
            reserved1: 0,
        };
        let st = unsafe { sys::_na_memory_map(&mut frame) };
        if st != sys::STATUS_OK {
            return Err(format!("_na_memory_map failed: {st:?}"));
        }
        Ok(Self {
            handle,
            ptr: frame.address as *mut u8,
            len: aligned,
        })
    }

    pub fn duplicate_handle(&self) -> Result<OwnedHandle, String> {
        let mut dup = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_handle_duplicate(self.handle.get(), 0, &mut dup) };
        if st != sys::STATUS_OK {
            return Err(format!("_na_handle_duplicate failed: {st:?}"));
        }
        Ok(unsafe { OwnedHandle::from_raw(dup) })
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for MappedMem {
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

pub enum DisplayBackend {
    VirtioGpu(VirtioGpuBackend),
    SimpleFb(SimpleFbBackend),
}

pub struct VirtioGpuBackend {
    device: ProtocolClientEndpoint,
    width: u32,
    height: u32,
    scanout_mem: MappedMem,
    buffer_id: u32,
    hw_cursor: bool,
    flip_seq: u64,
}

pub struct SimpleFbBackend {
    fb_ep: ProtocolClientEndpoint,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    fb_mem: Option<MappedMem>,
    wc_enabled: bool,
}

impl DisplayBackend {
    pub async fn open(context: &Context) -> Result<Self, String> {
        match VirtioGpuBackend::try_open(context).await {
            Ok(gpu) => {
                log::info!(
                    "displayd: using VirtIO-GPU 2D backend ({}x{}, hw_cursor={})",
                    gpu.width,
                    gpu.height,
                    gpu.hw_cursor
                );
                return Ok(Self::VirtioGpu(gpu));
            }
            Err(err) => {
                log::info!("displayd: VirtIO-GPU unavailable ({err}), falling back to SimpleFB");
            }
        }
        let fb = SimpleFbBackend::open(context).await?;
        log::info!(
            "displayd: using SimpleFB backend ({}x{}, pitch={}, bpp={}, wc={})",
            fb.width,
            fb.height,
            fb.pitch,
            fb.bpp,
            fb.wc_enabled
        );
        Ok(Self::SimpleFb(fb))
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::VirtioGpu(g) => g.width,
            Self::SimpleFb(f) => f.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::VirtioGpu(g) => g.height,
            Self::SimpleFb(f) => f.height,
        }
    }

    pub fn uses_hw_cursor(&self) -> bool {
        match self {
            Self::VirtioGpu(g) => g.hw_cursor,
            Self::SimpleFb(_) => false,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::VirtioGpu(_) => "virtio-gpu-0",
            Self::SimpleFb(_) => "simplefb-0",
        }
    }

    pub async fn present(&mut self, backbuffer: &[u32], damage: &[Rect]) {
        match self {
            Self::VirtioGpu(g) => g.present(backbuffer, damage).await,
            Self::SimpleFb(f) => f.present(backbuffer, damage),
        }
    }

    pub async fn move_cursor(&mut self, x: i32, y: i32) {
        if let Self::VirtioGpu(g) = self {
            if g.hw_cursor {
                g.move_cursor(x, y).await;
            }
        }
    }

    pub async fn set_active(&mut self, active: bool) {
        match self {
            Self::VirtioGpu(g) => g.set_active(active).await,
            Self::SimpleFb(f) => f.set_active(active).await,
        }
    }
}

impl VirtioGpuBackend {
    async fn try_open(context: &Context) -> Result<Self, String> {
        let access = servicekit::connect_until(
            context.service_directory_handle(),
            VIRTIO_GPU_URI,
            vda_idl::PROTOCOL_UUID,
            sys::PROTOCOL_RIGHT_INVOKE,
            vda_idl::PROTOCOL_REVISION,
            vda_idl::PROTOCOL_FEATURES,
            Duration::from_millis(500),
        )
        .await
        .map_err(|e| format!("connect {VIRTIO_GPU_URI}: {e:?}"))?;

        let mut list_req = [0u8; vda_idl::LIST_REQUEST_HEADER_BYTES];
        let mut lcall = vda_idl::submit_list(
            &access,
            &vda_idl::list_request {},
            ResourceTransferBuilder::new(),
            &mut list_req,
            0,
        )
        .map_err(|e| format!("submit list: {e:?}"))?;
        let _ = servicekit::wait_ready_async(&[lcall.get()], Some(2_000)).await;
        let mut list_resp = [0u8; vda_idl::LIST_RESPONSE_HEADER_BYTES];
        let list = vda_idl::take_list(&mut lcall, &mut list_resp)
            .map_err(|e| format!("take list: {e:?}"))?;
        let online_slot = list
            .slots
            .iter()
            .take(list.count as usize)
            .find(|s| s.online != 0)
            .ok_or_else(|| "no online virtio-gpu device".to_string())?;

        let mut open_req = [0u8; vda_idl::OPEN_REQUEST_HEADER_BYTES];
        let mut ocall = vda_idl::submit_open(
            &access,
            &vda_idl::open_request {
                index: online_slot.index,
            },
            ResourceTransferBuilder::new(),
            &mut open_req,
            0,
        )
        .map_err(|e| format!("submit open: {e:?}"))?;
        let _ = servicekit::wait_ready_async(&[ocall.get()], Some(2_000)).await;
        let mut open_resp = [0u8; vda_idl::OPEN_RESPONSE_HEADER_BYTES];
        let (open_body, mut open_res) = vda_idl::take_open(&mut ocall, &mut open_resp)
            .map_err(|e| format!("take open: {e:?}"))?;
        let dev_handle = open_res
            .take(open_body.endpoint)
            .ok_or_else(|| "missing DisplayDevice endpoint".to_string())?;
        let device = unsafe { ProtocolClientEndpoint::from_raw(dev_handle.into_raw()) };

        let mut lo_req = [0u8; disp_idl::LIST_OUTPUTS_REQUEST_HEADER_BYTES];
        let mut locall = disp_idl::submit_list_outputs(
            &device,
            &disp_idl::list_outputs_request {},
            ResourceTransferBuilder::new(),
            &mut lo_req,
            0,
        )
        .map_err(|e| format!("submit list_outputs: {e:?}"))?;
        let _ = servicekit::wait_ready_async(&[locall.get()], Some(2_000)).await;
        let mut lo_resp = vec![0u8; 8192];
        let outputs = disp_idl::take_list_outputs(&mut locall, &mut lo_resp)
            .map_err(|e| format!("take list_outputs: {e:?}"))?;
        let out0 = outputs
            .outputs
            .first()
            .ok_or_else(|| "virtio-gpu reported 0 outputs".to_string())?;
        let width = out0.current_width.max(640);
        let height = out0.current_height.max(480);
        let supports_hw_cursor = (out0.capabilities & 1) != 0;

        let stride = width * 4;
        let scanout_mem = MappedMem::create_shared((stride as usize) * (height as usize))?;
        let dup = scanout_mem.duplicate_handle()?;
        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(dup)
            .map_err(|e| format!("transfer scanout mem: {e:?}"))?;
        let mut imp_req = [0u8; disp_idl::IMPORT_SCANOUT_BUFFER_REQUEST_HEADER_BYTES];
        let mut icall = disp_idl::submit_import_scanout_buffer(
            &device,
            &disp_idl::import_scanout_buffer_request {
                spec: disp_idl::BufferSpec {
                    width,
                    height,
                    stride,
                    offset: 0,
                    format: disp_idl::PixelFormat::XRGB8888,
                    modifier: 0,
                },
                memory: slot,
            },
            transfer,
            &mut imp_req,
            0,
        )
        .map_err(|e| format!("submit import_scanout_buffer: {e:?}"))?;
        let _ = servicekit::wait_ready_async(&[icall.get()], Some(2_000)).await;
        let mut imp_resp = [0u8; disp_idl::IMPORT_SCANOUT_BUFFER_RESPONSE_HEADER_BYTES];
        let imported = disp_idl::take_import_scanout_buffer(&mut icall, &mut imp_resp)
            .map_err(|e| format!("take import_scanout_buffer: {e:?}"))?;

        let mut hw_cursor = false;
        if supports_hw_cursor {
            let cursor_bytes = cursor_pixels_to_bytes(&default_cursor_argb());
            if let Ok(mut cmem) = MappedMem::create_shared(cursor_bytes.len()) {
                cmem.as_mut_slice()[..cursor_bytes.len()].copy_from_slice(&cursor_bytes);
                if let Ok(cdup) = cmem.duplicate_handle() {
                    let mut ctransfer = ResourceTransferBuilder::new();
                    if let Ok(cslot) = ctransfer.push_move(cdup) {
                        let mut cur_req = [0u8; disp_idl::SET_CURSOR_REQUEST_HEADER_BYTES];
                        if let Ok(mut ccall) = disp_idl::submit_set_cursor(
                            &device,
                            &disp_idl::set_cursor_request {
                                output_id: 0,
                                visible: 1,
                                width: DEFAULT_CURSOR_WIDTH,
                                height: DEFAULT_CURSOR_HEIGHT,
                                hotspot_x: DEFAULT_CURSOR_HOTSPOT_X,
                                hotspot_y: DEFAULT_CURSOR_HOTSPOT_Y,
                                image: cslot,
                            },
                            ctransfer,
                            &mut cur_req,
                            0,
                        ) {
                            let _ = servicekit::wait_ready_async(&[ccall.get()], Some(2_000)).await;
                            let mut cur_resp = [0u8; disp_idl::SET_CURSOR_RESPONSE_HEADER_BYTES];
                            if disp_idl::take_set_cursor(&mut ccall, &mut cur_resp).is_ok() {
                                hw_cursor = true;
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            device,
            width,
            height,
            scanout_mem,
            buffer_id: imported.buffer_id,
            hw_cursor,
            flip_seq: 1,
        })
    }

    async fn present(&mut self, backbuffer: &[u32], damage: &[Rect]) {
        let dst = self.scanout_mem.as_mut_slice();
        let w = self.width as usize;
        let h = self.height as usize;
        let mut idl_damage = Vec::with_capacity(damage.len().min(32));
        for &r in damage.iter().take(32) {
            let x0 = r.x.max(0) as usize;
            let y0 = r.y.max(0) as usize;
            let x1 = (r.right().max(0) as usize).min(w);
            let y1 = (r.bottom().max(0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            for y in y0..y1 {
                let row_px_start = y * w + x0;
                let row_px_end = y * w + x1;
                if row_px_end > backbuffer.len() {
                    continue;
                }
                let byte_start = row_px_start * 4;
                let byte_len = (x1 - x0) * 4;
                if byte_start + byte_len <= dst.len() {
                    let src_bytes = unsafe {
                        core::slice::from_raw_parts(
                            backbuffer[row_px_start..row_px_end].as_ptr().cast::<u8>(),
                            byte_len,
                        )
                    };
                    dst[byte_start..byte_start + byte_len].copy_from_slice(src_bytes);
                }
            }
            idl_damage.push(disp_idl::DisplayRect {
                x: x0 as i32,
                y: y0 as i32,
                width: (x1 - x0) as u32,
                height: (y1 - y0) as u32,
            });
        }
        let token = self.flip_seq;
        self.flip_seq += 1;
        let mut req_buf = vec![0u8; 1024];
        if let Ok(mut call) = disp_idl::submit_commit_frame(
            &self.device,
            &disp_idl::commit_frame_request {
                output_id: 0,
                buffer_id: self.buffer_id,
                flip_token: token,
                damage: idl_damage,
            },
            ResourceTransferBuilder::new(),
            &mut req_buf,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(2_000)).await;
            let mut resp_buf = [0u8; disp_idl::COMMIT_FRAME_RESPONSE_HEADER_BYTES];
            let _ = disp_idl::take_commit_frame(&mut call, &mut resp_buf);
        }
    }

    async fn move_cursor(&mut self, x: i32, y: i32) {
        let mut req_buf = [0u8; disp_idl::MOVE_CURSOR_REQUEST_HEADER_BYTES];
        if let Ok(mut call) = disp_idl::submit_move_cursor(
            &self.device,
            &disp_idl::move_cursor_request {
                output_id: 0,
                x,
                y,
            },
            ResourceTransferBuilder::new(),
            &mut req_buf,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(500)).await;
            let mut resp_buf = [0u8; disp_idl::MOVE_CURSOR_RESPONSE_HEADER_BYTES];
            let _ = disp_idl::take_move_cursor(&mut call, &mut resp_buf);
        }
    }

    async fn set_active(&mut self, active: bool) {
        let mut req_buf = [0u8; disp_idl::SET_ACTIVE_REQUEST_HEADER_BYTES];
        if let Ok(mut call) = disp_idl::submit_set_active(
            &self.device,
            &disp_idl::set_active_request {
                active: if active { 1 } else { 0 },
            },
            ResourceTransferBuilder::new(),
            &mut req_buf,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[call.get()], Some(1_000)).await;
            let mut resp_buf = [0u8; disp_idl::SET_ACTIVE_RESPONSE_HEADER_BYTES];
            let _ = disp_idl::take_set_active(&mut call, &mut resp_buf);
        }
    }
}

impl SimpleFbBackend {
    async fn fetch_fb(fb_ep: &ProtocolClientEndpoint) -> Result<(fb_idl::FramebufferInfo, OwnedHandle), String> {
        let mut req = [0u8; fb_idl::GET_REQUEST_HEADER_BYTES];
        let mut call = fb_idl::submit_get(
            fb_ep,
            &fb_idl::get_request {},
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .map_err(|e| format!("Framebuffer::submit_get: {e:?}"))?;
        let _ = servicekit::wait_ready_async(&[call.get()], Some(2_000)).await;
        let mut resp = [0u8; fb_idl::GET_RESPONSE_HEADER_BYTES];
        let (body, mut res) = fb_idl::take_get(&mut call, &mut resp)
            .map_err(|e| format!("Framebuffer::take_get: {e:?}"))?;
        let handle = res
            .take(body.framebuffer)
            .ok_or_else(|| "missing framebuffer MemoryObject".to_string())?;
        Ok((body.info, handle))
    }

    async fn open(context: &Context) -> Result<Self, String> {
        let fb_handle = servicekit::resolve_resource(
            context.service_directory_handle(),
            FRAMEBUFFER_URI,
        )
        .map_err(|e| format!("resolve {FRAMEBUFFER_URI}: {e:?}"))?;
        let fb_ep = unsafe { ProtocolClientEndpoint::from_raw(fb_handle.into_raw()) };
        let mut backend = Self {
            fb_ep,
            width: 1024,
            height: 768,
            pitch: 1024 * 4,
            bpp: 32,
            fb_mem: None,
            wc_enabled: false,
        };
        // Try acquiring immediately; if VT1 (consoled) currently owns the framebuffer (EBUSY),
        // stay in standby until INPUT_CTRL_DISPLAY_RESUME transfers ownership to VT2.
        if let Err(err) = backend.acquire().await {
            log::info!("displayd: SimpleFB in standby until VT2 active ({err})");
        }
        Ok(backend)
    }

    async fn acquire(&mut self) -> Result<(), String> {
        if self.fb_mem.is_some() {
            return Ok(());
        }
        let (info, mem_handle) = Self::fetch_fb(&self.fb_ep).await?;
        let smem_len = info.smem_bytes as usize;
        let wc_flags = sys::MEMORY_MAP_READ
            | sys::MEMORY_MAP_WRITE
            | sys::MEMORY_MAP_SHARED
            | sys::MEMORY_MAP_WRITE_COMBINING;
        let (fb_mem, wc_enabled) = match MappedMem::map_existing(mem_handle, smem_len, wc_flags) {
            Ok(mem) => (mem, true),
            Err(_) => {
                let (_, mem_handle2) = Self::fetch_fb(&self.fb_ep).await?;
                let mem = MappedMem::map_existing(
                    mem_handle2,
                    smem_len,
                    sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
                )?;
                (mem, false)
            }
        };
        self.width = info.width as u32;
        self.height = info.height as u32;
        self.pitch = info.pitch as u32;
        self.bpp = info.bpp as u32;
        self.fb_mem = Some(fb_mem);
        self.wc_enabled = wc_enabled;
        log::info!(
            "displayd: SimpleFB acquired ({}x{}, pitch={}, bpp={}, wc={})",
            self.width,
            self.height,
            self.pitch,
            self.bpp,
            self.wc_enabled
        );
        Ok(())
    }

    fn release(&mut self) {
        if self.fb_mem.take().is_some() {
            log::info!("displayd: SimpleFB released for VT switch");
        }
    }

    async fn set_active(&mut self, active: bool) {
        if active {
            if let Err(err) = self.acquire().await {
                log::warn!("displayd: SimpleFB acquire on resume failed: {err}");
            }
        } else {
            self.release();
        }
    }

    fn present(&mut self, backbuffer: &[u32], damage: &[Rect]) {
        if self.bpp != 32 {
            return;
        }
        let Some(fb_mem) = self.fb_mem.as_mut() else {
            return;
        };
        let w = self.width as usize;
        let h = self.height as usize;
        let pitch = self.pitch as usize;
        let dst = fb_mem.as_mut_slice();
        for &r in damage {
            let x0 = r.x.max(0) as usize;
            let y0 = r.y.max(0) as usize;
            let x1 = (r.right().max(0) as usize).min(w);
            let y1 = (r.bottom().max(0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let row_bytes = (x1 - x0) * 4;
            for y in y0..y1 {
                let src_start = y * w + x0;
                let src_end = y * w + x1;
                let dst_start = y * pitch + x0 * 4;
                if src_end <= backbuffer.len() && dst_start + row_bytes <= dst.len() {
                    let src_bytes = unsafe {
                        core::slice::from_raw_parts(
                            backbuffer[src_start..src_end].as_ptr().cast::<u8>(),
                            row_bytes,
                        )
                    };
                    dst[dst_start..dst_start + row_bytes].copy_from_slice(src_bytes);
                }
            }
        }
    }
}
