#!/bin/bash
# Android 编译环境设置脚本 (Linux/macOS)
# 此脚本会自动配置 .cargo/config.toml

set -e

echo "========================================"
echo "  TLD Core Android 编译环境设置"
echo "========================================"
echo ""

ANDROID_NDK_VERSION="${ANDROID_NDK_VERSION:-30.0.16248370}"

# 检测操作系统
if [[ "$OSTYPE" == "darwin"* ]]; then
    echo "[信息] 检测到 macOS"
    NDK_PATH="$HOME/Library/Android/sdk/ndk"
    CONFIG_SRC=".cargo/config-macos.toml"
else
    echo "[信息] 检测到 Linux"
    NDK_PATH="${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}/ndk"
    CONFIG_SRC=".cargo/config-linux.toml"
fi

echo "[信息] 查找 Android NDK（固定版本 ${ANDROID_NDK_VERSION}）..."
echo ""

if [ -n "${ANDROID_NDK_HOME:-}" ] && [ -d "$ANDROID_NDK_HOME" ]; then
    NDK_DIR="$ANDROID_NDK_HOME"
    NDK_VERSION="$(basename "$NDK_DIR")"
elif [ -d "$NDK_PATH/$ANDROID_NDK_VERSION" ]; then
    NDK_DIR="$NDK_PATH/$ANDROID_NDK_VERSION"
    NDK_VERSION="$ANDROID_NDK_VERSION"
else
    echo "[错误] 找不到 Android NDK ${ANDROID_NDK_VERSION}"
    echo "请设置 ANDROID_NDK_HOME 或安装对应版本 NDK"
    echo "预期路径: $NDK_PATH/$ANDROID_NDK_VERSION"
    exit 1
fi

echo "[信息] 找到 NDK: $NDK_DIR"
echo ""

# 更新配置文件中的 NDK 版本号
if [ -f "$CONFIG_SRC" ]; then
    cp "$CONFIG_SRC" ".cargo/config.toml"
    sed -i.tmp "s|ndk/[0-9.]*|ndk/$NDK_VERSION|g" .cargo/config.toml
    rm -f .cargo/config.toml.tmp

    echo "[成功] 已配置 .cargo/config.toml"
    echo "  NDK 版本: $NDK_VERSION"
else
    echo "[错误] 找不到配置文件: $CONFIG_SRC"
    exit 1
fi

echo ""
echo "[信息] 检查并安装 Rust 目标..."

# 检查并安装所有 Android 目标
TARGETS=(
    "aarch64-linux-android"
    "armv7-linux-androideabi"
    "i686-linux-android"
    "x86_64-linux-android"
)

for TARGET in "${TARGETS[@]}"; do
    if ! rustup target list --installed | grep -q "$TARGET"; then
        echo "  [安装] $TARGET"
        rustup target add "$TARGET"
    else
        echo "  [已安装] $TARGET"
    fi
done

echo ""
echo "========================================"
echo "  设置完成!"
echo "========================================"
echo ""
echo "现在可以运行以下命令编译 Android SO:"
echo "  ./build-android.sh arm64-v8a"
echo "  ./build-all-android.sh"
echo ""