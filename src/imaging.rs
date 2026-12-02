// 图片解码、异步加载与预加载

use eframe::egui;
use egui::Color32;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

pub const MAX_TEXTURE_DIM: u32 = 2048;

pub(crate) const ARROW_ZONE_W: f32 = 80.0;

pub(crate) const ARROW_ZONE_H: f32 = 100.0;

// ─── 图片数据 ───────────────────────────────────────

pub(crate) struct PendingImage {
    pub(crate) path: PathBuf,

    pub(crate) pixels: Vec<Color32>,

    pub(crate) tex_w: usize,

    pub(crate) tex_h: usize,

    pub(crate) orig_w: usize,

    pub(crate) orig_h: usize,
}

#[derive(Clone)]

pub(crate) struct PreloadedImage {
    pub(crate) path: PathBuf,

    pub(crate) tex_w: usize,

    pub(crate) tex_h: usize,

    pub(crate) pixels: Vec<Color32>,

    pub(crate) orig_w: usize,

    pub(crate) orig_h: usize,
}

/// 动画帧
pub(crate) struct AnimFrame {
    pub(crate) image: Arc<egui::ColorImage>,
    pub(crate) delay_ms: u32,
}

pub(crate) type ModelRenderResult = (usize, usize, Vec<Color32>, bool);

pub(crate) fn resize_for_texture(img: DynamicImage) -> DynamicImage {
    let max_dim = img.width().max(img.height());

    if max_dim > MAX_TEXTURE_DIM {
        let scale = MAX_TEXTURE_DIM as f32 / max_dim as f32;

        let nw = (img.width() as f32 * scale).round() as u32;

        let nh = (img.height() as f32 * scale).round() as u32;

        img.resize_exact(nw, nh, FilterType::Triangle)
    } else {
        img
    }
}

pub(crate) fn rgba_to_color32(rgba: &[u8]) -> Vec<Color32> {
    let mut pixels = Vec::with_capacity(rgba.len() / 4);

    for chunk in rgba.as_chunks::<4>().0 {
        pixels.push(Color32::from_rgba_unmultiplied(
            chunk[0], chunk[1], chunk[2], chunk[3],
        ));
    }

    pixels
}

/// 把整帧抽成小图，仅用于箭头/UI 自适应配色
pub(crate) fn downsample_for_tint(
    src: &[Color32],
    w: usize,
    h: usize,
    side: usize,
) -> Vec<Color32> {
    if w == 0 || h == 0 || src.len() < w * h {
        return src.to_vec();
    }

    let side = side.max(4);

    let mut out = Vec::with_capacity(side * side);

    for y in 0..side {
        let sy = y * h / side;

        for x in 0..side {
            let sx = x * w / side;

            out.push(src[sy * w + sx]);
        }
    }

    out
}

/// 用内容嗅探打开图片，避免扩展名不匹配导致解码失败（如QQ截图保存为.jpg但实际是PNG）
pub(crate) fn open_image_robust(
    path: &std::path::Path,
) -> Result<image::DynamicImage, image::ImageError> {
    // 先尝试按扩展名打开（快）

    match image::open(path) {
        Ok(img) => Ok(img),

        Err(_) => {
            // 扩展名匹配失败，用 with_guessed_format 按内容嗅探

            image::ImageReader::open(path)?
                .with_guessed_format()?
                .decode()
        }
    }
}

/// 用内容嗅探获取图片尺寸，避免扩展名不匹配
pub(crate) fn image_dimensions_robust(
    path: &std::path::Path,
) -> Result<(u32, u32), image::ImageError> {
    // 先尝试按扩展名

    match image::image_dimensions(path) {
        Ok(dim) => Ok(dim),

        Err(_) => {
            // 回退：内容嗅探只读头部取尺寸，避免整图解码卡 UI 线程
            let reader = image::ImageReader::open(path)?.with_guessed_format()?;
            reader.into_dimensions()
        }
    }
}

