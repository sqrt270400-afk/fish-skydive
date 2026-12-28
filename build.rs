use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Standard Windows Explorer / Taskbar / Tray icon resolutions.
const ICON_SIZES: &[u32] = &[16, 24, 32, 48, 64, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let ico_path = out_dir.join("fish-skydive.ico");
    let rc_path = out_dir.join("fish-skydive.rc");
    let res_path = out_dir.join("fish-skydive.res");

    let ico_bytes = build_ico(ICON_SIZES);
    fs::write(&ico_path, ico_bytes).expect("failed to write fish-skydive.ico");

    let rc_text = r#"1 ICON "fish-skydive.ico"

1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "080404B0"
        BEGIN
            VALUE "FileDescription", "fish-skydive"
            VALUE "FileVersion", "0.1.0.0"
            VALUE "InternalName", "fish-skydive"
            VALUE "OriginalFilename", "fish-skydive.exe"
            VALUE "ProductName", "fish-skydive"
            VALUE "ProductVersion", "0.1.0.0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0804, 1200
    END
END
"#;
    fs::write(&rc_path, rc_text).expect("failed to write fish-skydive.rc");

    let rc_exe = find_rc_exe().expect("Windows SDK rc.exe not found");
    let status = Command::new(&rc_exe)
        .current_dir(&out_dir)
        .args(["/nologo", "/fo", "fish-skydive.res", "fish-skydive.rc"])
        .status()
        .expect("failed to run rc.exe");
    assert!(status.success(), "rc.exe failed with status {status}");

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits_bin)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for ver in versions {
        let candidate = ver.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Each ICO entry holds a lossless PNG, including its alpha channel.
fn build_ico(sizes: &[u32]) -> Vec<u8> {
    let mut out = vec![0, 0, 1, 0];
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    out.resize(6 + sizes.len() * 16, 0);
    for (i, &size) in sizes.iter().enumerate() {
        let rgba: Vec<_> = (0..size)
            .flat_map(|y| (0..size).flat_map(move |x| sample_pixel(x, y, size)))
            .collect();
        let offset = out.len() as u32;
        let mut png = png::Encoder::new(&mut out, size, size);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.set_compression(png::Compression::High);
        png.write_header().unwrap().write_image_data(&rgba).unwrap();

        let len = out.len() as u32 - offset;
        let entry = &mut out[6 + i * 16..][..16];
        // ICO encodes a 256-pixel dimension as zero.
        entry[..8].copy_from_slice(&[size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        entry[8..12].copy_from_slice(&len.to_le_bytes());
        entry[12..].copy_from_slice(&offset.to_le_bytes());
    }
    out
}

/// 4x4 supersampled pixel of the fish-skydive emblem: sky-to-ocean badge with a diving white fish.
fn sample_pixel(x: u32, y: u32, size: u32) -> [u8; 4] {
    let center = (size as f32) * 0.5;
    let radius = (size as f32) * 0.46;
    let (sin_a, cos_a) = 0.49_f32.sin_cos(); // ~28° diving down-right

    let mut sum_r = 0.0_f32;
    let mut sum_g = 0.0_f32;
    let mut sum_b = 0.0_f32;
    let mut sum_a = 0.0_f32;

    for sy in 0..4 {
        for sx in 0..4 {
            let px = x as f32 + (sx as f32 + 0.5) * 0.25;
            let py = y as f32 + (sy as f32 + 0.5) * 0.25;
            let nx = (px - center) / radius;
            let ny = (py - center) / radius;
            let dist = (nx * nx + ny * ny).sqrt();
            if dist > 1.0 {
                continue;
            }

            // Smooth sky-cyan (#38BDF8) to deep cobalt (#1D4ED8) diagonal gradient
            let t = ((nx * 0.35 + ny * 0.65) * 0.5 + 0.5).clamp(0.0, 1.0);
            let mut bg_r = 56.0 + (29.0 - 56.0) * t;
            let mut bg_g = 189.0 + (78.0 - 189.0) * t;
            let mut bg_b = 248.0 + (216.0 - 248.0) * t;

            // Crisp bright rim near the edge for separation on dark/light taskbars
            if dist > 0.91 {
                let rim = ((dist - 0.91) / 0.09).clamp(0.0, 1.0) * 0.26;
                bg_r += (255.0 - bg_r) * rim;
                bg_g += (255.0 - bg_g) * rim;
                bg_b += (255.0 - bg_b) * rim;
            }

            // Local diving-fish coordinates (+u nose diving down-right, -v dorsal top)
            let u = nx * cos_a + ny * sin_a;
            let v = -nx * sin_a + ny * cos_a;

            let in_body = ((u - 0.14) / 0.48).powi(2) + (v / 0.28).powi(2) <= 1.0;
            let in_tail = u >= -0.66
                && u <= -0.18
                && v.abs() <= (-u - 0.12) * 0.72
                && !(u < -0.47 && v.abs() < (-0.47 - u) * 0.95);
            let in_dorsal = u >= -0.14
                && u <= 0.22
                && v <= -0.18
                && v >= -0.40
                && (-v - 0.18) <= (0.22 - u) * 0.62
                && (-v - 0.18) <= (u + 0.18) * 1.4;
            let in_eye = (u - 0.36).powi(2) + (v + 0.06).powi(2) <= 0.085_f32.powi(2);

            let (r, g, b) = if (in_body || in_tail || in_dorsal) && !in_eye {
                (255.0, 255.0, 255.0)
            } else {
                (bg_r, bg_g, bg_b)
            };

            sum_r += r;
            sum_g += g;
            sum_b += b;
            sum_a += 1.0;
        }
    }

    if sum_a > 0.0 {
        [
            (sum_r / sum_a).round().clamp(0.0, 255.0) as u8,
            (sum_g / sum_a).round().clamp(0.0, 255.0) as u8,
            (sum_b / sum_a).round().clamp(0.0, 255.0) as u8,
            ((sum_a / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8,
        ]
    } else {
        [0, 0, 0, 0]
    }
}
