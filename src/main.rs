mod capture;
mod compositor;

use std::{
    collections::HashSet,
    mem::ManuallyDrop,
    sync::Arc,
    time::{Duration, Instant},
};

use ash::{khr, vk};
use capture::CaptureManager;
use compositor::{AlphaCompositor, QuadPushConstants};
use egui_ash_renderer::{allocator::DefaultAllocator, DynamicRendering, Options, RenderMode, Renderer};
use windows::{
    core::{w, PWSTR},
    Win32::{
        Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, TRUE},
        Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
        System::{
            Registry::{
                RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD,
                REG_OPTION_NON_VOLATILE,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetClassNameW, GetSystemMetrics, GetWindow, GetWindowRect,
            GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
            SetWindowDisplayAffinity, GW_OWNER, SM_CXSCREEN, SM_CYSCREEN,
            WDA_EXCLUDEFROMCAPTURE,
        },
    },
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle},
    window::{Window, WindowId},
};

#[derive(Clone, Debug)]
struct WindowInfo {
    hwnd: isize,
    owner_hwnd: isize,
    pid: u32,
    exe_name: String,
    class_name: String,
    title: String,
    rect: RECT,
}

fn get_exe_name_for_pid(pid: u32) -> String {
    if pid == 0 {
        return String::from("unknown.exe");
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::from("system.exe");
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
            .is_ok();
        let _ = CloseHandle(handle);

        if !ok || size == 0 {
            return String::from("unknown.exe");
        }
        let full_path = String::from_utf16_lossy(&buf[..size as usize]);
        full_path
            .rsplit('\\')
            .next()
            .unwrap_or("unknown.exe")
            .to_lowercase()
    }
}

fn set_windows_toasts_enabled(enabled: bool) {
    let val: u32 = if enabled { 1 } else { 0 };
    unsafe {
        let mut hkey = HKEY::default();
        let subkey = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings");
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
            .is_ok()
        {
            let value_name = w!("NOC_GLOBAL_SETTING_TOASTS_ENABLED");
            let bytes = val.to_le_bytes();
            let _ = RegSetValueExW(hkey, value_name, 0, REG_DWORD, Some(&bytes));
        }
    }
}

fn enumerate_windows(ignore_a: HWND, ignore_b: HWND) -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    let mut state = (ignore_a, ignore_b, &mut windows);

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let (ignore_a, ignore_b, list) =
                &mut *(lparam.0 as *mut (HWND, HWND, &mut Vec<WindowInfo>));

            if hwnd == *ignore_a
                || hwnd == *ignore_b
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
            {
                return TRUE;
            }

            let mut cloaked: u32 = 0;
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut _ as *mut _,
                std::mem::size_of::<u32>() as u32,
            );
            if cloaked != 0 {
                return TRUE;
            }

            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);

            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if width < 20 || height < 16 {
                return TRUE;
            }

            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let exe_name = get_exe_name_for_pid(pid);

            let mut class_buf = [0u16; 256];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);

            let mut title_buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, &mut title_buf);
            let title = if len == 0 {
                if width < 320 && height < 70 {
                    return TRUE;
                }
                if exe_name == "explorer.exe"
                    || exe_name == "shellexperiencehost.exe"
                    || exe_name == "searchhost.exe"
                    || exe_name == "textinputhost.exe"
                {
                    return TRUE;
                }
                String::from("[Untitled Overlay]")
            } else {
                String::from_utf16_lossy(&title_buf[..len as usize])
            };

            let owner_hwnd = GetWindow(hwnd, GW_OWNER)
                .map(|h| h.0 as isize)
                .unwrap_or(0);

            list.push(WindowInfo {
                hwnd: hwnd.0 as isize,
                owner_hwnd,
                pid,
                exe_name,
                class_name,
                title,
                rect,
            });

            TRUE
        }
    }

    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut state as *mut _ as isize));
    }

    windows.reverse();
    windows
}

