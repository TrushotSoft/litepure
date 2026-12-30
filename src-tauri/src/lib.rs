mod engine;

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use image::{DynamicImage, ImageFormat};
use once_cell::sync::Lazy;
use serde::Serialize;

/* ===== 路径安全校验 ===== */

/// 允许的输入扩展名
const IN_EXTS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "bmp"];
/// 允许的导出扩展名（常见图片格式）
const OUT_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "tiff"];

fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_ascii_lowercase().to_string_lossy().to_string())
        .unwrap_or_default()
}

/// 魔数校验：PNG / JPEG 有明确文件头，可低成本挡掉「改名伪装」的非图片文件。
/// 其余格式（WebP / BMP）没有统一短头，交给 image 解码阶段报错。
fn check_magic(path: &Path, ext: &str) -> Result<(), String> {
    let (needle, len) = match ext {
        "png" => (&[0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..], 8usize),
        "jpg" | "jpeg" => (&[0xFFu8, 0xD8, 0xFF][..], 3usize),
        _ => return Ok(()),
    };
    let mut buf = [0u8; 8];
    let mut f = std::fs::File::open(path).map_err(|e| format!("无法读取文件: {e}"))?;
    let n = f.read(&mut buf).map_err(|e| format!("无法读取文件: {e}"))?;
    if n < len || &buf[..len] != needle {
        return Err(format!("文件内容与扩展名不符，不是有效的 {} 图片", ext.to_uppercase()));
    }
    Ok(())
}

/// 输入校验：绝对路径 + 存在 + 图片扩展名 + 真实路径规范化（拒绝链接）+ 魔数校验。
/// 返回规范化后的真实路径，后续读取一律基于它，避免先校验后读取之间被掉包（TOCTOU）。
fn validate_input(p: &str) -> Result<PathBuf, String> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return Err(format!("路径必须是绝对路径: {p}"));
    }
    // 取链接自身的元数据：拒绝最终组件为符号链接/普通文件的链接，否则可跟随到用户授权范围之外。
    // 注意 symlink_metadata 只查最终组件，中间目录组件（如 junction 目录）不逐一校验。
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("文件不存在: {p}（{e}）"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("不支持符号链接或目录联接: {p}"));
    }
    if !meta.is_file() {
        return Err(format!("不是文件: {p}"));
    }
    let ext = ext_of(path);
    if !IN_EXTS.contains(&ext.as_str()) {
        return Err(format!("仅支持 JPG / PNG / WebP / BMP 图片: {p}"));
    }
    // canonicalize 解掉 .. / 链接，得到唯一真实路径
    let real = std::fs::canonicalize(path).map_err(|e| format!("无法解析真实路径: {p}（{e}）"))?;
    check_magic(&real, &ext)?;
    Ok(real)
}

/// 输出校验：绝对路径 + 常见图片扩展名（由前端保存对话框选定，天然在用户授权范围内）
fn validate_out(p: &str) -> Result<(), String> {
    if p.trim().is_empty() {
        return Err("输出路径不能为空".to_string());
    }
    let path = Path::new(p);
    if !path.is_absolute() {
        return Err(format!("输出路径必须是绝对路径: {p}"));
    }
    let ext = ext_of(path);
    if !OUT_EXTS.contains(&ext.as_str()) {
        return Err(format!("仅支持导出 PNG / JPG / WebP / BMP / TIFF: {p}"));
    }
    Ok(())
}

/// Windows 长路径加 `\\?\` 前缀，避免 260 字符限制导致读写失败。
/// UNC（\\server\share）必须转成 `\\?\UNC\...`，直接拼 `\\?\` 是无效路径。
#[cfg(windows)]
fn lwp(p: &str) -> String {
    let s = p.replace('/', "\\");
    if s.starts_with(r"\\?\") {
        s
    } else if let Some(rest) = s.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{}", rest)
    } else {
        format!(r"\\?\{}", s)
    }
}
#[cfg(not(windows))]
fn lwp(p: &str) -> String {
    p.to_string()
}

/// 缓存键：真实路径 + mtime + 文件大小。
/// 只用路径做键时，两次操作之间源文件被替换会导出到旧图的结果且无任何提示。
fn cache_key(real: &Path) -> Result<String, String> {
    let m = std::fs::metadata(real).map_err(|e| format!("无法读取文件信息: {e}"))?;
    let mtime = m
        .modified()
        .map_err(|e| format!("无法读取文件修改时间: {e}"))?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok(format!("{}|{}|{}", real.display(), mtime, m.len()))
}