pub(crate) fn load_image_async(
    path: PathBuf,
    dest: Arc<Mutex<Option<PendingImage>>>,
    err: Arc<Mutex<Option<String>>>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        if Arc::strong_count(&dest) == 1 { return; }
        match open_image_robust(&path) {
        Ok(img) => {
            if Arc::strong_count(&dest) == 1 { return; }
            let orig_w = img.width() as usize;

            let orig_h = img.height() as usize;

            let tex = resize_for_texture(img);

            let tw = tex.width() as usize;

            let th = tex.height() as usize;

            let rgba = tex.into_rgba8();

            let pixels = rgba_to_color32(&rgba);

            *dest.lock().unwrap() = Some(PendingImage {
                path: path.clone(),
                pixels,
                tex_w: tw,
                tex_h: th,
                orig_w,
                orig_h,
            });
        }

        Err(e) => {
            *err.lock().unwrap() = Some(format!("无法打开图片: {}", e));
        }
        }
        ctx.request_repaint();
    });
}

const MAX_ANIM_FRAMES: usize = 2048;
const MAX_ANIM_BYTES: usize = 128 * 1024 * 1024;

pub(crate) type AnimResult = anyhow::Result<Option<Vec<AnimFrame>>>;

pub(crate) fn load_anim_frames(path: &std::path::Path, cancelled: impl Fn() -> bool) -> AnimResult {
    let reader = std::io::BufReader::new(std::fs::File::open(path)?);
    decode_animation(reader, cancelled, MAX_ANIM_FRAMES, MAX_ANIM_BYTES)
}

fn decode_animation<R: std::io::BufRead + std::io::Seek>(
    reader: R, cancelled: impl Fn() -> bool, max_frames: usize, max_bytes: usize,
) -> AnimResult {
    use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
    use image::ImageFormat;

    if cancelled() { return Ok(None); }
    let reader = image::ImageReader::new(reader).with_guessed_format()?;
    let format = reader.format();
    let reader = reader.into_inner();
    // 动画解码器先合成原尺寸画布再缩放，尤其 WebP 不会自行限制这次分配。
    let check_canvas = |decoder: &dyn image::ImageDecoder| -> anyhow::Result<()> {
        let (w, h) = decoder.dimensions();
        anyhow::ensure!(u64::from(w) * u64::from(h) <= (MAX_ANIM_BYTES / 4) as u64,
            "动画原始画布 {w} × {h} 超过 128 MiB 解码上限");
        Ok(())
    };
    let mut iter = match format {
        Some(ImageFormat::Gif) => {
            let decoder = GifDecoder::new(reader)?;
            check_canvas(&decoder)?;
            decoder.into_frames()
        }
        Some(ImageFormat::WebP) => {
            let decoder = WebPDecoder::new(reader)?;
            if !decoder.has_animation() { return Ok(None); }
            check_canvas(&decoder)?;
            decoder.into_frames()
        }
        Some(ImageFormat::Png) => {
            let decoder = PngDecoder::new(reader)?;
            if !decoder.is_apng()? { return Ok(None); }
            check_canvas(&decoder)?;
            decoder.apng()?.into_frames()
        }
        _ => return Ok(None),
    };

    let mut frames = Vec::new();
    let mut remaining = max_bytes;
    while !cancelled() {
        let Some(frame) = iter.next() else {
            return Ok((frames.len() > 1).then_some(frames));
        };
        let frame = frame?;
        anyhow::ensure!(frames.len() < max_frames, "动画超过帧数上限（{max_frames} 帧）");
        let (n, d) = frame.delay().numer_denom_ms();
        let delay_ms = n.checked_div(d).filter(|&ms| ms > 0).unwrap_or(100);
        let buffer = resize_for_texture(DynamicImage::ImageRgba8(frame.into_buffer())).into_rgba8();
        remaining = remaining.checked_sub(buffer.as_raw().len()).ok_or_else(|| {
            anyhow::anyhow!("动画超过帧缓存上限（{} MiB）", max_bytes / (1024 * 1024))
        })?;
        let size = [buffer.width() as usize, buffer.height() as usize];
        frames.push(AnimFrame {
            image: Arc::new(egui::ColorImage::from_rgba_unmultiplied(size, &buffer)),
            delay_ms,
        });
    }
    Ok(None)
}

