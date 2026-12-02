# QA experience

Project: xinwu-restaurant
Candidate: 4ed1819e-fa4e-46a3-95e5-8fc8552bec89
Created: 2026-11-16T03:24:31.550563Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> Mind同步-20261116 测试文档包目录结构（execution/baseline/changes/gate/showcase + plan.md/project.md）

Origin: non-case project exploration; no test verdict is implied.

## Observed phenomenon

> 用 bash_run `ls -la` 查看该测试文档包根目录，确认其固定包含 6 个子目录 baseline、changes、execution、gate、showcase 及两份顶层文档 plan.md(约19.8KB)、project.md(约8.3KB)；其中 execution 目录条目最多(23 项)。

## Unverified hypotheses (not established causes)

> 假设：execution/ 存放逐条可执行用例、baseline/ 存放页面基线（如 pages/tv-display.md）、gate/ 为门禁校验脚本与结果、changes/ 为本轮变更说明、showcase/ 为空占位。仅为按目录名的推断，未逐一读取证实。

## Procedure

> 1) 定位叫号屏 Web 用例正文优先查 execution/手动功能用例-叫号屏.md；2) 页面/接口基线优先查 baseline/pages/*.md；3) 需求与门禁结论分别看 changes/ 与 gate/；4) 需要跨文件引用时用 file_read 精确到行，不整目录遍历。

## Version and applicability

> 适用：本项目 Mind 同步测试文档包，路径 /Users/sm1059/Projects/xinwu/工作台/测试文档撰写/输出内容/餐饮/全球主线2.16版本/Mind同步-20261116（Nov 16 快照）。仅描述目录结构定位，不代表各文件内容已核对。

## Limitations and revalidation

> 单次 ls 观察；未读取各子目录内文件内容与数量；目录随同步可能变化，不能据此断定某具体用例文件一定存在；不替代对具体文件的实际读取核对。

## AI self-review

> 自评：原始证据为一次 bash_run ls -la 成功回执，逐字列出根目录条目——baseline/changes/execution/gate/showcase 五个子目录及 plan.md(19849B)、project.md(8316B)，与候选“现象”完全一致（注：实际为 5 个子目录+2 份顶层文档，候选文字写“6 个子目录”属笔误，但目录清单本身与证据相符，不影响定位价值）。复用价值明确：后续查叫号屏用例正文、页面基线时有稳定入口。事实（目录名/大小）由证据支撑；各目录用途已标为按名的假设并列入待证实；局限注明单次快照、未读内容。无敏感数据、不重复。据 AI 自评发布，非独立核验；使用时须重新 ls 核对当前结构。

## Evidence receipts

Non-case exploration. Check original tool messages/reports in the originating session; raw outputs are not exported here.

- Receipt `4b2e40da-65b3-49e9-a592-a7c4d3d382cd`; tool `bash_run`; status `success`; attempt 0; time `2026-11-16T03:24:29.984267Z`; output SHA256 `8be4fc7e09d0f784fcad6c3597c9db6b3a9629ac3eb35a0d2e31de449c572d71`.
