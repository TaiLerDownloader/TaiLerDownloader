@echo off
REM HarmonyOS 动态库构建脚本
REM 用法: build-harmonyos.bat [架构]
REM 架构选项: arm64-v8a (默认), armeabi-v7a, x86_64, x86
REM 与 CI 对齐：使用 OHOS_NDK_HOME 指向 OpenHarmony SDK 的 native 目录，产物为 libTaiLerDownloader.so

setlocal enabledelayedexpansion

REM 设置默认架构
set ARCH=%1
if "%ARCH%=="" set ARCH=arm64-v8a

echo ========================================
echo   TLD Core HarmonyOS 动态库构建脚本
echo ========================================
echo.

REM 检查 OHOS NDK 路径（OHOS_NDK_HOME 优先，与 CI 约定一致）
if not defined OHOS_NDK_HOME (
    if defined OHOS_NDK (
        set "OHOS_NDK_HOME=%OHOS_NDK%"
    ) else (
        set "OHOS_NDK_HOME=%USERPROFILE%\AppData\Local\Huawei\Sdk\ohos-ndk"
    )
)
if exist "%OHOS_NDK_HOME%\native" (
    set "NDK_NATIVE=%OHOS_NDK_HOME%\native"
) else (
    set "NDK_NATIVE=%OHOS_NDK_HOME%"
)
if not exist "%NDK_NATIVE%\llvm\bin" (
    echo [错误] 找不到 HarmonyOS NDK
    echo 请设置环境变量 OHOS_NDK_HOME 指向 OpenHarmony SDK 的 native 目录
    echo 当前路径: %NDK_NATIVE%
    exit /b 1
)

echo [信息] 使用 HarmonyOS NDK: %NDK_NATIVE%
echo [信息] 目标架构: %ARCH%
echo.

REM 映射架构名称到 Rust 目标
if "%ARCH%=="arm64-v8a" (
    set RUST_TARGET=aarch64-unknown-linux-ohos
    set CLANG_TARGET=aarch64-linux-ohos
    set SYSROOT_ARCH=aarch64-linux-ohos
    set OHOS_ARCH=arm64-v8a
) else if "%ARCH%=="armeabi-v7a" (
    set RUST_TARGET=armv7-unknown-linux-ohos
    set CLANG_TARGET=armv7-unknown-linux-ohos
    set SYSROOT_ARCH=arm-linux-ohos
    set OHOS_ARCH=armeabi-v7a
) else if "%ARCH%=="x86" (
    set RUST_TARGET=i686-unknown-linux-ohos
    set CLANG_TARGET=i686-linux-ohos
    set SYSROOT_ARCH=i686-linux-ohos
    set OHOS_ARCH=x86
) else if "%ARCH%=="x86_64" (
    set RUST_TARGET=x86_64-unknown-linux-ohos
    set CLANG_TARGET=x86_64-linux-ohos
    set SYSROOT_ARCH=x86_64-linux-ohos
    set OHOS_ARCH=x86_64
) else (
    echo [错误] 不支持的架构: %ARCH%
    echo 支持的架构: arm64-v8a, armeabi-v7a, x86, x86_64
    exit /b 1
)

echo [信息] Rust 目标: %RUST_TARGET%
echo [信息] HarmonyOS 架构: %OHOS_ARCH%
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

REM 生成临时 Cargo 配置（展开 OHOS_NDK_HOME 实际路径）
set "NDK_NATIVE_FWD=%NDK_NATIVE:\=/%"
set "CARGO_CONFIG=%TEMP%\tld-harmonyos-cargo-config-%RANDOM%.toml"
> "%CARGO_CONFIG%" echo [target.%RUST_TARGET%]
>> "%CARGO_CONFIG%" echo ar = "%NDK_NATIVE_FWD%/llvm/bin/llvm-ar.exe"
>> "%CARGO_CONFIG%" echo linker = "%NDK_NATIVE_FWD%/llvm/bin/clang.exe"
>> "%CARGO_CONFIG%" echo rustflags = [
>> "%CARGO_CONFIG%" echo   "-C", "link-arg=--target=%CLANG_TARGET%",
>> "%CARGO_CONFIG%" echo   "-C", "link-arg=--sysroot=%NDK_NATIVE_FWD%/sysroot",
>> "%CARGO_CONFIG%" echo   "-C", "link-arg=-fuse-ld=lld",
>> "%CARGO_CONFIG%" echo   "-C", "link-arg=-L%NDK_NATIVE_FWD%/sysroot/usr/lib/%SYSROOT_ARCH%",
>> "%CARGO_CONFIG%" echo ]

REM 创建输出目录
set OUTPUT_DIR=HarmonyOS\libs\%OHOS_ARCH%
if not exist "%OUTPUT_DIR%" mkdir "%OUTPUT_DIR%"

echo [信息] 开始编译...
echo.

REM 编译项目（使用根据 OHOS_NDK_HOME 生成的临时配置）
cargo build --target %RUST_TARGET% --release --config "%CARGO_CONFIG%"

if errorlevel 1 (
    echo [错误] 编译失败
    del "%CARGO_CONFIG%" >nul 2>&1
    exit /b 1
)

echo.
echo [信息] 复制库文件到 %OUTPUT_DIR%...

REM 复制生成的 .so 文件（与 crate/CI 产物名一致）
copy "target\%RUST_TARGET%\release\libTaiLerDownloader.so" "%OUTPUT_DIR%\libTaiLerDownloader.so" >nul
del "%CARGO_CONFIG%" >nul 2>&1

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
echo 1. 将 HarmonyOS/libs 文件夹复制到 HarmonyOS 项目的 entry/libs/ 目录
echo 2. 在 build-profile.json5 中配置 abiFilters: ["%OHOS_ARCH%"]
echo 3. 在 ArkTS 代码中加载库: System.loadLibrary("TaiLerDownloader")
echo 4. 调用 C 接口函数进行下载操作
echo.

endlocal