#[cfg(test)]
mod animation_tests {
    use super::*;
    use std::io::Cursor;

    // Pillow 编码的 1×1 红、蓝两帧，时长分别为 40、90 ms；WebP 两帧均设置为覆盖画布。
    const WEBP: &str = "524946468400000057454250565038580a00000002000000000000000000\
        414e494d06000000000000000000414e4d462800000000000000000000000000000028000002\
        5650384c0f0000002f000000000710fd8ffe0722a2ff0100414e4d4628000000000000000000\
        0000000000005a0000025650384c0f0000002f000000000710d1fffe0722a2ff0100";
    const APNG: &str = "89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de\
        000000086163544c0000000200000000f38d93700000001a6663544c000000000000000100000001\
        0000000000000000000100190000441f2df90000000c49444154789c63f8cfc0000003010100c9fe92ef\
        0000001a6663544c0000000100000001000000010000000000000000000900640000b33577ef\
        000000106664415400000002789c636060f80f000103010068bfedf40000000049454e44ae426082";
    const GIF: &str = "47494638396101000100810000ff000000000000000000000021ff0b4e455453434150\
        45322e30030100000021f90400040000002c0000000001000100000804000104040021f904010900\
        01002c0000000001000100810000ff000000000000000000080400010404003b";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn decodes_two_distinct_frames_and_delays() {
        for fixture in [WEBP, APNG, GIF] {
            let frames = decode_animation(Cursor::new(bytes(fixture)), || false, 2, 8).unwrap().unwrap();
            assert_eq!(frames.len(), 2);
            for (frame, (color, delay)) in frames.iter().zip([(Color32::RED, 40), (Color32::BLUE, 90)]) {
                assert_eq!(frame.image.size, [1, 1]);
                assert_eq!(frame.image.pixels, [color]);
                assert_eq!(frame.delay_ms, delay);
            }
        }
    }

    #[test]
    fn static_images_are_not_animations() {
        use image::ImageFormat::{Gif, Png, WebP};
        for format in [Gif, Png, WebP] {
            let mut file = Cursor::new(Vec::new());
            DynamicImage::new_rgba8(2, 2).write_to(&mut file, format).unwrap();
            file.set_position(0);
            assert!(decode_animation(file, || false, 2, 16).unwrap().is_none());
        }
    }

    #[test]
    fn over_budget_or_damaged_tail_never_returns_partial_animation() {
        for (count, size, reason) in [(1, 8, "帧数上限"), (2, 7, "帧缓存上限")] {
            let err = decode_animation(Cursor::new(bytes(WEBP)), || false, count, size).err().unwrap();
            assert!(err.to_string().contains(reason));
        }
        let mut damaged = bytes(APNG);
        damaged.truncate(damaged.len() - 24);
        assert!(decode_animation(Cursor::new(damaged), || false, 2, 8).is_err());
    }

    #[test]
    fn cancelled_decode_discards_already_read_frames() {
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        assert!(decode_animation(Cursor::new(bytes(WEBP)), cancelled, 2, 8).unwrap().is_none());
    }
}

/// 预加载最多同时运行的线程数，避免快速翻页时打满磁盘与 CPU
const MAX_PRELOAD_THREADS: u32 = 2;

static PRELOAD_INFLIGHT: AtomicU32 = AtomicU32::new(0);

struct PreloadGuard;

