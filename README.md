# CloakCast

**CloakCast** is a real-time Windows 11 privacy compositor written in Rust and Vulkan. It lets you share your entire desktop layout on Discord (or OBS/Zoom) while selectively hiding specific windows, without leaking private chats, browsers, or the control panel itself.

---

## How It Works

Instead of capturing your raw monitor output, CloakCast creates a virtual desktop canvas powered by **Windows Graphics Capture (WGC)** and **Vulkan**:

1. **Window Enumeration:** Scans visible, non-minimized top-level windows (`EnumWindows` + `DwmGetWindowAttribute`) in real-time back-to-front Z-order.
2. **Zero-Copy GPU Interop:** Captures each allowed window via `Windows.Graphics.Capture` into a Direct3D 11 texture and shares it directly with Vulkan (`VK_KHR_external_memory_win32` + `IDXGIKeyedMutex`) without CPU readbacks.
3. **Selective Compositing:** Blits (`vkCmdBlitImage`) only your unhidden windows onto the **Discord Stream Output** window at their exact relative monitor positions.
4. **Stealth Control Panel:** Applies `WDA_EXCLUDEFROMCAPTURE` (`SetWindowDisplayAffinity`) to the `egui` control panel so it remains invisible to screen capture tools.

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
   - **Discord Privacy Compositor - Control Panel** (hidden from screen capture)
   - **Discord Stream Output** (the composited stream canvas)
2. In **Discord**, join a voice channel, click **Share Your Screen** -> **Applications**, and select **Discord Stream Output**.
3. Use the checkboxes in the **Control Panel** to hide or reveal individual windows on your stream in real time.

---

## License

This project is licensed under the [MIT License](LICENSE).


