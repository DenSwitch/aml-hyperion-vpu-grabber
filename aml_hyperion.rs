use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};
use std::os::unix::io::AsRawFd;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// --- Minimal POSIX/Linux FFI (musl ARMv7) ---
extern "C" {
    fn open(pathname: *const c_char, flags: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    fn setsockopt(
        fd: c_int,
        level: c_int,
        optname: c_int,
        optval: *const c_void,
        optlen: u32,
    ) -> c_int;
    fn __errno_location() -> *mut c_int;
}

fn errno() -> i32 {
    unsafe { *__errno_location() }
}

const O_RDWR: c_int = 2;
const O_NONBLOCK: c_int = 0o4000;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
const POLLIN: i16 = 0x0001;
const MSG_DONTWAIT: c_int = 0x40;
const TIOCOUTQ: c_ulong = 0x5411;
const SIOCOUTQNSD: c_ulong = 0x894B;
const IPPROTO_IP: c_int = 0;
const IPPROTO_TCP: c_int = 6;
const IP_TOS: c_int = 1;
const IPTOS_LOWDELAY: c_int = 0x10;
const TCP_THIN_LINEAR_TIMEOUTS: c_int = 16;
const TCP_THIN_DUPACK: c_int = 17;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

// --- Linux V4L2 structs for 32-bit ARM ---
const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_FIELD_ANY: u32 = 0;
const V4L2_PIX_FMT_RGB24: u32 = u32::from_le_bytes(*b"RGB3");
const V4L2_PIX_FMT_NV21: u32 = u32::from_le_bytes(*b"NV21");

const VIDIOC_S_FMT: c_ulong = 0xc0cc5605;
const VIDIOC_G_FMT: c_ulong = 0xc0cc5604;
const VIDIOC_REQBUFS: c_ulong = 0xc0145608;
const VIDIOC_QUERYBUF: c_ulong = 0xc0445609;
const VIDIOC_QBUF: c_ulong = 0xc044560f;
const VIDIOC_DQBUF: c_ulong = 0xc0445611;
const VIDIOC_STREAMON: c_ulong = 0x40045612;
const VIDIOC_STREAMOFF: c_ulong = 0x40045613;
const VIDIOC_S_INPUT: c_ulong = 0xc0045627;
const VIDIOC_S_PARM: c_ulong = 0xc0cc5616;

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
struct V4l2Format {
    type_: u32,
    pix: V4l2PixFormat,
    _pad: [u8; 200 - std::mem::size_of::<V4l2PixFormat>()],
}

#[repr(C)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    reserved: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Timeval {
    tv_sec: i32,
    tv_usec: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Buffer {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: V4l2Timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m_offset: u32,
    length: u32,
    reserved2: u32,
    reserved: u32,
}

#[repr(C)]
struct V4l2StreamParm {
    type_: u32,
    capability: u32,
    capturemode: u32,
    timeperframe_num: u32,
    timeperframe_den: u32,
    extendedmode: u32,
    readbuffers: u32,
    _pad: [u8; 200 - 24],
}

// --- Config & Shared State ---
#[derive(Clone)]
struct Config {
    enabled: bool,
    pause_on_sleep: bool,
    host: String,
    port: u16,
    priority: i32,
    fps: u32,
    width: u32,
    height: u32,
    mode: String, // "video_osd" or "video"
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            pause_on_sleep: true,
            host: String::new(),
            port: 19400,
            priority: 100,
            fps: 30,
            width: 64,
            height: 36,
            mode: "video_osd".to_string(),
        }
    }
}

impl Config {
    fn load(path: &str) -> Self {
        let mut cfg = Self::default();
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "enabled" => cfg.enabled = v == "true" || v == "1",
                        "pause_on_sleep" => cfg.pause_on_sleep = v == "true" || v == "1",
                        "host" if !v.is_empty() => cfg.host = v.to_string(),
                        "port" => if let Ok(p) = v.parse() { cfg.port = p; },
                        "priority" => if let Ok(p) = v.parse() { cfg.priority = p; },
                        "fps" => if let Ok(f) = v.parse::<u32>() { cfg.fps = f.clamp(5, 60); },
                        "width" => if let Ok(w) = v.parse::<u32>() { cfg.width = w.clamp(32, 320); },
                        "height" => if let Ok(h) = v.parse::<u32>() { cfg.height = h.clamp(18, 180); },
                        "mode" if v == "video_osd" || v == "video" => cfg.mode = v.to_string(),
                        _ => {}
                    }
                }
            }
        }
        cfg
    }

    fn save(&self, path: &str) {
        let content = format!(
            "enabled={}\npause_on_sleep={}\nhost={}\nport={}\npriority={}\nfps={}\nwidth={}\nheight={}\nmode={}\n",
            self.enabled,
            self.pause_on_sleep,
            self.host,
            self.port,
            self.priority,
            self.fps,
            self.width,
            self.height,
            self.mode
        );
        let _ = fs::write(path, content);
    }

    fn port_type(&self) -> u32 {
        if self.mode == "video" {
            0x10000001 // VIDEO only + start_vdin_flag=1 + vdin1
        } else {
            0x11000001 // VIDEO + OSD + start_vdin_flag=1 + vdin1
        }
    }
}

struct SharedState {
    config_path: String,
    cfg: Mutex<Config>,
    gen: AtomicU64,
    status: Mutex<RuntimeStatus>,
}

#[derive(Clone, Default)]
struct RuntimeStatus {
    capturing: bool,
    connected: bool,
    sleeping: bool,
    actual_fps: f32,
    last_error: String,
}

