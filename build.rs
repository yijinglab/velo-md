//! 编译期图标资产管线：
//! 1. 读取 `assets/logo.png`（若缺失则回退裁切 `assets/icon-raw.png` / `assets/icon-raw.jpg`
//!    并应用 22.0% 圆角矩形 1.5px 抗锯齿透明遮罩）；
//! 2. 预烘焙 256x256 GPUI `BGRA` 原始纹理 `$OUT_DIR/app_icon_256.bgra`（运行时零解码开销）；
//! 3. 在 Windows 平台打包 16..256 七尺寸高清 `.ico` 并通过 `winres` 嵌入 `.exe` 资源与版本元数据。

use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use image::RgbaImage;

fn main() {
    println!("cargo:rerun-if-changed=assets/logo.png");
    println!("cargo:rerun-if-changed=assets/icon-raw.jpg");
    println!("cargo:rerun-if-changed=assets/icon-raw.png");

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let logo = load_or_build_logo();

    // 产出 1：GPUI 零解码开销 256x256 BGRA 原始像素缓冲（256 * 256 * 4 字节）
    let icon_256 = image::imageops::resize(&logo, 256, 256, FilterType::Lanczos3);
    let mut bgra = icon_256.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        if px[3] == 0 {
            px.fill(0);
        } else {
            px.swap(0, 2);
        }
    }
    assert_eq!(
        bgra.len(),
        256 * 256 * 4,
        "pre-baked BGRA icon buffer must be exactly 256*256*4 bytes"
    );
    std::fs::write(out_dir.join("app_icon_256.bgra"), &bgra)
        .expect("failed to write $OUT_DIR/app_icon_256.bgra");

    // 产出 2：Windows 可执行文件多尺寸高清图标与版本元数据
    #[cfg(windows)]
    embed_windows_icon(&logo, &out_dir);
}

fn load_or_build_logo() -> RgbaImage {
    let logo_path = Path::new("assets/logo.png");
    if logo_path.exists() {
        return image::open(logo_path)
            .expect("failed to open assets/logo.png")
            .into_rgba8();
    }

    for fallback in ["assets/icon-raw.png", "assets/icon-raw.jpg"] {
        let path = Path::new(fallback);
        if path.exists() {
            let raw = image::open(path)
                .unwrap_or_else(|e| panic!("failed to open {fallback}: {e}"))
                .into_rgba8();
            return crop_and_mask_raw_icon(&raw);
        }
    }

    panic!("missing icon asset: expected assets/logo.png or assets/icon-raw.(png|jpg)");
}

