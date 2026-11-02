//! 从 SVG 生成多尺寸 ICO 与托盘 PNG，是图标资产的流水线工具。
//!
//! 用 resvg 渲染并手写 ICO 封装：原 PowerShell 脚本只能在 Windows 上跑，
//! 纯 Rust 实现让 CI/开发机任意平台都能重建图标；输出供 daemon 构建脚本
//! 嵌入 exe，32x32 一帧同时复用作托盘图标（用法：`cargo run -p icon-gen`）。

use resvg::render;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

/// 内嵌尺寸：覆盖资源管理器各视图、任务栏与托盘（16 为列表视图下限，
/// 256 为 Vista+ 大图标上限），多帧同存让系统按 DPI 自动挑最清晰的一帧。
const SIZES: [u16; 5] = [256, 64, 48, 32, 16];

fn main() {
    // 以 crate 位置锚定仓库根：可从任意工作目录调用，无参时路径仍指向仓库内资产
    let repo_root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into()))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let args: Vec<String> = env::args().collect();
    let svg_path = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("assets/icons/black-hole.svg"));
    let ico_path = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("assets/icons/black-hole.ico"));

    if let Err(e) = run(&svg_path, &ico_path) {
        eprintln!("[ERROR] {e}");
        process::exit(1);
    }
}

fn run(svg_path: &Path, ico_path: &Path) -> Result<(), Box<dyn Error>> {
    eprintln!("[ICON] Generating icons from SVG...");

    if !svg_path.exists() {
        return Err(format!("SVG not found: {}", svg_path.display()).into());
    }

    let svg_data = fs::read(svg_path)?;

    let opt = Options::default();
    let tree = Tree::from_data(&svg_data, &opt)?;
    eprintln!(
        "  SVG loaded: {}x{}",
        tree.size().width(),
        tree.size().height()
    );

    // 每档尺寸都从 SVG 重新光栅化，而不是缩放位图：小尺寸（16x16）只有矢量渲染
    // 才不糊边
    let mut png_entries: Vec<(u16, Vec<u8>)> = Vec::new();

    for &size in &SIZES {
        let width = size as u32;
        let height = size as u32;

        let scale_x = width as f32 / tree.size().width() as f32;
        let scale_y = height as f32 / tree.size().height() as f32;
        let ts = Transform::from_scale(scale_x, scale_y);

        let mut pixmap = Pixmap::new(width, height).ok_or("Failed to create pixmap")?;

        render(&tree, ts, &mut pixmap.as_mut());

        let png_data = pixmap.encode_png()?;
        png_entries.push((size, png_data));
        eprintln!("  Rendered {size}x{size}");
    }

    let ico_dir = ico_path.parent().unwrap();
    if !ico_dir.exists() {
        fs::create_dir_all(ico_dir)?;
    }

    write_ico(&png_entries, ico_path)?;
    eprintln!("  [OK] ICO: {}", ico_path.display());

    // 32x32 同时作为托盘图标复用
    if let Some((_, data)) = png_entries.iter().find(|(s, _)| *s == 32) {
        let tray_path = ico_dir.join("tray_icon.png");
        fs::write(&tray_path, data)?;
        eprintln!("  [+] tray_icon.png (32x32)");
    }

    eprintln!("[OK] Icon generation complete");
    Ok(())
}

/// 按 ICO（ICONDIR + ICONDIRENTRY + 图像数据）格式封装多帧 PNG。
///
/// 直接用 PNG 作为帧数据而非 BMP：Vista 及以后才支持 PNG 帧，但体积远小于
/// 未压缩 DIB，且 Windows 资源管理器/任务栏用的正是这些尺寸。
fn write_ico(entries: &[(u16, Vec<u8>)], path: &Path) -> io::Result<()> {
    let count = entries.len() as u16;
    let mut buf: Vec<u8> = Vec::new();

    // ICO 文件头（6 bytes）：reserved=0、type=1（ICO）、图像数
    buf.write_all(&0u16.to_le_bytes())?; // reserved
    buf.write_all(&1u16.to_le_bytes())?; // type: 1 = ICO
    buf.write_all(&count.to_le_bytes())?; // image count

    // 目录项（每项 16 bytes）位于图像数据之前，数据偏移据此累加
    let mut data_offset = (6 + (count as usize) * 16) as u32;

    // 先算好每帧的（尺寸、字节数、偏移）再统一写：目录区在数据区之前，
    // 每个目录项都要填后面的数据偏移，只能两遍完成
    struct DirEntry {
        width: u8,
        height: u8,
        data_size: u32,
        data_offset: u32,
    }

    let mut dir_entries = Vec::new();

    // 宽高 ≥256 时写 0（ICO 格式约定：0 表示 256）
    for (size, png_data) in entries {
        let w = if *size >= 256 { 0 } else { *size as u8 };
        let h = if *size >= 256 { 0 } else { *size as u8 };

        dir_entries.push(DirEntry {
            width: w,
            height: h,
            data_size: png_data.len() as u32,
            data_offset,
        });

        data_offset += png_data.len() as u32;
    }

    for entry in &dir_entries {
        buf.write_all(&[entry.width])?; // width (0 = 256)
        buf.write_all(&[entry.height])?; // height (0 = 256)
        buf.write_all(&[0u8])?; // color palette
        buf.write_all(&[0u8])?; // reserved
        buf.write_all(&1u16.to_le_bytes())?; // color planes
        buf.write_all(&32u16.to_le_bytes())?; // bits per pixel
        buf.write_all(&entry.data_size.to_le_bytes())?;
        buf.write_all(&entry.data_offset.to_le_bytes())?;
    }

    // 图像数据顺序必须与目录项顺序一致：偏移已在上一轮按此累加
    for (_, png_data) in entries {
        buf.write_all(png_data)?;
    }

    fs::write(path, &buf)
}