fn build_clear_packet(priority: i32) -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&[0u8; 4]);
    let fb_start = b.len();
    b.extend_from_slice(&0u32.to_le_bytes());

    // Request vtable: field0(command_type)=4, field1(command)=8
    let req_vt = b.len() - fb_start;
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&12u16.to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());

    let req_tbl = b.len() - fb_start;
    b.extend_from_slice(&((req_tbl as i32) - (req_vt as i32)).to_le_bytes());
    b.push(3u8); // Command::Clear = 3
    b.extend_from_slice(&[0u8; 3]);
    let req_cmd_pos = b.len();
    b.extend_from_slice(&0u32.to_le_bytes());

    // Clear vtable: size=6 (padded to 8), table_size=8, field0(priority)=4
    let clr_vt = b.len() - fb_start;
    b.extend_from_slice(&6u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());

    let clr_tbl = b.len() - fb_start;
    b.extend_from_slice(&((clr_tbl as i32) - (clr_vt as i32)).to_le_bytes());
    b.extend_from_slice(&priority.to_le_bytes());

    b[fb_start..fb_start + 4].copy_from_slice(&(req_tbl as u32).to_le_bytes());
    let cmd_uoff = (clr_tbl - (req_cmd_pos - fb_start)) as u32;
    b[req_cmd_pos..req_cmd_pos + 4].copy_from_slice(&cmd_uoff.to_le_bytes());

    let payload_len = (b.len() - 4) as u32;
    b[0..4].copy_from_slice(&payload_len.to_be_bytes());
    b
}

// --- Hyperion FlatBuffers encoder ---
fn build_register_packet(origin: &str, priority: i32) -> Vec<u8> {
    let mut b = Vec::with_capacity(128);
    b.extend_from_slice(&[0u8; 4]);
    let fb_start = b.len();
    b.extend_from_slice(&0u32.to_le_bytes());

    let req_vt = b.len() - fb_start;
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&12u16.to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());

    let req_tbl = b.len() - fb_start;
    b.extend_from_slice(&((req_tbl as i32) - (req_vt as i32)).to_le_bytes());
    b.push(4u8); // Register
    b.extend_from_slice(&[0u8; 3]);
    let req_cmd_pos = b.len();
    b.extend_from_slice(&0u32.to_le_bytes());

    let reg_vt = b.len() - fb_start;
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&12u16.to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());

    let reg_tbl = b.len() - fb_start;
    b.extend_from_slice(&((reg_tbl as i32) - (reg_vt as i32)).to_le_bytes());
    let reg_origin_pos = b.len();
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&priority.to_le_bytes());

    let str_pos = b.len() - fb_start;
    b.extend_from_slice(&(origin.len() as u32).to_le_bytes());
    b.extend_from_slice(origin.as_bytes());
    b.push(0);
    while (b.len() - fb_start) % 4 != 0 {
        b.push(0);
    }

    b[fb_start..fb_start + 4].copy_from_slice(&(req_tbl as u32).to_le_bytes());
    let cmd_uoff = (reg_tbl - (req_cmd_pos - fb_start)) as u32;
    b[req_cmd_pos..req_cmd_pos + 4].copy_from_slice(&cmd_uoff.to_le_bytes());
    let origin_uoff = (str_pos - (reg_origin_pos - fb_start)) as u32;
    b[reg_origin_pos..reg_origin_pos + 4].copy_from_slice(&origin_uoff.to_le_bytes());

    let payload_len = (b.len() - 4) as u32;
    b[0..4].copy_from_slice(&payload_len.to_be_bytes());
    b
}

fn build_image_packet(buf: &mut Vec<u8>, rgb: &[u8], width: i32, height: i32) {
    buf.clear();
    buf.extend_from_slice(&[0u8; 4]);
    let fb_start = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());

    let req_vt = buf.len() - fb_start;
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&12u16.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());

    let req_tbl = buf.len() - fb_start;
    buf.extend_from_slice(&((req_tbl as i32) - (req_vt as i32)).to_le_bytes());
    buf.push(2u8); // Image
    buf.extend_from_slice(&[0u8; 3]);
    let req_cmd_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());

    // Image vtable: field0(data_type)=4, field1(data)=8, field2(duration)=12
    let img_vt = buf.len() - fb_start;
    buf.extend_from_slice(&10u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&12u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // align to 4

    // Image table (16 bytes)
    let img_tbl = buf.len() - fb_start;
    buf.extend_from_slice(&((img_tbl as i32) - (img_vt as i32)).to_le_bytes());
    buf.push(1u8); // RawImage
    buf.extend_from_slice(&[0u8; 3]);
    let img_data_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(-1i32).to_le_bytes()); // duration = -1 (infinite while connected)

    let raw_vt = buf.len() - fb_start;
    buf.extend_from_slice(&10u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&12u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    let raw_tbl = buf.len() - fb_start;
    buf.extend_from_slice(&((raw_tbl as i32) - (raw_vt as i32)).to_le_bytes());
    let raw_vec_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&width.to_le_bytes());
    buf.extend_from_slice(&height.to_le_bytes());

    let vec_pos = buf.len() - fb_start;
    buf.extend_from_slice(&(rgb.len() as u32).to_le_bytes());
    buf.extend_from_slice(rgb);
    while (buf.len() - fb_start) % 4 != 0 {
        buf.push(0);
    }

    buf[fb_start..fb_start + 4].copy_from_slice(&(req_tbl as u32).to_le_bytes());
    let cmd_uoff = (img_tbl - (req_cmd_pos - fb_start)) as u32;
    buf[req_cmd_pos..req_cmd_pos + 4].copy_from_slice(&cmd_uoff.to_le_bytes());
    let data_uoff = (raw_tbl - (img_data_pos - fb_start)) as u32;
    buf[img_data_pos..img_data_pos + 4].copy_from_slice(&data_uoff.to_le_bytes());
    let vec_uoff = (vec_pos - (raw_vec_pos - fb_start)) as u32;
    buf[raw_vec_pos..raw_vec_pos + 4].copy_from_slice(&vec_uoff.to_le_bytes());

    let payload_len = (buf.len() - 4) as u32;
    buf[0..4].copy_from_slice(&payload_len.to_be_bytes());
}

fn nv21_to_rgb24(nv21: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    out.clear();
    out.resize(w * h * 3, 0);
    let y_plane = w * h;
    for y in 0..h {
        let uv_row = y_plane + (y >> 1) * w;
        for x in 0..w {
            let yv = nv21[y * w + x] as i32;
            let uv_idx = uv_row + (x & !1);
            let v = nv21[uv_idx] as i32 - 128;
            let u = nv21[uv_idx + 1] as i32 - 128;
            let c = (yv - 16).max(0);
            let r = ((298 * c + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * u + 128) >> 8).clamp(0, 255) as u8;
            let idx = (y * w + x) * 3;
            out[idx] = r;
            out[idx + 1] = g;
            out[idx + 2] = b;
        }
    }
}

