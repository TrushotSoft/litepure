@echo off
set "APP=litepure"
if "%~1"=="" (
  cmd /c "%~f0" _ 2>&1 | powershell -NoProfile -Command "$input | ForEach-Object { $_ | Out-File -Append -Encoding utf8 '%~dp0build_litepure.log'; $_ }"
  echo.
  echo ============================================================
  echo   编译结束。完整日志已保存至：
  echo   %~dp0build_litepure.log
  echo   若失败，请用记事本打开该日志并附上报错内容。
  echo ============================================================
  pause
  exit /b
)

setlocal enabledelayedexpansion
set "APP=litepure"
set "APP_DIR=%~dp0"
set "OUT=%~dp0build"

if not defined npm_config_cache set "npm_config_cache=%LOCALAPPDATA%\npm-cache"
if not defined npm_config_prefix set "npm_config_prefix=%LOCALAPPDATA%\npm"

echo ============================================================
echo   litepure 编译（Tauri v2）
echo ============================================================

REM --- 定位 node ---
set "NODE_DIR="
where node >nul 2>&1
if not errorlevel 1 goto node_ok
if exist "C:\Program Files\nodejs\node.exe" set "NODE_DIR=C:\Program Files\nodejs"
if not exist "%NODE_DIR%\node.exe" (
  echo [错误] 未找到 Node.js。请安装：https://nodejs.org （安装时勾选 Add to PATH）
  goto fail
)
set "PATH=%NODE_DIR%;%PATH%"
:node_ok

REM --- 定位 cargo ---
set "CARGO_DIR="
where cargo >nul 2>&1
if not errorlevel 1 goto cargo_ok
if exist "%USERPROFILE%\.cargo\bin\cargo.exe" set "CARGO_DIR=%USERPROFILE%\.cargo\bin"
if not exist "%CARGO_DIR%\cargo.exe" (
  echo [错误] 未找到 Rust / cargo。请安装：https://rustup.rs
  goto fail
)
set "PATH=%CARGO_DIR%;%PATH%"
:cargo_ok

cd /d "%APP_DIR%"

echo [0/3] 检查 AI 模型与运行时...
set "MDIR=%APP_DIR%\src-tauri\models"
if not exist "%MDIR%\birefnet-general-lite.onnx" goto no_birefnet
if not exist "%MDIR%\onnxruntime\onnxruntime.dll" goto no_ort
for %%F in ("%MDIR%\birefnet-general-lite.onnx") do if %%~zF LSS 200000000 goto bad_birefnet
for %%F in ("%MDIR%\onnxruntime\onnxruntime.dll") do if %%~zF LSS 5000000 goto bad_ort
echo   模型与运行时已就绪
goto model_ok

:no_birefnet
echo   [错误] 缺少抠图模型：models\birefnet-general-lite.onnx
echo   请运行 src-tauri\models\fetch-models.bat 下载后再编译。
goto fail

:no_ort
echo   [错误] 缺少 ONNX Runtime：models\onnxruntime\onnxruntime.dll
echo   请运行 src-tauri\models\fetch-models.bat 下载后再编译。
goto fail

:bad_birefnet
echo   [错误] 抠图模型体积异常（小于 190MB），多半是上次下载失败留下的坏文件。
echo   请删除 models\birefnet-general-lite.onnx 后重新运行 fetch-models.bat。
goto fail

:bad_ort
echo   [错误] onnxruntime.dll 体积异常（小于 5MB），多半是上次下载失败留下的坏文件。
echo   请删除 models\onnxruntime 目录后重新运行 fetch-models.bat。
goto fail

:model_ok

echo [1/3] 准备前端依赖（npm install）...
if exist "%APP_DIR%\node_modules\.bin\tauri.cmd" (
  echo   依赖已就绪，跳过安装
) else (
  if exist "%APP_DIR%\node_modules" (
    echo   发现不完整的 node_modules，清理后重新安装...
    rmdir /s /q "%APP_DIR%\node_modules" 2>nul
  )
  call npm install
  if errorlevel 1 (
    echo   [警告] 首次安装失败，清理后重试一次...
    rmdir /s /q "%APP_DIR%\node_modules" 2>nul
    call npm install
    if errorlevel 1 goto fail
  )
)

echo [2/3] 编译中（首次会下载并编译 Rust 依赖，可能耗时数分钟到数十分钟）...
call npm run tauri build
if errorlevel 1 goto fail

echo [3/3] 复制绿色版到 %OUT% ...
if not exist "%OUT%" mkdir "%OUT%"

set "BUNDLE_DIR=%APP_DIR%\src-tauri\target\release\bundle"
set "EXE=%APP_DIR%\src-tauri\target\release\%APP%.exe"

if exist "%BUNDLE_DIR%" (
  robocopy "%BUNDLE_DIR%" "%OUT%" /E /IS /IT /NFL /NDL /NJH /NJS
  if errorlevel 8 goto fail
  echo   安装包已复制到：%OUT%
) else (
  if exist "%EXE%" (
    copy /Y "%EXE%" "%OUT%\" >nul
    echo   已复制绿色版 %APP%.exe 到 %OUT%
  ) else (
    echo [失败] 未找到 %APP%.exe，编译可能未成功。
    goto fail
  )
)

echo.
echo ============================================================
echo   完成！绿色版位于：
echo   %OUT%
echo ============================================================
exit /b 0

:fail
echo.
echo [失败] 编译未完成，请查看上方错误信息（或 build_litepure.log）。
exit /b 1
