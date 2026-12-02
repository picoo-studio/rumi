# GPOS 执行踩坑与边界

> 记录 GPOS 项目踩过的环境坑、数据边界与排障线索。

- **腾黄默认环境变量串项目坑（2026-11-30 核实）**：`~/.agent-fleet/cred/todhorn-env.sh` 默认导出全球主线的 `TODHORN_TENANT`（`TNT2507318...`）和 `TODHORN_PORTFOLIO`（`POC260304...`）。在 GPOS 任务中运行 `todhorn_issue.py` 或 `dedup.py` 时，必须在同一 shell 中显式覆盖 `TODHORN_TENANT="TNT221031vlpmjl9c7vmj0afql3d6ri6f9"` 与 `TODHORN_PORTFOLIO="POC250807z54j6ukn9c7rkqmrijtgzlyl0"`，否则会查到或写入全球主线的 `F38R-*` 单据。
  - 通用机制与自检手法见 `.learnings/LEARNINGS.md` L092；本节只记 GPOS 的具体租户/方案值。
  - GPOS 的自检线：返回单号必须是 `S02R-*`，出现 `F38R-*` 即为串线。
- **`list_aide_issues` 与 `IssueQueryFacade/pageIssues` 口径差异（2026-11-30 实测）**：在 `PVC261127z8497z905f36m20w80ga1l34j` 上调用 `max-bridge` 的 `list_aide_issues` 返回 `total: 0`，但直接按 `Sunmi TH` 租户调腾黄 `IssueQueryFacade/pageIssues`（`portfolioCode=POC250807z54j6ukn9c7rkqmrijtgzlyl0`）实有 88 条 `S02R-*` 单据（含绑定该 PVC 的 `S02R-99`）。GPOS 缺陷查重一律以腾黄 `IssueQueryFacade/pageIssues` 为准，不可仅凭 `list_aide_issues` 判零命中。
  - 通用口径（跨项目适用、与 E031 返回结构坑并列）见 `.learnings/LEARNINGS.md` L093；本节保留 GPOS 的实测版本号与单号。
- **`ws pull` 在 `Gpos_v2` / `Gpos_m` 上默认拉错迭代（2026-11-30 实测）**：`ws pull` 内部调 `max_node project-info` 取工程最后打开的 `maxDevIterationDTO`。在 GPOS 上，`Gpos_v2` 默认返回 `SI261123-0076100`（`ITE261123rmtmnrvlhee6v4lbf9agmr9jr`，`V2.15.2`）、`Gpos_m` 默认返回 `SI261123-0076090`（`ITE261123zizdw7kq3t50nhd0udc6ri6qn`，`V2.15.2`），而非 `PVC261127z8497z905f36m20w80ga1l34j` 绑定的 `SI261124-0076130` / `SI261124-0076146`。拉取指定 PVC 迭代前必须核对 PVC 绑定关系，不一致时按 L096 构造目标 `iterationCode` 的 manifest 调 `max_node pull-manifest <manifest> <out_dir>`。
- **Muse `3.11.0` 页面/组件 JSON 结构迁移（2026-11-30 实测）**：V2.16 前端工程升至 `3.11.0` 后，`*.page.json` / `*.component.json` 节点树从 `componentsTree[0].children` 迁至 `boardConfig[].components`（通用口径见 L097）；复用 `/Users/sm1059/Projects/max-restaurant/scripts/test-gpos-*.mjs` 时需先剔除 `boardConfig` 结构与 `Good` 新静态方法 mock 缺失带来的假阳性，再判真实回归。
- **本机传腾黄附件内网 OSS 超时，需经 GPOS AIDE 会话中转上传（2026-11-30 实测）**：本机跑 `todhorn_issue.py upload` 时，`prepareIssueAttachmentUpload` 返回的 `putUrl` 指向阿里云内网域名 `sunmi-todhorn.oss-cn-hangzhou-internal.aliyuncs.com`，本机直连会 `TimeoutError`（通用机制见 L098）。由于 `max-bridge` 的 `send_aide_message` 无图片参数且单条文本上限约 `64KB`，稳妥做法是将用户截图压至 `<=40KB`（base64 `<=55KB`）发给处于 `IDLE` 的 GPOS AIDE 会话解码到 `/tmp/*.jpg`，由云端容器内 `mcp_todhorn_issue` 秒传 OSS，再在本机调 `IssueQueryFacade/listIssueAttachments` 回读核验。
- **GPOS AIDE 无法直接读取 Teambition 任务评论（2026-11-30 实测）**：云端 AIDE 挂载的 `teambition` MCP（`https://mcp.teambition.com/mcp?skills=task`）只有 18 个任务详情/进展/写评论工具，无读取评论接口；且容器内浏览器访问 `www.teambition.com` 直接 `ERR_CONNECTION_CLOSED`。需由本机浏览器（登录 `ego lite - agent` 持久化空间后）抓取评论文本，再通过 `send_aide_message` 喂给 GPOS AIDE 对照代码复核。