fn downsample_rgb24(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, out: &mut Vec<u8>) {
    out.clear();
    out.resize(dw * dh * 3, 0);
    let sx_step = sw / dw;
    let sy_step = sh / dh;
    if sx_step >= 2 && sy_step >= 2 && sw == dw * sx_step && sh == dh * sy_step {
        let count = (sx_step * sy_step) as u32;
        for dy in 0..dh {
            let sy0 = dy * sy_step;
            for dx in 0..dw {
                let sx0 = dx * sx_step;
                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                for y in sy0..sy0 + sy_step {
                    let row = y * sw * 3;
                    for x in sx0..sx0 + sx_step {
                        let p = row + x * 3;
                        r_sum += src[p] as u32;
                        g_sum += src[p + 1] as u32;
                        b_sum += src[p + 2] as u32;
                    }
                }
                let o = (dy * dw + dx) * 3;
                out[o] = (r_sum / count) as u8;
                out[o + 1] = (g_sum / count) as u8;
                out[o + 2] = (b_sum / count) as u8;
            }
        }
    } else {
        for dy in 0..dh {
            let sy = (dy * sh) / dh;
            for dx in 0..dw {
                let sx = (dx * sw) / dw;
                let p = (sy * sw + sx) * 3;
                let o = (dy * dw + dx) * 3;
                out[o] = src[p];
                out[o + 1] = src[p + 1];
                out[o + 2] = src[p + 2];
            }
        }
    }
}

struct MmapBuf {
    ptr: *mut c_void,
    len: usize,
}

struct V4lCapture {
    fd: c_int,
    bufs: Vec<MmapBuf>,
    width: u32,
    height: u32,
    pixfmt: u32,
}

impl Drop for V4lCapture {
    fn drop(&mut self) {
        unsafe {
            let mut ty = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            ioctl(self.fd, VIDIOC_STREAMOFF, &mut ty);
            for b in &self.bufs {
                if b.ptr != MAP_FAILED && !b.ptr.is_null() {
                    munmap(b.ptr, b.len);
                }
            }
            close(self.fd);
        }
    }
}

impl V4lCapture {
    fn open(dev: &str, width: u32, height: u32, fps: u32, port_type: u32) -> Result<Self, String> {
        let cdev = CString::new(dev).unwrap();
        let fd = unsafe { open(cdev.as_ptr(), O_RDWR | O_NONBLOCK) };
        if fd < 0 {
            return Err(format!("open({}) failed: errno={}", dev, errno()));
        }

        let mut in_port: c_uint = port_type;
        let _ = unsafe { ioctl(fd, VIDIOC_S_INPUT, &mut in_port) };

        let mut fmt: V4l2Format = unsafe { std::mem::zeroed() };
        fmt.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.pix.width = width;
        fmt.pix.height = height;
        fmt.pix.field = V4L2_FIELD_ANY;

        let mut ok_fmt = false;
        for &pf in &[V4L2_PIX_FMT_RGB24, V4L2_PIX_FMT_NV21] {
            fmt.pix.pixelformat = pf;
            if unsafe { ioctl(fd, VIDIOC_S_FMT, &mut fmt) } == 0 {
                ok_fmt = true;
                break;
            }
        }
        if !ok_fmt {
            let e = errno();
            unsafe { close(fd); }
            return Err(format!("VIDIOC_S_FMT failed: errno={}", e));
        }
        let _ = unsafe { ioctl(fd, VIDIOC_G_FMT, &mut fmt) };
        let actual_w = fmt.pix.width;
        let actual_h = fmt.pix.height;
        let chosen_fmt = fmt.pix.pixelformat;

        let mut parm: V4l2StreamParm = unsafe { std::mem::zeroed() };
        parm.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        parm.timeperframe_num = 1;
        parm.timeperframe_den = fps;
        let _ = unsafe { ioctl(fd, VIDIOC_S_PARM, &mut parm) };

        let mut req: V4l2RequestBuffers = unsafe { std::mem::zeroed() };
        req.count = 3;
        req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        req.memory = V4L2_MEMORY_MMAP;
        if unsafe { ioctl(fd, VIDIOC_REQBUFS, &mut req) } < 0 {
            let e = errno();
            unsafe { close(fd); }
            return Err(format!("VIDIOC_REQBUFS failed: errno={}", e));
        }

        let mut bufs = Vec::with_capacity(req.count as usize);
        let mut qbufs = Vec::with_capacity(req.count as usize);
        for i in 0..req.count {
            let mut vb: V4l2Buffer = unsafe { std::mem::zeroed() };
            vb.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            vb.memory = V4L2_MEMORY_MMAP;
            vb.index = i;
            if unsafe { ioctl(fd, VIDIOC_QUERYBUF, &mut vb) } < 0 {
                let e = errno();
                unsafe { close(fd); }
                return Err(format!("VIDIOC_QUERYBUF({}) failed: errno={}", i, e));
            }
            let p = unsafe {
                mmap(
                    ptr::null_mut(),
                    vb.length as usize,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    vb.m_offset as i64,
                )
            };
            if p == MAP_FAILED {
                let e = errno();
                unsafe { close(fd); }
                return Err(format!("mmap({}) failed: errno={}", i, e));
            }
            bufs.push(MmapBuf {
                ptr: p,
                len: vb.length as usize,
            });
            qbufs.push(vb);
        }
        for i in 0..req.count {
            let mut qb = qbufs[i as usize];
            if unsafe { ioctl(fd, VIDIOC_QBUF, &mut qb) } < 0 {
                let e = errno();
                unsafe { close(fd); }
                return Err(format!("VIDIOC_QBUF({}) failed: errno={}", i, e));
            }
        }

        let mut ty = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if unsafe { ioctl(fd, VIDIOC_STREAMON, &mut ty) } < 0 {
            let e = errno();
            unsafe { close(fd); }
            return Err(format!("VIDIOC_STREAMON failed: errno={}", e));
        }

        Ok(Self {
            fd,
            bufs,
            width: actual_w,
            height: actual_h,
            pixfmt: chosen_fmt,
        })
    }

