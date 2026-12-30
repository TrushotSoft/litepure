//! 抠图引擎：ONNX Runtime 会话管理 + 图像预处理 / 推理 / 后处理。
//!
//! 设计要点（对应既定方案）：
//! 1. 模型与 onnxruntime.dll 全部 `include_bytes!` 嵌入 exe —— 交付单一 exe，绿色免安装。
//! 2. dll 首次启动释放到系统临时目录后加载（Windows 加载动态库必须有文件路径）。
//! 3. 模型用 `commit_from_memory` 从内存直接加载，磁盘零残留。
//! 4. 推理在模型输入尺寸（1024）进行，蒙版再上采样回原图尺寸 —— 大图也能处理且耗时与图幅无关。
//!
//! 模型选型说明（实测结论，勿轻易改动）：
//! - BiRefNet lite **FP32**（约 214MB）是纯 CPU 环境下唯一可用形态。
//!   FP16 在 CPU EP 上是模拟计算（单线程 150s 跑不完）；INT8 动态量化体积可压到 89MB，
//!   但因 DynamicQuantizeLinear 开销反而慢 3.5 倍（28s vs 8s）。
//! - 输入形状是**固定的 [1,3,1024,1024]**（导出时写死，非动态轴），不可降分辨率提速。
//! - 许可证 MIT / Apache-2.0，可商用。

use std::path::PathBuf;
use std::sync::Mutex;

use image::{DynamicImage, GrayImage, ImageBuffer, Rgba, RgbaImage};
use once_cell::sync::Lazy;

// ONNX Runtime 动态库（由 build.rs 扫描 models/onnxruntime/*.dll 生成后嵌入）
// 注意这里用 // 而非 ///：include! 是宏调用，rustdoc 不会为它生成文档，用 /// 会告警。
include!(concat!(env!("OUT_DIR"), "/embedded_dlls.rs"));

/// BiRefNet lite —— 高精度抠图
const MODEL: &[u8] = include_bytes!("../../models/birefnet-general-lite.onnx");

/// 模型输入边长（正方形）。BiRefNet lite 导出为固定 1024，改动会导致推理报错。
const INPUT_SIZE: u32 = 1024;

/// ImageNet 归一化参数（与 HF 上的 preprocessor_config.json 一致）
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

/* ===== ONNX Runtime 初始化（单 exe：释放 dll 到专属目录后加载） ===== */

/// 运行时 dll 的释放目录。
/// 必须落在 %LOCALAPPDATA%（当前用户专有、别的用户不可写），不能用 %TEMP%——
/// 后者对所有登录用户可写，攻击者可以预置恶意 dll 等我们加载。
fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("Local"))
        });
    match base {
        Some(b) => b.join("LitePure").join("runtime"),
        None => std::env::temp_dir().join("LitePure").join("runtime"),
    }
}

/// ORT 初始化状态：None=未尝试 / Some(Ok)=成功（缓存）/ Some(Err)=上次失败。
/// 失败的 Err 不缓存——瞬时故障（临时目录被占、dll 写入竞争）下次调用自动重试；
/// 只有成功才缓存，避免每次重复释放/加载 dll。
static ORT_INIT: Mutex<Option<Result<(), String>>> = Mutex::new(None);

fn ort_init_inner() -> Result<(), String> {
    if EMBEDDED_DLLS.is_empty() {
        return Err(
            "未嵌入 ONNX Runtime 动态库。请先运行 src-tauri/models/fetch-models.bat 下载，再重新编译。"
                .to_string(),
        );
    }

    let dir = runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建运行时目录失败: {e}"))?;

    // 释放全部 dll（新版 ORT 的 onnxruntime.dll 依赖 onnxruntime_providers_shared.dll）
    for (name, bytes) in EMBEDDED_DLLS {
        let path = dir.join(name);
        // 逐字节比对内容，内容一致才跳过写入（避免每次启动都写 15MB）。
        // 只比字节长度是不够的：攻击者可以预置一个等长的恶意 dll 直接被加载执行。
        let need_write = match std::fs::read(&path) {
            Ok(existing) => existing != *bytes,
            Err(_) => true,
        };
        if need_write {
            std::fs::write(&path, bytes)
                .map_err(|e| format!("释放 {name} 失败: {e}"))?;
        }
    }

    // 把临时目录加进 PATH：LoadLibrary 加载 onnxruntime.dll 时才能找到同目录的依赖 dll
    let dir_str = dir.to_string_lossy().to_string();
    let old = std::env::var("PATH").unwrap_or_default();
    if !old.split(';').any(|p| p.eq_ignore_ascii_case(&dir_str)) {
        let new_path = if old.is_empty() {
            dir_str.clone()
        } else {
            format!("{dir_str};{old}")
        };
        std::env::set_var("PATH", new_path);
    }

    // init_from 必须在任何其它 ort API 之前调用；commit() 返回 bool（是否已初始化），不是 Result
    let main_dll = dir.join("onnxruntime.dll");
    if !main_dll.exists() {
        return Err(format!(
            "缺少 onnxruntime.dll（models/onnxruntime/ 中需包含官方 ONNX Runtime 1.28.0 的 dll）"
        ));
    }
    ort::init_from(&main_dll)
        .map_err(|e| format!("加载 onnxruntime.dll 失败: {e}"))?
        .commit();
    Ok(())
}