struct WindowTarget {
    window: Arc<Window>,
    hwnd: HWND,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    image_views: Vec<vk::ImageView>,
    format: vk::Format,
    extent: vk::Extent2D,
    command_buffer: vk::CommandBuffer,
    image_available_sem: vk::Semaphore,
    render_finished_sem: vk::Semaphore,
    in_flight_fence: vk::Fence,
}

impl WindowTarget {
    #[allow(clippy::too_many_arguments)]
    fn new(
        entry: &ash::Entry,
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        surface_loader: &khr::surface::Instance,
        swapchain_loader: &khr::swapchain::Device,
        command_pool: vk::CommandPool,
        event_loop: &ActiveEventLoop,
        title: &str,
        size: winit::dpi::Size,
        exclude_from_capture: bool,
    ) -> Self {
        let window_attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(size);
        let window = Arc::new(event_loop.create_window(window_attrs).unwrap());

        let hwnd = match window.window_handle().unwrap().as_raw() {
            RawWindowHandle::Win32(handle) => HWND(handle.hwnd.get() as *mut _),
            _ => panic!("Expected Win32 window handle"),
        };

        if exclude_from_capture {
            unsafe {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
        }

        let surface = unsafe {
            ash_window::create_surface(
                entry,
                instance,
                event_loop.display_handle().unwrap().as_raw(),
                window.window_handle().unwrap().as_raw(),
                None,
            )
                .unwrap()
        };

        let (swapchain, images, image_views, format, extent) = Self::create_swapchain(
            device,
            physical_device,
            surface_loader,
            surface,
            swapchain_loader,
            window.inner_size(),
            vk::SwapchainKHR::null(),
        );

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = unsafe { device.allocate_command_buffers(&alloc_info).unwrap()[0] };

        let sem_info = vk::SemaphoreCreateInfo::default();
        let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        let image_available_sem = unsafe { device.create_semaphore(&sem_info, None).unwrap() };
        let render_finished_sem = unsafe { device.create_semaphore(&sem_info, None).unwrap() };
        let in_flight_fence = unsafe { device.create_fence(&fence_info, None).unwrap() };

        Self {
            window,
            hwnd,
            surface,
            swapchain,
            images,
            image_views,
            format,
            extent,
            command_buffer,
            image_available_sem,
            render_finished_sem,
            in_flight_fence,
        }
    }

    fn create_swapchain(
        device: &ash::Device,
        physical_device: vk::PhysicalDevice,
        surface_loader: &khr::surface::Instance,
        surface: vk::SurfaceKHR,
        swapchain_loader: &khr::swapchain::Device,
        window_size: winit::dpi::PhysicalSize<u32>,
        old_swapchain: vk::SwapchainKHR,
    ) -> (
        vk::SwapchainKHR,
        Vec<vk::Image>,
        Vec<vk::ImageView>,
        vk::Format,
        vk::Extent2D,
    ) {
        let caps = unsafe {
            surface_loader
                .get_physical_device_surface_capabilities(physical_device, surface)
                .unwrap()
        };
        let formats = unsafe {
            surface_loader
                .get_physical_device_surface_formats(physical_device, surface)
                .unwrap()
        };
        let format = formats
            .iter()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .unwrap_or(&formats[0])
            .format;

        let extent = vk::Extent2D {
            width: window_size
                .width
                .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
            height: window_size
                .height
                .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
        };

        let image_count = (caps.min_image_count + 1).min(if caps.max_image_count > 0 {
            caps.max_image_count
        } else {
            u32::MAX
        });

        let create_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(image_count)
            .image_format(format)
            .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true)
            .old_swapchain(old_swapchain);

        let swapchain = unsafe { swapchain_loader.create_swapchain(&create_info, None).unwrap() };
        let images = unsafe { swapchain_loader.get_swapchain_images(swapchain).unwrap() };
        let image_views = images
            .iter()
            .map(|&image| {
                let view_info = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    });
                unsafe { device.create_image_view(&view_info, None).unwrap() }
            })
            .collect();

        (swapchain, images, image_views, format, extent)
    }

    fn recreate_swapchain(
        &mut self,
        device: &ash::Device,
        physical_device: vk::PhysicalDevice,
        surface_loader: &khr::surface::Instance,
        swapchain_loader: &khr::swapchain::Device,
    ) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        unsafe {
            device.device_wait_idle().unwrap();
            for view in self.image_views.drain(..) {
                device.destroy_image_view(view, None);
            }
            let old = self.swapchain;
            let (sc, imgs, views, fmt, ext) = Self::create_swapchain(
                device,
                physical_device,
                surface_loader,
                self.surface,
                swapchain_loader,
                size,
                old,
            );
            swapchain_loader.destroy_swapchain(old, None);
            self.swapchain = sc;
            self.images = imgs;
            self.image_views = views;
            self.format = fmt;
            self.extent = ext;
        }
    }

    unsafe fn destroy(
        &mut self,
        device: &ash::Device,
        surface_loader: &khr::surface::Instance,
        swapchain_loader: &khr::swapchain::Device,
    ) {
        unsafe {
            device.destroy_semaphore(self.image_available_sem, None);
            device.destroy_semaphore(self.render_finished_sem, None);
            device.destroy_fence(self.in_flight_fence, None);
            for view in self.image_views.drain(..) {
                device.destroy_image_view(view, None);
            }
            swapchain_loader.destroy_swapchain(self.swapchain, None);
            surface_loader.destroy_surface(self.surface, None);
        }
    }
}

