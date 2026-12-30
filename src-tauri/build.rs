//! 构建脚本：把 ONNX Runtime 的动态库嵌入 exe。
//!
//! 单 exe 方案：
//! - 模型 `include_bytes!` 编进 exe → 运行时 `commit_from_memory` 从内存加载，磁盘零残留。
//! - ONNX Runtime 的 dll 同样编进 exe → 启动时释放到系统临时目录后加载
//!   （Windows 的 LoadLibrary 必须有真实文件路径，这是唯一的技术让步，用户无感）。
//!
//! dll 来源：`models/onnxruntime/*.dll`，由 `models/fetch-models.bat` 下载（ONNX Runtime 1.28.0）。
//! 该目录下的 **所有** dll 都会被嵌入并释放 —— 新版 ORT 可能需要额外的
//! `onnxruntime_providers_shared.dll`，这里一并处理，无需改代码。

use std::path::PathBuf;

fn main() {
    tauri_build::build();

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dll_dir = manifest.join("models").join("onnxruntime");

    // 收集 models/onnxruntime 下的所有 dll（排序保证构建可复现）
    let mut dlls: Vec<PathBuf> = Vec::new();
    if dll_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&dll_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("dll"))
                        .unwrap_or(false)
                {
                    dlls.push(p);
                }
            }
        }
    }
    dlls.sort();

    // 生成 include_bytes! 表：绝对路径需把反斜杠换成正斜杠（Windows 接受，且避免转义问题）
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let mut code = String::from(
        "// 由 build.rs 自动生成，请勿手改。\n\
         /// 嵌入的 ONNX Runtime 动态库：(文件名, 字节内容)\n\
         pub const EMBEDDED_DLLS: &[(&str, &[u8])] = &[\n",
    );
    for p in &dlls {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let abs = p.to_string_lossy().replace('\\', "/");
        if name.is_empty() {
            continue;
        }
        code.push_str(&format!("    (\"{name}\", include_bytes!(\"{abs}\")),\n"));
    }
    code.push_str("];\n");
    std::fs::write(out.join("embedded_dlls.rs"), code).expect("写入 embedded_dlls.rs 失败");

    if dlls.is_empty() {
        println!(
            "cargo:warning=轻净：models/onnxruntime/ 下没有 dll，运行时将无法初始化 AI 引擎。\
             请先运行 src-tauri/models/fetch-models.bat 下载 ONNX Runtime 后再编译。"
        );
    } else {
        let names: Vec<String> = dlls
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        println!("cargo:warning=轻净：已嵌入 ONNX Runtime 动态库 → {}", names.join(", "));
    }

    // 模型与 dll 变更时重新编译（两者都以 include_bytes 嵌入）
    println!("cargo:rerun-if-changed=models");
}
