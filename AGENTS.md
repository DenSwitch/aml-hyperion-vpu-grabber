# AGENTS.md — Architecture, Investigation Log & Engineering Guide

This document records the complete root-cause investigation, dead ends, hardware/kernel discoveries, protocol pitfalls, and architectural decisions made while developing **Amlogic VPU Hyperion Grabber** (`aml_hyperion`). Future AI agents and contributors MUST read this before modifying the codebase.

---

## 1. Problem Statement & Target Environment

- **Target Hardware:** Mecool KM6 (Amlogic S905X4 / `sc2` platform, 2 GB RAM, 100 Mbps Ethernet `dwmac`, Mali-G31 GPU)
- **Firmware:** Slimbox TV ATV 11.45 (Android 11, Linux kernel `5.4.125-android11-2`, 64-bit `aarch64` kernel running 32-bit `armeabi-v7a` Android userspace, Magisk 24.3 root)
- **Original Symptom:** Standard Android screen grabbers (`Hyperion Android Grabber` and forks using Android's `MediaProjection` + `VirtualDisplay` + `ImageReader`), `screencap`, and Android's "Simulate secondary displays" developer overlay ALL capture **100% pure black (`RGB [0, 0, 0]`)** whenever hardware-accelerated video plays in YouTube, SmartTube, Nova, Vimu, VLC, NextPlayer, MX Player (`HW`), etc., even for non-DRM (`isSecure=false`, `hasProtectedContent=false`) content.

---

## 2. Chronological Investigation & Dead Ends (Why Naive Fixes Fail)

### Phase 1: Tracing SurfaceFlinger, OMX2 & `meson_uvm_allocator`

1. **SurfaceFlinger Inspection (`dumpsys SurfaceFlinger`):**
   - During 4K60 VP9 playback in SmartTube (`org.smarttube.beta`), the video `SurfaceView` layer had `isSecure=false` and `hasProtectedContent=false` — ruling out Widevine DRM / `FLAG_SECURE`.
   - On the primary HDMI display, `hwcomposer.amlogic.so` composed the video layer as `DEVICE` (`video_composer.0 -> video_render.0` in `/sys/class/vfm/map`), feeding Amlogic's dedicated hardware video plane directly.
   - On any `VirtualDisplay` (`HyperionScreenEncoder`) or `screencap`, SurfaceFlinger is forced to use `CLIENT` composition (`RenderEngine` on the Mali-G31 GPU) to sample the `BufferQueueLayer` (`activeBuffer=[3840x2160:3840,Unknown 0x000011]`, usage `0x408033` / `0x400200` containing `GRALLOC_USAGE_AML_VIDEO_OVERLAY = 0x400000`).
2. **Kernel Root Cause (`dmesg`):**
   - Running `screencap` or keeping `HyperionScreenEncoder` active spammed `dmesg` with:
     ```text
     MUA: gpu_realloc: screen cap should not access the uvm buffer.
     ```
   - `MUA` is Amlogic's **Meson UVM Allocator** (`meson_uvm_allocator` inside the `aml_media` kernel module). Hardware decoders (`OMX.amlogic.*.decoder.awesome2`) allocate **UVM (Unified Video Memory)** DMA-buf handles pointing to AFBC-compressed VPU frames rather than GPU-readable linear textures. By default, `/sys/module/aml_media/parameters/enable_screencap` is `0`, so `meson_uvm_allocator` explicitly blocks GPU/CPU mapping of UVM buffers and returns zeroed memory (pure black).

### Phase 2: Dead End #1 — `enable_screencap=1` with Stock AFBC

- **Experiment:** Set `echo 1 > /sys/module/aml_media/parameters/enable_screencap`.
- **Result:** `screencap` and `HyperionAndroidGrabber` immediately received full-color frames (`99.5%` non-zero pixels), **HOWEVER** `dmesg` revealed a catastrophic bottleneck:
  ```text
  FBC Decompress time: 765ms
  bitblk time: 56ms
  ```
- **Why it failed:** Because the V4L2/OMX2 decoder outputs AFBC-compressed frames (`mDoubleWriteMode = 3`), `meson_uvm_allocator::gpu_realloc` had to run **software AFBC decompression on the CPU** for every captured 4K frame (`~600–765 ms` per frame = `~1.2 FPS` and heavy CPU load). Testing `vendor.media.omx2.dw=1` (AFBC + 1:1 linear double-write) still triggered the `fbc decoder path` (`vf->type: 0x501080` has `VIDTYPE_COMPRESS` set -> `599 ms` per frame).

### Phase 3: Dead End #2 — `enable_screencap=1` + `vendor.media.omx2.dw=16`

- **Experiment:** Set `vendor.media.omx2.dw=16` (`0x10`, uncompressed linear 8-bit YUV output from hardware decoder, bypassing AFBC).
- **Result:** Software `FBC Decompress` disappeared (`v4lvideo_data_copy` via hardware GE2D took `0.13 ms`), **HOWEVER** two severe regressions occurred on real 4K60 playback:
  1. **Severe Memory Thrashing & 4K60 Stutter:** Uncompressed 4K NV21 buffers are `12.4 MB` each. Between 15–20 decoder buffers and `gpu_realloc` shadow allocations, ~350+ MB of extra CMA/RAM was consumed on a 2 GB box, driving `kswapd0` to `48% CPU`, exhausting swap (`0 free`), and making 4K60/1080p60 playback stutter badly.
  2. **Green Color Cast:** `v4lvideo_data_copy` (`ge2d_config.src_para.format: 0x01020007`) copied aligned `2176`-line UV planes with mismatched NV12/NV21 plane offsets/order, overlaying a strong green filter across captured video.
- **Lesson:** Forcing `SurfaceFlinger` + `meson_uvm_allocator` to copy full 4K buffers into GPU-accessible RAM just so `MediaProjection` can shrink them to `32×18` or `128×72` is **architecturally wrong** on Amlogic SoCs. Also, modifying `vendor.media.omx2.*` properties globally breaks third-party apps (e.g., setting `vendor.media.omx2.use_nv21=0` caused **MX Player `HW+`** to swap U and V channels, turning orange into blue on screen because `HW+` expects Amlogic's default `NV21` output in non-tunneled OpenGL mode). **Never modify `enable_screencap` or `vendor.media.omx*` properties.**

---

## 3. The Winning Architecture: Hardware VPU Loopback (`vdin1` → `amlvideo2`)

Inspecting `/sys/class/vfm/map`, `/sys/class/vdin/vdin1`, `/sys/class/video4linux/video*`, and Amlogic's vendor `screencontrol` HAL (`/vendor/lib/hw/screen_source.amlogic.so` + `/vendor/bin/screencatch`) revealed Amlogic's dedicated hardware loopback pipeline:

```text
[VPU Post-Blend Output (4K60 Video + HDR/SDR + OSD UI)]
                     │ (internal VPU loopback port 0xa006)
                     ▼
                 [ vdin1 ]  (Hardware color-matrix YUV->RGB + hardware downscaler)
                     │ (VFM map: default_amlvideo2 { vdin1 -> amlvideo2.1 })
                     ▼
          [ /dev/video12 (amlvideo2) ]  (Standard V4L2 capture node, RGB24 MMAP)
                     │
                     ▼
           [ aml_hyperion daemon ]  (Static Rust ARMv7 binary, <3% CPU, ~0.5 MB RSS)
                     │
                     ├──► TCP :19400  Hyperion FlatBuffers (Register / RawImage / Clear)
                     └──► HTTP :19401 Embedded Web UI & JSON REST API
```

### Why This Architecture Wins Completely
1. **100% Zero Impact on Video Playback:** `enable_screencap` stays `0` and all `vendor.media.omx*` properties remain completely stock. Hardware AFBC, 4K60, HDR/SDR, and all players (SmartTube, YouTube, Nova, Vimu, VLC, Kodi, MX Player `HW` & `HW+`) run at full native speed with `0%` `kswapd0` pressure.
2. **True Hardware Downscaling & Native RGB24:** `vdin1` + `amlvideo2` downscales `3840×2160` directly to `128×72` in hardware and outputs **`V4L2_PIX_FMT_RGB24` (`RGB3`)** directly into 3 small `30 KB` MMAP buffers — zero GPU load and zero YUV-to-RGB math on the CPU.
3. **Selectable Source (`VIDIOC_S_INPUT`):**
   - Tracing `/vendor/bin/screencatch` with `echo 1 > /sys/module/aml_media/parameters/amlvideo2_dbg_en` revealed the exact `VIDIOC_S_INPUT` bitmask expected by `amlvideo2`:
     - **`0x11000001`**: `video + osd` (`port: 0xa006` = `TVIN_PORT_VIU1_WB0_POST_BLEND`), `start_vdin_flag = 1`, `vdin_device_num = 1` (`vdin1`).
     - **`0x10000001`**: `video only`, `start_vdin_flag = 1`, `vdin_device_num = 1` (`vdin1`).

---

## 4. Critical Low-Level Bugs & Pitfalls Solved During Development

Every item below caused a real failure on hardware and is solved in `aml_hyperion.rs`:

### 4.1. Musl ARMv7 `mmap` 64-bit `off_t` (`EINVAL` on `VIDIOC_QBUF(1)`)
- **Symptom:** When compiling for `armv7-unknown-linux-musleabihf`, `VIDIOC_QBUF(0)` (`m_offset = 0x0`) succeeded, while `VIDIOC_QBUF(1)` (`m_offset = 0x8000`) failed with `errno = 22 (EINVAL)`.
- **Root Cause:** Even on 32-bit ARMv7, `musl` libc defines `off_t` as **64-bit (`i64`)**. Declaring `extern "C" fn mmap(..., offset: isize)` (32-bit) passed garbage in the high register half for any non-zero `m_offset`, leaving buffer `>= 1` unmapped in `amlvideo2`'s `videobuf` state.
- **Fix:** `offset: i64` in the `mmap` FFI signature (`vb.m_offset as i64`).

### 4.2. `vdin1` Hardware Vertical Downscaler 32× Limit on 4K
- **Symptom:** Requesting `64×36` directly from `/dev/video12` while 4K (`3840×2160`) video played logged:
  `[vdin..]vdin_set_vscale error. cannot be divided more than 31.9999.` (`2160 / 36 = 60.0 > 31.9999`).
- **Fix:** Always open `/dev/video12` at `hw_w = width.max(128)`, `hw_h = height.max(72)` (`2160 / 72 = 30.0 <= 31.9999`), and if the user selects `64×36` or `32×18`, first bulk-copy (`extend_from_slice` burst `memcpy`) from the uncached CMA `mmap` buffer into a cached `Vec<u8>` before running `downsample_rgb24()` (`2×2` or `4×4` box filter). Reading byte-by-byte directly from uncached CMA `mmap` memory stalled Cortex-A55 at `~28% CPU`; bulk-copying to cached RAM first dropped `aml_hyperion` to `~3% CPU` (and `service.sh` launches it at `nice -n 10`).

### 4.3. Hyperion FlatBuffers `Image` Table Schema (`5-Second Cutoff`)
- **Symptom:** Stream worked for ~4 seconds and then vanished from Hyperion's `priorities`, showing `"duration_ms": 85` counting down in `serverinfo`.
- **Root Cause:** In Hyperion's `hyperion_request.fbs`, **`Image` does NOT have a `priority` field** (`priority` only exists in `Register` and `Clear`):
  ```fbs
  table Image {
    data:ImageType (required); // field 0: type (u8), field 1: offset (u32)
    duration:int = -1;         // field 2: duration in ms (-1 = infinite)
  }
  ```
  Placing `priority (100)` at field 2 caused Hyperion to interpret `100` as `duration = 100 ms`!
- **Fix:** `Image` vtable has exactly 3 entries (`data_type`, `data`, `duration = -1`).

### 4.4. Non-Blocking TCP Write Partial-Frame Corruption
- **Symptom:** Setting `TcpStream::set_nonblocking(true)` caused `write_all(&pkt_buf)` on `27 KB` frames to hit `ErrorKind::WouldBlock` mid-packet; ignoring `WouldBlock` desynchronized the 4-byte FlatBuffers length framing on Hyperion's side.
- **Fix:** Keep `TcpStream` in **blocking mode** with `set_write_timeout(2s)` so `write_all` is atomic, and drain incoming Hyperion `Reply` messages non-blockingly via `recv(fd, ..., MSG_DONTWAIT)`.

### 4.5. Reconnect Priority Race Condition on Config Save
- **Symptom:** Clicking "Save & Apply" closed the old TCP connection and immediately (<1 ms) opened a new connection with the same `priority = 100`. Hyperion registered the new connection first and processed the old socket's `disconnected()` cleanup a few milliseconds later — clearing `priority = 100`!
- **Fix:**
  1. Always `sleep(500ms)` after `drop(stream)` before opening a new connection so Hyperion finishes tearing down the old session first.
  2. Parse incoming Hyperion `Reply` packets (`parse_reply_error`): normal OK replies have payload length `24` (28 bytes total); error replies (e.g. `"not registered"` after a timeout) have payload length `> 24`. If any error reply arrives, `aml_hyperion` immediately re-sends `Register`.

### 4.6. Auto-Recovery When `vdin1` Stalls Across Video/Mode Transitions
- **Symptom:** Switching videos or HDMI refresh rates (AFR) stops `vdin1` frame delivery on the existing file descriptor, leaving `poll(/dev/video12)` timing out indefinitely.
- **Fix:** After 4 consecutive `500 ms` `poll` timeouts (`2 seconds` with no frames) while awake, `run_capture_loop` breaks out, drops `/dev/video12` (`VIDIOC_STREAMOFF` + `munmap` + `close`), and reopens `/dev/video12` cleanly.

### 4.7. Eliminating Variable Latency & Bufferbloat on 100 Mbps Ethernet (`TIOCOUTQ` + FIFO Drain)
- **Symptom:** During heavy 4K60 streaming in SmartTube, higher grabber FPS (`60 FPS` @ `128×72` = `1,200 TCP segs/sec`) caused fluctuating `0.3–1.5s` LED delay. `ss -ti` revealed `1,296` TCP retransmissions and `38+ KB` queued in `Send-Q` due to burst contention on the S905X4's 100 Mbps `eth0` NIC (`dwmac` softirq).
- **Root Cause:** Reliable TCP FIFO buffered dozens of stale frames in `Send-Q` during micro-bursts, and `V4lCapture` popped the oldest queued buffer rather than the newest.
- **Fix:**
  1. **V4L2 FIFO Drain:** On wakeup in `next_frame()`, non-blockingly loop `VIDIOC_DQBUF`, requeueing older ready buffers until only the **newest** VPU frame remains (`0 ms` V4L2 queue delay).
  2. **TCP `TIOCOUTQ` (`0x5411`) Backpressure Drop:** Before sending a frame, query `ioctl(tcp_fd, TIOCOUTQ, &mut unsent)`. Note that Linux `TIOCOUTQ` includes un-ACKed in-flight bytes (`sk_wmem_queued`, affected by ~40 ms delayed ACKs), so requiring `unsent == 0` artificially caps throughput to ~24 FPS. Allowing **at most 1 frame in flight** (`unsent <= width * height * 3 + 256`) achieves full `30–60 FPS` while guaranteeing **2+ frames can never queue up** in `Send-Q`.

### 4.8. AFR-Safe Device Standby (Sleep / Wake) Detection
- **Findings Tested on Real Hardware (`input keyevent 223` / `224`):**
  - `/sys/class/drm/card0-HDMI-A-1/enabled` stays `enabled` even during sleep — **useless**.
  - During real sleep (`mWakefulness=Asleep`): `/sys/class/amhdmitx/amhdmitx0/disp_mode` becomes `VIC:0`, `/sys/class/amhdmitx/amhdmitx0/ready` becomes `0`, and `debug.tracing.screen_state` becomes `1` (`Display.STATE_OFF`).
  - During AFR HDMI refresh-rate switches: `ready` / `disp_mode` briefly reset while HDMI re-handshakes, **but `debug.tracing.screen_state` stays `2` (`Display.STATE_ON`)**.
  - Immediately after wakeup (`keyevent 224`): `screen_state` turns `2` right away, while `amhdmitx0/ready` takes ~1–1.5s to return to `1`.
- **Implementation (`is_device_sleeping` + `wait_hdmi_ready_on_wake`):**
  - Fast path (~5 µs, zero subprocesses): read `/sys/class/amhdmitx/amhdmitx0/disp_mode`. If valid and `!= "VIC:0"`, device is awake (`0%` CPU overhead during playback).
  - Only if `disp_mode == "VIC:0"`, confirm `getprop debug.tracing.screen_state == "1"` so AFR mode switches never falsely pause LEDs.
  - On entering sleep (or manual Disable): send an explicit FlatBuffers `Clear` (`command_type = 3`) packet and flush before closing TCP & `/dev/video12`, turning LEDs off immediately.
  - On wakeup: wait up to `2.5s` for `/sys/class/amhdmitx/amhdmitx0/ready == "1"` before reopening `/dev/video12`.

### 4.9. HTTP `Content-Length` Split-Read & Pre-Rooted Slimbox Magisk Installer
- **HTTP Body Split:** Some HTTP clients send headers and `POST` body in separate TCP segments; `handle_http` loops `read()` until `header_end + Content-Length` bytes arrive.
- **Slimbox TV Magisk Quirk & `ETXTBSY`:** Pre-rooted Slimbox TV firmwares ship `/system/bin/magisk` with an empty `/data/adb/magisk/` until the user opens the Magisk app and runs "Additional Setup", causing `magisk --install-module` to fail with `Incomplete Magisk install` (`util_functions.sh` missing). Furthermore, unpacking over a running `bin/aml_hyperion` fails with `Text file busy` (`ETXTBSY`).
  - `build_module.py`'s `update-binary` uses `util_functions.sh` when present, and falls back to stopping `aml_hyperion`, `rm -f "$MODPATH/bin/aml_hyperion"` (unlinking the running inode), and extracting directly to `/data/adb/modules/aml_hyperion_grabber`.
  - User config lives at `/data/adb/aml_hyperion.conf` (outside the module folder) so module updates never overwrite user settings.

---

## 5. Build & Packaging Instructions

### Prerequisites
- Rust toolchain (`rustc`) with the `armv7-unknown-linux-musleabihf` target installed:
  ```powershell
  rustup target add armv7-unknown-linux-musleabihf
  ```
- Python 3 (for deterministic Unix-permission `.zip` creation via `build_module.py`).
- Zero external C compilers, Android NDK, or Cargo crates are required — `aml_hyperion.rs` is a single self-contained file linked directly with Rust's bundled `rust-lld`.

### Compile & Build Magisk ZIP
```powershell
$lld = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-msvc\lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"
rustc --target armv7-unknown-linux-musleabihf -C linker="$lld" -C opt-level=3 -C strip=symbols aml_hyperion.rs -o aml_hyperion
python build_module.py
```
*(On Linux/macOS hosts, replace `rust-lld.exe` with the host toolchain's `rust-lld` path or `-C linker=rust-lld`.)*

### Repository Layout
- `aml_hyperion.rs` — Complete Rust daemon source (V4L2 `/dev/video12` MMAP capture, downsampler, FlatBuffers encoder, sleep/wake monitor, HTTP Web UI & REST server).
- `build_module.py` — Builds `aml-hyperion-vpu-grabber-v1.0.0.zip` with Unix `LF` line endings and executable permissions (`0755`).
- `aml-hyperion-vpu-grabber-v1.0.0.zip` — Flashable Magisk module archive.
- `README.md` — End-user documentation.

---

## 6. 4K60 High-Bitrate Network Tuning & L2 Packet Loss Investigation

### 6.1 Symptom
During high-bitrate 4K60 (especially HDR) playback in SmartTube, the Hyperion live preview and LEDs froze for 100–500 ms several times per 10 s while TV video playback itself remained smooth. Capture (`vdin1` → `/dev/video12`) was not the bottleneck; freezes were caused by network packet loss on the box's 100 Mbps Ethernet link.

### 6.2 Measured Root Cause: L2 Packet Loss on 100 Mbps Link Under Burst Load
- Video paused → 0 TCP retransmits, 0% ping loss. Video playing (25–55 Mbps QUIC download bursts) → ~5% loss.
- Directional test (host pings box 150×, compared against box MMC/ICMP counters): **7 requests never reached the box MAC (RX loss), 3 replies were sent by the box but never reached the host (TX loss)**. Box counters showed 0 RX CRC/FIFO/missed, 0 TX errors, and 0 qdisc drops — loss occurs on the wire/PHY/switch outside the kernel driver.
- Per 20 s of 4K60 playback: `RetransSegs +110…+380`, `TCPFastRetrans 73–256`, `TCPTimeouts 11–62`, `TCPDSACKRecv 14–37` (DSACK confirms spurious retransmits from lost ACKs).
- Ruled out: GSO off (no change); ping RTT remained 2–3 ms. Moving `eth0` IRQ off CPU0 to CPU3 cut retransmits by ~3×.

### 6.3 Bogus EEE (802.3az) on Amlogic Internal PHY
- PHY ID `0x01803301` (Amlogic G12A/SC2 internal PHY, `CONFIG_MESON_GXL_PHY=m`). Clause-22 MMD indirect regs 13/14 read `0xffff` → the kernel's `phy_init_eee()` believes all EEE modes are supported (`ETHTOOL_GEEE`: `active=1 adv=lp=0xe1028`, `phy_eee_wakeup_error_n=65535`). Mainline Linux fixes this with `genphy_read_mmd_unsupported` for this PHY; the vendor 5.4 kernel does not.
- Consequently `st_gmac` (`stmmac`) puts the MAC TX path into LPI constantly under load (`irq_tx_path_in_lpi_mode_n` +80,000 in 150 s, ~540/s).
- `ETHTOOL_SEEE eee_enabled=0` does not stick (triggers autoneg restart and `stmmac_mac_link_up()` unconditionally re-runs `phy_init_eee()`/`stmmac_eee_init()`). Setting `tx_lpi_timer=500` or `1000000` sticks in `ETHTOOL_GEEE` but does not stop `tx_clean` from re-arming LPI or eliminate 4K60 packet loss. Disabling EEE requires doing so on the switch/router port.

### 6.4 Mitigations Implemented in Code & Magisk Module
1. **Backpressure (`aml_hyperion.rs`):** Gate on `SIOCOUTQNSD` (`0x894B`, bytes not yet on the wire) `== 0` plus a hard cap of 4 frames in `TIOCOUTQ`, so a single lost ACK no longer freezes the stream until RTO.
2. **Automatic per-host `rto_min 15ms quickack 1` route (`apply_low_rto_route()` in `aml_hyperion.rs`):** Runs `ip route get <host>` on every (re)connect and installs `<ip>/32 [via <gw>] dev <dev> [table <table>] proto static [scope link] rto_min 15ms quickack 1`.
3. **Low-latency TCP socket options (`connect_hyperion()` in `aml_hyperion.rs`):** `TCP_NODELAY`, `TCP_THIN_LINEAR_TIMEOUTS`, `TCP_THIN_DUPACK`, and `IP_TOS = IPTOS_LOWDELAY` (maps Hyperion frames to band 0 of `eth0`'s `pfifo_fast` qdisc).
4. **Dynamic `eth0` IRQ pinning (`service.sh` in `build_module.py`):** Locates `eth0`'s IRQ in `/proc/interrupts` at boot and pins it off CPU0 to CPU3 (`echo 8 > /proc/irq/$ETH_IRQ/smp_affinity`).
5. **Resolution trade-off:** `64×36 @ 30 FPS` sends 4× fewer segments per frame than `128×72` and stays smoother (`max_gap ~170–217 ms`, `~14.5–15 FPS`) during heavy 30–45 Mbps 4K60 bursts, while 1080p/normal 4K playback is completely smooth even at `128×72`.

### 6.5 Measurements with Mitigations (20 s windows; Hyperion `imagestream` caps at ~15 FPS)
| Size | Video RX | Max Gap | Gaps >100 ms | `RetransSegs` | RTOs |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `128×72` | 37 Mbps | 365 ms | 28 | +380 | 62 |
| `64×36` | 22 Mbps | 179 ms | 6 | +110 | 11 |
| `128×72` | 27 Mbps | 431 ms | 10 | +224 | 18 |
| `64×36` | 31 Mbps | 434 ms | 16 | +192 | 31 |
