# Agent Duty 走 git 的最小增量

## 目的
- 让 `agents/*.md` 作为 agent duty 的权威来源。
- 本机可没有本地 duty 文件时，先从 git 仓库恢复，再按名字派发。
- 不自动 clone 业务仓，不写 token/路径，不 push main。

## 设计
- `Duty` 与 `Place` 分离：职责正文来自 git 仓库，工作目录/上下文仍存在于本地 mount 配置。
- `git pull --ff-only` 只在真实 git 仓库上尝试；没有上游时视为本地权威源，不抛错。
- `rumi agent publish NAME` 只做本地 `git add/commit`，不推送远端。
- `hub` 解析 runner 前，先触发 `duty()` 的恢复逻辑，确保缺失职责能先补齐再路由。
- `paired()` 只检查已有的本地职责文件，不拉取或回填；挂载配对不会因启动目录里的权威源而改变本地文件。`duty()` 仍优先读本地，缺失时再恢复。

## 验收
- A：文档说明权威源、Duty/Place 分离和本地发布策略。
- B：删除 `agents/*.md` 后，`pull`/`duty()` 可恢复该文件。
- C：没有 duty 但名字已挂载时，派发前会先补填 duty，再 resolve runner。
- D：`cargo check` 与针对性测试通过；提交说明中文、保留当前工作树范围。
- E：配对检查不创建职责文件；显式恢复后才配对成功。不可用目标回归使用没有权威源的独立角色，不把可自动恢复的默认职责当成不可用。
