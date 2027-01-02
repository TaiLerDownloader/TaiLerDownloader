@echo off
REM Android 动态库构建脚本
REM 用法: build-android.bat [架构]
REM 架构选项: arm64-v8a (默认), armeabi-v7a, x86, x86_64
REM 与 CI 对齐：优先使用 ANDROID_NDK_HOME，产物为 libTaiLerDownloader.so

setlocal enabledelayedexpansion

REM 设置默认架构
set ARCH=%1
if "%ARCH%=="" set ARCH=arm64-v8a
if not defined ANDROID_NDK_VERSION set ANDROID_NDK_VERSION=30.0.16248370
if not defined ANDROID_API_LEVEL set ANDROID_API_LEVEL=21

echo ========================================
echo   TLD Core Android 动态库构建脚本
echo ========================================
echo.

REM 检查 NDK 路径（ANDROID_NDK_HOME 优先）
if defined ANDROID_NDK_HOME (
    set "NDK_PATH=%ANDROID_NDK_HOME%"
) else if defined ANDROID_SDK_ROOT (
    set "NDK_PATH=%ANDROID_SDK_ROOT%\ndk\%ANDROID_NDK_VERSION%"
) else (
    set "NDK_PATH=%LOCALAPPDATA%\Android\Sdk\ndk\%ANDROID_NDK_VERSION%"
)
if not exist "%NDK_PATH%" (
    echo [错误] 找不到 Android NDK
    echo 请设置环境变量 ANDROID_NDK_HOME 或安装 NDK %ANDROID_NDK_VERSION%
    echo 当前路径: %NDK_PATH%
    exit /b 1
)

echo [信息] 使用 NDK: %NDK_PATH%
echo [信息] 目标架构: %ARCH%
echo.

REM 映射架构名称到 Rust 目标
if "%ARCH%=="arm64-v8a" (
    set RUST_TARGET=aarch64-linux-android
    set CLANG_PREFIX=aarch64-linux-android
    set TARGET_ENV=AARCH64_LINUX_ANDROID
) else if "%ARCH%=="armeabi-v7a" (
    set RUST_TARGET=armv7-linux-androideabi
    set CLANG_PREFIX=armv7a-linux-androideabi
    set TARGET_ENV=ARMV7_LINUX_ANDROIDEABI
) else if "%ARCH%=="x86" (
    set RUST_TARGET=i686-linux-android
    set CLANG_PREFIX=i686-linux-android
    set TARGET_ENV=I686_LINUX_ANDROID
) else if "%ARCH%=="x86_64" (
    set RUST_TARGET=x86_64-linux-android
    set CLANG_PREFIX=x86_64-linux-android
    set TARGET_ENV=X86_64_LINUX_ANDROID
) else (
    echo [错误] 不支持的架构: %ARCH%
    echo 支持的架构: arm64-v8a, armeabi-v7a, x86, x86_64
    exit /b 1
)

echo [信息] Rust 目标: %RUST_TARGET%
echo.

REM 检查是否已添加 Rust 目标
rustup target list | findstr /C:"%RUST_TARGET% (installed)" >nul
if errorlevel 1 (
    echo [警告] 未安装 Rust 目标 %RUST_TARGET%
    echo 正在安装...
    rustup target add %RUST_TARGET%
    if errorlevel 1 (
        echo [错误] 安装 Rust 目标失败
        exit /b 1
    )
    echo [信息] Rust 目标安装成功
    echo.
)

REM 配置 NDK 工具链（固定版本 NDK）
set "TOOLCHAIN=%NDK_PATH%\toolchains\llvm\prebuilt\windows-x86_64\bin"
set "CARGO_TARGET_%TARGET_ENV%_LINKER=%TOOLCHAIN%\%CLANG_PREFIX%%ANDROID_API_LEVEL%-clang.cmd"
set "CARGO_TARGET_%TARGET_ENV%_AR=%TOOLCHAIN%\llvm-ar.exe"

REM 创建输出目录
set OUTPUT_DIR=jniLibs\%ARCH%
if not exist "%OUTPUT_DIR%" mkdir "%OUTPUT_DIR%"

echo [信息] 开始编译...
echo.

REM 编译项目
cargo build --target %RUST_TARGET% --release --features android

if errorlevel 1 (
    echo [错误] 编译失败
    exit /b 1
)

echo.
echo [信息] 复制库文件到 %OUTPUT_DIR%...

REM 复制生成的 .so 文件（与 CI 产物名一致）
copy "target\%RUST_TARGET%\release\libTaiLerDownloader.so" "%OUTPUT_DIR%\libTaiLerDownloader.so" >nul

if errorlevel 1 (
    echo [错误] 复制文件失败
    exit /b 1
)

echo.
echo ========================================
echo   构建成功!
echo ========================================
echo 输出文件: %OUTPUT_DIR%\libTaiLerDownloader.so
echo.
echo 使用方法:
echo 1. 将 jniLibs 文件夹复制到 Android 项目的 src/main/ 目录
echo 2. 在 Java/Kotlin 代码中加载库: System.loadLibrary("TaiLerDownloader")
echo.

endlocal