/// 当仓库缺少预生成的 `assets/logo.png` 时，对原图执行与离线脚本一致的
/// 自动裁边 + 512x512 Lanczos3 缩放 + 22.0% 圆角矩形 1.5px 抗锯齿 Alpha 遮罩。
fn crop_and_mask_raw_icon(raw: &RgbaImage) -> RgbaImage {
    let (w, h) = raw.dimensions();
    let top_sample = raw.get_pixel(w / 2, 8.min(h.saturating_sub(1))).0;
    let left_sample = raw.get_pixel(8.min(w.saturating_sub(1)), h / 2).0;
    let bg_r = (f64::from(top_sample[0]) + f64::from(left_sample[0])) * 0.5;
    let bg_g = (f64::from(top_sample[1]) + f64::from(left_sample[1])) * 0.5;
    let bg_b = (f64::from(top_sample[2]) + f64::from(left_sample[2])) * 0.5;

    let is_edge = |x: u32, y: u32| -> bool {
        let p = raw.get_pixel(x, y).0;
        let dr = (f64::from(p[0]) - bg_r).max(0.0);
        let dg = (f64::from(p[1]) - bg_g).max(0.0);
        let db = (f64::from(p[2]) - bg_b).max(0.0);
        (dr + dg + db) >= 40.0
    };

    let mut tops = Vec::with_capacity(31);
    let mut bots = Vec::with_capacity(31);
    let mut lefts = Vec::with_capacity(31);
    let mut rights = Vec::with_capacity(31);

    for k in 0..=30u32 {
        let frac = 0.35 + 0.30 * (f64::from(k) / 30.0);
        let cx = ((f64::from(w) * frac).round() as u32).min(w.saturating_sub(1));
        let cy = ((f64::from(h) * frac).round() as u32).min(h.saturating_sub(1));

        for y in 0..(h / 2) {
            if is_edge(cx, y) {
                tops.push(y);
                break;
            }
        }
        for y in ((h / 2)..h).rev() {
            if is_edge(cx, y) {
                bots.push(y);
                break;
            }
        }
        for x in 0..(w / 2) {
            if is_edge(x, cy) {
                lefts.push(x);
                break;
            }
        }
        for x in ((w / 2)..w).rev() {
            if is_edge(x, cy) {
                rights.push(x);
                break;
            }
        }
    }

    let median = |mut v: Vec<u32>, default_val: u32| -> u32 {
        if v.is_empty() {
            default_val
        } else {
            v.sort_unstable();
            v[v.len() / 2]
        }
    };

    let top = median(tops, 0);
    let bot = median(bots, h.saturating_sub(1));
    let left = median(lefts, 0);
    let right = median(rights, w.saturating_sub(1));

    let bw = right.saturating_sub(left) + 1;
    let bh = bot.saturating_sub(top) + 1;
    let side = bw.max(bh).min(w.min(h)).max(1);
    let cx = (f64::from(left) + f64::from(right) + 1.0) * 0.5;
    let cy = (f64::from(top) + f64::from(bot) + 1.0) * 0.5;
    let crop_x = (cx - f64::from(side) * 0.5)
        .round()
        .clamp(0.0, f64::from(w - side)) as u32;
    let crop_y = (cy - f64::from(side) * 0.5)
        .round()
        .clamp(0.0, f64::from(h - side)) as u32;

    let cropped = RgbaImage::from_fn(side, side, |x, y| *raw.get_pixel(crop_x + x, crop_y + y));
    let mut out = image::imageops::resize(&cropped, 512, 512, FilterType::Lanczos3);

    let out_size = 512.0f64;
    let half = out_size * 0.5;
    let radius = out_size * 0.22;
    let inner = half - radius;
    let feather = 1.5f64;

    for y in 0..512u32 {
        let dy = ((f64::from(y) + 0.5) - half).abs() - inner;
        for x in 0..512u32 {
            let dx = ((f64::from(x) + 0.5) - half).abs() - inner;
            let qx = dx.max(0.0);
            let qy = dy.max(0.0);
            let sdf = qx.hypot(qy) + dx.max(dy).min(0.0) - radius;
            let cov = ((-sdf) / feather).clamp(0.0, 1.0);
            let px = out.get_pixel_mut(x, y);
            let new_a = (f64::from(px.0[3]) * cov).round() as u8;
            if new_a == 0 {
                px.0 = [0, 0, 0, 0];
            } else {
                px.0[3] = new_a;
            }
        }
    }
    out
}

#[cfg(windows)]
fn embed_windows_icon(logo: &RgbaImage, out_dir: &Path) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut icon_dir = ico::IconDir::new(ico::ResourceType::Icon);
    for sz in [16u32, 24, 32, 48, 64, 128, 256] {
        let scaled = image::imageops::resize(logo, sz, sz, FilterType::Lanczos3);
        let icon_img = ico::IconImage::from_rgba_data(sz, sz, scaled.into_raw());
        let entry = ico::IconDirEntry::encode(&icon_img)
            .unwrap_or_else(|e| panic!("failed to encode {sz}x{sz} ico entry: {e}"));
        icon_dir.add_entry(entry);
    }

    let ico_path = out_dir.join("velo-md.ico");
    let file = std::fs::File::create(&ico_path).expect("failed to create $OUT_DIR/velo-md.ico");
    icon_dir
        .write(file)
        .expect("failed to write $OUT_DIR/velo-md.ico");

    let ico_str = ico_path
        .to_str()
        .expect("OUT_DIR path must be valid UTF-8 for winres");
    let mut res = winres::WindowsResource::new();
    res.set_icon(ico_str);
    res.set("ProductName", "Velo-MD");
    res.set("FileDescription", "Velo-MD High-Performance Markdown Editor");
    res.compile()
        .expect("failed to compile Windows icon & version resource");
}
