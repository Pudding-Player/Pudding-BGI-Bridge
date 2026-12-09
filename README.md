<div align="center">

<img src="https://raw.githubusercontent.com/Pudding-Player/Pudding/main/assets/brand/avatar.png" width="72" alt="Pudding" />

# Pudding BetterGI Bridge

[Pudding](https://github.com/Pudding-Player/Pudding) 接入 BetterGI（原神）的桥与配套插件。

[![License: GPL v3](https://img.shields.io/badge/License-GPL%20v3-blue.svg)](LICENSE) ![Platform](https://img.shields.io/badge/Platform-Windows-0078D6.svg) ![Language](https://img.shields.io/badge/.NET%208-blueviolet.svg)

[Pudding 主仓](https://github.com/Pudding-Player/Pudding) · [BetterGI](https://github.com/babalae/better-genshin-impact) · [桥说明](bgi-bridge/README.md)

</div>

> 本仓库是 Pudding 的适配桥，不是 BetterGI 本体；BetterGI 由其原项目维护。

## 能力

- **原生引导与托管桥**（`bgi-bridge/`）：随 BetterGI 进程运行的原生组件与托管桥，执行 Pudding 提交的任务与配置修改。
- **恢复工具**：核对 BetterGI 配置备份并在宿主未运行时恢复，操作前先备份当前文件。
- **插件**（`plugins/bgi/`）：v2 插件清单、领域技能和独立 Rust stdio provider（`plugins/bgi/provider/`）。Pudding 只通过 `pudding-bgi-provider.exe` 与通用插件协议通信，provider 再经桥内 HTTP 调用原生组件。

## 接入

主仓通过 `scripts/bridges.lock.json` 锁定本仓提交，构建脚本自动获取并组装。Windows 安装布局为 `plugins/bgi/pudding-bgi-provider.exe` 与 `plugins/bgi/bridge/`（原生组件与空凭据模板 `bridge.config.example.json`）。用户 `bridge.config.json` 由 provider 在 `PUDDING_PLUGIN_DATA_DIR` 下管理，主仓不再写入，也不参与安装包。自身配置不存在时，provider 以同一安装根内的旧桥配置（`bridge/bridge.config.json`、`bridge.config.json`）为起始设置并沿用其中合法的绝对 `userDirectory`，旧文件只读保持原样；配置里记住的 `bettergiPath` 只在用户要求启动而 BetterGI 未运行时复用。桥不自动启动 BetterGI 或游戏。

## 构建

Windows 需要 .NET 8 SDK、Visual Studio 2022 C++ Build Tools 和 Rust 稳定版工具链：

```cmd
bgi-bridge\build.cmd
```

桥产物位于 `target/bridge/`，中间文件位于 `target/dotnet/`；provider 源码在 `plugins/bgi/provider/`，编译输出位于 `target/provider/`。

桥协议、组件布局与验证边界的完整说明见[桥说明](bgi-bridge/README.md)，插件清单见 [`plugins/bgi/.pudding-plugin/manifest.json`](plugins/bgi/.pudding-plugin/manifest.json)。

## 许可

本仓库以 [GPL v3](LICENSE) 发布，Copyright © 2026 Pudding contributors。BetterGI 与第三方依赖分别遵循其原许可与资源使用条件。
