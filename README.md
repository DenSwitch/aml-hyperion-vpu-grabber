# Amlogic VPU Hyperion Grabber

Lightweight hardware ambilight grabber (Magisk module) originally built for **Mecool KM6 Classic / Deluxe** (Amlogic S905X4, Slimbox TV ATV 11), and designed to work on other rooted **Amlogic Android TV** boxes (S905X4, S905X3, S905Y4, S922X, etc.).

Instead of Android's `MediaProjection` API (which outputs pure black on hardware-decoded video on Amlogic Android 11+), it reads directly from the VPU hardware loopback (`vdin1` → `/dev/video12` `amlvideo2`) in native `RGB24` and streams frames to **Hyperion / Hyperion.NG** over FlatBuffers — with a built-in Web UI (`:19401`) and AFR-safe standby detection.

> <sub>**Author's Note:** Built with AI (Google Antigravity) on a **Mecool KM6 Classic** (Slimbox TV ATV 11.45). Only tested on my own box, though it should work on KM6 Deluxe and other rooted Amlogic Android TV devices exposing `/dev/video12` (`amlvideo2` / `vdin1`). See [`AGENTS.md`](AGENTS.md) for the full investigation log and technical notes if you need to adapt it.</sub>

---

## Why Standard Android Grabbers Show Black

On Amlogic Android 11+ kernels, hardware decoders (`OMX.amlogic.*.decoder.awesome2`) allocate **UVM (Unified Video Memory)** AFBC-compressed buffers routed straight to the hardware video plane (`video_composer`). When app-based grabbers use `MediaProjection` / `VirtualDisplay`, `meson_uvm_allocator` blocks GPU access and returns zeroed (black) frames:

```text
MUA: gpu_realloc: screen cap should not access the uvm buffer.
```

Enabling `enable_screencap=1` or forcing uncompressed decoder output (`vendor.media.omx2.dw=16`) causes ~600–765 ms CPU AFBC decompression stalls, heavy CMA/RAM thrashing on 4K60, or broken colors in third-party players.

This daemon leaves all decoder and kernel parameters untouched and taps Amlogic's dedicated **hardware VPU writeback (`vdin1` → `/dev/video12`)**:
- **Zero playback impact:** Works across YouTube, SmartTube, Kodi, Nova, Vimu, VLC, MX Player, NextPlayer, and system UI at 4K60 without touching OMX properties.
- **Hardware downscaling & native RGB24:** `< 3%` CPU usage and `~0.5 MB` RSS (single static Rust binary, zero runtime dependencies).
- **Low-latency network control:** V4L2 FIFO drain + `SIOCOUTQNSD`/`TIOCOUTQ` backpressure, automatic per-host `rto_min 15ms quickack 1` route, `TCP_THIN_LINEAR_TIMEOUTS` / `TCP_THIN_DUPACK`, `IPTOS_LOWDELAY`, and `eth0` IRQ pinning off CPU0.
- **AFR-safe Sleep / Wake:** Clears LEDs and releases `/dev/video12` on real standby (`disp_mode == VIC:0` + `screen_state == 1`), resuming automatically on wake without false triggers during HDMI refresh-rate switches.

## Compatibility

- **Requirements:** Rooted Amlogic Android TV box (32-bit `armeabi-v7a` userspace or 64-bit kernel with 32-bit compat) with `/dev/video12` (`amlvideo2`) and `vdin1`, plus a reachable **Hyperion / Hyperion.NG** FlatBuffers server (default port `19400`).
- **DRM content:** Hardware-encrypted Widevine L1 secure video planes (e.g. Netflix, Disney+) are protected inside ARM TrustZone/TEE and cannot be read by `vdin1`. All non-DRM hardware-decoded streams work at full speed.
- Disable or uninstall any old *Hyperion Android Grabber* APK so its `VirtualDisplay` does not waste GPU resources or conflict on the same priority.

---

## Installation

**Magisk Manager:**
1. Download `aml-hyperion-vpu-grabber-v1.0.0.zip` from [Releases](https://github.com/DenSwitch/aml-hyperion-vpu-grabber/releases/latest).
2. **Magisk → Modules → Install from storage** → select the ZIP and reboot.

**ADB (root):**
```bash
adb push aml-hyperion-vpu-grabber-v1.0.0.zip /data/local/tmp/
adb shell su -c "magisk --install-module /data/local/tmp/aml-hyperion-vpu-grabber-v1.0.0.zip && reboot"
```

<details>
<summary>Pre-rooted Slimbox fallback (if <code>magisk --install-module</code> says Incomplete Magisk install)</summary>

```bash
adb shell su -c "unzip -p /data/local/tmp/aml-hyperion-vpu-grabber-v1.0.0.zip META-INF/com/google/android/update-binary > /data/local/tmp/ub.sh && sh /data/local/tmp/ub.sh 3 0 /data/local/tmp/aml-hyperion-vpu-grabber-v1.0.0.zip && rm -f /data/local/tmp/ub.sh && reboot"
```

</details>

After reboot, open the Web UI from any browser on your LAN:
```text
http://<TV_BOX_IP>:19401/
```
Enter your **Hyperion IP**, choose resolution and FPS, and click **Save & Apply**.

---

## Configuration & HTTP API

Settings are persisted at `/data/adb/aml_hyperion.conf` (preserved across module updates):

| Setting | Key | Default | Description |
| :--- | :--- | :--- | :--- |
| **Enable / Disable** | `enabled` | `true` | Starts/stops capture; sends `Clear` to Hyperion immediately when disabled. |
| **Hyperion IP** | `host` | *(empty)* | IP address of your Hyperion / Hyperion.NG server. |
| **FlatBuffers Port** | `port` | `19400` | Hyperion FlatBuffers Server port. |
| **Priority** | `priority` | `100` | Hyperion source priority (lower number = higher priority). |
| **Frame Rate** | `fps` | `30` | `15`, `30`, or `60` FPS (`30 FPS` recommended on 100 Mbps Ethernet boxes). |
| **Resolution** | `width` / `height` | `64×36` | `32×18`, `64×36` (recommended for 4K60 HDR), `128×72`, or `192×108`. |
| **Capture Source** | `mode` | `video_osd` | `video_osd` (video + UI/subtitles) or `video` (video plane only). |
| **Pause on Sleep** | `pause_on_sleep` | `true` | Clears LEDs and releases VPU on standby; resumes on wake. |

**HTTP API (Port `19401`)** — for Home Assistant, scripts, or remote button mapping:
- `GET /api/status` — Live JSON status (`enabled`, `sleeping`, `capturing`, `connected`, `actual_fps`, config fields, `last_error`).
- `POST /api/toggle` — Toggles capture `ON` / `OFF` and saves config.
- `POST /api/config` — Updates URL-encoded fields (e.g. `host=192.168.1.50&fps=30&width=64&height=36`).

---

## Build & Uninstall

`aml_hyperion.rs` has zero external crate or NDK dependencies (Rust `musl` ARMv7 + Python 3 stdlib):

```bash
rustup target add armv7-unknown-linux-musleabihf
rustc --edition 2021 --target armv7-unknown-linux-musleabihf -C linker=rust-lld -C opt-level=3 -C strip=symbols aml_hyperion.rs -o aml_hyperion
python3 build_module.py
```

*(On Windows MSVC hosts, pass the full path to `rust-lld.exe` inside your rustup toolchain's `bin/` directory.)*

Uninstall via Magisk Manager or ADB:
```bash
adb shell su -c "rm -rf /data/adb/modules/aml_hyperion_grabber && reboot"
```