fn ensure_ort_ready() -> Result<(), String> {
    // 锁中毒自愈：临界区内 panic（如 ort 内部 panic）会让 std Mutex 进入中毒态，
    // 直接收 Err 会让此后所有抠图固定失败直到重启；into_inner 取回数据继续用
    let mut guard = ORT_INIT.lock().unwrap_or_else(|p| p.into_inner());
    // 上次失败：清掉状态让本次重试（瞬时故障自愈；持续失败则每次调用都会重试，
    // 代价是一次失败的 init 尝试，可接受）
    if let Some(Err(_)) = guard.as_ref() {
        *guard = None;
    }
    if guard.is_none() {
        *guard = Some(ort_init_inner());
    }
    guard.as_ref().unwrap().clone()
}

/// 会话缓存：只构建一次 Session（首次构建约 5 秒）
static SESSION: Lazy<Mutex<Option<ort::session::Session>>> = Lazy::new(|| Mutex::new(None));

fn get_session() -> Result<(), String> {
    ensure_ort_ready()?;

    let mut guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_some() {
        return Ok(());
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get() as usize)
        .unwrap_or(4)
        .clamp(1, 8);

    // 注意：with_* 系列是消耗 self 并返回 BuilderResult；commit_from_memory 需要 &mut self，
    // 因此必须先 ? 解包到一个 mut 绑定上，不能直接链式调用。
    let mut builder = ort::session::Session::builder()
        .map_err(|e| format!("创建会话构建器失败: {e}"))?
        .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3)
        .map_err(|e| format!("设置优化级别失败: {e}"))?
        .with_intra_threads(threads)
        .map_err(|e| format!("设置线程数失败: {e}"))?;
    let session = builder
        .commit_from_memory(MODEL)
        .map_err(|e| format!("加载抠图模型失败: {e}"))?;

    *guard = Some(session);
    Ok(())
}

/// 在会话缓存中执行推理（返回 1×1×H×W 的原始输出）
fn run_model(input: ndarray::Array4<f32>) -> Result<ndarray::ArrayD<f32>, String> {
    get_session()?;
    let mut guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
    let session = guard.as_mut().ok_or("抠图会话未就绪")?;

    let tensor =
        ort::value::Tensor::from_array(input).map_err(|e| format!("构造输入张量失败: {e}"))?;
    let outputs = session
        .run(ort::inputs![tensor])
        .map_err(|e| format!("推理失败: {e}"))?;
    let arr = outputs[0]
        .try_extract_array::<f32>()
        .map_err(|e| format!("解析输出失败: {e}"))?
        .to_owned();
    Ok(arr)
}

/* ===== 解码限幅 ===== */

/// 解码边长上限与像素数上限（双闸门）。
/// 本模块此前直接用 `image::open`，它内部走 `Limits::default()` —— 宽高与分配字节
/// 均无限制，于是一张高压缩比的超大图（例如 60000×40000 的 PNG）解码后要 9GB 内存，
/// 进程直接 OOM。litepic 有 200MB 输入上限、liteview 有 4096 限幅，本模块此前两者皆无。
/// 限幅不影响画质：模型输入固定 1024×1024，原图无论多大都会 letterbox 缩到 1024。
const MAX_IMAGE_DIM: u32 = 20_000;
/// 约 8000 万像素（RGBA 约 320MB）。6000×4000 的相机原图（2400 万）仍可正常处理。
const MAX_IMAGE_PIXELS: u64 = 80_000_000;

