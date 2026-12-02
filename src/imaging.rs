// 图片解码、异步加载与预加载

use eframe::egui;
use egui::Color32;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage};
use anyhow::Context as _;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

pub const MAX_TEXTURE_DIM: u32 = 2048;

pub(crate) const ARROW_ZONE_W: f32 = 80.0;

pub(crate) const ARROW_ZONE_H: f32 = 100.0;

// ─── 图片数据 ───────────────────────────────────────

pub(crate) struct PendingImage {
    pub(crate) path: PathBuf,
    pub(crate) animation_candidate: bool,

    pub(crate) pixels: Vec<Color32>,

    pub(crate) tex_w: usize,

    pub(crate) tex_h: usize,

    pub(crate) orig_w: usize,

    pub(crate) orig_h: usize,
}

#[derive(Clone)]

pub(crate) struct PreloadedImage {
    pub(crate) path: PathBuf,
    pub(crate) animation_candidate: bool,

    pub(crate) tex_w: usize,

    pub(crate) tex_h: usize,

    pub(crate) pixels: Vec<Color32>,

    pub(crate) orig_w: usize,

    pub(crate) orig_h: usize,
}

/// 动画帧
#[derive(Clone)]
pub(crate) struct AnimFrame {
    pub(crate) image: Arc<egui::ColorImage>,
    pub(crate) delay_ms: u32,
}

pub(crate) type ModelRenderResult = (usize, usize, Vec<Color32>, bool);

pub(crate) fn resize_for_texture(img: DynamicImage) -> DynamicImage {
    fit_texture(img, MAX_TEXTURE_DIM)
}

