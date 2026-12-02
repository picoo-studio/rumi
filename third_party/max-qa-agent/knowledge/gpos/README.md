# GPOS 餐饮（泰国）· 测试知识库（团队共享）

> 本目录是团队处理「GPOS / GPOS F&B（Sunmi TH）」项目时**开工先读**的项目专属知识库。
> 与全球主线（`knowledge/restaurant/`）严格隔离：租户、方案编码、AIDE 工作区、腾黄单号前缀（`S02R-*` vs `F38R-*`）、测试门店与账号均不可混用。
> 不写凭证明文；账号密码一律走 DS Bot Secrets（`$DSH_SECRET_*`）或指向受管凭据位置。

## 索引
- `project.json` — 宿主发现项目用的稳定 ID（`sunmi-th-gpos`）、名称与别名
- `environment.md` — 租户、AIDE 工作区、腾黄方案/工程编码、Web/门店/设备约定与运行态隔离目录
- `known-issues.md` — GPOS 已知问题与待复验判据（由「复盘」Bot 维护，标明验证日期与构建版本）
- `methods.md` — GPOS 专属操作要点
- `pitfalls.md` — GPOS 专属执行踩坑与边界