impl Drop for PreloadGuard {
    fn drop(&mut self) {
        PRELOAD_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn preload_async(path: PathBuf, dest: Arc<Mutex<Option<PreloadedImage>>>) {
    loop {
        let cur = PRELOAD_INFLIGHT.load(Ordering::Relaxed);

        if cur >= MAX_PRELOAD_THREADS {
            return;
        }

        if PRELOAD_INFLIGHT
            .compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }

    thread::spawn(move || {
        let _guard = PreloadGuard;

        if let Ok(img) = open_image_robust(&path) {
            let orig_w = img.width() as usize;

            let orig_h = img.height() as usize;

            let tex = resize_for_texture(img);

            let tw = tex.width() as usize;

            let th = tex.height() as usize;

            let rgba = tex.into_rgba8();

            let pixels = rgba_to_color32(&rgba);

            *dest.lock().unwrap() = Some(PreloadedImage {
                path: path.clone(),
                tex_w: tw,
                tex_h: th,
                pixels,
                orig_w,
                orig_h,
            });
        }
    });
}

/// 根据纹理像素在指定区域（屏幕坐标）的平均亮度，返回箭头颜色（黑或白）
/// screen_rect 是当前窗口区域，arrow_pos 是箭头中心点
pub(crate) fn adaptive_arrow_color(
    pixels: &[Color32],
    tex_size: [usize; 2],
    img_w: usize,
    img_h: usize,
    zoom: f32,
    screen_rect: egui::Rect,
    arrow_center: egui::Pos2,
) -> Color32 {
    let [tw, th] = tex_size;

    if tw == 0 || th == 0 || pixels.is_empty() {
        return Color32::WHITE;
    }

    // 将箭头位置转换为纹理像素坐标

    // 图片在窗口中居中显示，先算图片在窗口中的偏移

    let display_w = img_w as f32 * zoom;

    let display_h = img_h as f32 * zoom;

    let offset_x = (screen_rect.width() - display_w) / 2.0;

    let offset_y = (screen_rect.height() - display_h) / 2.0;

    // 箭头中心相对窗口左上角 → 相对图片左上角 → 归一化到纹理坐标

    let rel_x = arrow_center.x - screen_rect.left() - offset_x;

    let rel_y = arrow_center.y - screen_rect.top() - offset_y;

    // 缩放到纹理像素坐标

    let px = (rel_x / display_w * tw as f32) as isize;

    let py = (rel_y / display_h * th as f32) as isize;

    // 采样一个区域（中心±8像素范围），计算平均亮度

    let r = 8;

    let mut total_luma = 0u32;

    let mut count = 0u32;

    for dy in -r..=r {
        for dx in -r..=r {
            let sx = px + dx;

            let sy = py + dy;

            if sx >= 0 && sx < tw as isize && sy >= 0 && sy < th as isize {
                let c = pixels[sy as usize * tw + sx as usize];

                let luma = c.r() as u32 * 299 + c.g() as u32 * 587 + c.b() as u32 * 114;

                total_luma += luma / 1000;

                count += 1;
            }
        }
    }

    if count == 0 {
        return Color32::WHITE;
    }

    let avg_luma = total_luma / count;

    // 亮度>128用黑箭头，否则用白箭头

    if avg_luma > 140 {
        Color32::from_rgba_unmultiplied(0, 0, 0, 180) // 半透明黑
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 200) // 半透明白
    }
}

pub(crate) fn in_arrow_zone(pos: egui::Pos2, screen: egui::Rect) -> bool {
    let cy = screen.center().y;

    let left_zone = egui::Rect::from_min_max(
        egui::pos2(screen.left(), cy - ARROW_ZONE_H / 2.0),
        egui::pos2(screen.left() + ARROW_ZONE_W, cy + ARROW_ZONE_H / 2.0),
    );

    let right_zone = egui::Rect::from_min_max(
        egui::pos2(screen.right() - ARROW_ZONE_W, cy - ARROW_ZONE_H / 2.0),
        egui::pos2(screen.right(), cy + ARROW_ZONE_H / 2.0),
    );

    left_zone.contains(pos) || right_zone.contains(pos)
}
