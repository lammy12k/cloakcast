use std::collections::{HashMap, HashSet};

use ash::vk;
use windows::{
    core::{Interface, Result},
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                IDXGIDevice, IDXGIKeyedMutex, IDXGIResource1, DXGI_SHARED_RESOURCE_READ,
                DXGI_SHARED_RESOURCE_WRITE,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RoInitialize, RO_INIT_MULTITHREADED,
        },
    },
};

pub struct ImportedVkTexture {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub memory: vk::DeviceMemory,
    pub width: u32,
    pub height: u32,
    pub initialized: bool,
}

pub struct WindowCapture {
    pub _item: GraphicsCaptureItem,
    pub frame_pool: Direct3D11CaptureFramePool,
    pub session: GraphicsCaptureSession,
    pub shared_d3d_tex: ID3D11Texture2D,
    pub keyed_mutex: IDXGIKeyedMutex,
    pub vk_tex: ImportedVkTexture,
    pub width: u32,
    pub height: u32,
    pub content_w: u32,
    pub content_h: u32,
}

pub struct CaptureManager {
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    sync_query: ID3D11Query,
    winrt_device: IDirect3DDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    pub captures: HashMap<isize, WindowCapture>,
}

impl CaptureManager {
    pub fn new(instance: &ash::Instance, physical_device: vk::PhysicalDevice) -> Result<Self> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let mut d3d_device = None;
        let mut d3d_context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                Some(&mut d3d_context),
            )?;
        }
        let d3d_device = d3d_device.unwrap();
        let d3d_context = d3d_context.unwrap();

        let query_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut sync_query = None;
        unsafe {
            d3d_device.CreateQuery(&query_desc, Some(&mut sync_query))?;
        }
        let sync_query = sync_query.unwrap();

        let dxgi_device: IDXGIDevice = d3d_device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };

        Ok(Self {
            d3d_device,
            d3d_context,
            sync_query,
            winrt_device,
            mem_props,
            captures: HashMap::new(),
        })
    }

    fn create_shared_texture_pair(
        d3d_device: &ID3D11Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        vk_device: &ash::Device,
        width: u32,
        height: u32,
    ) -> Result<(ID3D11Texture2D, IDXGIKeyedMutex, ImportedVkTexture)> {
        let w = width.max(1);
        let h = height.max(1);

        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
        };

        let mut d3d_tex = None;
        unsafe {
            d3d_device.CreateTexture2D(&desc, None, Some(&mut d3d_tex))?;
        }
        let d3d_tex = d3d_tex.unwrap();
        let keyed_mutex: IDXGIKeyedMutex = d3d_tex.cast()?;

        let dxgi_res: IDXGIResource1 = d3d_tex.cast()?;
        let nt_handle: HANDLE = unsafe {
            dxgi_res.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                None,
            )?
        };

        let mut ext_img_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE);

        let img_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_img_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: w,
                height: h,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let vk_image = unsafe { vk_device.create_image(&img_info, None).unwrap() };
        let mem_reqs = unsafe { vk_device.get_image_memory_requirements(vk_image) };

        let mem_type_index = (0..mem_props.memory_type_count)
            .find(|&i| {
                (mem_reqs.memory_type_bits & (1 << i)) != 0
                    && mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .expect("No DEVICE_LOCAL memory type for imported D3D11 texture");

        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(vk_image);
        let mut import_info = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE)
            .handle(nt_handle.0 as isize);

        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut dedicated_info)
            .push_next(&mut import_info)
            .allocation_size(mem_reqs.size)
            .memory_type_index(mem_type_index);

        let vk_memory = unsafe {
            let mem = vk_device.allocate_memory(&alloc_info, None).unwrap();
            vk_device.bind_image_memory(vk_image, mem, 0).unwrap();
            let _ = CloseHandle(nt_handle);
            mem
        };

        let view_info = vk::ImageViewCreateInfo::default()
            .image(vk_image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let vk_view = unsafe { vk_device.create_image_view(&view_info, None).unwrap() };

        Ok((
            d3d_tex,
            keyed_mutex,
            ImportedVkTexture {
                image: vk_image,
                view: vk_view,
                memory: vk_memory,
                width: w,
                height: h,
                initialized: false,
            },
        ))
    }

    pub fn sync_and_update(
        &mut self,
        vk_device: &ash::Device,
        visible_windows: &[(isize, RECT)],
        hidden_hwnds: &HashSet<isize>,
    ) {
        let active_set: HashSet<isize> = visible_windows
            .iter()
            .map(|(h, _)| *h)
            .filter(|h| !hidden_hwnds.contains(h))
            .collect();

        let needs_cleanup = self.captures.keys().any(|h| !active_set.contains(h));
        if needs_cleanup {
            unsafe {
                let _ = vk_device.device_wait_idle();
            }
        }

        self.captures.retain(|hwnd, cap| {
            if !active_set.contains(hwnd) {
                let _ = cap.session.Close();
                let _ = cap.frame_pool.Close();
                unsafe {
                    vk_device.destroy_image_view(cap.vk_tex.view, None);
                    vk_device.destroy_image(cap.vk_tex.image, None);
                    vk_device.free_memory(cap.vk_tex.memory, None);
                }
                false
            } else {
                true
            }
        });

        let mut copied_any = false;

        for &(hwnd_raw, rect) in visible_windows {
            if hidden_hwnds.contains(&hwnd_raw) {
                continue;
            }
            let w = (rect.right - rect.left).max(1) as u32;
            let h = (rect.bottom - rect.top).max(1) as u32;

            if !self.captures.contains_key(&hwnd_raw) {
                if let Ok(cap) = self.start_capture(vk_device, HWND(hwnd_raw as *mut _), w, h) {
                    self.captures.insert(hwnd_raw, cap);
                }
            }

            if let Some(cap) = self.captures.get_mut(&hwnd_raw) {
                if let Ok(frame) = cap.frame_pool.TryGetNextFrame() {
                    if let Ok(content_size) = frame.ContentSize() {
                        let cw = (content_size.Width.max(1)) as u32;
                        let ch = (content_size.Height.max(1)) as u32;

                        if cw != cap.width || ch != cap.height {
                            let _ = cap.frame_pool.Recreate(
                                &self.winrt_device,
                                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                1,
                                content_size,
                            );
                            if let Ok((new_d3d, new_mutex, new_vk)) =
                                Self::create_shared_texture_pair(
                                    &self.d3d_device,
                                    &self.mem_props,
                                    vk_device,
                                    cw,
                                    ch,
                                )
                            {
                                unsafe {
                                    let _ = vk_device.device_wait_idle();
                                    vk_device.destroy_image_view(cap.vk_tex.view, None);
                                    vk_device.destroy_image(cap.vk_tex.image, None);
                                    vk_device.free_memory(cap.vk_tex.memory, None);
                                }
                                cap.shared_d3d_tex = new_d3d;
                                cap.keyed_mutex = new_mutex;
                                cap.vk_tex = new_vk;
                                cap.width = cw;
                                cap.height = ch;
                                cap.content_w = cw;
                                cap.content_h = ch;
                            }
                        }

                        if let Ok(surface) = frame.Surface() {
                            if let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() {
                                if let Ok(src_tex) =
                                    unsafe { access.GetInterface::<ID3D11Texture2D>() }
                                {
                                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                                    unsafe {
                                        src_tex.GetDesc(&mut src_desc);
                                    }

                                    if src_desc.Width == cap.width
                                        && src_desc.Height == cap.height
                                        && src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                                    {
                                        cap.content_w = cw;
                                        cap.content_h = ch;
                                        unsafe {
                                            if cap.keyed_mutex.AcquireSync(0, 100).is_ok() {
                                                self.d3d_context
                                                    .CopyResource(&cap.shared_d3d_tex, &src_tex);
                                                let _ = cap.keyed_mutex.ReleaseSync(0);
                                                copied_any = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let _ = frame.Close();
                }
            }
        }

        if copied_any {
            unsafe {
                self.d3d_context.End(&self.sync_query);
                while self
                    .d3d_context
                    .GetData(&self.sync_query, None, 0, 0)
                    .is_err()
                {
                    std::hint::spin_loop();
                }
            }
        }
    }

    fn start_capture(
        &self,
        vk_device: &ash::Device,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<WindowCapture> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
        let size = item.Size()?;
        let w = (size.Width.max(width as i32).max(1)) as u32;
        let h = (size.Height.max(height as i32).max(1)) as u32;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        )?;
        let session = frame_pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(false);
        session.StartCapture()?;

        let (shared_d3d_tex, keyed_mutex, vk_tex) = Self::create_shared_texture_pair(
            &self.d3d_device,
            &self.mem_props,
            vk_device,
            w,
            h,
        )?;

        Ok(WindowCapture {
            _item: item,
            frame_pool,
            session,
            shared_d3d_tex,
            keyed_mutex,
            vk_tex,
            width: w,
            height: h,
            content_w: w,
            content_h: h,
        })
    }

    pub unsafe fn destroy(&mut self, vk_device: &ash::Device) {
        for (_, cap) in self.captures.drain() {
            let _ = cap.session.Close();
            let _ = cap.frame_pool.Close();
            unsafe {
                vk_device.destroy_image_view(cap.vk_tex.view, None);
                vk_device.destroy_image(cap.vk_tex.image, None);
                vk_device.free_memory(cap.vk_tex.memory, None);
            }
        }
    }
}
