# CloakCast

**CloakCast** is a real-time Windows 11 privacy compositor written in Rust and Vulkan. It lets you share your entire desktop layout on Discord (or OBS/Zoom) while selectively hiding specific windows, apps, and notifications—without leaking private chats, password managers, or the control panel itself.

---

## Features

- **Selective Window Cloaking:** Toggle individual open windows on or off in real time while preserving your exact desktop layout and back-to-front Z-order.
- **Executable & Window Class Blacklists:** Automatically hide all windows belonging to specific executables (e.g., `discord.exe`, `1password.exe`, `keepassxc.exe`, `bitwarden.exe`) or backdrop overlay classes (`MyDockAPP`).
- **Smart Sub-Window Privacy:** Automatically hides newly opened popups, dialogs, and child windows belonging to hidden apps while leaving pre-existing pop-out windows untouched.
- **Windows Banner Notification Suppression:** Optional one-click toggle to mute Windows toast notifications while streaming (automatically restored on exit).
- **Zero-Copy GPU Pipeline:** Shares Direct3D 11 capture textures directly with Vulkan (`VK_KHR_external_memory_win32` + `IDXGIKeyedMutex`) with premultiplied alpha blending (`naga` WGSL -> SPIR-V) to preserve Windows 11 rounded corners and translucent overlays.
- **Stealth Control Panel:** Uses `WDA_EXCLUDEFROMCAPTURE` (`SetWindowDisplayAffinity`) so the control panel remains invisible to screen capture tools.

---

## How It Works

1. **Window Enumeration:** Scans visible, non-minimized top-level windows (`EnumWindows` + `GetWindowRect` + `DwmGetWindowAttribute`) in real-time back-to-front Z-order.
2. **Zero-Copy GPU Interop:** Captures each allowed window via `Windows.Graphics.Capture` into a shared D3D11 texture and imports it into Vulkan (`VK_KHR_external_memory_win32`) without CPU readbacks.
3. **Alpha-Blended Compositing:** Renders textured quads using a custom WGSL/SPIR-V graphics pipeline onto the **Discord Stream Output** window, preserving rounded corners and dynamic window resizing.
4. **Stealth Control Panel:** Applies `WDA_EXCLUDEFROMCAPTURE` to the `egui` control panel so you can manage privacy filters on the same monitor without viewers seeing the UI.

---

## Requirements

- **OS:** Windows 10 (build 2004+) or Windows 11
- **GPU:** Vulkan 1.3-compatible graphics card and drivers
- **Toolchain:** Rust (`stable-x86_64-pc-windows-msvc`) + Windows SDK / Visual Studio C++ Build Tools

---

## Building & Running

1. **Clone the repository:**
   ```bash
   git clone https://github.com/lammy12k/cloakcast.git
   cd cloakcast
   ```
2. **Build and run in release mode:**
   ```bash
   cargo run --release
   ```

---

## Usage

1. Launch **CloakCast**. Two windows will open:
   - **CloakCast - Control Panel** (hidden from screen capture)
   - **Discord Stream Output** (the composited stream canvas)
2. In **Discord**, join a voice channel, click **Share Your Screen** -> **Applications**, and select **Discord Stream Output**.
3. Use the **Control Panel** to hide individual windows, manage `.exe` or window class blacklists, or mute Windows banner notifications in real time.

---

## License

This project is licensed under the [MIT License](https://github.com/lammy12k/cloakcast/blob/master/LICENSE).