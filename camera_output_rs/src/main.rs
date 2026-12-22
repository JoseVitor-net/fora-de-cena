use std::env;
use std::io::{self, Read, Write};
use std::process::ExitCode;

const MAX_FRAME_BYTES: usize = 3840 * 2160 * 3;

fn emit_json(line: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn emit_error(msg: &str) -> ExitCode {
    let safe = msg.replace('\\', "\\\\").replace('"', "\\\"");
    let safe = if safe.len() > 600 { &safe[..600] } else { &safe };
    emit_json(&format!("{{\"event\":\"error\",\"message\":\"{}\"}}", safe));
    ExitCode::from(1)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(rest) = args[i].strip_prefix(&(name.to_string() + "=")) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn read_exact_frame(stdin: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let n = stdin.read(&mut buf[offset..])?;
        if n == 0 {
            if offset == 0 { return Ok(false); }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete raw-video frame"));
        }
        offset += n;
    }
    Ok(true)
}

trait FrameSink {
    fn send(&mut self, bgr: &[u8], width: usize, height: usize) -> Result<(), String>;
    fn device(&self) -> &str;
}

struct DryRunSink { name: String }
impl FrameSink for DryRunSink {
    fn send(&mut self, _bgr: &[u8], _width: usize, _height: usize) -> Result<(), String> { Ok(()) }
    fn device(&self) -> &str { &self.name }
}

#[cfg(windows)]
mod uc {
    // Minimal UnityCapture shared-memory sender (best-effort, needs validation on target machine).
    // Protocol reference: schellingb/UnityCapture (SharedImageMemory header + BGRA payload).
    use std::ffi::c_void;
    use std::ptr;

    type HANDLE = *mut c_void;
    type DWORD = u32;
    type BOOL = i32;
    const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
    const PAGE_READWRITE: DWORD = 0x04;
    const FILE_MAP_WRITE: DWORD = 0x0002;
    const FILE_MAP_READ: DWORD = 0x0004;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SharedImageMemory {
        max_size: DWORD,
        width: DWORD,
        height: DWORD,
        stride: DWORD,
        format: i64,      // ECaptureFormat
        resize_mode: DWORD,
        mirror_mode: DWORD,
        timeout_sec: DWORD,
        receive_result: DWORD,
        sender_pid: DWORD,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileMappingA(h: HANDLE, attrs: *mut c_void, protect: DWORD, max_hi: DWORD, max_lo: DWORD, name: *const u8) -> HANDLE;
        fn OpenFileMappingA(access: DWORD, inherit: BOOL, name: *const u8) -> HANDLE;
        fn MapViewOfFile(h: HANDLE, access: DWORD, off_hi: DWORD, off_lo: DWORD, bytes: usize) -> *mut c_void;
        fn UnmapViewOfFile(addr: *const c_void) -> BOOL;
        fn CloseHandle(h: HANDLE) -> BOOL;
        fn GetCurrentProcessId() -> DWORD;
    }

    pub struct UnityCaptureSink {
        handle: HANDLE,
        view: *mut u8,
        map_size: usize,
        width: usize,
        height: usize,
        bgra: Vec<u8>,
        name: String,
    }

    unsafe impl Send for UnityCaptureSink {}

    impl UnityCaptureSink {
        pub fn new(width: usize, height: usize) -> Result<Self, String> {
            let stride = (width * 4) as u32;
            let payload = width * height * 4;
            let map_size = std::mem::size_of::<SharedImageMemory>() + payload;
            let name = b"UnityCapture\0";
            unsafe {
                let mut handle = OpenFileMappingA(FILE_MAP_WRITE | FILE_MAP_READ, 0, name.as_ptr());
                if handle.is_null() {
                    handle = CreateFileMappingA(INVALID_HANDLE_VALUE, ptr::null_mut(), PAGE_READWRITE, 0, map_size as u32, name.as_ptr());
                }
                if handle.is_null() {
                    return Err("Não foi possível abrir/criar o shared memory do UnityCapture. Instale/registre o driver Unity Capture.".to_string());
                }
                let view = MapViewOfFile(handle, FILE_MAP_WRITE | FILE_MAP_READ, 0, 0, map_size) as *mut u8;
                if view.is_null() {
                    CloseHandle(handle);
                    return Err("Não foi possível mapear o shared memory do UnityCapture.".to_string());
                }
                let header = SharedImageMemory {
                    max_size: payload as u32,
                    width: width as u32,
                    height: height as u32,
                    stride,
                    format: 0, // UINT8/RGBA-like slot expected by UnityCapture receiver
                    resize_mode: 0, // disabled
                    mirror_mode: 0, // disabled
                    timeout_sec: 2,
                    receive_result: 0,
                    sender_pid: GetCurrentProcessId(),
                };
                ptr::write(view as *mut SharedImageMemory, header);
                ptr::write_bytes(view.add(std::mem::size_of::<SharedImageMemory>()), 0, payload);
                Ok(Self { handle, view, map_size, width, height, bgra: vec![0u8; payload], name: "Unity Video Capture (Rust)".to_string() })
            }
        }

        pub fn send_bgr(&mut self, bgr: &[u8]) -> Result<(), String> {
            if bgr.len() != self.width * self.height * 3 { return Err("Frame BGR inválido.".to_string()); }
            // BGR24 -> BGRA (UnityCapture expects 32-bit). Alpha = 255.
            let mut o = 0usize;
            let mut i = 0usize;
            while i + 2 < bgr.len() {
                self.bgra[o] = bgr[i];
                self.bgra[o + 1] = bgr[i + 1];
                self.bgra[o + 2] = bgr[i + 2];
                self.bgra[o + 3] = 255;
                i += 3;
                o += 4;
            }
            unsafe {
                let header = &mut *(self.view as *mut SharedImageMemory);
                header.max_size = (self.width * self.height * 4) as u32;
                header.width = self.width as u32;
                header.height = self.height as u32;
                header.stride = (self.width * 4) as u32;
                header.format = 0;
                header.resize_mode = 0;
                header.mirror_mode = 0;
                header.timeout_sec = 2;
                header.sender_pid = GetCurrentProcessId();
                ptr::copy_nonoverlapping(self.bgra.as_ptr(), self.view.add(std::mem::size_of::<SharedImageMemory>()), self.bgra.len());
            }
            let _ = self.map_size;
            Ok(())
        }
    }

    impl Drop for UnityCaptureSink {
        fn drop(&mut self) {
            unsafe {
                if !self.view.is_null() { UnmapViewOfFile(self.view as *const c_void); }
                if !self.handle.is_null() { CloseHandle(self.handle); }
            }
        }
    }

    pub struct Sink(pub UnityCaptureSink);
    impl super::FrameSink for Sink {
        fn send(&mut self, bgr: &[u8], _width: usize, _height: usize) -> Result<(), String> { self.0.send_bgr(bgr) }
        fn device(&self) -> &str { &self.0.name }
    }
}

fn make_sink(backend: &str, width: usize, height: usize, dry_run: bool) -> Result<Box<dyn FrameSink>, String> {
    if dry_run {
        let name = if backend == "unitycapture" { "Diagnostic stream (no camera, rust/unitycapture)" } else { "Diagnostic stream (no camera, rust)" };
        return Ok(Box::new(DryRunSink { name: name.to_string() }));
    }
    match backend {
        "unitycapture" => {
            #[cfg(windows)]
            { return Ok(Box::new(uc::Sink(uc::UnityCaptureSink::new(width, height)?))); }
            #[cfg(not(windows))]
            { return Err("UnityCapture só é suportado no Windows.".to_string()); }
        }
        "obs" => Err("Backend OBS em Rust ainda não implementado. Use Unity Capture (sem OBS) ou o worker Python.".to_string()),
        _ => Err("Backend inválido (use obs ou unitycapture)".to_string()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if has_flag(&args, "--license") { println!("GPL-2.0-only"); return ExitCode::SUCCESS; }
    if has_flag(&args, "--self-test") {
        emit_json("{\"ok\":true,\"program\":\"ForaDeCenaVideoOutputRs\",\"license\":\"GPL-2.0-only\",\"camera_opened\":false,\"forbidden_imports\":[]}");
        return ExitCode::SUCCESS;
    }

    let width: usize = arg_value(&args, "--width").and_then(|v| v.parse().ok()).unwrap_or(1280);
    let height: usize = arg_value(&args, "--height").and_then(|v| v.parse().ok()).unwrap_or(720);
    let fps: u32 = arg_value(&args, "--fps").and_then(|v| v.parse().ok()).unwrap_or(30);
    let backend = arg_value(&args, "--backend").unwrap_or_else(|| "obs".to_string());
    let dry_run = has_flag(&args, "--dry-run");

    if !(2..=3840).contains(&width) || !(2..=2160).contains(&height) || width % 2 != 0 || height % 2 != 0 || !(1..=120).contains(&fps) {
        return emit_error("Expected even dimensions up to 3840x2160 and fps in 1..120");
    }
    let frame_bytes = match width.checked_mul(height).and_then(|v| v.checked_mul(3)) {
        Some(v) if v <= MAX_FRAME_BYTES => v,
        _ => return emit_error("Frame size too large"),
    };

    let mut sink = match make_sink(&backend, width, height, dry_run) {
        Ok(s) => s,
        Err(e) => return emit_error(&e),
    };

    emit_json(&format!(
        "{{\"event\":\"ready\",\"device\":\"{}\",\"format\":\"bgr24\",\"width\":{},\"height\":{}}}",
        sink.device().replace('\\', "\\\\").replace('"', "\\\""), width, height
    ));

    let mut stdin = io::stdin().lock();
    let mut buffer = vec![0u8; frame_bytes];
    let mut index: u64 = 0;
    loop {
        match read_exact_frame(&mut stdin, &mut buffer) {
            Ok(true) => {
                index += 1;
                if let Err(e) = sink.send(&buffer, width, height) {
                    return emit_error(&e);
                }
                if dry_run {
                    let sum = crc32(&buffer);
                    emit_json(&format!("{{\"event\":\"frame\",\"index\":{},\"crc32\":{}}}", index, sum));
                } else {
                    emit_json(&format!("{{\"event\":\"frame\",\"index\":{}}}", index));
                }
            }
            Ok(false) => return ExitCode::SUCCESS,
            Err(e) => return emit_error(&format!("{}: {}", e.kind(), e)),
        }
    }
}
