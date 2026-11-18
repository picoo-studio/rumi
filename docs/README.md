# 项目范围与设计

当前范围：聊天、Copilot 任务执行与控制、多设备 runner、AIDE 和业务定时任务。
本地 workflow / 离线模型工作流实验和独立 audit 审核校准已移除；历史数据保留。

- [任务卡](plan/task-card.md)
- [共享任务池](plan/shared-pool.md)
- [定时任务](plan/cron.md)
- [证据缓存](plan/evidence-cache.md)
- [Agent 规则同步](plan/agent-duty-git.md)
- [rumi 规则盘点与代码边界](rumi-rules-audit.md)

## 按需偏好

偏好存在数据目录 `prefs/<person>.jsonl`。派卡时由 Hub 按原任务提出人读取，
只选择 `active` 且 `applies_to` 中任一非空词命中当前目标或派发原文的条目
（忽略大小写，不匹配房间其他任务、历史或证据）。不内置人物、仓库或卡型词表。
未设适用词的旧档案、候选及已取代条目不自动注入，避免全量兜底；
普通闲聊、前台对话和纯进度查询不注入。

```sh
rumi prefs add fiction-pilot "交付前执行约定验收" --when "星砂引擎" --when "【修复星砂】"
rumi prefs add fiction-pilot "图标与文字保持对齐" --when "月影界面"
```

`--when` 可重复，或通过 `prefs import` 导入 `applies_to: ["词一", "词二"]`。
新增／确认偏好仅取代**同一适用词集合**的旧生效条目；不同范围可以并存。
旧档案不自动推断适用范围，需补充 `applies_to` 或重新用 `--when` 添加后才参与注入。
匹配结果作为独立动态偏好块保留全文，不占房间最近消息预算，也不进入固定身份前缀。
执行日志 `log/t/` 的 `preferences` 节记录实际注入的 `ids`、`tokens` 和
`token_method=chars_div_ceil_4`（含整个偏好块的估算，非模型计费值）；空选择记录零。
Copilot 的 `prompt_token_sections.preferences` 另记录该动态分节的内容估算。
档案损坏会明确报错，不静默跳过。
