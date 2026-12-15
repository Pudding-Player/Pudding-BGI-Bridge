# BetterGI 连接插件

本包供采用独立 BetterGI 提供程序的 Pudding Windows x64 版本使用。安装包已附带本插件，旧版 Pudding 0.3.0 使用另一种连接方式，需先升级主程序。

在「工具与扩展 → 插件 → BetterGI」的更多菜单中检查更新。更新地址写在 `.pudding-plugin/manifest.json` 的 `versionUrl`，版本清单中的 `releaseUrl` 指向 CNB 发布页。

手动更新时，先核对 ZIP 的 SHA-256，退出 Pudding 和 BetterGI。将压缩包中的 `bgi` 目录合并到 Pudding 安装目录的 `plugins/bgi`，确认 `pudding-bgi-provider.exe` 位于这层目录后重启。随包插件不通过用户插件导入入口替换。用户设置保存在独立的数据目录中。
