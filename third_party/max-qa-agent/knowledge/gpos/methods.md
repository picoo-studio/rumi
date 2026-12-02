# GPOS 操作要点

> 记录 GPOS 项目专属的端侧、Web 低代码页面与接口操作手法。跨项目通用的低代码/浏览器规则见仓库根目录 `AGENTS.md`。

- **AIDE 动态路由**：调用 `max-bridge`（`http://wt.picoo.studio:9412/mcp`）时无需改动 `~/.copilot/mcp-config.json`，直接在单次 HTTP 请求头传 `max-tenant-code: TNT221031vlpmjl9c7vmj0afql3d6ri6f9`、`aide-workspace-code: WKS_2097509433721622528`、`aide-portfolio-version-code: <目标PVC>`。

- **AIDE 能改 Teambition 任务状态（2026-11-30 实测）**：`update_task_status(taskId, tfsName)` 可写；改前列名用 `search_project_workflow_status(projectId, q)` 查。TQL 过滤状态**必须用 `taskflowstatusId`，写 `tfsId` 会报 `invalid field name tfsId` (errorCode 10028)**。`get_task_detail` 里 `stageId` 是阶段分组、`tfsId` 才是工作流状态，二者不可混用。GPOS F&B（`65937f551bfc455f72d035eb`）状态链：待测试验证 `6a98f07f04c288f0decfcb0c` → 验证完成，待发布 `6a98f07f04c288f0decfcb0e` → 已发布，待客户验收 → 验收完成，关单；**项目里没有「测试通过」这一列**，改状态的目标列应取「验证完成，待发布」。
- **AIDE 改状态后必须独立会话回读**：同一会话自报「已改」不可信，另开一个只读会话用 `search_task_ids_by_tql` + `get_task_detail` 复核 tfsId 与列内计数（本次 21→12 条，9 条 tfsId 全为 `...0e`，验证通过）。

- **AIDE 提单是「两阶段确认」流程（2026-12-01 实测）**：把缺陷现象/证据/执行人派给 AIDE 后，它先起多个 general-purpose 子代理做 L2 只读定位（在 `/mnt/nas/cloud_data/tmp/defect/<日期>/<id>/` 落 `defectContext.json` + `defect-report/report.md` 并跑 validate），然后回一份「提交预览」并**停下来问确认**（本次问了三点：是否按预览提交、发现阶段扩展字段要不要统一填、某条分析口径与原始现象有差异要不要改）。**不确认它不会建单**。追加新单可以并进同一条确认消息里，不必等它建完再发。
- **回收 AIDE 结论只认 `last_ai_message`**：`get_aide_session` 返回的 `events[].data` 在这版桥里全是 `null`，`events[].text` 也拿不到正文；唯一可靠通道是顶层 `last_ai_message`（本次可读到 1.6~6KB 的完整预览/交付说明）。轮询判结束看 `effective_state`，别只看 `counts` 为空就以为没进展。
- **云端 AIDE 建单不挂附件**：`send_aide_message` 无附件参数，沙箱也读不到本机截图路径。派单时必须写明「附件稍后由本机补挂」，建完再用本机 `skills/max-defect-submit/scripts/todhorn_issue.py upload --issue <S02R-xxx> --file <jpg>` 逐张补，最后用 `IssueQueryFacade/listIssueAttachments` 回读条数与字节数核对。
- **附件后缀与实际格式不符仍能上传**：从聊天附件目录拷出的 `.png` 实际是 JPEG，腾黄上传不报错、也能正常回读；但规范做法是先 `sips -s format jpeg in.png --out out.jpg` 转成真 jpg 再传，避免后续预览端解析异常。
- **本轮 5 条叫号 TV 缺陷（2026-12-01，均 PENDING、执行人 5909）**：`S02R-122` Web 预览泰语「取单」文案与 TV 真机不一致（P3/C）；`S02R-123` 泰国租户叫号语音序列无可选泰语（P2/B）；`S02R-124` 多栏样式第 5 栏栏头被卡片边界裁切且无省略号（P3/C）；`S02R-125` 多栏编辑页提示引用「自动收敛为 5 栏」按钮但该按钮只在 >5 栏渲染（P3/C）；`S02R-126` 叫号语音/显示语言可选语言项与系统支持语言不一致，多出中国香港（中文-香港）、缺缅甸语（P2/B）。附件各 2 张已回读确认。
