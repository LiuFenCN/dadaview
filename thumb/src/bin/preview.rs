//! 手动检查 3D 缩略图渲染的小工具：
//!
//! ```bash
//! cargo run --release --bin preview -- ../tests/cube.stl out.png 256
//! ```
//!
//! 输出 PNG（透明底），用于肉眼确认缩略图构图、光照与原文件是否一致。

use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("用法: preview <模型文件> <输出.png> [像素尺寸=256]");
        std::process::exit(1);
    }
    let input = Path::new(&args[1]);
    let output = Path::new(&args[2]);
    let px: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(256);

    let Some((w, bgra)) = dadaview_thumb::render_preview_bgra(input, px) else {
        eprintln!("渲染失败: {}", input.display());
        std::process::exit(2);
    };

    // BGRA -> RGBA，交给 png 编码器
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }

    if let Err(e) = image::save_buffer(output, &rgba, w, w, image::ColorType::Rgba8) {
        eprintln!("写文件失败: {e}");
        std::process::exit(3);
    }
    println!("已生成 {} ({}×{})", output.display(), w, w);
}
