//! DaDaView 资源管理器缩略图提供器（in-proc COM 服务器）
//!
//! Windows 资源管理器对 3D 模型格式（OBJ / STL / GLB / FBX…）没有系统内置
//! 缩略图处理程序，过去只能显示 `DefaultIcon` 里的文档图标。本 DLL 注册为
//! `IThumbnailProvider`（`{e357fccd-a995-4576-b01f-234630154e96}`），把模型
//! 用 DaDaView 自己的软件光栅化渲染成透明底预览图交给 Explorer。
//!
//! 设计约束（务必保留）：
//!   * 运行在 explorer.exe 进程内 —— 任何 panic / 死循环都会崩掉资源管理器。
//!     因此入口都 `catch_unwind`，并且限制文件大小、像素尺寸与三角形数。
//!   * 只依赖纯 CPU 渲染，不初始化 wgpu / winit。
//!   * 渲染失败时返回失败 HRESULT，Explorer 自动回落到文档图标，不会破图。

#![allow(non_snake_case, non_camel_case_types)]

#[path = "../../src/mesh3d.rs"]
#[allow(dead_code)]
mod mesh3d;

#[path = "../../src/thumb_id.rs"]
#[allow(dead_code)]
mod thumb_id;

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use egui::Color32;

// ─── 诊断日志（仅 --features debug-log 编译时生效） ────────

#[cfg(feature = "debug-log")]
fn log(msg: &str) {
    use std::io::Write as _;
    let path = std::env::temp_dir().join("dadaview_thumb.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[{}] {}", std::process::id(), msg);
    }
}

#[cfg(not(feature = "debug-log"))]
fn log(_msg: &str) {}

// ─── HRESULT / GUID ─────────────────────────────────────────

type HResult = i32;

const S_OK: HResult = 0;
const S_FALSE: HResult = 1;
const E_POINTER: HResult = 0x8000_4003u32 as i32;
const E_FAIL: HResult = 0x8000_4005u32 as i32;
const E_NOINTERFACE: HResult = 0x8000_4002u32 as i32;
const E_OUTOFMEMORY: HResult = 0x8007_000Eu32 as i32;
const CLASS_E_NOAGGREGATION: HResult = 0x8004_0110u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: HResult = 0x8004_0111u32 as i32;

/// COM GUID / CLSID（`repr(C)` 与 Windows 定义逐字节一致）
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

impl Guid {
    const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }

    fn to_string(self) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

const CLSID_THUMB: Guid = Guid::new(
    thumb_id::CLSID_DATA1,
    thumb_id::CLSID_DATA2,
    thumb_id::CLSID_DATA3,
    thumb_id::CLSID_DATA4,
);

