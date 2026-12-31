# Vendor 补丁来源与许可证说明

本目录中的 crate 为本地 `[patch.crates-io]` 补丁，用于在**不提交 `Cargo.lock`** 的前提下
消除已披露的漏洞依赖（`chrono`，RUSTSEC-2026-0543）。补丁版本号与上游保持一致，
因此 CI 的 `scripts/check_vendor_patches.py` 会同时校验：

- `Cargo.toml` 中 `[patch.crates-io]` 仍指向 `vendor/<crate>`；
- `Cargo.lock` 中对应包来源必须为本地 path（无 `source` 字段）且版本等于固定版本；
- `Cargo.lock` 中不得出现 `chrono`；
- `vendor/` 清单中不得重新引入 `chrono` 依赖或悬空 feature。

若上游发布新版本导致补丁被绕过，或有人更新了 vendor 版本，校验会直接失败并要求人工复审。

## librqbit-dht

- 上游来源：<https://github.com/ikatson/rqbit>（crates.io 包 `librqbit-dht`）
- 补丁基线版本：`9.1.0`
- 许可证：Apache-2.0（见 `vendor/librqbit-dht/LICENSE-APACHE`）
- 本地修改：移除对未维护 `chrono` 的依赖，改用 `time`（`0.3`），避免
  `RUSTSEC-2026-0543` 进入依赖图；`Cargo.toml` 已无 `chrono` 依赖。
- 上游升级时：必须重新对比上游源码、确认 `chrono` 未回归，并更新
  `EXPECTED_PATCHES` 与补丁说明。

## serde_with

- 上游来源：<https://github.com/jonasbb/serde_with>（crates.io 包 `serde_with`）
- 补丁基线版本：`3.25.0`
- 许可证：MIT OR Apache-2.0（见 `vendor/serde_with/LICENSE-MIT`、
  `vendor/serde_with/LICENSE-APACHE`）
- 本地修改：移除可选的 `chrono_0_4` 依赖，并同时移除已悬空的 `chrono` /
  `chrono_0_4` feature 定义（启用未知 feature 会在解析阶段直接报错，而不是静默编入
  缺失依赖）；受影响的 `chrono_0_4` 源码模块因 feature 不存在而不会编译，
  `unexpected_cfgs` 仅对该 crate 设为 allow 以避免历史 cfg 产生噪声告警。
- 上游升级时：必须确认 `chrono` 依赖/feature 是否回归，并更新
  `EXPECTED_PATCHES` 与补丁说明。
