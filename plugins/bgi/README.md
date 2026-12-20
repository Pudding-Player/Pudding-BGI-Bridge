# BetterGI 连接插件

同一份 Windows x64 插件可供 Pudding 和 DeepSeek Harness（DSH）使用。两个宿主共用提供程序、原生桥和技能，各自保存连接设置。

## Pudding

安装包已附带本插件，旧版 Pudding 0.3.0 使用另一种连接方式，需先升级主程序。

在「工具与扩展 → 插件 → BetterGI」的更多菜单中检查更新。更新地址写在 `.pudding-plugin/manifest.json` 的 `versionUrl`，版本清单中的 `releaseUrl` 指向 CNB 发布页。

手动更新时，先核对 ZIP 的 SHA-256，退出 Pudding 和 BetterGI。将压缩包中的 `bgi` 目录合并到 Pudding 安装目录的 `plugins/bgi`，确认 `pudding-bgi-provider.exe` 位于这层目录后重启。随包插件不通过用户插件导入入口替换。用户设置保存在独立的数据目录中。

## DeepSeek Harness

在桌面端「插件 → 添加插件 → 安装第三方插件」中填写本目录的绝对路径。请选择同时含有 `package.json`、`pudding-bgi-provider.exe` 和 `bridge/` 的成品目录。DSH 链接本地目录，请保留原位置，更新文件前先退出使用它的宿主。

可先询问“检查 BetterGI 的连接状态”，需要操作时再说“连接已打开的 BetterGI，列出配置组”。插件启用时只加载工具与技能。DSH 通过内置 MCP 管理器启动提供程序，数据目录为 `$DSH_HOME/plugins/bgi`。不要在两个宿主中重复提交同一个游戏任务。