struct VulkanApp {
    control_target: WindowTarget,
    canvas_target: WindowTarget,

    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    open_windows: Vec<WindowInfo>,
    hidden_hwnds: HashSet<isize>,
    known_hwnds: HashSet<isize>,
    blacklisted_exes: HashSet<String>,
    blacklisted_classes: HashSet<String>,
    new_exe_input: String,
    hide_notifications: bool,
    last_ui_refresh: Instant,

    _entry: ash::Entry,
    instance: ash::Instance,
    surface_loader: khr::surface::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_loader: khr::swapchain::Device,
    command_pool: vk::CommandPool,

    egui_renderer: ManuallyDrop<Renderer<DefaultAllocator>>,
    capture_manager: CaptureManager,
    compositor: AlphaCompositor,
}

impl VulkanApp {
    fn new(event_loop: &ActiveEventLoop) -> Self {
        let entry = unsafe { ash::Entry::load().expect("Failed to load Vulkan DLL") };
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"CloakCast")
            .api_version(vk::API_VERSION_1_3);

        let display_handle = event_loop.display_handle().unwrap().as_raw();
        let surface_extensions = ash_window::enumerate_required_extensions(display_handle).unwrap();

        let create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(surface_extensions);

        let instance = unsafe { entry.create_instance(&create_info, None).unwrap() };
        let surface_loader = khr::surface::Instance::new(&entry, &instance);

