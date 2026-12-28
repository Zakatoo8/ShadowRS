//! Build script for ShadowRS & ShadowRS-Setup:
//! 1. Procedurally renders the crisp multi-resolution ShadowRS hexagonal `.ico` (`16..256 px` PNG-in-ICO).
//! 2. Embeds the app icon, `PerMonitorV2` DPI + `asInvoker` manifest, and Win32 `VERSIONINFO` into
//!    release/debug executables via Windows SDK `rc.exe`.
//! 3. When building with `--features installer`, compresses `target/release/shadowrs.exe` (or
//!    `SHADOWRS_PAYLOAD_EXE`) with deflate into `OUT_DIR/shadowrs_payload.deflate` for single-file setup.

use std::env;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::write::ZlibEncoder;
use flate2::Compression;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SHADOWRS_PAYLOAD_EXE");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR missing"));

    // 1. Always generate crisp multi-size ICO + manifest + VERSIONINFO resource for Windows binaries.
    let ico_path = out_dir.join("shadowrs.ico");
    let ico_bytes = build_shadowrs_ico(&[16, 24, 32, 48, 64, 128, 256]);
    fs::write(&ico_path, &ico_bytes).expect("failed to write shadowrs.ico");

    let manifest_path = out_dir.join("shadowrs.manifest");
    let manifest_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.1.0.0" processorArchitecture="amd64" name="ShadowRS.App" type="win32"/>
  <description>ShadowRS - Instant Replay and Game Recorder</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;
    fs::write(&manifest_path, manifest_xml).expect("failed to write shadowrs.manifest");

    let is_installer = env::var_os("CARGO_FEATURE_INSTALLER").is_some();
    let (file_desc, internal_name, orig_filename) = if is_installer {
        ("ShadowRS Installer", "shadowrs-setup", "ShadowRS-Setup.exe")
    } else {
        (
            "ShadowRS - Instant Replay & Game Recorder",
            "shadowrs",
            "shadowrs.exe",
        )
    };

    let rc_path = out_dir.join("shadowrs.rc");
    let rc_src = format!(
        r#"1 ICON "{ico}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "ShadowRS"
            VALUE "FileDescription", "{file_desc}"
            VALUE "FileVersion", "0.1.0.0"
            VALUE "InternalName", "{internal_name}"
            VALUE "LegalCopyright", "MIT License"
            VALUE "OriginalFilename", "{orig_filename}"
            VALUE "ProductName", "ShadowRS"
            VALUE "ProductVersion", "0.1.0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#,
        ico = escape_rc_path(&ico_path),
        manifest = escape_rc_path(&manifest_path),
    );
    fs::write(&rc_path, rc_src).expect("failed to write shadowrs.rc");

    if let Some(rc_exe) = find_windows_rc_exe() {
        let res_path = out_dir.join("shadowrs.res");
        let status = Command::new(&rc_exe)
            .args([
                "/nologo",
                "/fo",
                res_path.to_str().expect("utf8 res path"),
                rc_path.to_str().expect("utf8 rc path"),
            ])
            .status();
        if let Ok(s) = status {
            if s.success() && res_path.exists() {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            } else {
                println!("cargo:warning=rc.exe exited with {s}; continuing without embedded .res");
            }
        }
    } else {
        println!("cargo:warning=Windows SDK rc.exe not found; skipping embedded icon/version resource");
    }

    // 2. When building with `--features installer`, package compressed shadowrs.exe payload.
    if env::var_os("CARGO_FEATURE_INSTALLER").is_some() {
        let payload_out = out_dir.join("shadowrs_payload.deflate");
        let payload_src = env::var("SHADOWRS_PAYLOAD_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
                    .join("target")
                    .join("release")
                    .join("shadowrs.exe")
            });

        if payload_src.is_file() {
            println!("cargo:rerun-if-changed={}", payload_src.display());
            let raw = fs::read(&payload_src).expect("failed to read shadowrs.exe payload");
            let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&raw).expect("deflate payload write failed");
            let compressed = enc.finish().expect("deflate payload finish failed");
            fs::write(&payload_out, &compressed).expect("failed to write compressed payload");
        } else {
            // Allow `cargo clippy --features installer` before the release payload exists.
            fs::write(&payload_out, []).expect("failed to write empty placeholder payload");
        }
    }
}

fn escape_rc_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\")
}

fn find_windows_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_bin) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(newest) = versions.pop() {
            return Some(newest);
        }
    }
    None
}

/// Builds a valid multi-size Windows `.ico` containing PNG-encoded RGBA frames of the ShadowRS emblem.
fn build_shadowrs_ico(sizes: &[u32]) -> Vec<u8> {
    let mut pngs: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let rgba = render_shadowrs_logo_rgba(sz as usize);
        let png = encode_rgba_png(sz, sz, &rgba);
        pngs.push((sz, png));
    }

    let count = pngs.len() as u16;
    let mut out = Vec::new();
    // ICONDIR header: reserved=0, type=1 (ICO), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut data_offset = 6u32 + (pngs.len() as u32) * 16;
    for &(sz, ref png) in &pngs {
        let dim_byte = if sz >= 256 { 0u8 } else { sz as u8 };
        out.push(dim_byte); // width
        out.push(dim_byte); // height
        out.push(0); // color palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&data_offset.to_le_bytes());
        data_offset = data_offset.saturating_add(png.len() as u32);
    }

    for (_, png) in pngs {
        out.extend_from_slice(&png);
    }
    out
}