const IID_IUNKNOWN: Guid = Guid::new(
    0x0000_0000,
    0x0000,
    0x0000,
    [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
);
const IID_ICLASS_FACTORY: Guid = Guid::new(
    0x0000_0001,
    0x0000,
    0x0000,
    [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
);
/// `IThumbnailProvider`
const IID_ITHUMBNAIL_PROVIDER: Guid = Guid::new(
    0xE357_FCCD,
    0xA995,
    0x4576,
    [0xB0, 0x1F, 0x23, 0x46, 0x30, 0x15, 0x4E, 0x96],
);
const IID_IINITIALIZE_WITH_FILE: Guid = Guid::new(
    0xB7D1_4566,
    0x0509,
    0x4CCE,
    [0xA7, 0x1F, 0x0A, 0x55, 0x42, 0x33, 0xBD, 0x9B],
);
const IID_IINITIALIZE_WITH_STREAM: Guid = Guid::new(
    0xB824_B49D,
    0x22AC,
    0x4161,
    [0xAC, 0x8A, 0x99, 0x16, 0xE8, 0xFA, 0x3F, 0x7F],
);

// ─── 缩略图渲染（纯 CPU，可单独测试） ─────────────────────

/// 单个文件允许读取的上限。资源管理器会并发取几十个缩略图，
/// 超大文件（3D 扫描、打印塔 G-code）在这里直接放弃，避免卡死 explorer。
const MAX_FILE_BYTES: u64 = 192 * 1024 * 1024;
const MAX_THUMB_PX: u32 = 1024;
const MIN_THUMB_PX: u32 = 16;

/// 渲染 `path` 为 `px × px` 的 BGRA 像素（直通 alpha，背景透明）。
///
/// 失败（格式不支持 / 解析失败 / 空模型 / 文件过大）返回 `None`。
pub fn render_preview_bgra(path: &Path, px: u32) -> Option<(u32, Vec<u8>)> {
    if !mesh3d::is_model_path(path) {
        return None;
    }
    let size = std::fs::metadata(path).ok()?.len();
    if size == 0 || size > MAX_FILE_BYTES {
        return None;
    }
    let px = px.clamp(MIN_THUMB_PX, MAX_THUMB_PX);

    let model = mesh3d::Model3D::load_path(path).ok()?;
    let mesh = model.mesh.clone();
    let cam = model.camera.clone();
    let pixels = mesh3d::render_mesh_with_bg(
        &mesh,
        &cam,
        px as usize,
        px as usize,
        false,
        Color32::TRANSPARENT,
    );
    let mut pixels = pixels;
    add_soft_outline(&mut pixels, px as usize);

    let mut out = Vec::with_capacity(pixels.len() * 4);
    for p in &pixels {
        let [r, g, b, a] = p.to_array();
        out.extend_from_slice(&[b, g, r, a]);
    }
    Some((px, out))
}

/// 给透明背景上的模型加一圈很淡的描边阴影。
///
/// 否则白模（OBJ 无材质时默认接近纯白）在资源管理器的浅色背景上几乎看不见。
/// 只在紧贴不透明像素的透明像素上画，不会糊住模型。
fn add_soft_outline(pixels: &mut [Color32], px: usize) {
    let w = px;
    let mut halo = Vec::new();
    let mut edge = Vec::new();
    for y in 1..w.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            let neighbor_opaque = pixels[i - 1].a() != 0
                || pixels[i + 1].a() != 0
                || pixels[i - w].a() != 0
                || pixels[i + w].a() != 0;
            if pixels[i].a() == 0 {
                if neighbor_opaque {
                    halo.push(i);
                }
            } else if !neighbor_opaque {
                edge.push(i);
            }
        }
    }
    for i in halo {
        pixels[i] = Color32::from_rgba_unmultiplied(30, 34, 44, 80);
    }
    // 轮廓内侧压暗一点，白模在浅色背景上也有边界
    for i in edge {
        let [r, g, b, a] = pixels[i].to_array();
        let scale = 0.80f32;
        pixels[i] = Color32::from_rgba_premultiplied(
            (r as f32 * scale) as u8,
            (g as f32 * scale) as u8,
            (b as f32 * scale) as u8,
            a,
        );
    }
}

// ─── GDI：32bpp 自顶向下 DIB ────────────────────────────────

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct RgbQuad {
    rgb_blue: u8,
    rgb_green: u8,
    rgb_red: u8,
    rgb_reserved: u8,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [RgbQuad; 1],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateDIBSection(
        hdc: *mut c_void,
        pbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut c_void,
        h_section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
}

/// 把 BGRA 缓冲包成 HBITMAP（32bpp ARGB、自顶向下，alpha 直通）。
unsafe fn create_hbitmap(px: u32, bgra: &[u8]) -> Option<*mut c_void> {
    if bgra.len() < (px as usize) * (px as usize) * 4 {
        return None;
    }
    let info = BitmapInfo {
        header: BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: px as i32,
            bi_height: -(px as i32),
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: 0,
            bi_size_image: px * px * 4,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        },
        colors: [RgbQuad {
            rgb_blue: 0,
            rgb_green: 0,
            rgb_red: 0,
            rgb_reserved: 0,
        }],
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let hbm = unsafe {
        CreateDIBSection(
            std::ptr::null_mut(),
            &info,
            0,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if hbm.is_null() || bits.is_null() {
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
    }
    Some(hbm)
}

// ─── 对象模型 ──────────────────────────────────────────────
//
// 一个 Provider 同时暴露三个接口视图，各自带独立 vtable 指针：
//
//   offset  0 : IThumbnailProvider（主视图，也是 IUnknown 的身份）
//   offset  8 : IInitializeWithFile（拿完整路径）
//   offset 16 : IInitializeWithStream（资源管理器实际会调用的入口）
//
// 三个视图共享同一块内存与同一个引用计数，`QueryInterface` 直接在指针之间
// 切换，无需额外对象。
//
// 为什么必须支持 IInitializeWithStream：实测资源管理器只 QI 这一个初始化
// 接口（对 IInitializeWithFile 视而不见），而流本身不带文件名，只能读字节 +
// 嗅探格式 + 落到临时文件，再交给按扩展名分派的加载器。

const INIT_VIEW_OFFSET: usize = std::mem::size_of::<*const c_void>();
const STREAM_VIEW_OFFSET: usize = 2 * INIT_VIEW_OFFSET;

#[repr(C)]
#[allow(dead_code)]
struct Provider {
    thumb_vtbl: *const ThumbVtbl,
    init_vtbl: *const InitFileVtbl,
    stream_vtbl: *const InitStreamVtbl,
    refs: AtomicU32,
    path: Mutex<Option<PathBuf>>,
    /// 由流初始化时落到磁盘的临时文件，Release 时删除
    temp_file: Mutex<Option<PathBuf>>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        if let Ok(slot) = self.temp_file.lock()
            && let Some(path) = slot.as_ref()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[repr(C)]
struct ThumbVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_thumbnail: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut i32) -> HResult,
}

#[repr(C)]
struct InitFileVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    initialize: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HResult,
}

#[repr(C)]
struct InitStreamVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    initialize: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HResult,
}