fn fit_texture(img: DynamicImage, limit: u32) -> DynamicImage {
    let max_dim = img.width().max(img.height());

    if max_dim > limit {
        let scale = limit as f32 / max_dim as f32;

        let nw = (img.width() as f32 * scale).round() as u32;

        let nh = (img.height() as f32 * scale).round() as u32;

        img.resize_exact(nw.max(1), nh.max(1), FilterType::Triangle)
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
) -> Result<(image::DynamicImage, bool), image::ImageError> {
    let reader = image::ImageReader::open(path)?.with_guessed_format()?;
    let candidate = matches!(reader.format(), Some(image::ImageFormat::Gif | image::ImageFormat::WebP | image::ImageFormat::Png));
    Ok((reader.decode()?, candidate))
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
        Ok((img, animation_candidate)) => {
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
                animation_candidate,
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

const MAX_CANVAS_BYTES: u64 = 128 << 20;
#[derive(Clone, Copy)]
struct AnimLimits { resident_frames: usize, memory: usize, disk: u64 }
// 极小帧也有独立的堆分配；达到常驻条目上限后继续写盘，不截断动画。
const ANIM_LIMITS: AnimLimits = AnimLimits { resident_frames: 100_000, memory: 128 << 20, disk: 8 << 30 };

#[derive(Default)]
pub(crate) struct AnimFrames {
    memory: Vec<AnimFrame>,
    disk: Option<DiskFrames>,
}

struct DiskFrames {
    count: usize,
    requests: mpsc::SyncSender<(usize, egui::Context)>,
    results: mpsc::Receiver<std::io::Result<AnimFrame>>,
    reading: Option<usize>,
    cached: Option<(usize, AnimFrame)>,
}

impl DiskFrames {
    fn start(mut file: std::fs::File, size: [usize; 2], count: usize) -> anyhow::Result<Self> {
        let (requests, work) = mpsc::sync_channel::<(usize, egui::Context)>(1);
        let (done, results) = mpsc::sync_channel(1);
        let stride = size[0] * size[1] * 4;
        // 定长记录：4 字节帧时长 + 原始 RGBA。无需随磁盘帧数增长的内存索引。
        let record_bytes = stride as u64 + 4;
        // 丢弃 requests 即停止；文件句柄仅归工作线程所有，关闭时系统删除文件。
        thread::Builder::new().name("anim-reader".into()).spawn(move || {
            let mut rgba = Vec::new();
            while let Ok((index, ctx)) = work.recv() {
                let read = (|| {
                    file.seek(SeekFrom::Start(index as u64 * record_bytes))?;
                    let mut delay = [0; 4];
                    file.read_exact(&mut delay)?;
                    rgba.resize(stride, 0);
                    file.read_exact(&mut rgba)?;
                    Ok(AnimFrame {
                        image: Arc::new(egui::ColorImage::from_rgba_unmultiplied(size, &rgba)),
                        delay_ms: u32::from_le_bytes(delay),
                    })
                })();
                let failed = read.is_err();
                if done.send(read).is_err() { break; }
                ctx.request_repaint();
                if failed { break; } // 不等 UI 处理错误就关闭临时文件。
            }
        }).context("无法启动动画帧读取线程")?;
        Ok(Self { count, requests, results, reading: None, cached: None })
    }

    fn get(&mut self, index: usize, ctx: &egui::Context) -> anyhow::Result<Option<AnimFrame>> {
        if let Some(old) = self.reading {
            match self.results.try_recv() {
                Ok(result) => {
                    self.reading = None;
                    self.cached = Some((old, result.context("读取动画临时文件失败")?));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => anyhow::bail!("动画读取线程已退出"),
            }
        }
        if let Some((i, frame)) = &self.cached && *i == index { return Ok(Some(frame.clone())); }
        if self.reading.is_none() {
            self.requests.try_send((index, ctx.clone())).context("无法请求动画帧")?;
            self.reading = Some(index);
        }
        Ok(None)
    }
}

impl AnimFrames {
    pub(crate) fn len(&self) -> usize { self.memory.len() + self.disk.as_ref().map_or(0, |d| d.count) }

    pub(crate) fn get(&mut self, index: usize, ctx: &egui::Context) -> anyhow::Result<Option<AnimFrame>> {
        if let Some(frame) = self.memory.get(index) { return Ok(Some(frame.clone())); }
        anyhow::ensure!(index < self.len(), "动画帧索引越界：{index}");
        self.disk.as_mut().unwrap().get(index - self.memory.len(), ctx)
    }

    #[cfg(test)]
    pub(crate) fn resident(frames: Vec<AnimFrame>) -> Self { Self { memory: frames, disk: None } }
}

pub(crate) type AnimResult = anyhow::Result<Option<AnimFrames>>;

struct AnimRequest {
    path: PathBuf,
    texture_limit: u32,
    dest: std::sync::Weak<Mutex<Option<AnimResult>>>,
    ctx: egui::Context,
}

pub(crate) struct AnimLoader {
    latest: Arc<Mutex<Option<AnimRequest>>>,
    wake: mpsc::SyncSender<()>,
}

impl AnimLoader {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let latest = Arc::new(Mutex::new(None::<AnimRequest>));
        let pending = latest.clone();
        let (wake, work) = mpsc::sync_channel(1);
        thread::Builder::new().name("anim-decoder".into()).spawn(move || {
            while work.recv().is_ok() {
                let request = pending.lock().unwrap().take();
                let Some(AnimRequest { path, texture_limit, dest, ctx }) = request else { continue };
                let cancelled = || dest.strong_count() == 0;
                if cancelled() { continue; }
                let result = std::fs::File::open(path).map_err(anyhow::Error::from).and_then(|file| {
                    decode_animation(std::io::BufReader::new(file), cancelled, ANIM_LIMITS, texture_limit)
                });
                if let Some(slot) = dest.upgrade() {
                    *slot.lock().unwrap() = Some(result);
                    ctx.request_repaint();
                }
            }
        }).context("无法启动动画解码线程")?;
        Ok(Self { latest, wake })
    }

    pub(crate) fn request(&self, path: PathBuf, texture_limit: u32, dest: &Arc<Mutex<Option<AnimResult>>>, ctx: &egui::Context) -> anyhow::Result<()> {
        // 只保留最新路径。信道满表示已有唤醒通知，不需要阻塞或再开线程。
        *self.latest.lock().unwrap() = Some(AnimRequest { path, texture_limit, dest: Arc::downgrade(dest), ctx: ctx.clone() });
        match self.wake.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(())) => anyhow::bail!("动画解码线程已退出"),
        }
    }
}

fn decode_animation<R: std::io::BufRead + std::io::Seek>(
    reader: R, cancelled: impl Fn() -> bool, limits: AnimLimits, texture_limit: u32,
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
        anyhow::ensure!(u64::from(w) * u64::from(h) <= MAX_CANVAS_BYTES / 4,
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

    let mut memory = Vec::new();
    let mut remaining = limits.memory;
    let mut spool = None;
    let mut disk_count = 0;
    let mut size = [0; 2];
    let mut written = 0u64;
    while !cancelled() {
        let Some(frame) = iter.next() else {
            if memory.len() + disk_count < 2 { return Ok(None); }
            let disk = spool.map(|file| DiskFrames::start(file, size, disk_count)).transpose()?;
            return Ok(Some(AnimFrames { memory, disk }));
        };
        let frame = frame?;
        let (n, d) = frame.delay().numer_denom_ms();
        let delay_ms = n.checked_div(d).filter(|&ms| ms > 0).unwrap_or(100);
        let buffer = fit_texture(DynamicImage::ImageRgba8(frame.into_buffer()), texture_limit).into_rgba8();
        let dims = [buffer.width() as usize, buffer.height() as usize];
        if size == [0; 2] { size = dims; }
        anyhow::ensure!(size == dims, "动画合成帧的画布尺寸不一致");
        let bytes = buffer.as_raw().len();
        if spool.is_none() && bytes <= remaining && memory.len() < limits.resident_frames {
            remaining -= bytes;
            memory.push(AnimFrame {
                image: Arc::new(egui::ColorImage::from_rgba_unmultiplied(size, &buffer)), delay_ms,
            });
        } else {
            let record_bytes = bytes as u64 + 4;
            anyhow::ensure!(record_bytes <= limits.disk - written,
                "动画超过临时文件上限（{} MiB）", limits.disk >> 20);
            if spool.is_none() { spool = Some(tempfile::tempfile().context("创建动画临时文件失败")?); }
            let file = spool.as_mut().unwrap();
            file.write_all(&delay_ms.to_le_bytes()).and_then(|()| file.write_all(&buffer))
                .context("写入动画临时文件失败，请检查可用磁盘空间")?;
            written += record_bytes;
            disk_count += 1;
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod animation_tests {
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
    fn renamed_webp_is_an_animation_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("renamed.jpg");
        std::fs::write(&path, bytes(WEBP)).unwrap();
        let (preview, candidate) = open_image_robust(&path).unwrap();
        assert_eq!((preview.width(), preview.height()), (1, 1));
        assert!(candidate);
    }

    pub(crate) fn toolbar_fixtures() -> [(&'static str, AnimFrames); 3] {
        [("WebP", WEBP), ("GIF", GIF), ("APNG", APNG)].map(|(name, fixture)| {
            let frames = decode_animation(Cursor::new(bytes(fixture)), || false, ANIM_LIMITS, 2048)
                .unwrap().unwrap();
            (name, frames)
        })
    }

    fn read_frame(frames: &mut AnimFrames, index: usize) -> AnimFrame {
        let ctx = egui::Context::default();
        // 仅测试等待工作线程；生产路径由 request_repaint 唤醒。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(frame) = frames.get(index, &ctx).unwrap() { return frame; }
            assert!(std::time::Instant::now() < deadline, "等待读帧超时");
            std::thread::yield_now();
        }
    }

    #[test]
    fn decodes_two_distinct_frames_and_delays() {
        for fixture in [WEBP, APNG, GIF] {
            for memory in [0, 4, 8] {
                let limits = AnimLimits { memory, ..ANIM_LIMITS };
                let mut frames = decode_animation(Cursor::new(bytes(fixture)), || false, limits, 2048).unwrap().unwrap();
                assert_eq!(frames.len(), 2);
                assert_eq!(frames.memory.len(), memory / 4);
                for i in [1, 0, 1, 0] {
                    let frame = read_frame(&mut frames, i);
                    assert_eq!(frame.image.size, [1, 1]);
                    assert_eq!(frame.image.pixels, [[Color32::RED, Color32::BLUE][i]]);
                    assert_eq!(frame.delay_ms, [40, 90][i]);
                }
            }
        }
    }

    fn tiled_gif(canvas: u16, count: usize) -> Vec<u8> {
        // 扩大逻辑画布，重复 1×1 更新块；解码器仍须产出每帧的完整合成画面。
        let src = bytes(GIF);
        let marker = [0x21, 0xf9, 4];
        let starts: Vec<_> = src.windows(3).enumerate().filter(|(_, w)| *w == marker).map(|(i, _)| i).collect();
        let mut gif = src[..starts[0]].to_vec();
        gif[6..8].copy_from_slice(&canvas.to_le_bytes());
        gif[8..10].copy_from_slice(&canvas.to_le_bytes());
        for i in 0..count {
            gif.extend_from_slice(if i % 2 == 0 { &src[starts[0]..starts[1]] } else { &src[starts[1]..src.len()-1] });
        }
        gif.push(0x3b);
        gif
    }

    #[test]
    fn crosses_both_old_limits_with_production_budgets() {
        for (canvas, count, resident) in [(1, 2051, 2051), (512, 131, 128)] {
            let mut frames = decode_animation(Cursor::new(tiled_gif(canvas, count)), || false, ANIM_LIMITS, 2048).unwrap().unwrap();
            assert_eq!((frames.len(), frames.memory.len()), (count, resident));
            for i in [count-1, 0, count-2, 1, count-1] {
                let frame = read_frame(&mut frames, i);
                assert_eq!(frame.image.size, [canvas as usize; 2]);
                assert_eq!(frame.image.pixels[0], [Color32::RED, Color32::BLUE][i % 2]);
                assert_eq!(frame.delay_ms, [40, 90][i % 2]);
            }
        }
    }

    #[test]
    fn tiny_frames_spill_instead_of_hitting_an_index_limit() {
        let limits = AnimLimits { resident_frames: 2, ..ANIM_LIMITS };
        let mut frames = decode_animation(Cursor::new(tiled_gif(1, 7)), || false, limits, 2048).unwrap().unwrap();
        assert_eq!((frames.memory.len(), frames.len()), (2, 7));
        for i in [6, 2, 1, 5] {
            assert_eq!(read_frame(&mut frames, i).delay_ms, [40, 90][i % 2]);
        }
        assert!(frames.get(7, &egui::Context::default()).is_err());
    }

    #[test]
    fn latest_background_request_survives_rapid_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("final.gif");
        std::fs::write(&path, bytes(GIF)).unwrap();
        let loader = AnimLoader::new().unwrap();
        let ctx = egui::Context::default();
        for _ in 0..100 {
            loader.request(dir.path().join("obsolete.gif"), 2048, &Arc::default(), &ctx).unwrap();
        }
        let dest = Arc::default();
        loader.request(path, 2048, &dest, &ctx).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(result) = dest.lock().unwrap().take() {
                assert_eq!(result.unwrap().unwrap().len(), 2);
                break;
            }
            assert!(std::time::Instant::now() < deadline, "最新请求未唤醒解码线程");
            std::thread::yield_now();
        }
    }

    #[test]
    fn spooling_preserves_native_dimensions_within_gpu_limit() {
        let mut gif = tiled_gif(1, 2);
        gif[6..8].copy_from_slice(&3000u16.to_le_bytes());
        let mut frames = decode_animation(Cursor::new(gif), || false, AnimLimits { memory: 0, ..ANIM_LIMITS }, 4096).unwrap().unwrap();
        assert_eq!(read_frame(&mut frames, 1).image.size, [3000, 1]);
    }

    #[test]
    fn disk_playback_wraps_pauses_and_supersedes_pending_steps() {
        let limits = AnimLimits { memory: 4, ..ANIM_LIMITS };
        let frames = decode_animation(Cursor::new(tiled_gif(1, 6)), || false, limits, 2048).unwrap();
        let mut app = crate::DaDaViewApp::default();
        *app.anim_pending.lock().unwrap() = Some(Ok(frames));
        let ctx = egui::Context::default();
        let tick = |app: &mut crate::DaDaViewApp, time| {
            let _ = ctx.run(egui::RawInput { time: Some(time), ..Default::default() }, |ctx| app.update_animation(ctx));
        };
        let await_frame = |app: &mut crate::DaDaViewApp, time, wanted| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                tick(app, time);
                if app.anim_current == wanted { break; }
                assert!(std::time::Instant::now() < deadline, "播放调度未显示目标帧 {wanted}");
                std::thread::yield_now();
            }
        };
        tick(&mut app, 0.0);
        app.anim_paused = true;
        app.step_anim_frame(-1, &ctx); // 从首帧回绕到磁盘末帧
        app.step_anim_frame(-1, &ctx); // 末帧请求尚未显示，目标应继续减一
        await_frame(&mut app, 1.0, 4);
        assert_eq!(app.current_pixels[0], Color32::RED);
        tick(&mut app, 2.0);
        assert_eq!(app.anim_current, 4);
        app.anim_paused = false;
        await_frame(&mut app, 3.0, 5);
        assert_eq!(app.current_pixels[0], Color32::BLUE);
        tick(&mut app, 3.05); // 蓝帧 90 ms，以实际显示时间起算
        assert_eq!(app.anim_current, 5);
        tick(&mut app, 3.10);
        assert_eq!(app.anim_current, 0);
        app.step_anim_frame(1, &ctx); // 切图时还有一次磁盘读取未被 UI 接收
        app.reset_animation();
        tick(&mut app, 4.0);
        assert!(!app.is_animated);
        assert_eq!(app.anim_frames.len(), 0);
    }

    #[test]
    fn static_images_are_not_animations() {
        use image::ImageFormat::{Gif, Png, WebP};
        for format in [Gif, Png, WebP] {
            let mut file = Cursor::new(Vec::new());
            DynamicImage::new_rgba8(2, 2).write_to(&mut file, format).unwrap();
            file.set_position(0);
            assert!(decode_animation(file, || false, ANIM_LIMITS, 2048).unwrap().is_none());
        }
    }

    #[test]
    fn over_budget_or_damaged_tail_never_returns_partial_animation() {
        // 两个 1×1 记录恰好 16 字节，连时长字段也要计入磁盘预算。
        let limits = AnimLimits { memory: 0, disk: 16, ..ANIM_LIMITS };
        let mut exact = decode_animation(Cursor::new(bytes(WEBP)), || false, limits, 2048).unwrap().unwrap();
        assert_eq!(read_frame(&mut exact, 1).delay_ms, 90);
        let err = decode_animation(Cursor::new(bytes(WEBP)), || false, AnimLimits { disk: 15, ..limits }, 2048).err().unwrap();
        assert!(err.to_string().contains("临时文件上限"));
        let mut damaged = bytes(APNG);
        damaged.truncate(damaged.len() - 24);
        assert!(decode_animation(Cursor::new(damaged), || false, AnimLimits { memory: 0, ..ANIM_LIMITS }, 2048).is_err());
    }

    #[test]
    fn failed_disk_read_is_reported_and_worker_releases_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::tempfile_in(dir.path()).unwrap();
        let mut disk = DiskFrames::start(file, [1, 1], 1).unwrap();
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match disk.get(0, &ctx) {
                Err(e) => { assert!(e.to_string().contains("读取动画临时文件失败")); break; }
                Ok(None) => std::thread::yield_now(),
                Ok(Some(_)) => panic!("截断的文件不能产生完整帧"),
            }
            assert!(std::time::Instant::now() < deadline);
        }
        // 即使 UI 仍持有 DiskFrames，失败的读取线程也必须主动退出并释放文件。
        while !matches!(disk.results.try_recv(), Err(mpsc::TryRecvError::Disconnected))
            || dir.path().read_dir().unwrap().next().is_some() {
            assert!(std::time::Instant::now() < deadline, "临时文件未释放");
            std::thread::yield_now();
        }
    }

    #[test]
    fn cancelled_decode_discards_already_read_frames() {
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        assert!(decode_animation(Cursor::new(bytes(WEBP)), cancelled, AnimLimits { memory: 0, ..ANIM_LIMITS }, 2048).unwrap().is_none());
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

        if let Ok((img, animation_candidate)) = open_image_robust(&path) {
            let orig_w = img.width() as usize;

            let orig_h = img.height() as usize;

            let tex = resize_for_texture(img);

            let tw = tex.width() as usize;

            let th = tex.height() as usize;

            let rgba = tex.into_rgba8();

            let pixels = rgba_to_color32(&rgba);

            *dest.lock().unwrap() = Some(PreloadedImage {
                path: path.clone(),
                animation_candidate,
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
