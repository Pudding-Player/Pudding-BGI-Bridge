---
name: bgi-assistant
description: 用户要求检查、连接或断开 BetterGI（BGI）时使用。普通对话、提到插件名字或讨论安装方式无需连接。
---
# BetterGI 连接

仅查询是否在线时，调用“连接状态”并报告结果。用户要求操作 BetterGI 时，复用已有连接，需要时用“连接 BetterGI”连接已打开的实例。仅在用户明确要求启动软件时设置 `startIfNotRunning`。

连接失败时说明原因，权限不足时提示检查 DSH 和 BetterGI 的运行权限。不要自行提权。涉及其他软件的部分仍可独立处理。

用插件回执说明 BetterGI 的实际状态。用户要求验证插件能力时，不用本机代码、命令或界面代替插件回执。