static THUMB_VTBL: ThumbVtbl = ThumbVtbl {
    query_interface: provider_query_interface,
    add_ref: provider_add_ref,
    release: provider_release,
    get_thumbnail: provider_get_thumbnail,
};

static INIT_FILE_VTBL: InitFileVtbl = InitFileVtbl {
    query_interface: provider_query_interface,
    add_ref: provider_add_ref,
    release: provider_release,
    initialize: provider_initialize,
};

static INIT_STREAM_VTBL: InitStreamVtbl = InitStreamVtbl {
    query_interface: provider_query_interface,
    add_ref: provider_add_ref,
    release: provider_release,
    initialize: provider_initialize_stream,
};

unsafe fn provider_base(this: *mut c_void) -> *mut Provider {
    let vtbl = unsafe { *(this as *mut *const c_void) } as usize;
    if vtbl == std::ptr::addr_of!(INIT_FILE_VTBL) as usize {
        ((this as usize) - INIT_VIEW_OFFSET) as *mut Provider
    } else if vtbl == std::ptr::addr_of!(INIT_STREAM_VTBL) as usize {
        ((this as usize) - STREAM_VIEW_OFFSET) as *mut Provider
    } else {
        this as *mut Provider
    }
}

unsafe fn provider_new() -> *mut Provider {
    let p = Box::new(Provider {
        thumb_vtbl: std::ptr::addr_of!(THUMB_VTBL),
        init_vtbl: std::ptr::addr_of!(INIT_FILE_VTBL),
        stream_vtbl: std::ptr::addr_of!(INIT_STREAM_VTBL),
        refs: AtomicU32::new(1),
        path: Mutex::new(None),
        temp_file: Mutex::new(None),
    });
    LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
    Box::into_raw(p)
}

unsafe fn provider_add_ref_impl(p: *mut Provider) {
    unsafe { (*p).refs.fetch_add(1, Ordering::Relaxed) };
}

/// 返回释放后的剩余引用数（对象已释放时为 0）
unsafe fn provider_release_impl(p: *mut Provider) -> u32 {
    let prev = unsafe { (*p).refs.fetch_sub(1, Ordering::AcqRel) };
    let left = prev.saturating_sub(1);
    if left == 0 {
        drop(unsafe { Box::from_raw(p) });
        LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
    left
}

unsafe extern "system" fn provider_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if riid.is_null() || this.is_null() {
        return E_POINTER;
    }
    let base = unsafe { provider_base(this) };
    let iid = unsafe { *riid };
    log(&format!("QI {}", iid.to_string()));
    let target = if iid == IID_IUNKNOWN || iid == IID_ITHUMBNAIL_PROVIDER {
        base as *mut c_void
    } else if iid == IID_IINITIALIZE_WITH_FILE {
        (base as usize + INIT_VIEW_OFFSET) as *mut c_void
    } else if iid == IID_IINITIALIZE_WITH_STREAM {
        (base as usize + STREAM_VIEW_OFFSET) as *mut c_void
    } else {
        return E_NOINTERFACE;
    };
    unsafe {
        provider_add_ref_impl(base);
        *ppv = target;
    }
    S_OK
}