/* ===== 工具 ===== */

fn encode_png(img: &DynamicImage) -> Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .map_err(|e| format!("PNG 编码失败: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&buf))
}

/// 原子落盘：显式按扩展名格式编码 → 写同目录隐藏临时文件 → rename 覆盖。
/// 此前 `img.save` 直接写目标路径，导出中途失败/进程被杀会留下损坏的半张图；
/// 与项目内其他落盘路径的 atomic_write 策略保持一致。
/// （Windows 下 std::fs::rename 带 MOVEFILE_REPLACE_EXISTING 语义，可覆盖已存在文件。）
fn atomic_save(img: &DynamicImage, target: &Path) -> Result<(), String> {
    let format = match ext_of(target).as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::WebP,
        "bmp" => ImageFormat::Bmp,
        "tiff" => ImageFormat::Tiff,
        other => return Err(format!("不支持的导出格式: {other}")),
    };
    let mut buf: Vec<u8> = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), format)
        .map_err(|e| format!("编码失败: {e}"))?;
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "export".into());
    let tmp = target.with_file_name(format!(".{file_name}.tmp"));
    let result = (|| -> Result<(), String> {
        std::fs::write(&tmp, &buf).map_err(|e| format!("写入临时文件失败: {e}"))?;
        std::fs::rename(&tmp, target).map_err(|e| format!("保存失败: {e}"))?;
        Ok(())
    })();
    if result.is_err() {
        // 失败时清掉临时文件，不在用户目录留垃圾
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 最近一次抠图结果缓存（缓存键 + 全分辨率 RGBA / 蒙版），供精修 / 导出复用，避免重复跑模型（约 8 秒）
static CACHE: Lazy<Mutex<Option<(String, engine::CutOutput)>>> = Lazy::new(|| Mutex::new(None));

/* ===== 命令返回结构 ===== */

#[derive(Serialize)]
struct ImageInfo {
    name: String,
    size: u64,
    width: u32,
    height: u32,
    preview: String,
}

#[derive(Serialize)]
struct CutResult {
    preview: String,
    elapsed_ms: u128,
}

#[derive(Serialize)]
struct LicenseItem {
    n: String,
    a: String,
    l: String,
    u: String,
}

#[derive(Serialize)]
struct AppInfo {
    name: String,
    version: String,
    copyright: String,
    homepage: String,
    licenses: Vec<LicenseItem>,
}

/* ===== 命令 ===== */

/// 读取图片元数据，并返回预览缩略图（避免大图 base64 过大导致前端卡顿）
#[tauri::command]
async fn load_image(path: String) -> Result<ImageInfo, String> {
    let real = validate_input(&path)?;
    tauri::async_runtime::spawn_blocking(move || {
        // 输入侧同样加长路径前缀，否则超过 260 字符的路径在 Windows 上读取失败；
        // 并走带 Limits 的解码，避免超大图直接 OOM
        let lp = lwp(&real.to_string_lossy());
        let img = engine::open_limited(&lp)?;
        let (w, h) = (img.width(), img.height());
        // 读取失败如实报错，不再静默返回 0（会让 UI 显示成 1 KB）
        let size = std::fs::metadata(&lp)
            .map_err(|e| format!("无法读取文件信息: {e}"))?
            .len();
        let name = real
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let thumb = engine::thumbnail(&img, 512);
        Ok(ImageInfo {
            name,
            size,
            width: w,
            height: h,
            preview: encode_png(&thumb)?,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 抠图：返回结果预览（缩略图透明 PNG）与耗时；导出时按原图全分辨率重新处理
#[tauri::command]
async fn cut_image(path: String) -> Result<CutResult, String> {
    let real = validate_input(&path)?;
    let key = cache_key(&real)?;
    tauri::async_runtime::spawn_blocking(move || {
        let lp = lwp(&real.to_string_lossy());
        let out = engine::cut(&lp)?;
        // 缓存最近一次结果（同图导出精修时复用，不重跑模型）
        if let Ok(mut g) = CACHE.lock() {
            *g = Some((key, out.clone()));
        }
        // 预览用缩略图（保持透明通道）
        let thumb = engine::thumbnail(&DynamicImage::ImageRgba8(out.rgba), 512);
        Ok(CutResult {
            preview: encode_png(&thumb)?,
            elapsed_ms: out.elapsed_ms,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 导出落盘：kind = "png"（透明底）| "mask"（灰度蒙版），按原图全分辨率处理。
/// feather / threshold / defringe 为边缘精修参数；同一张图复用缓存，不重跑模型。
#[tauri::command]
async fn export_result(
    path: String,
    out_path: String,
    kind: String,
    feather: u32,
    threshold: u32,
    defringe: bool,
) -> Result<String, String> {
    let real = validate_input(&path)?;
    validate_out(&out_path)?;
    let key = cache_key(&real)?;
    let opt = engine::RefineOptions {
        feather,
        threshold,
        defringe,
    };
    tauri::async_runtime::spawn_blocking(move || {
        // 同图复用缓存的抠图结果，避免重新推理（约 8 秒）
        let cached = CACHE
            .lock()
            .ok()
            .and_then(|g| g.as_ref().filter(|(k, _)| k == &key).map(|(_, o)| o.clone()));
        let out = match cached {
            Some(o) => o,
            None => {
                // 缓存未命中：推理一份，并顺手写回缓存——用户常会改参数反复导出，
                // 若不在导出侧回填，每次导出都要重跑模型。
                let lp = lwp(&real.to_string_lossy());
                let fresh = engine::cut(&lp)?;
                if let Ok(mut g) = CACHE.lock() {
                    *g = Some((key, fresh.clone()));
                }
                fresh
            }
        };
        let refined = engine::refine(&out.rgba, &opt);
        let target = lwp(&out_path);
        let img: DynamicImage = if kind == "mask" {
            // 用精修后的 alpha 通道作为蒙版：此前直接用原生 out.mask，
            // feather/threshold/defringe 对导出的蒙版完全无效，导致蒙版与右侧预览、
            // 与同时导出的透明 PNG 的 alpha 均不一致（精修只作用于 alpha，二者本应同源）
            let (w, h) = refined.dimensions();
            let mut gray = image::GrayImage::new(w, h);
            for (dst, px) in gray.pixels_mut().zip(refined.pixels()) {
                dst[0] = px[3];
            }
            DynamicImage::ImageLuma8(gray)
        } else {
            DynamicImage::ImageRgba8(refined)
        };
        atomic_save(&img, Path::new(&target))?;
        Ok(out_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 应用信息（版权弹窗）—— 版本与 tauri.conf.json 单一数据源
#[tauri::command]
fn get_app_info(app: tauri::AppHandle) -> AppInfo {
    let cfg = app.config();
    let version = app.package_info().version.to_string();
    AppInfo {
        name: cfg
            .product_name
            .clone()
            .unwrap_or_else(|| "轻净 LitePure".into()),
        version,
        copyright: cfg
            .bundle
            .copyright
            .clone()
            .unwrap_or_else(|| "© 群像设计工作室".into()),
        homepage: "https://www.qunxiang.com.cn/products/".to_string(),
        licenses: licenses(),
    }
}

/// 开源项目清单（与官网 / demo 保持一致）
fn licenses() -> Vec<LicenseItem> {
    vec![
        LicenseItem { n: "Tauri".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/tauri".into() },
        LicenseItem { n: "tauri-plugin-dialog".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "tauri-plugin-opener".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "serde".into(), a: "David Tolnay".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/serde-rs/serde".into() },
        LicenseItem { n: "indexmap".into(), a: "indexmap contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/indexmap-rs/indexmap".into() },
        LicenseItem { n: "base64".into(), a: "Marshall Pierce".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/marshallpierce/rust-base64".into() },
        LicenseItem { n: "image".into(), a: "The image-rs Developers".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/image-rs/image".into() },
        LicenseItem { n: "ort".into(), a: "pyke.io, Nicolas Bigaouette".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/pykeio/ort".into() },
        LicenseItem { n: "ndarray".into(), a: "Ulrik Sverdrup, Jim Turner".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/rust-ndarray/ndarray".into() },
        LicenseItem { n: "once_cell".into(), a: "Aleksey Kladov".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/matklad/once_cell".into() },
        LicenseItem { n: "BiRefNet".into(), a: "ZhengPeng".into(), l: "MIT".into(), u: "https://github.com/ZhengPeng7/BiRefNet".into() },
        LicenseItem { n: "ONNX Runtime".into(), a: "Microsoft Corporation".into(), l: "MIT".into(), u: "https://github.com/microsoft/onnxruntime".into() },
        LicenseItem { n: "@tauri-apps/api".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/tauri".into() },
        LicenseItem { n: "@tauri-apps/plugin-dialog".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "@tauri-apps/plugin-opener".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "Inter".into(), a: "The Inter Project Authors".into(), l: "OFL-1.1".into(), u: "https://github.com/rsms/inter".into() },
        LicenseItem { n: "Source Han Sans".into(), a: "Adobe".into(), l: "OFL-1.1".into(), u: "https://github.com/adobe-fonts/source-han-sans".into() },
    ]
}

/// 许可证全文条目（编译期嵌入，供关于弹窗离线查看）
#[derive(serde::Serialize)]
struct LicenseText {
    id: String,
    title: String,
    text: String,
}

/// 许可证全文（含各组件版权声明与许可条款）
#[tauri::command]
fn get_license_texts() -> Vec<LicenseText> {
    vec![
        LicenseText { id: "MIT".into(), title: "MIT License".into(), text: include_str!("../../licenses/MIT.txt").into() },
        LicenseText { id: "Apache-2.0".into(), title: "Apache License, Version 2.0".into(), text: include_str!("../../licenses/Apache-2.0.txt").into() },
        LicenseText { id: "BSD-3-Clause".into(), title: "BSD 3-Clause License".into(), text: include_str!("../../licenses/BSD-3-Clause.txt").into() },
        LicenseText { id: "ISC".into(), title: "ISC License".into(), text: include_str!("../../licenses/ISC.txt").into() },
        LicenseText { id: "Zlib".into(), title: "zlib License".into(), text: include_str!("../../licenses/Zlib.txt").into() },
        LicenseText { id: "MPL-2.0".into(), title: "Mozilla Public License Version 2.0".into(), text: include_str!("../../licenses/MPL-2.0.txt").into() },
        LicenseText { id: "Unicode-3.0".into(), title: "Unicode License v3".into(), text: include_str!("../../licenses/Unicode-3.0.txt").into() },
        LicenseText { id: "Unlicense".into(), title: "The Unlicense".into(), text: include_str!("../../licenses/Unlicense.txt").into() },
        LicenseText { id: "0BSD".into(), title: "BSD Zero Clause License".into(), text: include_str!("../../licenses/0BSD.txt").into() },
        LicenseText { id: "CC0-1.0".into(), title: "Creative Commons CC0 1.0 Universal".into(), text: include_str!("../../licenses/CC0-1.0.txt").into() },
        LicenseText { id: "MIT-0".into(), title: "MIT No Attribution".into(), text: include_str!("../../licenses/MIT-0.txt").into() },
        LicenseText { id: "OFL-1.1".into(), title: "SIL Open Font License 1.1".into(), text: include_str!("../../licenses/OFL-1.1.txt").into() },
    ]
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        // 启动即后台预热：会话构建（图优化）在 CPU 上约 5 秒，
        // 放在用户浏览/拖图的这段空档里跑掉，首次抠图就不用再等这 5 秒。
        .setup(|_app| {
            tauri::async_runtime::spawn_blocking(|| {
                if let Err(e) = engine::warmup() {
                    eprintln!("[LitePure] AI 引擎预热失败，将在首次抠图时重试：{e}");
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_app_info,
            load_image,
            cut_image,
            export_result,
            get_license_texts
        ])
        .run(tauri::generate_context!());
    // 启动失败时打印原因再退出，不用 panic（panic 只给一屏看不懂的堆栈，用户看不到提示）
    if let Err(e) = result {
        eprintln!("[LitePure] 启动失败：{e}");
        std::process::exit(1);
    }
}

// ---------- 单元测试 ----------
// 重点覆盖路径/输入校验：这里是「用户授权范围」的唯一边界，
// 一旦放宽就可能读写到用户没选中的文件；同时校验失败必须给出可读的中文提示。
#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "litepure_lib_test_{}_{}_{}",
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

    /// 真实 PNG 字节（8×8 纯色），用于骗过魔数校验
    fn png_bytes() -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn ext_of_lowercases_and_handles_missing_extension() {
        assert_eq!(ext_of(Path::new("a.PNG")), "png");
        assert_eq!(ext_of(Path::new("a.JpEg")), "jpeg");
        assert_eq!(ext_of(Path::new("noext")), "");
        assert_eq!(ext_of(Path::new("dir/.hidden")), "");
    }

    #[cfg(windows)]
    #[test]
    fn lwp_adds_prefix_once_and_converts_unc() {
        assert_eq!(lwp("C:/a/b.png"), r"\\?\C:\a\b.png");
        assert_eq!(lwp(r"\\server\share\a.png"), r"\\?\UNC\server\share\a.png");
        // 已带前缀不能重复加，否则变成无效路径
        assert_eq!(lwp(r"\\?\C:\a\b.png"), r"\\?\C:\a\b.png");
        assert_eq!(lwp(r"\\?\UNC\server\share\a.png"), r"\\?\UNC\server\share\a.png");
    }

    #[test]
    fn validate_out_rejects_empty_relative_and_unsupported() {
        assert!(validate_out("").is_err(), "空路径必须拒绝");
        assert!(validate_out("   ").is_err(), "纯空格必须拒绝");
        let e = validate_out("relative/a.png").unwrap_err();
        assert!(e.contains("绝对路径"), "相对路径必须拒绝，实际：{e}");
        assert!(validate_out("C:\\a.txt").is_err(), "txt 不在导出白名单");
        assert!(validate_out("C:\\a.png").is_ok());
        assert!(validate_out("C:\\a.jpeg").is_ok());
        assert!(validate_out("C:\\a.tiff").is_ok());
    }

    #[test]
    fn validate_input_rejects_relative_missing_and_non_image() {
        assert!(validate_input("relative.png").is_err());

        let dir = tmp_dir("vin");
        let missing = dir.join("nope.png");
        let e = validate_input(missing.to_str().unwrap()).unwrap_err();
        assert!(e.contains("文件不存在"), "缺失文件应给出明确提示，实际：{e}");

        // 扩展名不在白名单：即使内容是真图片也要拒绝（保持授权范围可预期）
        let p = dir.join("a.txt");
        std::fs::write(&p, png_bytes()).unwrap();
        let e = validate_input(p.to_str().unwrap()).unwrap_err();
        assert!(e.contains("仅支持"), "非图片扩展名应被拒绝，实际：{e}");

        // 目录不是文件
        let e = validate_input(dir.to_str().unwrap()).unwrap_err();
        assert!(e.contains("不是文件"), "目录应被拒绝，实际：{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_input_accepts_real_png() {
        let dir = tmp_dir("vin_ok");
        let p = dir.join("a.png");
        std::fs::write(&p, png_bytes()).unwrap();
        let real = validate_input(p.to_str().unwrap()).expect("真实 PNG 应通过校验");
        assert!(real.is_absolute());
        assert!(real.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_magic_catches_renamed_non_image() {
        let dir = tmp_dir("magic");
        // 内容不是 PNG 却叫 .png → 必须在解码前就被挡掉
        let fake = dir.join("fake.png");
        std::fs::write(&fake, b"hello world, not a png").unwrap();
        let e = check_magic(&fake, "png").unwrap_err();
        assert!(e.contains("不是有效的 PNG"), "改名伪装应被识别，实际：{e}");

        // 内容是真 PNG → 通过
        let real = dir.join("real.png");
        std::fs::write(&real, png_bytes()).unwrap();
        assert!(check_magic(&real, "png").is_ok());

        // JPEG 头 → .jpg 通过
        let jpg = dir.join("a.jpg");
        std::fs::write(&jpg, [0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).unwrap();
        assert!(check_magic(&jpg, "jpg").is_ok());
        assert!(check_magic(&jpg, "jpeg").is_ok());

        // 无统一魔数的格式（bmp/webp）直接放行，交给解码阶段报错
        let bmp = dir.join("a.bmp");
        std::fs::write(&bmp, b"whatever").unwrap();
        assert!(check_magic(&bmp, "bmp").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_key_changes_when_file_content_changes() {
        let dir = tmp_dir("cache");
        let p = dir.join("a.png");
        std::fs::write(&p, png_bytes()).unwrap();
        let k1 = cache_key(&p).unwrap();
        let k2 = cache_key(&p).unwrap();
        assert_eq!(k1, k2, "同一文件两次取键应一致");
        assert!(k1.contains(&p.display().to_string()), "键应含真实路径");

        // 内容被替换（大小变化）→ 键必须变，否则会导出到旧图的结果
        std::fs::write(&p, vec![0u8; 4096]).unwrap();
        let k3 = cache_key(&p).unwrap();
        assert_ne!(k1, k3, "源文件被替换后缓存键必须变化");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_png_returns_base64_payload() {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            4,
            image::Rgba([1, 2, 3, 255]),
        ));
        let s = encode_png(&img).expect("PNG 编码应成功");
        assert!(!s.is_empty());
        // 应可再次解码出同尺寸（证明是合法 PNG 数据而非损坏字节）
        let raw = base64::engine::general_purpose::STANDARD.decode(&s).unwrap();
        let back = image::load_from_memory(&raw).unwrap();
        assert_eq!(back.dimensions(), (4, 4));
    }
}