/// 带上限的解码：Limits 在解码前生效，decoder 读到超限数据即报错，不会先申请巨量内存。
/// 解码后按 EXIF orientation 转正：手机竖拍照片不带这一步会横向显示/导出
/// （系统看图器与浏览器都会转正，用户会感知为「图是歪的」）。
pub fn open_limited(path: &str) -> Result<DynamicImage, String> {
    use image::ImageDecoder as _; // orientation / dimensions / exif_metadata 为 trait 方法
    let mut reader = image::ImageReader::open(path)
        .map_err(|e| format!("无法读取图片: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("无法读取图片: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    // ⚠️ max_alloc 的单位是「字节」而非像素（image 默认即 512MiB），且该闸门只有
    // PNG/TIFF 解码器实现——此前把像素数 80_000_000 塞进去，实际把 PNG 的闸门
    // 压到 ≈80MB 字节（2000 万像素 RGBA 就被拒，6000×4000 的 PNG 误判超限），
    // 而 JPEG/BMP/WebP 完全不受限。这里保持 512MiB 字节上限，像素上限改为
    // 读头后按真实尺寸自查（对所有格式统一生效，且发生在分配解码缓冲之前）。
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| format!("无法读取图片: {e}"))?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MAX_IMAGE_PIXELS {
        return Err(format!(
            "图片尺寸超限：{w}×{h} 已超过 {} 万像素上限",
            MAX_IMAGE_PIXELS / 10_000
        ));
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("无法读取图片: {e}"))?;
    img.apply_orientation(orientation);
    Ok(img)
}

/* ===== 预处理：等比缩放 + 居中填充（letterbox），返回 NCHW 张量与还原参数 ===== */
struct Preprocess {
    /// 缩放后未填充的内容尺寸
    new_w: u32,
    new_h: u32,
    /// 左侧 / 上方填充量
    pad_x: u32,
    pad_y: u32,
}

fn preprocess(img: &DynamicImage, size: u32) -> (ndarray::Array4<f32>, Preprocess) {
    let (ow, oh) = (img.width(), img.height());
    let scale = (size as f32 / ow as f32).min(size as f32 / oh as f32);
    let new_w = ((ow as f32 * scale).round() as u32).max(1);
    let new_h = ((oh as f32 * scale).round() as u32).max(1);
    let pad_x = (size - new_w) / 2;
    let pad_y = (size - new_h) / 2;

    let resized = img.resize_exact(new_w, new_h, image::imageops::FilterType::Triangle);
    let rgb = resized.to_rgb8();

    // 填充用 0：位于归一化空间，对应原始像素 ≈ (124,116,104) 的中性灰（并非黑色），
    // 与常见实现的 letterbox 填充约定一致
    let mut data = ndarray::Array4::<f32>::zeros([1, 3, size as usize, size as usize]);
    for y in 0..new_h {
        for x in 0..new_w {
            let p = rgb.get_pixel(x, y);
            for c in 0..3usize {
                let v = (p[c] as f32 / 255.0 - MEAN[c]) / STD[c];
                data[[0, c, (y + pad_y) as usize, (x + pad_x) as usize]] = v;
            }
        }
    }
    (data, Preprocess { new_w, new_h, pad_x, pad_y })
}

/* ===== 后处理：sigmoid → 裁剪填充 → 上采样回原图尺寸 → 得到 0..255 蒙版 ===== */
fn postprocess(
    raw: ndarray::ArrayD<f32>,
    pre: &Preprocess,
    model_size: u32,
    out_w: u32,
    out_h: u32,
) -> Result<GrayImage, String> {
    // 取最后一个通道维度（兼容 [1,1,H,W] / [1,H,W]）
    let shape: Vec<usize> = raw.shape().to_vec();
    if shape.len() < 2 {
        return Err(format!("意外的输出形状: {shape:?}"));
    }
    let (h, w) = (shape[shape.len() - 2], shape[shape.len() - 1]);
    let plane: Vec<f32> = if shape.len() >= 4 {
        raw.slice(ndarray::s![0, 0, .., ..]).iter().copied().collect()
    } else {
        raw.iter().copied().collect()
    };

    // 判断是否需要 sigmoid：输出超出 [0,1] 即视为 logits
    let need_sigmoid = plane.iter().any(|v| *v < -0.01 || *v > 1.01);

    // 先裁剪掉 letterbox 填充区域，得到内容区蒙版。
    // 内容区在输入空间的位置是 (pad_y, pad_x, new_h, new_w)；若模型输出尺寸与输入不同，
    // 按 输出/输入 的比例映射到输出空间，保证对齐。
    let ry = h as f32 / model_size as f32;
    let rx = w as f32 / model_size as f32;
    let mut content: Vec<f32> = Vec::with_capacity((pre.new_w * pre.new_h) as usize);
    for y in 0..pre.new_h {
        let sy = ((y as f32 + pre.pad_y as f32) * ry) as usize;
        for x in 0..pre.new_w {
            let sx = ((x as f32 + pre.pad_x as f32) * rx) as usize;
            let idx = sy * w + sx;
            let v = plane.get(idx).copied().unwrap_or(0.0);
            content.push(if need_sigmoid { 1.0 / (1.0 + (-v).exp()) } else { v });
        }
    }

    // 内容区蒙版上采样到原图尺寸
    let small = GrayImage::from_vec(
        pre.new_w,
        pre.new_h,
        content.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect(),
    )
    .ok_or("构造蒙版失败")?;
    let small_dyn = DynamicImage::ImageLuma8(small);
    let up = small_dyn.resize_exact(out_w, out_h, image::imageops::FilterType::CatmullRom);
    Ok(up.to_luma8())
}

/* ===== 对外主入口 ===== */
/// 抠图结果。需要 Clone：lib.rs 的 CACHE 要缓存一份供导出复用（避免重跑约 8 秒的推理）
#[derive(Clone)]
pub struct CutOutput {
    /// 抠图结果（透明底 RGBA）
    pub rgba: RgbaImage,
    /// 灰度蒙版（白=前景，黑=背景）
    pub mask: GrayImage,
    /// 推理+后处理耗时（毫秒）
    pub elapsed_ms: u128,
}

/// 对指定图片执行抠图，返回透明底 RGBA 与灰度蒙版（均为原图尺寸）
pub fn cut(path: &str) -> Result<CutOutput, String> {
    let started = std::time::Instant::now();

    // 加长路径前缀（已带前缀时 lwp 原样返回），否则超过 260 字符的路径在 Windows 上读取失败。
    // 走带 Limits 的解码：超大图在申请巨量内存之前就被拒绝，而不是把进程撑爆。
    let img = open_limited(&crate::lwp(path))?;
    let (ow, oh) = (img.width(), img.height());
    if ow == 0 || oh == 0 {
        return Err("图片尺寸无效".to_string());
    }

    let (data, pre) = preprocess(&img, INPUT_SIZE);
    let raw = run_model(data)?;
    let mask = postprocess(raw, &pre, INPUT_SIZE, ow, oh)?;

    // 合成透明底 RGBA：原图像素 + 蒙版作为 alpha
    let rgb = img.to_rgb8();
    let mut rgba: RgbaImage = ImageBuffer::new(ow, oh);
    for y in 0..oh {
        for x in 0..ow {
            let p = rgb.get_pixel(x, y);
            let a = mask.get_pixel(x, y)[0];
            rgba.put_pixel(x, y, Rgba([p[0], p[1], p[2], a]));
        }
    }

    Ok(CutOutput {
        rgba,
        mask,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// 生成预览缩略图（限制最长边，避免大图在前端传输与解码上卡顿）
pub fn thumbnail(img: &DynamicImage, max_edge: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= max_edge {
        return img.clone();
    }
    img.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
}

/// 预热：提前初始化运行时与会话（首次约 5 秒），避免首次抠图时的长时间等待
pub fn warmup() -> Result<(), String> {
    get_session()
}

/* ===== 边缘精修（与前端 refineImage 语义对齐，保证预览 / 导出一致） ===== */

/// 边缘精修参数（由前端滑块透传）
#[derive(Clone, Copy, Debug, Default)]
pub struct RefineOptions {
    /// 羽化强度 0..=20（相对短边比例，见 refine）
    pub feather: u32,
    /// 边缘阈值 0..=100，50 为中性
    pub threshold: u32,
    /// 去彩边开关
    pub defringe: bool,
}

impl RefineOptions {
    fn is_default(&self) -> bool {
        self.feather == 0 && self.threshold == 50 && !self.defringe
    }
}

/// 对抠图结果（全分辨率 RGBA）应用羽化 / 阈值 / 去彩边，返回精修后 RGBA。
/// 算法与前端 `refineImage` 严格对齐：阈值线性重映射、仅 alpha 通道高斯模糊、
/// 去彩边向 3×3 邻域最实前景色拉近。羽化量纲用「相对短边比例」换算成原图像素，
/// 使预览（缩略图）与导出（原图）视觉一致。
pub fn refine(rgba: &RgbaImage, opt: &RefineOptions) -> RgbaImage {
    let (w, h) = (rgba.width(), rgba.height());
    if opt.is_default() {
        return rgba.clone();
    }
    let mut buf: Vec<u8> = rgba.as_raw().to_vec();
    let short = (w.min(h)) as f32;

    // 1) 边缘阈值：以 50% 为中性，向两侧线性重映射
    if opt.threshold != 50 {
        let t = opt.threshold as f32 / 100.0;
        let lo = (t - 0.15).max(0.0);
        let hi = (t + 0.15).min(1.0);
        let denom = (hi - lo).max(1e-6);
        for chunk in buf.chunks_exact_mut(4) {
            let v = (chunk[3] as f32 / 255.0 - lo) / denom;
            chunk[3] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }

    // 2) 羽化：仅对 alpha 通道做可分高斯模糊。
    //    r = (feather/20)*0.04*短边（与前端 CSS blur(r) 同量纲）；CSS blur(r) 等效高斯 sigma = r/2。
    if opt.feather > 0 {
        let r = (opt.feather as f32 / 20.0) * 0.04 * short;
        let sigma = (r / 2.0).max(0.0);
        if sigma > 0.0 {
            let mut alpha: Vec<u8> = Vec::with_capacity(w as usize * h as usize);
            for chunk in buf.chunks_exact(4) {
                alpha.push(chunk[3]);
            }
            let blurred = gaussian_blur_alpha(&alpha, w as usize, h as usize, sigma);
            for (i, v) in blurred.iter().enumerate() {
                buf[i * 4 + 3] = *v;
            }
        }
    }

    // 3) 去彩边：半透明边缘像素往邻域最实前景色拉近（k=1）。
    // 邻域半径随图幅缩放：预览在 ≤512px 缩略图上跑 ±1 邻域，原图若仍用 ±1，
    // 6000px 图上的作用范围只有缩略图的 1/12 —— 预览与导出强度严重不符。
    // 半径 = max边/512（与预览缩放比一致），上限 8 控制邻域遍历开销。
    if opt.defringe {
        let snap = buf.clone();
        let wu = w as usize;
        let hu = h as usize;
        let dr = ((w.max(h) as f32 / 512.0).round() as i32).clamp(1, 8);
        for y in 0..hu {
            for x in 0..wu {
                let idx = (y * wu + x) * 4;
                let alpha = buf[idx + 3];
                if alpha > 0 && alpha < 255 {
                    let mut best_a: i32 = -1;
                    let mut bi = idx;
                    for dy in -dr..=dr {
                        for dx in -dr..=dr {
                            let nx = x as i32 + dx;
                            let ny = y as i32 + dy;
                            if nx < 0 || ny < 0 || nx >= wu as i32 || ny >= hu as i32 {
                                continue;
                            }
                            let nidx = (ny as usize * wu + nx as usize) * 4;
                            let na = buf[nidx + 3] as i32;
                            if na > best_a {
                                best_a = na;
                                bi = nidx;
                            }
                        }
                    }
                    if best_a > alpha as i32 {
                        for c in 0..3 {
                            let cur = buf[idx + c] as f32;
                            let target = snap[bi + c] as f32;
                            buf[idx + c] = (cur + (target - cur)) as u8;
                        }
                    }
                }
            }
        }
    }

    RgbaImage::from_vec(w, h, buf).unwrap_or_else(|| rgba.clone())
}

/// 单通道（alpha）可分高斯模糊；边界用 clamp（复制边缘）。radius 上限 120px 控性能。
fn gaussian_blur_alpha(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    if sigma <= 0.0 {
        return src.to_vec();
    }
    let radius = ((3.0 * sigma).ceil() as usize).clamp(1, 120);
    let mut kernel = vec![0.0f32; radius * 2 + 1];
    let mut sum = 0.0;
    for i in 0..=radius * 2 {
        let x = i as f32 - radius as f32;
        let v = (-x * x / (2.0 * sigma * sigma)).exp();
        kernel[i] = v;
        sum += v;
    }
    for k in &mut kernel {
        *k /= sum;
    }
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0;
            for k in 0..=radius * 2 {
                let sx = (x as isize + (k as isize - radius as isize))
                    .clamp(0, w as isize - 1) as usize;
                acc += src[y * w + sx] as f32 * kernel[k];
            }
            tmp[y * w + x] = acc;
        }
    }
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0;
            for k in 0..=radius * 2 {
                let sy = (y as isize + (k as isize - radius as isize))
                    .clamp(0, h as isize - 1) as usize;
                acc += tmp[sy * w + x] as f32 * kernel[k];
            }
            out[y * w + x] = acc.clamp(0.0, 255.0) as u8;
        }
    }
    out
}

// ---------- 单元测试 ----------
// 只测「不依赖 ONNX 会话」的纯逻辑：精修算法、缩略图、高斯模糊、解码限幅。
// 推理链路（cut/warmup）需要真实模型与 dll，放到手动验收环节，不进自动化测试。
#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "litepure_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 造一张 w×h 的 RGBA 图，alpha 由 alpha_at 决定
    fn build(w: u32, h: u32, alpha_at: impl Fn(u32, u32) -> u8) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let a = alpha_at(x, y);
                img.put_pixel(x, y, Rgba([200, 100, 50, a]));
            }
        }
        img
    }

    fn alpha_of(img: &RgbaImage, x: u32, y: u32) -> u8 {
        img.get_pixel(x, y)[3]
    }

    #[test]
    fn refine_is_identity_when_options_are_neutral() {
        // 中性参数（feather=0 / threshold=50 / 不去彩边）必须原样返回：
        // 前端滑块位于默认位置时不应有任何像素变化，否则预览与导出结果会不一致
        let src = build(4, 4, |_, _| 77);
        let neutral = RefineOptions { feather: 0, threshold: 50, defringe: false };
        assert!(neutral.is_default(), "中性参数应命中短路分支");
        let out = refine(&src, &neutral);
        assert_eq!(alpha_of(&out, 1, 1), 77, "中性参数必须原样返回");
        assert_eq!(out.dimensions(), src.dimensions());

        // 陷阱记录：#[derive(Default)] 给出的 threshold 是 0 而非中性值 50，
        // 所以 RefineOptions::default() **不等价于** 中性参数，直接拿去 refine
        // 会把所有半透明像素推到全实。生产代码（lib.rs）始终显式构造参数，
        // 目前无影响；这里把差异钉死，防止以后误用 default()。
        let d = RefineOptions::default();
        assert_eq!(d.threshold, 0);
        assert!(!d.is_default());
        assert_eq!(alpha_of(&refine(&src, &d), 1, 1), 255);
    }

    #[test]
    fn refine_threshold_remaps_alpha_monotonically() {
        // 同一个半透明像素：阈值调低 → 更实；阈值调高 → 更透
        let src = build(1, 1, |_, _| 128);
        let low = refine(&src, &RefineOptions { feather: 0, threshold: 0, defringe: false });
        let high = refine(&src, &RefineOptions { feather: 0, threshold: 100, defringe: false });
        assert_eq!(alpha_of(&low, 0, 0), 255, "阈值 0 应把半透明推到全实");
        assert_eq!(alpha_of(&high, 0, 0), 0, "阈值 100 应把半透明推到全透");
        assert!(alpha_of(&low, 0, 0) > alpha_of(&high, 0, 0));
    }

    #[test]
    fn refine_feather_softens_hard_alpha_edge() {
        // 左半全透、右半全实：羽化后边界必须出现中间值（否则边缘仍是锯齿硬边）
        let src = build(100, 100, |x, _| if x < 50 { 0 } else { 255 });
        let out = refine(&src, &RefineOptions { feather: 20, threshold: 50, defringe: false });
        let mut soft = 0usize;
        for y in 0..100 {
            for x in 0..100 {
                let a = alpha_of(&out, x, y);
                if a > 0 && a < 255 {
                    soft += 1;
                }
            }
        }
        assert!(soft > 0, "羽化后边界应出现半透明像素");
        // 远离边界的区域不应被羽化影响
        assert_eq!(alpha_of(&out, 5, 50), 0, "远离边界的透明区不应被羽化抬升");
        assert!(alpha_of(&out, 95, 50) >= 250, "远离边界的实心区应基本保持 255");
    }

    #[test]
    fn refine_defringe_pulls_edge_color_to_opaque_neighbor() {
        // 中间像素半透明且颜色是蓝，两侧全实红色 → 去彩边后应被拉向红
        let mut img = RgbaImage::new(3, 1);
        img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, Rgba([0, 0, 255, 128]));
        img.put_pixel(2, 0, Rgba([255, 0, 0, 255]));

        let out = refine(&img, &RefineOptions { feather: 0, threshold: 50, defringe: true });
        let p = out.get_pixel(1, 0);
        assert_eq!(p[0], 255, "半透明边缘的 R 应被拉向前景色：{p:?}");
        assert_eq!(p[2], 0, "半透明边缘的 B 应被拉向前景色：{p:?}");
        assert_eq!(p[3], 128, "去彩边只改 RGB，不该改 alpha：{p:?}");
    }

    #[test]
    fn thumbnail_shrinks_long_edge_and_keeps_small_images() {
        let big = DynamicImage::ImageRgba8(build(200, 100, |_, _| 255));
        let t = thumbnail(&big, 50);
        assert_eq!(t.width(), 50);
        assert_eq!(t.height(), 25);

        let small = DynamicImage::ImageRgba8(build(10, 10, |_, _| 255));
        let t = thumbnail(&small, 50);
        assert_eq!(t.dimensions(), (10, 10), "小图不应被放大");
    }

    #[test]
    fn gaussian_blur_alpha_handles_degenerate_inputs() {
        assert_eq!(gaussian_blur_alpha(&[1, 2, 3], 3, 1, 0.0), vec![1, 2, 3], "sigma=0 应原样返回");
        // 1×1 与单行/单列不能越界 panic
        assert_eq!(gaussian_blur_alpha(&[200], 1, 1, 2.0).len(), 1);
        assert_eq!(gaussian_blur_alpha(&[10, 20, 30], 3, 1, 1.0).len(), 3);
        // 常量图模糊后应保持常量（权重和为 1）
        let flat = vec![128u8; 25];
        let out = gaussian_blur_alpha(&flat, 5, 5, 3.0);
        assert!(out.iter().all(|v| (127..=129).contains(v)), "常量图模糊后应仍近似常量：{out:?}");
    }

    #[test]
    fn open_limited_accepts_normal_image() {
        let dir = tmp_dir("open_ok");
        let p = dir.join("a.png");
        let img = DynamicImage::ImageRgba8(build(32, 32, |x, y| ((x + y) % 255) as u8));
        img.save(&p).unwrap();

        let got = open_limited(p.to_str().unwrap()).expect("常规图片应能解码");
        assert_eq!(got.dimensions(), (32, 32));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_limited_rejects_oversized_image_before_allocating() {
        let dir = tmp_dir("open_big");
        let p = dir.join("wide.png");
        // 宽度 20001 > MAX_IMAGE_DIM(20000)：解码前就该被拒绝，而不是先吃掉几百 MB 内存
        let img = DynamicImage::ImageRgba8(RgbaImage::new(MAX_IMAGE_DIM + 1, 1));
        img.save(&p).unwrap();

        let err = open_limited(p.to_str().unwrap()).unwrap_err();
        assert!(err.contains("已限制"), "超限应给出限幅提示，实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_limited_reports_missing_file_clearly() {
        let dir = tmp_dir("open_missing");
        let err = open_limited(dir.join("nope.png").to_str().unwrap()).unwrap_err();
        assert!(err.contains("无法读取图片"), "缺失文件应给出可读错误，实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preprocess_letterboxes_to_model_size() {
        let img = DynamicImage::ImageRgba8(build(640, 480, |_, _| 255));
        let (data, pre) = preprocess(&img, INPUT_SIZE);
        assert_eq!(data.shape(), &[1, 3, INPUT_SIZE as usize, INPUT_SIZE as usize]);
        // 640×480 等比缩放后应为 1024×768，上下各留 128
        assert_eq!((pre.new_w, pre.new_h), (1024, 768));
        assert_eq!((pre.pad_x, pre.pad_y), (0, 128));
    }
}