unsafe extern "system" fn provider_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let base = unsafe { provider_base(this) };
    unsafe { provider_add_ref_impl(base) };
    unsafe { (*base).refs.load(Ordering::Relaxed) }
}

unsafe extern "system" fn provider_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let base = unsafe { provider_base(this) };
    unsafe { provider_release_impl(base) }
}

unsafe extern "system" fn provider_get_thumbnail(
    this: *mut c_void,
    cx: u32,
    phbmp: *mut *mut c_void,
    pdw_alpha: *mut i32,
) -> HResult {
    if phbmp.is_null() || this.is_null() {
        return E_POINTER;
    }
    unsafe {
        *phbmp = std::ptr::null_mut();
        if !pdw_alpha.is_null() {
            *pdw_alpha = 0; // WTSAT_UNKNOWN
        }
    }

    let path = unsafe {
        let base = provider_base(this);
        match (*base).path.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => None,
        }
    };
    let Some(path) = path else {
        return E_FAIL;
    };

    let rendered = catch_unwind(AssertUnwindSafe(|| render_preview_bgra(&path, cx)));
    let outcome = match rendered {
        Ok(Some((px, _))) => format!("GetThumbnail ok px={px} path={}", path.display()),
        Ok(None) => format!("GetThumbnail 渲染失败 path={}", path.display()),
        Err(_) => format!("GetThumbnail panic path={}", path.display()),
    };
    log(&outcome);
    let Some(Some((px, bgra))) = rendered.ok() else {
        return E_FAIL;
    };

    let hbm = unsafe { create_hbitmap(px, &bgra) };
    let Some(hbm) = hbm else {
        return E_FAIL;
    };

    unsafe {
        *phbmp = hbm;
        if !pdw_alpha.is_null() {
            *pdw_alpha = 2; // WTSAT_ARGB
        }
    }
    S_OK
}

/// 当前存活的 COM 对象数（Provider + ClassFactory），用于 `DllCanUnloadNow`
static LIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);

/// IStream vtable 里只用到 Read（vtable 第 4 个槽位）
#[repr(C)]
struct StreamVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    read: unsafe extern "system" fn(*mut c_void, *mut u8, u32, *mut u32) -> HResult,
}

/// 把整条流读进内存（超过上限直接放弃，避免 explorer 内存暴涨）
unsafe fn stream_read_all(stream: *mut c_void) -> Option<Vec<u8>> {
    if stream.is_null() {
        return None;
    }
    unsafe {
        let vtbl = *(stream as *mut *const StreamVtbl);
        if vtbl.is_null() {
            return None;
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let mut read: u32 = 0;
            let hr = ((*vtbl).read)(stream, chunk.as_mut_ptr(), chunk.len() as u32, &mut read);
            if hr < 0 {
                return None;
            }
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read as usize]);
            if buf.len() as u64 > MAX_FILE_BYTES {
                return None;
            }
        }
        Some(buf)
    }
}

/// 靠文件头猜格式（流不带文件名，加载器又是按扩展名分派的）
fn sniff_ext(bytes: &[u8]) -> Option<&'static str> {
    let start = bytes.get(..32).unwrap_or(bytes);
    if start.starts_with(b"glTF") {
        return Some("glb");
    }
    if bytes.starts_with(b"Kaydara FBX Binary") || start.starts_with(b"FBX") {
        return Some("fbx");
    }
    if start.starts_with(b"ply") {
        return Some("ply");
    }
    if start.starts_with(b"OFF") {
        return Some("off");
    }
    if start.starts_with(b"PMX ") {
        return Some("pmx");
    }
    if start.starts_with(b"Pmd") || start.starts_with(b"PMD") {
        return Some("pmd");
    }
    if start.starts_with(b"# vtk") {
        return Some("vtk");
    }
    if start.starts_with(b"#VRML") {
        return Some("wrl");
    }
    if start.starts_with(b"PK\x03\x04") {
        // zip 容器：3MF 与 USDZ 都长这样，靠内嵌文件名区分
        let is_3mf = bytes
            .get(..4096)
            .unwrap_or(bytes)
            .windows(16)
            .any(|w| w == b"3D/3dmodel.model");
        return Some(if is_3mf { "3mf" } else { "usdz" });
    }
    if start.starts_with(b"solid") {
        return Some("stl");
    }
    if start.starts_with(&[0x4D, 0x4D]) {
        return Some("3ds");
    }

    let head = std::str::from_utf8(bytes.get(..bytes.len().min(4096)).unwrap_or_default());
    if let Ok(text) = head {
        if text.contains("<COLLADA") {
            return Some("dae");
        }
        if text.contains("<amf") || text.contains("<AMF") {
            return Some("amf");
        }
        if text.starts_with("v ") || text.contains("\nv ") || text.contains("\r\nv ") {
            return Some("obj");
        }
        if text.contains("G0 X") || text.contains("G1 X") || text.contains("M104") {
            return Some("gcode");
        }
    }

    // 二进制 STL：84 字节头 + 4 字节三角形数，文件长度需恰好匹配
    if bytes.len() >= 84 {
        let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
        if 84 + 4 + count.saturating_mul(50) == bytes.len() {
            return Some("stl");
        }
    }
    None
}

