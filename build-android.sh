#!/bin/bash
# Android 动态库构建脚本 (Linux/macOS)
# 用法: ./build-android.sh [架构]
# 架构选项: arm64-v8a (默认), armeabi-v7a, x86, x86_64
# 与 CI 对齐：优先使用 ANDROID_NDK_HOME（CI 通过 cargo-ndk 指定），产物名与 crate 一致为 libTaiLerDownloader.so

set -e

# 设置默认架构
ARCH=${1:-arm64-v8a}
ANDROID_NDK_VERSION="${ANDROID_NDK_VERSION:-30.0.16248370}"
ANDROID_API_LEVEL="${ANDROID_API_LEVEL:-21}"

echo "========================================"
echo "  TLD Core Android 动态库构建脚本"
echo "========================================"
echo ""

# 检测操作系统并设置 NDK 路径（与 CI 约定一致：ANDROID_NDK_HOME 优先）
if [ -n "${ANDROID_NDK_HOME:-}" ]; then
    NDK_PATH="$ANDROID_NDK_HOME"
elif [[ "$OSTYPE" == "darwin"* ]]; then
    NDK_PATH="$HOME/Library/Android/sdk/ndk/$ANDROID_NDK_VERSION"
else
    NDK_PATH="${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}/ndk/$ANDROID_NDK_VERSION"
fi

# 检查 NDK 路径是否存在
if [ ! -d "$NDK_PATH" ]; then
    echo "[错误] 找不到 Android NDK"
    echo "请设置 ANDROID_NDK_HOME 或安装 NDK $ANDROID_NDK_VERSION"
    echo "当前路径: $NDK_PATH"
    exit 1
fi

if [[ "$OSTYPE" == "darwin"* ]]; then
    TOOLCHAIN="$NDK_PATH/toolchains/llvm/prebuilt/darwin-x86_64/bin"
else
    TOOLCHAIN="$NDK_PATH/toolchains/llvm/prebuilt/linux-x86_64/bin"
fi
if [ ! -d "$TOOLCHAIN" ]; then
    echo "[错误] 找不到 NDK 工具链目录: $TOOLCHAIN"
    exit 1
fi

echo "[信息] 使用 NDK: $NDK_PATH"
echo "[信息] 目标架构: $ARCH"
echo ""

# 映射架构名称到 Rust 目标与 NDK clang 前缀
case "$ARCH" in
    arm64-v8a)
        RUST_TARGET=aarch64-linux-android
        CLANG_PREFIX=aarch64-linux-android
        TARGET_ENV=aarch64_linux_android
        TARGET_ENV_UPPER=AARCH64_LINUX_ANDROID
        ;;
    armeabi-v7a)
        RUST_TARGET=armv7-linux-androideabi
        CLANG_PREFIX=armv7a-linux-androideabi
        TARGET_ENV=armv7_linux_androideabi
        TARGET_ENV_UPPER=ARMV7_LINUX_ANDROIDEABI
        ;;
    x86)
        RUST_TARGET=i686-linux-android
        CLANG_PREFIX=i686-linux-android
        TARGET_ENV=i686_linux_android
        TARGET_ENV_UPPER=I686_LINUX_ANDROID
        ;;
    x86_64)
        RUST_TARGET=x86_64-linux-android
        CLANG_PREFIX=x86_64-linux-android
        TARGET_ENV=x86_64_linux_android
        TARGET_ENV_UPPER=X86_64_LINUX_ANDROID
        ;;
    *)
        echo "[错误] 不支持的架构: $ARCH"
        echo "支持的架构: arm64-v8a, armeabi-v7a, x86, x86_64"
        exit 1
        ;;
esac

echo "[信息] Rust 目标: $RUST_TARGET"
echo ""

# 检查是否已添加 Rust 目标
if ! rustup target list --installed | grep -q "$RUST_TARGET"; then
    echo "[警告] 未安装 Rust 目标 $RUST_TARGET"
    echo "正在安装..."
    rustup target add "$RUST_TARGET"
    if [ $? -ne 0 ]; then
        echo "[错误] 安装 Rust 目标失败"
        exit 1
    fi
    echo "[信息] Rust 目标安装成功"
    echo ""
fi

# 使用固定版本 NDK 配置链接器（不依赖 .cargo/config.toml 中的占位路径）
CLANG="$TOOLCHAIN/${CLANG_PREFIX}${ANDROID_API_LEVEL}-clang"
export "CARGO_TARGET_${TARGET_ENV_UPPER}_LINKER=$CLANG"
export "CARGO_TARGET_${TARGET_ENV_UPPER}_AR=$TOOLCHAIN/llvm-ar"
export "CC_${TARGET_ENV}=$CLANG"
export "CXX_${TARGET_ENV}=${CLANG}++"
export "AR_${TARGET_ENV}=$TOOLCHAIN/llvm-ar"

# 创建输出目录
OUTPUT_DIR="jniLibs/$ARCH"
mkdir -p "$OUTPUT_DIR"

echo "[信息] 开始编译..."
echo ""

# 编译项目
cargo build --target "$RUST_TARGET" --release --features android

if [ $? -ne 0 ]; then
    echo "[错误] 编译失败"
    exit 1
fi

echo ""
echo "[信息] 复制库文件到 $OUTPUT_DIR..."

# 复制生成的 .so 文件（与 CI 产物 libTaiLerDownloader.so 一致）
cp "target/$RUST_TARGET/release/libTaiLerDownloader.so" "$OUTPUT_DIR/libTaiLerDownloader.so"

if [ $? -ne 0 ]; then
    echo "[错误] 复制文件失败"
    exit 1
fi

echo ""
echo "========================================"
echo "  构建成功!"
echo "========================================"
echo "输出文件: $OUTPUT_DIR/libTaiLerDownloader.so"
echo ""
echo "使用方法:"
echo "1. 将 jniLibs 文件夹复制到 Android 项目的 src/main/ 目录"
echo "2. 在 Java/Kotlin 代码中加载库: System.loadLibrary(\"TaiLerDownloader\")"
echo ""
