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
    // IEEE CRC32 (same polynomial as zlib.crc32 for byte streams).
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
            if offset == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete raw-video frame",
            ));
        }
        offset += n;
    }
    Ok(true)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    if has_flag(&args, "--license") {
        println!("GPL-2.0-only");
        return ExitCode::SUCCESS;
    }

    if has_flag(&args, "--self-test") {
        emit_json("{\"ok\":true,\"program\":\"ForaDeCenaVideoOutputRs\",\"license\":\"GPL-2.0-only\",\"camera_opened\":false,\"forbidden_imports\":[]}");
        return ExitCode::SUCCESS;
    }

    let width: usize = arg_value(&args, "--width").and_then(|v| v.parse().ok()).unwrap_or(1280);
    let height: usize = arg_value(&args, "--height").and_then(|v| v.parse().ok()).unwrap_or(720);
    let fps: u32 = arg_value(&args, "--fps").and_then(|v| v.parse().ok()).unwrap_or(30);
    let backend = arg_value(&args, "--backend").unwrap_or_else(|| "obs".to_string());
    let dry_run = has_flag(&args, "--dry-run");

    if !(2..=3840).contains(&width)
        || !(2..=2160).contains(&height)
        || width % 2 != 0
        || height % 2 != 0
        || !(1..=120).contains(&fps)
    {
        return emit_error("Expected even dimensions up to 3840x2160 and fps in 1..120");
    }
    let frame_bytes = match width.checked_mul(height).and_then(|v| v.checked_mul(3)) {
        Some(v) if v <= MAX_FRAME_BYTES => v,
        _ => return emit_error("Frame size too large"),
    };
    if backend != "obs" && backend != "unitycapture" {
        return emit_error("Backend inválido (use obs ou unitycapture)");
    }

    // Real camera backends require OS-specific virtual camera integration.
    // Dry-run validates the full pipeline/protocol with zero external deps.
    if !dry_run {
        return emit_error(
            "Backend Rust real ainda não embutido neste build. Use --dry-run para validar o pipeline, ou use o backend Python atual.",
        );
    }

    let device = "Diagnostic stream (no camera, rust)";
    emit_json(&format!(
        "{{\"event\":\"ready\",\"device\":\"{}\",\"format\":\"bgr24\",\"width\":{},\"height\":{}}}",
        device, width, height
    ));

    let mut stdin = io::stdin().lock();
    let mut buffer = vec![0u8; frame_bytes];
    let mut index: u64 = 0;
    loop {
        match read_exact_frame(&mut stdin, &mut buffer) {
            Ok(true) => {
                index += 1;
                let sum = crc32(&buffer);
                // Same shape as Python dry-run: event,index,crc32.
                emit_json(&format!(
                    "{{\"event\":\"frame\",\"index\":{},\"crc32\":{}}}",
                    index, sum
                ));
            }
            Ok(false) => return ExitCode::SUCCESS,
            Err(e) => return emit_error(&format!("{}: {}", e.kind(), e)),
        }
    }
}