/// 把流内容落到临时文件，返回路径（Provider 释放时删除）
fn write_temp_file(bytes: &[u8], ext: &str) -> Option<PathBuf> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("dadaview-thumb");
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{}_{}_{}.{}", std::process::id(), stamp, seq, ext));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

unsafe extern "system" fn provider_initialize_stream(
    this: *mut c_void,
    stream: *mut c_void,
    _mode: u32,
) -> HResult {
    if this.is_null() || stream.is_null() {
        return E_POINTER;
    }
    let base = ((this as usize) - STREAM_VIEW_OFFSET) as *mut Provider;

    let Some(bytes) = (unsafe { stream_read_all(stream) }) else {
        log("InitializeStream: 读取失败或超过大小上限");
        return E_FAIL;
    };
    let Some(ext) = sniff_ext(&bytes) else {
        log("InitializeStream: 无法识别格式");
        return E_FAIL;
    };
    let Some(path) = write_temp_file(&bytes, ext) else {
        log("InitializeStream: 写临时文件失败");
        return E_FAIL;
    };
    log(&format!(
        "InitializeStream: {} bytes -> {} ({})",
        bytes.len(),
        path.display(),
        ext
    ));

    let Ok(mut slot) = (unsafe { (*base).path.lock() }) else {
        let _ = std::fs::remove_file(&path);
        return E_FAIL;
    };
    *slot = Some(path.clone());
    drop(slot);

    if let Ok(mut previous) = unsafe { (*base).temp_file.lock() }
        && let Some(old) = previous.replace(path)
    {
        let _ = std::fs::remove_file(old);
    }
    S_OK
}

/// 读取以 NUL 结尾的 UTF-16 字符串（路径）
unsafe fn wide_to_os(psz: *const u16) -> Option<OsString> {
    if psz.is_null() {
        return None;
    }
    let mut len = 0usize;
    loop {
        // 上限 32768 个码元，避免异常指针把 explorer 拖死
        if len >= 32768 {
            return None;
        }
        if unsafe { *psz.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(psz, len) };
    Some(OsString::from_wide(slice))
}

unsafe extern "system" fn provider_initialize(
    this: *mut c_void,
    psz_file_path: *const u16,
    _mode: u32,
) -> HResult {
    if this.is_null() || psz_file_path.is_null() {
        return E_POINTER;
    }
    let Some(os) = (unsafe { wide_to_os(psz_file_path) }) else {
        return E_POINTER;
    };
    let path = PathBuf::from(os);
    log(&format!("Initialize {}", path.display()));
    if !mesh3d::is_model_path(&path) {
        return E_FAIL;
    }
    let base = ((this as usize) - INIT_VIEW_OFFSET) as *mut Provider;
    match unsafe { (*base).path.lock() } {
        Ok(mut slot) => {
            *slot = Some(path);
            S_OK
        }
        Err(_) => E_FAIL,
    }
}

// ─── IClassFactory ─────────────────────────────────────────

#[repr(C)]
struct Factory {
    vtbl: *const FactoryVtbl,
    refs: AtomicU32,
}

#[repr(C)]
struct FactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HResult,
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    query_interface: factory_query_interface,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create_instance,
    lock_server: factory_lock_server,
};

unsafe fn factory_new() -> *mut Factory {
    LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
    Box::into_raw(Box::new(Factory {
        vtbl: std::ptr::addr_of!(FACTORY_VTBL),
        refs: AtomicU32::new(1),
    }))
}