/// Procedurally renders the ShadowRS hexagonal emblem (`#1C1E1A` hex + `#76B900` replay arc + white play wedge)
/// with 4x4 supersampled anti-aliasing.
fn render_shadowrs_logo_rgba(px: usize) -> Vec<u8> {
    let mut out = vec![0u8; px * px * 4];
    let s = px as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let r = s * 0.46;

    // Regular pointy-top hexagon vertices
    let mut hex = [[0.0f32; 2]; 6];
    for (i, v) in hex.iter_mut().enumerate() {
        let a = -FRAC_PI_2 + (i as f32) * (TAU / 6.0);
        *v = [cx + r * a.cos(), cy + r * a.sin()];
    }

    // Play wedge triangle in center
    let pw = r * 0.34;
    let ph = r * 0.38;
    let play = [
        [cx - pw * 0.55, cy - ph],
        [cx + pw * 1.05, cy],
        [cx - pw * 0.55, cy + ph],
    ];

    // Replay arc polyline + arrowhead
    let inner_r = r * 0.65;
    let start_a = -FRAC_PI_2 + 0.42;
    let sweep = TAU - 1.15;
    let arc_steps = 36;
    let mut arc_pts = Vec::with_capacity(arc_steps + 1);
    for i in 0..=arc_steps {
        let a = start_a + sweep * (i as f32 / arc_steps as f32);
        arc_pts.push([cx + inner_r * a.cos(), cy + inner_r * a.sin()]);
    }
    let tip = arc_pts[0];
    let head = [
        [tip[0] - r * 0.25, tip[1] - r * 0.06],
        [tip[0] + r * 0.09, tip[1] - r * 0.23],
        [tip[0] + r * 0.04, tip[1] + r * 0.17],
    ];

    let border_w = (s * 0.05).max(1.0);
    let arc_half_w = (s * 0.048).max(0.85);
    const SS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];

    for y in 0..px {
        for x in 0..px {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;

            for &oy in &SS {
                let sy = y as f32 + oy;
                for &ox in &SS {
                    let sx = x as f32 + ox;
                    if !point_in_poly(sx, sy, &hex) {
                        continue;
                    }
                    let edge_d = dist_to_closed_poly(sx, sy, &hex);
                    let mut col = if edge_d <= border_w {
                        [74.0, 82.0, 68.0] // metallic subtle green-gray bevel
                    } else {
                        [24.0, 26.0, 22.0] // deep obsidian fill
                    };

                    if point_in_poly(sx, sy, &head)
                        || dist_to_polyline(sx, sy, &arc_pts) <= arc_half_w
                    {
                        col = [118.0, 185.0, 0.0]; // NVIDIA green #76B900
                    }

                    if point_in_poly(sx, sy, &play) {
                        col = [245.0, 245.0, 245.0]; // crisp white play wedge
                    }

                    acc_r += col[0];
                    acc_g += col[1];
                    acc_b += col[2];
                    acc_a += 1.0;
                }
            }

            if acc_a > 0.0 {
                let idx = (y * px + x) * 4;
                out[idx] = (acc_r / acc_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 1] = (acc_g / acc_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = (acc_b / acc_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = ((acc_a / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

fn point_in_poly(px: f32, py: f32, poly: &[[f32; 2]]) -> bool {
    let n = poly.len();
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let [xi, yi] = poly[i];
        let [xj, yj] = poly[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_to_closed_poly(px: f32, py: f32, poly: &[[f32; 2]]) -> f32 {
    let n = poly.len();
    let mut best = f32::INFINITY;
    for i in 0..n {
        best = best.min(dist_point_seg(px, py, poly[i], poly[(i + 1) % n]));
    }
    best
}

fn dist_to_polyline(px: f32, py: f32, pts: &[[f32; 2]]) -> f32 {
    let mut best = f32::INFINITY;
    for w in pts.windows(2) {
        best = best.min(dist_point_seg(px, py, w[0], w[1]));
    }
    best
}

fn dist_point_seg(px: f32, py: f32, a: [f32; 2], b: [f32; 2]) -> f32 {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    let denom = abx * abx + aby * aby;
    if denom <= 1e-8 {
        return ((px - a[0]).powi(2) + (py - a[1]).powi(2)).sqrt();
    }
    let t = (((px - a[0]) * abx + (py - a[1]) * aby) / denom).clamp(0.0, 1.0);
    let dx = px - (a[0] + abx * t);
    let dy = py - (a[1] + aby * t);
    (dx * dx + dy * dy).sqrt()
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0); // deflate
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    let stride = (width as usize) * 4;
    let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
    for y in 0..(height as usize) {
        raw.push(0); // filter type None
        raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
    }
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::best());
    zlib.write_all(&raw).expect("png zlib write");
    let idat = zlib.finish().expect("png zlib finish");
    write_png_chunk(&mut out, b"IDAT", &idat);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = crc32_update(0xFFFF_FFFF, chunk_type);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}