    fn next_frame(&self, timeout_ms: i32) -> Result<Option<(u32, &[u8])>, String> {
        let mut pfd = PollFd {
            fd: self.fd,
            events: POLLIN,
            revents: 0,
        };
        let pr = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if pr == 0 {
            return Ok(None);
        }
        if pr < 0 {
            let e = errno();
            if e == 4 {
                return Ok(None);
            }
            return Err(format!("poll failed: errno={}", e));
        }

        let mut vb: V4l2Buffer = unsafe { std::mem::zeroed() };
        vb.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        vb.memory = V4L2_MEMORY_MMAP;
        if unsafe { ioctl(self.fd, VIDIOC_DQBUF, &mut vb) } < 0 {
            let e = errno();
            if e == 11 {
                return Ok(None);
            }
            return Err(format!("VIDIOC_DQBUF failed: errno={}", e));
        }
        let mut cur_vb = vb;
        // Drain any additional ready V4L2 buffers so we ALWAYS return the newest VPU frame (0ms FIFO lag)
        loop {
            let mut newer_vb: V4l2Buffer = unsafe { std::mem::zeroed() };
            newer_vb.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            newer_vb.memory = V4L2_MEMORY_MMAP;
            if unsafe { ioctl(self.fd, VIDIOC_DQBUF, &mut newer_vb) } == 0 {
                let _ = self.requeue(cur_vb.index);
                cur_vb = newer_vb;
            } else {
                break;
            }
        }
        let idx = cur_vb.index as usize;
        let len = if cur_vb.bytesused > 0 {
            (cur_vb.bytesused as usize).min(self.bufs[idx].len)
        } else {
            self.bufs[idx].len
        };
        let data = unsafe { slice::from_raw_parts(self.bufs[idx].ptr as *const u8, len) };
        Ok(Some((cur_vb.index, data)))
    }

    fn requeue(&self, index: u32) -> Result<(), String> {
        let mut vb: V4l2Buffer = unsafe { std::mem::zeroed() };
        vb.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        vb.memory = V4L2_MEMORY_MMAP;
        vb.index = index;
        if unsafe { ioctl(self.fd, VIDIOC_QBUF, &mut vb) } < 0 {
            return Err(format!("VIDIOC_QBUF({}) failed: errno={}", index, errno()));
        }
        Ok(())
    }
}

fn parse_reply_error(buf: &[u8]) -> Option<String> {
    // Hyperion FlatBuffers Reply packets are 4-byte BE length prefixed.
    // Normal OK Reply has plen == 24 (total 28 bytes). Error Reply has plen > 24 and an ASCII error message (>= 4 chars).
    let mut off = 0;
    while off + 8 <= buf.len() {
        let plen = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        if plen == 0 || plen > 1024 || off + 4 + plen > buf.len() {
            break;
        }
        if plen > 24 {
            let payload = &buf[off + 4..off + 4 + plen];
            let mut best = String::new();
            let mut cur = String::new();
            for &b in payload {
                if (0x20..=0x7e).contains(&b) {
                    cur.push(b as char);
                } else {
                    if cur.len() > best.len() {
                        best = cur.clone();
                    }
                    cur.clear();
                }
            }
            if cur.len() > best.len() {
                best = cur;
            }
            if best.len() >= 4 {
                return Some(best);
            }
        }
        off += 4 + plen;
    }
    None
}

fn is_device_sleeping() -> bool {
    // Fast path (~5 us, zero subprocesses): check Amlogic HDMI TX disp_mode.
    // While awake on HDMI, disp_mode is e.g. "VIC:97" or "1080p60hz".
    // During standby, disp_mode becomes "VIC:0" (or "null"/empty).
    if let Ok(dm) = fs::read_to_string("/sys/class/amhdmitx/amhdmitx0/disp_mode") {
        let dm = dm.trim();
        if !dm.is_empty() && dm != "VIC:0" && dm != "null" && dm != "off" {
            return false;
        }
    }
    // Confirm via Android screen_state ("1" = STATE_OFF / Asleep, "2" = STATE_ON / Awake)
    // so AFR refresh-rate switches (where disp_mode briefly resets while screen_state stays "2") never trigger sleep!
    if let Ok(out) = std::process::Command::new("/system/bin/getprop")
        .arg("debug.tracing.screen_state")
        .output()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        let s = s.trim();
        if !s.is_empty() {
            return s == "1";
        }
    }
    // Fallback if debug.tracing.screen_state is unavailable
    if let Ok(rdy) = fs::read_to_string("/sys/class/amhdmitx/amhdmitx0/ready") {
        return rdy.trim() == "0";
    }
    false
}

