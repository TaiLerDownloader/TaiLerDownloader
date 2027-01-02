#!/usr/bin/env bash
# 构建产物架构与导出符号静态校验（用于 arm64 / 移动端等无法在宿主直接加载的产物）
# 用法:
#   validate_artifact.sh --kind elf|macho|pe --arch x86_64|arm64|armv7|x86 --file <path> [--require-jni]
set -euo pipefail

KIND=""
ARCH=""
FILE=""
REQUIRE_JNI=0

while [ $# -gt 0 ]; do
  case "$1" in
    --kind) KIND="${2:-}"; shift 2 ;;
    --arch) ARCH="${2:-}"; shift 2 ;;
    --file) FILE="${2:-}"; shift 2 ;;
    --require-jni) REQUIRE_JNI=1; shift ;;
    *) echo "::error::未知参数: $1"; exit 2 ;;
  esac
done

fail() {
  echo "::error::$*"
  exit 1
}

[ -n "$KIND" ] && [ -n "$ARCH" ] && [ -n "$FILE" ] || fail "用法: --kind <elf|macho|pe> --arch <arch> --file <path> [--require-jni]"
[ -f "$FILE" ] || fail "产物文件不存在: $FILE"
[ -s "$FILE" ] || fail "产物文件为空: $FILE"

C_SYMBOLS=(
  start_download
  get_downloader
  start_download_id
  start_multiple_downloads_id
  pause_download
  resume_download
  stop_download
  set_speed_limit
  set_proxy
  set_retry_config
  get_performance_stats
  free_string
  set_host_allowlist
  set_block_private_hosts
  set_overwrite_policy
)

JNI_SYMBOLS=(
  Java_com_tthsd_TTHSDLibrary_startDownload
  Java_com_tthsd_TTHSDLibrary_getDownloader
  Java_com_tthsd_TTHSDLibrary_startDownloadById
  Java_com_tthsd_TTHSDLibrary_startMultipleDownloadsById
  Java_com_tthsd_TTHSDLibrary_pauseDownload
  Java_com_tthsd_TTHSDLibrary_resumeDownload
  Java_com_tthsd_TTHSDLibrary_stopDownload
  Java_com_tthsd_TTHSDLibrary_setSpeedLimit
  Java_com_tthsd_TTHSDLibrary_setProxy
  Java_com_tthsd_TTHSDLibrary_setRetryConfig
  Java_com_tthsd_TTHSDLibrary_setHostAllowlist
  Java_com_tthsd_TTHSDLibrary_setBlockPrivateHosts
  Java_com_tthsd_TTHSDLibrary_setOverwritePolicy
)

SYMS=""
case "$KIND" in
  elf)
    command -v readelf >/dev/null 2>&1 || fail "缺少 readelf，无法校验 ELF 产物"
    HDR="$(readelf -h "$FILE")"
    case "$ARCH" in
      x86_64) grep -q "Advanced Micro Devices X86-64" <<< "$HDR" || fail "ELF 架构不匹配: 期望 x86_64" ;;
      arm64)  grep -q "AArch64" <<< "$HDR" || fail "ELF 架构不匹配: 期望 AArch64" ;;
      armv7)  { grep -q "Machine:.*ARM" <<< "$HDR" && ! grep -q "AArch64" <<< "$HDR"; } || fail "ELF 架构不匹配: 期望 ARM(32)" ;;
      x86)    grep -q "Intel 80386" <<< "$HDR" || fail "ELF 架构不匹配: 期望 i386" ;;
      *) fail "不支持的 ELF 架构参数: $ARCH" ;;
    esac
    SYMS="$(readelf --dyn-syms -W "$FILE")"
    ;;
  macho)
    command -v lipo >/dev/null 2>&1 || fail "缺少 lipo，无法校验 Mach-O 产物"
    command -v nm >/dev/null 2>&1 || fail "缺少 nm，无法校验 Mach-O 符号"
    ARCHS="$(lipo -archs "$FILE" 2>/dev/null || true)"
    case "$ARCH" in
      arm64)  grep -qw "arm64" <<< "$ARCHS" || fail "Mach-O 架构不匹配: 期望 arm64，实际: $ARCHS" ;;
      x86_64) grep -qw "x86_64" <<< "$ARCHS" || fail "Mach-O 架构不匹配: 期望 x86_64，实际: $ARCHS" ;;
      *) fail "不支持的 Mach-O 架构参数: $ARCH" ;;
    esac
    SYMS="$(nm -gU "$FILE" 2>/dev/null || true)"
    ;;
  pe)
    command -v llvm-readobj >/dev/null 2>&1 || fail "缺少 llvm-readobj，无法校验 PE 产物"
    INFO="$(llvm-readobj --file-headers --coff-exports "$FILE")"
    case "$ARCH" in
      x86_64) grep -q "IMAGE_FILE_MACHINE_AMD64" <<< "$INFO" || fail "PE 架构不匹配: 期望 AMD64" ;;
      arm64)  grep -q "IMAGE_FILE_MACHINE_ARM64" <<< "$INFO" || fail "PE 架构不匹配: 期望 ARM64" ;;
      *) fail "不支持的 PE 架构参数: $ARCH" ;;
    esac
    SYMS="$INFO"
    ;;
  *) fail "不支持的产物类型: $KIND" ;;
esac

[ -n "$SYMS" ] || fail "无法读取产物符号表: $FILE"

check_symbols() {
  local label="$1"
  shift
  local sym
  for sym in "$@"; do
    if ! grep -Eq "(^|[^A-Za-z0-9_])_?${sym}(\$|[^A-Za-z0-9_])" <<< "$SYMS"; then
      fail "缺少${label}导出符号: ${sym}（文件: $FILE）"
    fi
  done
}

check_symbols " C ABI " "${C_SYMBOLS[@]}"
if [ "$REQUIRE_JNI" = "1" ]; then
  check_symbols " JNI " "${JNI_SYMBOLS[@]}"
fi

echo "✅ 产物校验通过: ${FILE} (kind=${KIND}, arch=${ARCH}, jni=${REQUIRE_JNI})"