unsafe fn factory_add_ref_impl(f: *mut Factory) {
    unsafe { (*f).refs.fetch_add(1, Ordering::Relaxed) };
}

unsafe fn factory_release_impl(f: *mut Factory) -> u32 {
    let prev = unsafe { (*f).refs.fetch_sub(1, Ordering::AcqRel) };
    let left = prev.saturating_sub(1);
    if left == 0 {
        drop(unsafe { Box::from_raw(f) });
        LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
    left
}

unsafe extern "system" fn factory_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if ppv.is_null() || riid.is_null() || this.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    let iid = unsafe { *riid };
    if iid == IID_IUNKNOWN || iid == IID_ICLASS_FACTORY {
        unsafe {
            factory_add_ref_impl(this as *mut Factory);
            *ppv = this;
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let f = this as *mut Factory;
    unsafe { factory_add_ref_impl(f) };
    unsafe { (*f).refs.load(Ordering::Relaxed) }
}

unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    unsafe { factory_release_impl(this as *mut Factory) }
}

unsafe extern "system" fn factory_create_instance(
    _this: *mut c_void,
    outer: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    log("CreateInstance");
    unsafe { *ppv = std::ptr::null_mut() };

    let p = unsafe { provider_new() };
    if p.is_null() {
        return E_OUTOFMEMORY;
    }
    let hr = unsafe { provider_query_interface(p as *mut c_void, riid, ppv) };
    unsafe { provider_release_impl(p) };
    hr
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, _lock: i32) -> HResult {
    S_OK
}

// ─── DLL 导出 ──────────────────────────────────────────────

/// COM 入口：创建 IClassFactory（缩略图 handler 实例由它再创建）
///
/// # Safety
/// 由 COM 运行时调用，指针按 COM 约定传入。
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const Guid,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    log("DllGetClassObject");
    unsafe { *ppv = std::ptr::null_mut() };
    if unsafe { *rclsid } != CLSID_THUMB {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    let f = unsafe { factory_new() };
    if f.is_null() {
        return E_OUTOFMEMORY;
    }
    let hr = unsafe { factory_query_interface(f as *mut c_void, riid, ppv) };
    unsafe { factory_release_impl(f) };
    hr
}

/// 没有存活对象时才允许卸载（否则 Explorer 卸载 DLL 会留下悬空 vtable）
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HResult {
    if LIVE_OBJECTS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

// ─── 测试 ──────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_cube_stl_transparent() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/cube.stl");
        let (px, bgra) = render_preview_bgra(&path, 256).expect("cube.stl 应能渲染");
        assert_eq!(px, 256);
        assert_eq!(bgra.len(), 256 * 256 * 4);

        // 背景透明、模型不透明
        let mut opaque = 0usize;
        let mut transparent = 0usize;
        for chunk in bgra.chunks_exact(4) {
            if chunk[3] == 0 {
                transparent += 1;
            } else if chunk[3] == 255 {
                opaque += 1;
            }
        }
        assert!(transparent > 0, "背景应透明");
        assert!(opaque > 0, "模型应被渲染出来");
    }

    #[test]
    fn rejects_non_model_extensions() {
        let png = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/dadaview-512.png");
        assert!(render_preview_bgra(&png, 64).is_none());
    }

    #[test]
    fn sniffs_common_formats() {
        assert_eq!(sniff_ext(b"glTF\x02\x00\x00\x00"), Some("glb"));
        assert_eq!(sniff_ext(b"solid cube\nfacet normal 0 0 0\n"), Some("stl"));
        assert_eq!(sniff_ext(b"v 0 0 0\nv 1 0 0\nf 1 2 3\n"), Some("obj"));
        assert_eq!(
            sniff_ext(b"PK\x03\x04xxxxxx3D/3dmodel.model"),
            Some("3mf")
        );
        assert_eq!(sniff_ext(b"Kaydara FBX Binary  \x00\x1a\x00"), Some("fbx"));
        assert_eq!(sniff_ext(b"# vtk DataFile Version 3.0\n"), Some("vtk"));
        assert_eq!(sniff_ext(b"<not a model>"), None);
    }

    #[test]
    fn temp_file_roundtrip() {
        let path = write_temp_file(b"solid\n", "stl").expect("temp file");
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"solid\n");
        let _ = std::fs::remove_file(path);
    }
}