fn wait_hdmi_ready_on_wake(state: &Arc<SharedState>, my_gen: u64) {
    // Wait up to 2.5s after wakeup for amhdmitx0/ready == 1 so vdin1 opens cleanly after HDMI handshake
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(2500) {
        if state.gen.load(Ordering::Acquire) != my_gen {
            return;
        }
        match fs::read_to_string("/sys/class/amhdmitx/amhdmitx0/ready") {
            Ok(s) if s.trim() == "1" => return,
            Err(_) => return,
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn apply_low_rto_route(host: &str) {
    // Lower per-host TCP RTO minimum (15ms instead of 200ms) and enable quickack so a single
    // dropped packet/ACK during 4K60 streaming bursts doesn't stall the LED stream for 200+ ms.
    if host.is_empty() || host.starts_with("127.") || host == "localhost" {
        return;
    }
    let out = match std::process::Command::new("/system/bin/ip")
        .args(&["route", "get", host])
        .output()
        .or_else(|_| std::process::Command::new("ip").args(&["route", "get", host]).output())
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return,
    };
    let line = match out.lines().next() {
        Some(l) => l,
        None => return,
    };
    let toks: Vec<&str> = line.split_whitespace().collect();
    let dst = match toks.first() {
        Some(&ip) if ip.split('.').count() == 4 && ip.chars().all(|c| c.is_ascii_digit() || c == '.') => ip,
        _ => return,
    };
    let mut dev: Option<&str> = None;
    let mut via: Option<&str> = None;
    let mut table: Option<&str> = None;
    let mut i = 1;
    while i + 1 < toks.len() {
        match toks[i] {
            "dev" => { dev = Some(toks[i + 1]); i += 2; }
            "via" => { via = Some(toks[i + 1]); i += 2; }
            "table" => { table = Some(toks[i + 1]); i += 2; }
            _ => { i += 1; }
        }
    }
    let dev = match dev {
        Some(d) if d != "lo" => d,
        _ => return,
    };
    let dst_cidr = format!("{}/32", dst);
    let mut args: Vec<&str> = vec!["route", "replace", &dst_cidr];
    if let Some(gw) = via {
        args.push("via");
        args.push(gw);
    }
    args.push("dev");
    args.push(dev);
    if let Some(tbl) = table {
        args.push("table");
        args.push(tbl);
    }
    args.push("proto");
    args.push("static");
    if via.is_none() {
        args.push("scope");
        args.push("link");
    }
    args.extend_from_slice(&["rto_min", "15ms", "quickack", "1"]);
    let _ = std::process::Command::new("/system/bin/ip")
        .args(&args)
        .output()
        .or_else(|_| std::process::Command::new("ip").args(&args).output());
}

fn connect_hyperion(addr: &str, priority: i32) -> Option<TcpStream> {
    if let Some((host, _)) = addr.rsplit_once(':') {
        apply_low_rto_route(host);
    }
    let mut stream = TcpStream::connect(addr).ok()?;
    let _ = stream.set_nodelay(true);
    unsafe {
        let fd = stream.as_raw_fd();
        let one: c_int = 1;
        let tos: c_int = IPTOS_LOWDELAY;
        setsockopt(fd, IPPROTO_TCP, TCP_THIN_LINEAR_TIMEOUTS, &one as *const c_int as *const c_void, 4);
        setsockopt(fd, IPPROTO_TCP, TCP_THIN_DUPACK, &one as *const c_int as *const c_void, 4);
        setsockopt(fd, IPPROTO_IP, IP_TOS, &tos as *const c_int as *const c_void, 4);
    }
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let reg = build_register_packet("AmlVpuGrabber", priority);
    stream.write_all(&reg).ok()?;
    let mut tmp = [0u8; 256];
    let _ = stream.read(&mut tmp);
    Some(stream)
}

fn run_capture_loop(state: Arc<SharedState>, dev: String) {
    let mut rgb_buf: Vec<u8> = Vec::with_capacity(320 * 180 * 3);
    let mut cached_buf: Vec<u8> = Vec::with_capacity(320 * 180 * 3);
    let mut scaled_buf: Vec<u8> = Vec::with_capacity(320 * 180 * 3);
    let mut pkt_buf: Vec<u8> = Vec::with_capacity(320 * 180 * 3 + 128);
    let mut reply_buf = [0u8; 512];
    let mut was_sleeping = false;

    loop {
        let my_gen = state.gen.load(Ordering::Acquire);
        let cfg = state.cfg.lock().unwrap().clone();

        if !cfg.enabled || cfg.host.is_empty() {
            was_sleeping = false;
            {
                let mut st = state.status.lock().unwrap();
                st.capturing = false;
                st.connected = false;
                st.sleeping = false;
                st.actual_fps = 0.0;
                st.last_error = if cfg.enabled && cfg.host.is_empty() {
                    "Set Hyperion IP address in settings".to_string()
                } else {
                    String::new()
                };
            }
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        if cfg.pause_on_sleep && is_device_sleeping() {
            was_sleeping = true;
            {
                let mut st = state.status.lock().unwrap();
                st.capturing = false;
                st.connected = false;
                st.sleeping = true;
                st.actual_fps = 0.0;
                st.last_error.clear();
            }
            thread::sleep(Duration::from_millis(400));
            continue;
        }

        if was_sleeping {
            was_sleeping = false;
            wait_hdmi_ready_on_wake(&state, my_gen);
            if state.gen.load(Ordering::Acquire) != my_gen {
                continue;
            }
        }

        // Always capture >= 128x72 from vdin1 so 4K (2160p) stays within vdin1 max 32x hardware vscale limit,
        // then fast box-downsample in RAM if user selected 64x36 or 32x18.
        let hw_w = cfg.width.max(128);
        let hw_h = cfg.height.max(72);
        let cap = match V4lCapture::open(&dev, hw_w, hw_h, cfg.fps, cfg.port_type()) {
            Ok(c) => c,
            Err(e) => {
                {
                    let mut st = state.status.lock().unwrap();
                    st.capturing = false;
                    st.connected = false;
                    st.sleeping = false;
                    st.actual_fps = 0.0;
                    st.last_error = e;
                }
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        let addr = format!("{}:{}", cfg.host, cfg.port);
        let frame_interval = if cfg.fps == 0 || cfg.fps >= 60 {
            Duration::from_micros(0)
        } else {
            Duration::from_micros((1_000_000 / cfg.fps as u64).saturating_sub(2500))
        };

        let mut stream = connect_hyperion(&addr, cfg.priority);
        {
            let mut st = state.status.lock().unwrap();
            st.capturing = true;
            st.sleeping = false;
            st.connected = stream.is_some();
            if stream.is_none() {
                st.last_error = format!("Cannot connect to {}", addr);
            } else {
                st.last_error.clear();
            }
        }

        let mut last_send = Instant::now() - frame_interval;
        let mut last_reconnect = Instant::now();
        let mut last_sleep_check = Instant::now();
        let mut fps_window_start = Instant::now();
        let mut fps_frames: u32 = 0;
        let mut consecutive_timeouts: u32 = 0;
        let mut entered_sleep = false;

        loop {
            if state.gen.load(Ordering::Acquire) != my_gen {
                break;
            }

            if cfg.pause_on_sleep && last_sleep_check.elapsed() >= Duration::from_millis(500) {
                last_sleep_check = Instant::now();
                if is_device_sleeping() {
                    entered_sleep = true;
                    break;
                }
            }

            match cap.next_frame(500) {
                Ok(Some((idx, data))) => {
                    consecutive_timeouts = 0;
                    let now = Instant::now();
                    if now.duration_since(last_send) >= frame_interval {
                        if stream.is_none() && now.duration_since(last_reconnect) >= Duration::from_secs(2) {
                            last_reconnect = now;
                            stream = connect_hyperion(&addr, cfg.priority);
                            let mut st = state.status.lock().unwrap();
                            st.connected = stream.is_some();
                            if stream.is_some() {
                                st.last_error.clear();
                            }
                        }

                        // Low-latency backpressure (see AGENTS.md 4.10):
                        //  * SIOCOUTQNSD = bytes the kernel has NOT yet put on the wire. If a previous frame
                        //    is still waiting there (cwnd collapsed / link congested), drop this frame so stale
                        //    frames never pile up in Send-Q.
                        //  * TIOCOUTQ = unsent + sent-but-unACKed. Do NOT gate on ACKs of a single frame:
                        //    a single lost ACK (common when YouTube bursts saturate the 100 Mbps downlink)
                        //    would otherwise freeze the stream until the 200+ ms RTO. Keep sending; the next
                        //    frame's ACK cumulatively covers the lost one and real data loss is repaired by
                        //    SACK/RACK fast retransmit within a few ms. Hard cap: 4 frames in flight.
                        let frame_bytes = (cfg.width * cfg.height * 3 + 256) as c_int;
                        let max_inflight = frame_bytes * 4;
                        let mut can_send = false;
                        if let Some(ref s) = stream {
                            let fd = s.as_raw_fd();
                            let mut notsent: c_int = 0;
                            let mut outq: c_int = 0;
                            let nsd_ok = unsafe { ioctl(fd, SIOCOUTQNSD, &mut notsent) } == 0;
                            let outq_ok = unsafe { ioctl(fd, TIOCOUTQ, &mut outq) } == 0;
                            can_send = (!nsd_ok || notsent == 0) && (!outq_ok || outq <= max_inflight);
                        }

                        if can_send {
                            last_send = now;
                            let raw_rgb: &[u8] = if cap.pixfmt == V4L2_PIX_FMT_RGB24 {
                                let need = (cap.width * cap.height * 3) as usize;
                                &data[..need.min(data.len())]
                            } else {
                                nv21_to_rgb24(data, cap.width as usize, cap.height as usize, &mut rgb_buf);
                                &rgb_buf
                            };

                            let (send_rgb, send_w, send_h): (&[u8], i32, i32) =
                                if cfg.width < cap.width || cfg.height < cap.height {
                                    // Copy once from uncached CMA mmap buffer into cached RAM (burst memcpy)
                                    // before pixel-wise box averaging, cutting Cortex-A55 CPU from ~28% to ~2%!
                                    cached_buf.clear();
                                    cached_buf.extend_from_slice(raw_rgb);
                                    downsample_rgb24(
                                        &cached_buf,
                                        cap.width as usize,
                                        cap.height as usize,
                                        cfg.width as usize,
                                        cfg.height as usize,
                                        &mut scaled_buf,
                                    );
                                    (&scaled_buf, cfg.width as i32, cfg.height as i32)
                                } else {
                                    (raw_rgb, cap.width as i32, cap.height as i32)
                                };

                            if let Some(ref mut s) = stream {
                                build_image_packet(&mut pkt_buf, send_rgb, send_w, send_h);
                            match s.write_all(&pkt_buf) {
                                Ok(()) => {
                                    let fd = s.as_raw_fd();
                                    let mut closed = false;
                                    let mut reply_err: Option<String> = None;
                                    loop {
                                        let r = unsafe {
                                            recv(fd, reply_buf.as_mut_ptr() as *mut c_void, reply_buf.len(), MSG_DONTWAIT)
                                        };
                                        if r == 0 {
                                            closed = true;
                                            break;
                                        }
                                        if r < 0 {
                                            break;
                                        }
                                        if let Some(err) = parse_reply_error(&reply_buf[..r as usize]) {
                                            reply_err = Some(err);
                                        }
                                    }
                                    if closed {
                                        stream = None;
                                        let mut st = state.status.lock().unwrap();
                                        st.connected = false;
                                        st.last_error = "Hyperion closed connection".to_string();
                                    } else if let Some(err) = reply_err {
                                        let reg = build_register_packet("AmlVpuGrabber", cfg.priority);
                                        if s.write_all(&reg).is_err() {
                                            stream = None;
                                        }
                                        let mut st = state.status.lock().unwrap();
                                        st.last_error = format!("Hyperion: {} (re-registered)", err);
                                    } else {
                                        fps_frames += 1;
                                    }
                                }
                                Err(e) => {
                                    stream = None;
                                    let mut st = state.status.lock().unwrap();
                                    st.connected = false;
                                    st.last_error = format!("Send error: {}", e);
                                }
                            }
                            }
                        }

                        let dt = now.duration_since(fps_window_start).as_secs_f32();
                        if dt >= 1.0 {
                            let cur_fps = fps_frames as f32 / dt;
                            fps_frames = 0;
                            fps_window_start = now;
                            let mut st = state.status.lock().unwrap();
                            st.actual_fps = cur_fps;
                            st.connected = stream.is_some();
                            if cur_fps > 1.0 && stream.is_some() {
                                st.last_error.clear();
                            }
                        }
                    }

                    if let Err(e) = cap.requeue(idx) {
                        let mut st = state.status.lock().unwrap();
                        st.last_error = e;
                        break;
                    }
                }
                Ok(None) => {
                    if cfg.pause_on_sleep && is_device_sleeping() {
                        entered_sleep = true;
                        break;
                    }
                    consecutive_timeouts += 1;
                    if consecutive_timeouts >= 4 {
                        {
                            let mut st = state.status.lock().unwrap();
                            st.actual_fps = 0.0;
                            st.last_error = "Reopening VPU capture (mode/video switch)...".to_string();
                        }
                        break;
                    }
                }
                Err(e) => {
                    {
                        let mut st = state.status.lock().unwrap();
                        st.actual_fps = 0.0;
                        st.last_error = e;
                    }
                    break;
                }
            }
        }

        // Send explicit Clear packet when turning off or entering sleep so LEDs turn off immediately
        let now_disabled = !state.cfg.lock().unwrap().enabled;
        if entered_sleep || now_disabled {
            if let Some(ref mut s) = stream {
                let clr = build_clear_packet(cfg.priority);
                let _ = s.write_all(&clr);
                let _ = s.flush();
            }
        }

        drop(stream);
        drop(cap);
        if entered_sleep {
            was_sleeping = true;
            let mut st = state.status.lock().unwrap();
            st.capturing = false;
            st.connected = false;
            st.sleeping = true;
            st.actual_fps = 0.0;
            st.last_error.clear();
        } else {
            thread::sleep(Duration::from_millis(500));
        }
    }
}

// --- Embedded Web UI & REST API (port 19401) ---
const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Amlogic VPU Hyperion Grabber</title>
<style>
  :root { --bg:#0f1117; --card:#181c26; --border:#272d3d; --text:#eef1f7; --muted:#8f98ab; --accent:#4f8cff; --ok:#2ecc71; --off:#e74c3c; }
  * { box-sizing:border-box; }
  body { margin:0; font-family:system-ui,-apple-system,sans-serif; background:var(--bg); color:var(--text); padding:20px; display:flex; justify-content:center; }
  .wrap { width:100%; max-width:460px; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:16px; padding:20px; margin-bottom:16px; }
  h1 { font-size:20px; margin:0 0 6px; }
  .sub { color:var(--muted); font-size:13px; margin:0 0 16px; }
  .status-row { display:flex; align-items:center; justify-content:space-between; gap:12px; }
  .badge { display:inline-flex; align-items:center; gap:8px; padding:6px 12px; border-radius:999px; font-size:13px; font-weight:600; background:#232938; }
  .dot { width:10px; height:10px; border-radius:50%; background:var(--off); }
  .dot.on { background:var(--ok); box-shadow:0 0 8px var(--ok); }
  .dot.sleep { background:#f1c40f; box-shadow:0 0 8px #f1c40f; }
  .btn-toggle { border:none; border-radius:12px; padding:12px 22px; font-size:15px; font-weight:700; cursor:pointer; color:#fff; background:var(--accent); transition:.15s; }
  .btn-toggle.on { background:var(--off); }
  .btn-toggle:focus { outline:3px solid #fff; }
  .stats { margin-top:12px; font-size:13px; color:var(--muted); display:flex; justify-content:space-between; }
  .err { margin-top:8px; font-size:12px; color:#f39c12; min-height:16px; }
  label { display:block; font-size:13px; color:var(--muted); margin:12px 0 5px; }
  input, select { width:100%; padding:10px 12px; border-radius:10px; border:1px solid var(--border); background:#11141c; color:var(--text); font-size:15px; }
  .grid2 { display:grid; grid-template-columns:1fr 1fr; gap:12px; }
  .btn-save { width:100%; margin-top:18px; padding:13px; border:none; border-radius:12px; background:var(--accent); color:#fff; font-size:15px; font-weight:700; cursor:pointer; }
  .msg { text-align:center; font-size:13px; color:var(--ok); margin-top:10px; min-height:18px; }
</style>
</head>
<body>
<div class="wrap">
  <div class="card">
    <h1>Amlogic VPU Grabber</h1>
    <p class="sub">Hardware VPU loopback (vdin1 &rarr; Hyperion, zero-lag 4K60)</p>
    <div class="status-row">
      <div class="badge"><span id="dot" class="dot"></span><span id="stText">Loading...</span></div>
      <button id="toggleBtn" class="btn-toggle" onclick="toggleGrabber()">...</button>
    </div>
    <div class="stats">
      <span id="fpsText">FPS: &mdash;</span>
      <span id="connText">Hyperion: &mdash;</span>
    </div>
    <div id="errText" class="err"></div>
  </div>

  <div class="card">
    <div class="grid2">
      <div><label>Hyperion IP</label><input id="host" placeholder="192.168.1.100"></div>
      <div><label>FlatBuffers Port</label><input id="port" type="number" value="19400"></div>
    </div>
    <div class="grid2">
      <div><label>Priority</label><input id="priority" type="number" value="100"></div>
      <div><label>Frame Rate (FPS)</label>
        <select id="fps">
          <option value="15">15 FPS</option>
          <option value="30">30 FPS</option>
          <option value="60">60 FPS</option>
        </select>
      </div>
    </div>
    <div class="grid2">
      <div><label>Capture Resolution</label>
        <select id="res">
          <option value="32x18">32 &times; 18 (lowest latency)</option>
          <option value="64x36">64 &times; 36 (recommended)</option>
          <option value="128x72">128 &times; 72</option>
          <option value="192x108">192 &times; 108</option>
        </select>
      </div>
      <div><label>Capture Source</label>
        <select id="mode">
          <option value="video_osd">Video + UI (OSD)</option>
          <option value="video">Video Only</option>
        </select>
      </div>
    </div>
    <div>
      <label>Device Standby Behavior</label>
      <select id="pause_on_sleep">
        <option value="true">Pause capture &amp; clear LEDs on sleep (auto-resume on wake)</option>
        <option value="false">Keep running during sleep</option>
      </select>
    </div>
    <button class="btn-save" onclick="saveCfg()">Save &amp; Apply</button>
    <div id="msg" class="msg"></div>
  </div>
</div>
<script>
let loaded = false;
async function refresh() {
  try {
    const r = await fetch('/api/status');
    const d = await r.json();
    const dot = document.getElementById('dot');
    const st = document.getElementById('stText');
    const btn = document.getElementById('toggleBtn');
    if (d.enabled) {
      if (d.sleeping) {
        dot.className = 'dot sleep';
        st.textContent = 'Standby (Paused)';
      } else {
        dot.className = 'dot on';
        st.textContent = d.capturing ? 'Running' : 'Starting...';
      }
      btn.textContent = 'Disable';
      btn.className = 'btn-toggle on';
    } else {
      dot.className = 'dot';
      st.textContent = 'Disabled';
      btn.textContent = 'Enable';
      btn.className = 'btn-toggle';
    }
    document.getElementById('fpsText').textContent = 'FPS: ' + d.actual_fps.toFixed(1);
    document.getElementById('connText').textContent = 'Hyperion: ' + (d.sleeping ? 'paused (sleep)' : (d.connected ? 'connected' : 'disconnected'));
    document.getElementById('errText').textContent = d.last_error || '';
    if (!loaded) {
      loaded = true;
      document.getElementById('host').value = d.host;
      document.getElementById('port').value = d.port;
      document.getElementById('priority').value = d.priority;
      document.getElementById('fps').value = String(d.fps);
      document.getElementById('res').value = d.width + 'x' + d.height;
      document.getElementById('mode').value = d.mode;
      document.getElementById('pause_on_sleep').value = String(d.pause_on_sleep);
    }
  } catch (e) {}
}
async function toggleGrabber() {
  await fetch('/api/toggle', { method: 'POST' });
  refresh();
}
async function saveCfg() {
  const [w, h] = document.getElementById('res').value.split('x');
  const body = new URLSearchParams({
    host: document.getElementById('host').value.trim(),
    port: document.getElementById('port').value,
    priority: document.getElementById('priority').value,
    fps: document.getElementById('fps').value,
    width: w,
    height: h,
    mode: document.getElementById('mode').value,
    pause_on_sleep: document.getElementById('pause_on_sleep').value,
  });
  await fetch('/api/config', { method: 'POST', body });
  const m = document.getElementById('msg');
  m.textContent = 'Saved & applied!';
  setTimeout(() => m.textContent = '', 2500);
  refresh();
}
refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"#;

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn handle_http(mut stream: TcpStream, state: &Arc<SharedState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let mut header_end = None;
    let mut content_len = 0usize;

    loop {
        match stream.read(&mut tmp) {
            Ok(n) if n > 0 => {
                raw.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hend = pos + 4;
                        header_end = Some(hend);
                        let hdr_str = String::from_utf8_lossy(&raw[..hend]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(hend) = header_end {
                    if raw.len() >= hend + content_len {
                        break;
                    }
                }
                if raw.len() > 16384 {
                    break;
                }
            }
            _ => break,
        }
    }
    if raw.is_empty() {
        return;
    }
    let req = String::from_utf8_lossy(&raw);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    let (status_line, content_type, body) = match (method, path) {
        ("GET", "/") => ("200 OK", "text/html; charset=utf-8", INDEX_HTML.to_string()),
        ("GET", "/api/status") => {
            let cfg = state.cfg.lock().unwrap().clone();
            let st = state.status.lock().unwrap().clone();
            let json = format!(
                "{{\"enabled\":{},\"pause_on_sleep\":{},\"sleeping\":{},\"capturing\":{},\"connected\":{},\"actual_fps\":{:.1},\"host\":\"{}\",\"port\":{},\"priority\":{},\"fps\":{},\"width\":{},\"height\":{},\"mode\":\"{}\",\"last_error\":\"{}\"}}",
                cfg.enabled,
                cfg.pause_on_sleep,
                st.sleeping,
                st.capturing,
                st.connected,
                st.actual_fps,
                json_escape(&cfg.host),
                cfg.port,
                cfg.priority,
                cfg.fps,
                cfg.width,
                cfg.height,
                json_escape(&cfg.mode),
                json_escape(&st.last_error)
            );
            ("200 OK", "application/json", json)
        }
        ("POST", "/api/toggle") => {
            {
                let mut cfg = state.cfg.lock().unwrap();
                cfg.enabled = !cfg.enabled;
                cfg.save(&state.config_path);
            }
            state.gen.fetch_add(1, Ordering::Release);
            ("200 OK", "application/json", "{\"ok\":true}".to_string())
        }
        ("POST", "/api/config") => {
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
            {
                let mut cfg = state.cfg.lock().unwrap();
                for pair in body_str.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        let v = v.trim();
                        match k {
                            "enabled" => cfg.enabled = v == "true" || v == "1",
                            "pause_on_sleep" => cfg.pause_on_sleep = v == "true" || v == "1",
                            "host" if !v.is_empty() => cfg.host = v.to_string(),
                            "port" => if let Ok(p) = v.parse() { cfg.port = p; },
                            "priority" => if let Ok(p) = v.parse() { cfg.priority = p; },
                            "fps" => if let Ok(f) = v.parse::<u32>() { cfg.fps = f.clamp(5, 60); },
                            "width" => if let Ok(w) = v.parse::<u32>() { cfg.width = w.clamp(32, 320); },
                            "height" => if let Ok(h) = v.parse::<u32>() { cfg.height = h.clamp(18, 180); },
                            "mode" if v == "video_osd" || v == "video" => cfg.mode = v.to_string(),
                            _ => {}
                        }
                    }
                }
                cfg.save(&state.config_path);
            }
            state.gen.fetch_add(1, Ordering::Release);
            ("200 OK", "application/json", "{\"ok\":true}".to_string())
        }
        _ => ("404 Not Found", "text/plain", "Not Found".to_string()),
    };

    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n{}",
        status_line,
        content_type,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut config_path = "/data/adb/aml_hyperion.conf".to_string();
    let mut dev = "/dev/video12".to_string();
    let mut web_port: u16 = 19401;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => { config_path = args[i + 1].clone(); i += 1; }
            "--dev" if i + 1 < args.len() => { dev = args[i + 1].clone(); i += 1; }
            "--web-port" if i + 1 < args.len() => { web_port = args[i + 1].parse().unwrap_or(19401); i += 1; }
            _ => {}
        }
        i += 1;
    }

    let cfg = Config::load(&config_path);
    cfg.save(&config_path);

    let state = Arc::new(SharedState {
        config_path,
        cfg: Mutex::new(cfg),
        gen: AtomicU64::new(1),
        status: Mutex::new(RuntimeStatus::default()),
    });

    let cap_state = Arc::clone(&state);
    thread::spawn(move || run_capture_loop(cap_state, dev));

    if let Ok(listener) = TcpListener::bind(("0.0.0.0", web_port)) {
        for stream in listener.incoming().flatten() {
            let st = Arc::clone(&state);
            thread::spawn(move || handle_http(stream, &st));
        }
    } else {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
}
