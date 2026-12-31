<div align="center">

# 轻净 LitePure

本地 AI 自动去除图片背景，可精修边缘并导出透明 PNG 或黑白蒙版。

[下载最新版](https://github.com/TrushotSoft/litepure/releases/latest) · [更新日志](./CHANGELOG.md) · [反馈问题](https://github.com/TrushotSoft/litepure/issues) · [全部软件](https://www.qunxiang.com.cn/products/)

</div>

![轻净 LitePure 主界面](./images/preview.png)

*轻净 v1.2.0 · 使用示例图片*

## 快速开始

1. 打开[最新版发布页](https://github.com/TrushotSoft/litepure/releases/latest)，在 **Assets** 中下载以 `LitePure-setup-` 开头的安装包，双击运行并按向导完成安装。模型与运行时已内置，无需单独下载。
2. 启动轻净，点「打开图片」或将图片拖入窗口，程序自动完成抠图。
3. 拖动中间滑块对比原图与结果；滚轮缩放、拖动平移，双击画面复位。
4. 边缘不理想时，在「边缘精修」中调整「边缘阈值」与「羽化」，并按需勾选「去彩边」，画面实时更新。
5. 点「导出 PNG」保存透明底图片；需要自行合成时，点「导出蒙版」保存黑白蒙版。

## 功能

| 功能 | 说明 |
| --- | --- |
| **自动抠图** | 分离主体与背景，输出透明底 PNG |
| **边缘精修** | 调节「边缘阈值」与「羽化」，可勾选「去彩边」 |
| **对比查看** | 滑块对比原图与结果，支持缩放与平移 |
| **结果导出** | 导出透明底 PNG 或黑白蒙版 |
| **本地引擎** | 内置 AI 模型，全程本地运行，无需联网 |

## 使用边界

- 推理在 CPU 上执行，单张耗时可达数秒，随处理器性能与图片尺寸变化。
- 模型内置于程序；首次启动将 ONNX Runtime 动态库释放到系统临时目录 `%TEMP%\LitePure\runtime`，模型不写入磁盘。
- 可读取 JPEG、PNG、WebP 与 BMP；导出仅支持 PNG，蒙版也须保存为 PNG。
- 半透明物体、细密毛发及与背景颜色接近的边缘可能残留背景或出现白边。可将画面放大到 500% 检查，再调整「边缘阈值」「羽化」或勾选「去彩边」。
- 导出时按原图全分辨率重新处理，当前的精修参数会一并应用。

> 自动抠图结果仅供辅助参考；用于印刷或正式交付前，请人工核对边缘。

## 运行要求

| 项目 | 要求 |
| --- | --- |
| 系统 | Windows 10 及以上，64 位 |
| 内存 | 512 MB 及以上 |
| 磁盘 | 可用空间 300 MB 以上 |
| WebView2 | 需具备 WebView2 运行时，Windows 11 已自带，Windows 10 通常已随 Microsoft Edge 安装 |

## 从源码构建

1. 准备 Windows 10/11、Node.js 22 及以上、Rust 稳定版工具链（MSVC）、Visual Studio 生成工具（勾选「使用 C++ 的桌面开发」与 Windows SDK）及 WebView2 运行时。
2. 运行 `src-tauri\models\fetch-models.bat`，下载 BiRefNet lite 模型（约 214 MB）与 ONNX Runtime 1.28.0。
3. 在仓库根目录执行 `npm install`。
4. 运行 `build.bat`，产物位于 `build\litepure.exe`。

模型与动态库在编译期嵌入可执行文件，仅需下载一次。`src-tauri/.cargo/config.toml` 已配置静态链接 MSVC 运行库，产物不依赖 `VCRUNTIME140.dll`。

## 反馈

请在 [Issues](https://github.com/TrushotSoft/litepure/issues) 中注明软件版本、系统版本、图片尺寸、操作步骤与报错原文。截图请遮盖客户资料，勿上传原始图片。

## 许可

本项目采用 [MIT](./LICENSE) 许可。第三方组件声明见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)，许可证全文见 [licenses/](./licenses/)。

---

群像设计工作室 · [hi@qunxiang.com.cn](mailto:hi@qunxiang.com.cn)
