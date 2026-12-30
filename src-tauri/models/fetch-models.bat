@echo off
setlocal
set "DIR=%~dp0"
set "ORTDIR=%~dp0onnxruntime"
set "ORT_VER=1.28.0"
set "ORT_ZIP=onnxruntime-win-x64-%ORT_VER%.zip"
set "ORT_URL=https://github.com/microsoft/onnxruntime/releases/download/v%ORT_VER%/onnxruntime-win-x64-%ORT_VER%.zip"
set "BIREFNET_URL=https://huggingface.co/onnx-community/BiRefNet_lite-ONNX/resolve/main/onnx/model.onnx"
set "UA=Mozilla/5.0"
set "SPLIT=powershell -NoProfile -Command"

echo ============================================================
echo   轻净 LitePure - 运行所需文件下载
echo ============================================================
echo.
echo   以下内容在编译期嵌入 exe，只需下载一次，后续编译无需重复。
echo   已存在且体积正常的文件会自动跳过。
echo   下载目录：%DIR%
echo.
echo   注意：BiRefNet 模型约 214MB，首次下载需要几分钟。
echo.

where curl.exe >nul 2>nul
if errorlevel 1 goto useps

echo [1/2] BiRefNet lite 抠图模型 FP32（约 214MB）
call :check_birefnet
if "%BN_OK%"=="1" (
  echo   已存在，跳过
) else (
  curl.exe -L --progress-bar -A "%UA%" -o "%DIR%birefnet-general-lite.onnx" "%BIREFNET_URL%"
  if errorlevel 1 goto fail1
)

echo.
echo [2/2] ONNX Runtime %ORT_VER% 动态库（约 15MB，AI 引擎运行时）
rem 不要写成 `if exist A if exist B (...) else (...)`——else 只绑定内层 if，
rem 外层 if 无 else，一旦第一个条件为假，整个分支会被静默跳过。改用标志变量。
set "ORT_OK=1"
if not exist "%ORTDIR%\onnxruntime.dll" set "ORT_OK=0"
if not exist "%ORTDIR%\onnxruntime_providers_shared.dll" set "ORT_OK=0"
if "%ORT_OK%"=="1" (
  echo   已存在，跳过
) else (
  if not exist "%ORTDIR%" mkdir "%ORTDIR%"
  curl.exe -L --progress-bar -A "%UA%" -o "%DIR%%ORT_ZIP%" "%ORT_URL%"
  if errorlevel 1 goto fail2
  echo   解压并提取 dll...
  %SPLIT% "$t='%DIR%_ort_tmp'; Expand-Archive -Force -LiteralPath '%DIR%%ORT_ZIP%' -DestinationPath $t; Get-ChildItem -LiteralPath $t -Recurse -Filter *.dll ^| ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination '%ORTDIR%' -Force }; Remove-Item -LiteralPath $t -Recurse -Force; Remove-Item -LiteralPath '%DIR%%ORT_ZIP%' -Force"
  if errorlevel 1 goto fail2
)

goto verify

:useps
echo   未检测到 curl.exe，改用 PowerShell 下载...
call :check_birefnet
if not "%BN_OK%"=="1" (
  echo [1/2] BiRefNet lite 抠图模型 FP32（约 214MB）
  %SPLIT% "$ProgressPreference='Continue'; Invoke-WebRequest -Uri '%BIREFNET_URL%' -OutFile '%DIR%birefnet-general-lite.onnx' -UseBasicParsing"
  if errorlevel 1 goto fail1
)
if not exist "%ORTDIR%\onnxruntime.dll" (
  echo [2/2] ONNX Runtime %ORT_VER% 动态库（约 15MB）
  if not exist "%ORTDIR%" mkdir "%ORTDIR%"
  %SPLIT% "$ProgressPreference='Continue'; Invoke-WebRequest -Uri '%ORT_URL%' -OutFile '%DIR%%ORT_ZIP%' -UseBasicParsing"
  if errorlevel 1 goto fail2
  %SPLIT% "$t='%DIR%_ort_tmp'; Expand-Archive -Force -LiteralPath '%DIR%%ORT_ZIP%' -DestinationPath $t; Get-ChildItem -LiteralPath $t -Recurse -Filter *.dll ^| ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination '%ORTDIR%' -Force }; Remove-Item -LiteralPath $t -Recurse -Force; Remove-Item -LiteralPath '%DIR%%ORT_ZIP%' -Force"
  if errorlevel 1 goto fail2
)

:verify
echo.
echo ============================================================
echo   校验下载结果：
set "OK=1"
call :check_birefnet
if "%BN_OK%"=="1" (
  echo   [OK]   birefnet-general-lite.onnx
) else (
  echo   [缺失] birefnet-general-lite.onnx（文件或体积异常）
  set "OK=0"
)
if exist "%ORTDIR%\onnxruntime.dll" (
  echo   [OK]   onnxruntime\onnxruntime.dll
) else (
  echo   [缺失] onnxruntime\onnxruntime.dll
  set "OK=0"
)
if exist "%ORTDIR%\onnxruntime_providers_shared.dll" (
  echo   [OK]   onnxruntime\onnxruntime_providers_shared.dll
) else (
  echo   [缺失] onnxruntime\onnxruntime_providers_shared.dll
  set "OK=0"
)
echo.
if "%OK%"=="0" goto fail_all
echo   全部就绪。下一步：运行 apps\litepure\build.bat 编译单 exe。
echo ============================================================
pause
endlocal
exit /b 0

rem 体积校验：下载失败时常常只留下一个几字节的错误页，必须按体积判断
:check_birefnet
set "BN_OK=0"
if not exist "%DIR%birefnet-general-lite.onnx" goto :eof
for %%F in ("%DIR%birefnet-general-lite.onnx") do if %%~zF LSS 200000000 goto :eof
set "BN_OK=1"
goto :eof

:fail1
echo.
echo   [失败] BiRefNet 模型下载失败。
echo   可手动下载后放入 models 目录，文件名保持 birefnet-general-lite.onnx
echo   %BIREFNET_URL%
echo   备用地址：https://huggingface.co/onnx-community/BiRefNet_lite-ONNX
pause
endlocal
exit /b 1

:fail2
echo.
echo   [失败] ONNX Runtime 下载或解压失败。
echo   可手动下载并解压，把 lib 目录下的 dll 放入 models\onnxruntime\ ：
echo   %ORT_URL%
echo   需要的文件：onnxruntime.dll 与 onnxruntime_providers_shared.dll
pause
endlocal
exit /b 1

:fail_all
echo.
echo   [未完成] 以上列出的文件缺失或体积异常，请补齐后再编译。
pause
endlocal
exit /b 1