        let pdevices = unsafe { instance.enumerate_physical_devices().unwrap() };
        let (physical_device, queue_family_index) = pdevices
            .into_iter()
            .find_map(|pdevice| {
                let qfamilies =
                    unsafe { instance.get_physical_device_queue_family_properties(pdevice) };
                qfamilies.iter().enumerate().find_map(|(i, info)| {
                    if info.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                        Some((pdevice, i as u32))
                    } else {
                        None
                    }
                })
            })
            .expect("No suitable Vulkan GPU found");

        let queue_priorities = [1.0];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&queue_priorities)];

        let device_extensions = [
            khr::swapchain::NAME.as_ptr(),
            khr::external_memory_win32::NAME.as_ptr(),
        ];
        let mut dynamic_rendering_feature =
            vk::PhysicalDeviceDynamicRenderingFeatures::default().dynamic_rendering(true);

        let device_create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&device_extensions)
            .push_next(&mut dynamic_rendering_feature);

        let device = unsafe {
            instance
                .create_device(physical_device, &device_create_info, None)
                .unwrap()
        };
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
        let swapchain_loader = khr::swapchain::Device::new(&instance, &device);

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { device.create_command_pool(&pool_info, None).unwrap() };

        let control_target = WindowTarget::new(
            &entry,
            &instance,
            physical_device,
            &device,
            &surface_loader,
            &swapchain_loader,
            command_pool,
            event_loop,
            "CloakCast - Control Panel",
            LogicalSize::new(500.0, 680.0).into(),
            true,
        );

        let (screen_w, screen_h) = unsafe {
            (
                GetSystemMetrics(SM_CXSCREEN).max(1) as f64,
                GetSystemMetrics(SM_CYSCREEN).max(1) as f64,
            )
        };
        let canvas_w = (screen_w * 0.65).round() as u32;
        let canvas_h = (screen_h * 0.65).round() as u32;

        let canvas_target = WindowTarget::new(
            &entry,
            &instance,
            physical_device,
            &device,
            &surface_loader,
            &swapchain_loader,
            command_pool,
            event_loop,
            "Discord Stream Output",
            PhysicalSize::new(canvas_w, canvas_h).into(),
            false,
        );

        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &control_target.window,
            Some(control_target.window.scale_factor() as f32),
            None,
            None,
        );

        let egui_renderer = Renderer::with_default_allocator(
            &instance,
            physical_device,
            device.clone(),
            RenderMode::DynamicRendering(DynamicRendering {
                color_attachment_format: control_target.format,
                depth_attachment_format: None,
                stencil_attachment_format: None,
            }),
            Options::default(),
        )
            .expect("Failed to initialize egui-ash-renderer");

        let capture_manager = CaptureManager::new(&instance, physical_device)
            .expect("Failed to initialize Windows Graphics Capture");

        let compositor = AlphaCompositor::new(&device, canvas_target.format);

        let mut blacklisted_exes = HashSet::new();
        blacklisted_exes.insert("discord.exe".to_string());
        blacklisted_exes.insert("1password.exe".to_string());
        blacklisted_exes.insert("keepassxc.exe".to_string());
        blacklisted_exes.insert("bitwarden.exe".to_string());

        let mut blacklisted_classes = HashSet::new();
        blacklisted_classes.insert("MyDockAPP".to_string());

        let open_windows = enumerate_windows(control_target.hwnd, canvas_target.hwnd);
        let known_hwnds: HashSet<isize> = open_windows.iter().map(|w| w.hwnd).collect();

        Self {
            control_target,
            canvas_target,
            egui_ctx,
            egui_state,
            open_windows,
            hidden_hwnds: HashSet::new(),
            known_hwnds,
            blacklisted_exes,
            blacklisted_classes,
            new_exe_input: String::new(),
            hide_notifications: false,
            last_ui_refresh: Instant::now(),
            _entry: entry,
            instance,
            surface_loader,
            physical_device,
            device,
            queue,
            swapchain_loader,
            command_pool,
            egui_renderer: ManuallyDrop::new(egui_renderer),
            capture_manager,
            compositor,
        }
    }

    fn compute_effective_hidden(&mut self, windows: &[WindowInfo]) -> HashSet<isize> {
        let hidden_pids: HashSet<u32> = windows
            .iter()
            .filter(|w| self.hidden_hwnds.contains(&w.hwnd))
            .map(|w| w.pid)
            .collect();

        for win in windows {
            if !self.known_hwnds.contains(&win.hwnd) {
                self.known_hwnds.insert(win.hwnd);
                if hidden_pids.contains(&win.pid) {
                    self.hidden_hwnds.insert(win.hwnd);
                }
            }
        }

        let mut effective = self.hidden_hwnds.clone();

        for win in windows {
            if self.blacklisted_exes.contains(&win.exe_name) {
                effective.insert(win.hwnd);
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for win in windows {
                if win.owner_hwnd != 0
                    && effective.contains(&win.owner_hwnd)
                    && !effective.contains(&win.hwnd)
                {
                    effective.insert(win.hwnd);
                    changed = true;
                }
            }
        }

        for win in windows {
            if self.blacklisted_classes.contains(&win.class_name) {
                effective.insert(win.hwnd);
            }
        }

        effective
    }

    fn build_ui(&mut self, ui: &mut egui::Ui) {
        if self.last_ui_refresh.elapsed() >= Duration::from_millis(500) {
            self.open_windows =
                enumerate_windows(self.control_target.hwnd, self.canvas_target.hwnd);
            self.last_ui_refresh = Instant::now();
        }

        let effective_hidden = self.compute_effective_hidden(&self.open_windows.clone());

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("CloakCast Stream Privacy Filter");
            ui.label("Share 'Discord Stream Output' on Discord, then toggle windows below:");
            ui.add_space(6.0);

            if ui
                .checkbox(
                    &mut self.hide_notifications,
                    "Hide Windows Banner Notifications while streaming",
                )
                .changed()
            {
                set_windows_toasts_enabled(!self.hide_notifications);
            }

            ui.separator();

            ui.strong("Default Executable Blacklist (.exe)");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut self.new_exe_input);
                if ui.button("Add .exe").clicked() && !self.new_exe_input.trim().is_empty() {
                    let mut name = self.new_exe_input.trim().to_lowercase();
                    if !name.ends_with(".exe") {
                        name.push_str(".exe");
                    }
                    self.blacklisted_exes.insert(name);
                    self.new_exe_input.clear();
                }
            });

            let mut to_remove_exe = None;
            ui.horizontal_wrapped(|ui| {
                let mut sorted_exes: Vec<_> = self.blacklisted_exes.iter().cloned().collect();
                sorted_exes.sort();
                for exe in sorted_exes {
                    if ui.small_button(format!("{} [x]", exe)).clicked() {
                        to_remove_exe = Some(exe);
                    }
                }
            });

            if let Some(exe) = to_remove_exe {
                self.blacklisted_exes.remove(&exe);
            }

            if !self.blacklisted_classes.is_empty() {
                ui.add_space(4.0);
                ui.strong("Hidden Window Classes");
                let mut to_remove_class = None;
                ui.horizontal_wrapped(|ui| {
                    let mut sorted_classes: Vec<_> =
                        self.blacklisted_classes.iter().cloned().collect();
                    sorted_classes.sort();
                    for cls in sorted_classes {
                        if ui.small_button(format!("{} [x]", cls)).clicked() {
                            to_remove_class = Some(cls);
                        }
                    }
                });
                if let Some(cls) = to_remove_class {
                    self.blacklisted_classes.remove(&cls);
                }
            }

            ui.separator();

            ui.horizontal(|ui| {
                if ui.button("Refresh Now").clicked() {
                    self.open_windows =
                        enumerate_windows(self.control_target.hwnd, self.canvas_target.hwnd);
                    self.last_ui_refresh = Instant::now();
                }
                if ui.button("Show All").clicked() {
                    self.hidden_hwnds.clear();
                }
                if ui.button("Hide All").clicked() {
                    for win in &self.open_windows {
                        self.hidden_hwnds.insert(win.hwnd);
                    }
                }
            });

            ui.add_space(4.0);

            egui::ScrollArea::vertical().show(ui, |ui| {
                for win in &self.open_windows {
                    let is_blacklisted = self.blacklisted_exes.contains(&win.exe_name)
                        || self.blacklisted_classes.contains(&win.class_name);
                    let is_owner_hidden =
                        win.owner_hwnd != 0 && effective_hidden.contains(&win.owner_hwnd);
                    let mut is_hidden = effective_hidden.contains(&win.hwnd);

                    ui.horizontal(|ui| {
                        let width = win.rect.right - win.rect.left;
                        let height = win.rect.bottom - win.rect.top;
                        let suffix = if is_blacklisted {
                            " [Blacklisted]"
                        } else if is_owner_hidden {
                            " [Sub-window]"
                        } else {
                            ""
                        };

                        let label = format!(
                            "{} [{}] ({})  [{}x{}]{}",
                            win.title, win.class_name, win.exe_name, width, height, suffix
                        );

                        if ui.checkbox(&mut is_hidden, label).changed() {
                            if is_hidden {
                                self.hidden_hwnds.insert(win.hwnd);
                            } else {
                                self.hidden_hwnds.remove(&win.hwnd);
                            }
                        }

                        if !self.blacklisted_classes.contains(&win.class_name)
                            && ui
                            .small_button("Hide Class")
                            .on_hover_text(format!("Always hide class '{}'", win.class_name))
                            .clicked()
                        {
                            self.blacklisted_classes.insert(win.class_name.clone());
                        }

                        if !self.blacklisted_exes.contains(&win.exe_name)
                            && ui
                            .small_button("Blacklist .exe")
                            .on_hover_text(format!("Always hide all {} windows", win.exe_name))
                            .clicked()
                        {
                            self.blacklisted_exes.insert(win.exe_name.clone());
                        }
                    });
                }
            });
        });
    }

    fn render_control_panel(&mut self) {
        let size = self.control_target.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        unsafe {
            self.device
                .wait_for_fences(&[self.control_target.in_flight_fence], true, u64::MAX)
                .unwrap();
        }

        let acquire = unsafe {
            self.swapchain_loader.acquire_next_image(
                self.control_target.swapchain,
                u64::MAX,
                self.control_target.image_available_sem,
                vk::Fence::null(),
            )
        };

        let image_index = match acquire {
            Ok((idx, _)) => idx,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.control_target.recreate_swapchain(
                    &self.device,
                    self.physical_device,
                    &self.surface_loader,
                    &self.swapchain_loader,
                );
                return;
            }
            Err(e) => panic!("Control swapchain error: {:?}", e),
        };

        unsafe {
            self.device
                .reset_fences(&[self.control_target.in_flight_fence])
                .unwrap();
        }

        let raw_input = self.egui_state.take_egui_input(&self.control_target.window);
        let egui_ctx = self.egui_ctx.clone();
        let mut full_output = egui_ctx.run_ui(raw_input, |ui| {
            self.build_ui(ui);
        });
        self.egui_state
            .handle_platform_output(&self.control_target.window, full_output.platform_output);

        let clipped_primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        for (id, deltas) in &full_output.textures_delta.set {
            for delta in deltas {
                self.egui_renderer
                    .set_texture(self.queue, self.command_pool, *id, delta)
                    .unwrap();
            }
        }

        let cmd = self.control_target.command_buffer;
        unsafe {
            self.device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            self.device
                .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();

            let barrier_to_render = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .image(self.control_target.images[image_index as usize])
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);

            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier_to_render],
            );

            let color_attachment = vk::RenderingAttachmentInfo::default()
                .image_view(self.control_target.image_views[image_index as usize])
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.08, 0.08, 0.10, 1.0],
                    },
                });

            let rendering_info = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: self.control_target.extent,
                })
                .layer_count(1)
                .color_attachments(std::slice::from_ref(&color_attachment));

            self.device.cmd_begin_rendering(cmd, &rendering_info);
            self.egui_renderer
                .cmd_draw(
                    cmd,
                    self.control_target.extent,
                    full_output.pixels_per_point,
                    &clipped_primitives,
                )
                .unwrap();
            self.device.cmd_end_rendering(cmd);

            let barrier_to_present = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(self.control_target.images[image_index as usize])
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);

            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier_to_present],
            );

            self.device.end_command_buffer(cmd).unwrap();

            let wait_sems = [self.control_target.image_available_sem];
            let signal_sems = [self.control_target.render_finished_sem];
            let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let submit_info = vk::SubmitInfo::default()
                .wait_semaphores(&wait_sems)
                .wait_dst_stage_mask(&wait_stages)
                .command_buffers(std::slice::from_ref(&cmd))
                .signal_semaphores(&signal_sems);
            self.device
                .queue_submit(self.queue, &[submit_info], self.control_target.in_flight_fence)
                .unwrap();

            let swapchains = [self.control_target.swapchain];
            let image_indices = [image_index];
            let present_info = vk::PresentInfoKHR::default()
                .wait_semaphores(&signal_sems)
                .swapchains(&swapchains)
                .image_indices(&image_indices);

            if let Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::SUBOPTIMAL_KHR) =
                self.swapchain_loader.queue_present(self.queue, &present_info)
            {
                self.control_target.recreate_swapchain(
                    &self.device,
                    self.physical_device,
                    &self.surface_loader,
                    &self.swapchain_loader,
                );
            }
        }

        for id in &full_output.textures_delta.free {
            self.egui_renderer.free_texture(*id).unwrap();
        }
        full_output.textures_delta.clear();
    }
    fn render_stream_canvas(&mut self) {
        let size = self.canvas_target.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        unsafe {
            self.device
                .wait_for_fences(&[self.canvas_target.in_flight_fence], true, u64::MAX)
                .unwrap();
        }

        let live_windows = enumerate_windows(self.control_target.hwnd, self.canvas_target.hwnd);
        let effective_hidden = self.compute_effective_hidden(&live_windows);
        let window_rects: Vec<(isize, RECT)> =
            live_windows.iter().map(|w| (w.hwnd, w.rect)).collect();

        self.capture_manager
            .sync_and_update(&self.device, &window_rects, &effective_hidden);

        let acquire = unsafe {
            self.swapchain_loader.acquire_next_image(
                self.canvas_target.swapchain,
                u64::MAX,
                self.canvas_target.image_available_sem,
                vk::Fence::null(),
            )
        };

        let image_index = match acquire {
            Ok((idx, _)) => idx,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.canvas_target.recreate_swapchain(
                    &self.device,
                    self.physical_device,
                    &self.surface_loader,
                    &self.swapchain_loader,
                );
                return;
            }
            Err(e) => panic!("Canvas swapchain error: {:?}", e),
        };

        unsafe {
            self.device
                .reset_fences(&[self.canvas_target.in_flight_fence])
                .unwrap();

            let cmd = self.canvas_target.command_buffer;
            let dst_image = self.canvas_target.images[image_index as usize];

            self.device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            self.device
                .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();

            let mut acquired_mutexes = Vec::new();
            for win in &live_windows {
                if effective_hidden.contains(&win.hwnd) {
                    continue;
                }
                let Some(cap) = self.capture_manager.captures.get_mut(&win.hwnd) else {
                    continue;
                };
                if cap.keyed_mutex.AcquireSync(0, 50).is_err() {
                    continue;
                }
                acquired_mutexes.push(cap.keyed_mutex.clone());

                if !cap.vk_tex.initialized {
                    let src_barrier = vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .image(cap.vk_tex.image)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .dst_access_mask(vk::AccessFlags::SHADER_READ);

                    self.device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[src_barrier],
                    );
                    cap.vk_tex.initialized = true;
                }
            }

            let barrier_to_render = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);

            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier_to_render],
            );

            let color_attachment = vk::RenderingAttachmentInfo::default()
                .image_view(self.canvas_target.image_views[image_index as usize])
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.04, 0.04, 0.06, 1.0],
                    },
                });

            let rendering_info = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: self.canvas_target.extent,
                })
                .layer_count(1)
                .color_attachments(std::slice::from_ref(&color_attachment));

            self.device.cmd_begin_rendering(cmd, &rendering_info);
            self.compositor.begin_frame();

            let desk_w = GetSystemMetrics(SM_CXSCREEN).max(1) as f32;
            let desk_h = GetSystemMetrics(SM_CYSCREEN).max(1) as f32;

            for win in &live_windows {
                if effective_hidden.contains(&win.hwnd) {
                    continue;
                }
                let Some(cap) = self.capture_manager.captures.get(&win.hwnd) else {
                    continue;
                };
                if !cap.vk_tex.initialized {
                    continue;
                }

                let actual_w = cap.content_w.max(1) as f32;
                let actual_h = cap.content_h.max(1) as f32;

                let x0 = (win.rect.left as f32 / desk_w) * 2.0 - 1.0;
                let y0 = 1.0 - (win.rect.top as f32 / desk_h) * 2.0;
                let x1 = ((win.rect.left as f32 + actual_w) / desk_w) * 2.0 - 1.0;
                let y1 = 1.0 - ((win.rect.top as f32 + actual_h) / desk_h) * 2.0;

                let u_max = (actual_w / cap.vk_tex.width as f32).clamp(0.01, 1.0);
                let v_max = (actual_h / cap.vk_tex.height as f32).clamp(0.01, 1.0);

                let push = QuadPushConstants {
                    dst_rect: [x0, y0, x1, y1],
                    uv_rect: [0.0, 0.0, u_max, v_max],
                };

                self.compositor.draw_window(
                    &self.device,
                    cmd,
                    self.canvas_target.extent,
                    cap.vk_tex.view,
                    push,
                );
            }

            self.device.cmd_end_rendering(cmd);

            let barrier_to_present = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);

            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier_to_present],
            );

            self.device.end_command_buffer(cmd).unwrap();

            let wait_sems = [self.canvas_target.image_available_sem];
            let signal_sems = [self.canvas_target.render_finished_sem];
            let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let submit_info = vk::SubmitInfo::default()
                .wait_semaphores(&wait_sems)
                .wait_dst_stage_mask(&wait_stages)
                .command_buffers(std::slice::from_ref(&cmd))
                .signal_semaphores(&signal_sems);

            self.device
                .queue_submit(self.queue, &[submit_info], self.canvas_target.in_flight_fence)
                .unwrap();

            self.device
                .wait_for_fences(&[self.canvas_target.in_flight_fence], true, u64::MAX)
                .unwrap();

            for mutex in acquired_mutexes {
                let _ = mutex.ReleaseSync(0);
            }

            let swapchains = [self.canvas_target.swapchain];
            let image_indices = [image_index];
            let present_info = vk::PresentInfoKHR::default()
                .wait_semaphores(&signal_sems)
                .swapchains(&swapchains)
                .image_indices(&image_indices);

            if let Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::SUBOPTIMAL_KHR) =
                self.swapchain_loader.queue_present(self.queue, &present_info)
            {
                self.canvas_target.recreate_swapchain(
                    &self.device,
                    self.physical_device,
                    &self.surface_loader,
                    &self.swapchain_loader,
                );
            }
        }
    }
}
impl Drop for VulkanApp {
    fn drop(&mut self) {
        if self.hide_notifications {
            set_windows_toasts_enabled(true);
        }
        unsafe {
            self.device.device_wait_idle().unwrap();
            self.compositor.destroy(&self.device);
            self.capture_manager.destroy(&self.device);
            ManuallyDrop::drop(&mut self.egui_renderer);
            self.control_target
                .destroy(&self.device, &self.surface_loader, &self.swapchain_loader);
            self.canvas_target
                .destroy(&self.device, &self.surface_loader, &self.swapchain_loader);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
struct AppRunner {
    app: Option<VulkanApp>,
}

impl ApplicationHandler for AppRunner {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.app.is_none() {
            self.app = Some(VulkanApp::new(event_loop));
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(app) = &mut self.app else { return };
        if id == app.control_target.window.id() {
            let response = app
                .egui_state
                .on_window_event(&app.control_target.window, &event);
            if response.repaint {
                app.control_target.window.request_redraw();
            }

            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Resized(_) => app.control_target.recreate_swapchain(
                    &app.device,
                    app.physical_device,
                    &app.surface_loader,
                    &app.swapchain_loader,
                ),
                WindowEvent::RedrawRequested => {
                    app.render_control_panel();
                    app.control_target.window.request_redraw();
                }
                _ => {}
            }
        } else if id == app.canvas_target.window.id() {
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Resized(_) => app.canvas_target.recreate_swapchain(
                    &app.device,
                    app.physical_device,
                    &app.surface_loader,
                    &app.swapchain_loader,
                ),
                WindowEvent::RedrawRequested => {
                    app.render_stream_canvas();
                    app.canvas_target.window.request_redraw();
                }
                _ => {}
            }
        }
    }
}

fn main() {
    let event_loop = EventLoop::new().unwrap();
    let mut runner = AppRunner { app: None };
    event_loop.run_app(&mut runner).unwrap();
}