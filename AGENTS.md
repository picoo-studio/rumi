# Rumi Agent 工作指引

本文件只写**做事规则**。模块职责、机制、当前代码量、必留功能清单等**事实**记录在 `docs/ARCHITECTURE.md`，两边不重复；需要事实时去查它，不要在此复述。

每轮流程：先读架构 → 判断落点 → 在 `.worktrees` 里开分支 → 改代码 → 验证 → 按 §6 演进版本号（与改动同批）→ 合入 `main` → 清理 worktree → 推送 `main` 与 `v<版本>` tag 到 `origin/main`（没推到远端不算结束）。

## 1. 先读架构
- 必读 `docs/ARCHITECTURE.md`（`docs/archive/` 是旧版多设备 Hub 归档，不要按旧架构设计）。
- 改动前先确认它落在哪个模块、是否跨越模块边界，写代码前先说出这个判断，不凭印象改架构。
- 增删模块或调整结构时，同步更新 `docs/ARCHITECTURE.md` 的模块表与行数。
- **界面/TUI 改动先对口径**：动手前先给 ASCII 草图（目标形状）＋ 1–2 个待确认细节（间距、对齐、占位、出现条件等），等用户点头再改代码。
- **改条文／提示词（`src/preamble*.md`、AGENTS.md、README）＝原地改写**：把新规矩融进原句，让整段读下来本来就是这样；**不在末尾追加一段记账式补丁**（01-02 用户定：要从原地修改，不是记账）。

## 2. 代码只在 `.worktrees` 里改
- 主仓根目录是干净 `main`，**不直接在主仓改代码**；每个任务在 `.worktrees/<id>` 建独立 worktree + 独立分支（`.worktrees` 已在 `.gitignore` 里，不要提交进去）。
- 分支命名：开发用 `task/<id>`，流转/集成用 `merge/<id>-<名字>` 或 `integrate/<id>`。
- 合入 `main` 保持线性历史：先在 worktree 内 `git rebase main` 并在最新基线上通过验证，再 `--ff-only` 合入，不用 merge 提交。
- **合入后立即清理**：`git worktree remove .worktrees/<id>` + `git branch -d <分支>`；`git worktree list` 应只剩主仓与在办任务。未合入的改动不许留在 `.worktrees` 里当长期存货，确认已失效的残留用 `git worktree prune` 收掉。

## 3. 依赖与 MCP 约定
- 以 `Cargo.toml` 锁定的 `rig` / `rmcp` 版本为准，直接查 `~/.cargo/registry/src/*/rig-*/` 的 README 与源码签名；网上文档可能停在旧版本（如 `rig 0.44` 的 `McpTool::from_mcp_server`），不凭记忆写 API。
- 优先复用 Rig 官方能力，不重复造轮子：MCP 客户端走 `rig` + `rmcp` 官方 transport，不手写 JSON-RPC / `std::process::Command` 协议层；本地工具复用 `rig-tools`。具体接法见 `docs/ARCHITECTURE.md`。

## 4. 硬门槛：性能与规模
- **性能最优是必达规则，不是加分项**：新增/改动路径要能说清复杂度、IO 次数与分配次数；拿不出说法就不能写。性能退化等同缺陷，先修再提交。底线清单见 `docs/ARCHITECTURE.md`「性能底线」。
- 要拿性能换功能时，先给实测或量级对比并说明代价，用户明确同意后才可妥协，不得以"功能优先"或"代码更少"自行放过。
- **方案取舍优先级**（性能已单列硬门槛，不在本序列内）：架构完整（不破模块边界、不留半成品语义）→ 架构极简（不引入新抽象层）→ 代码最少。
- **代码量与其上限见 `docs/ARCHITECTURE.md`「约束」**；同时遵守以下 3 条防压行护栏：
  1. **先统一排版再量非测试行数**：禁止靠「把多行压成一行」腾预算；`#[cfg(test)]` 单测代码**不计入行数预算**（鼓励补测）。排版**沿用仓库既有紧凑风格**：`rustfmt.toml` 里的 `single_line_if_else_max_width` / `single_line_let_else_max_width` 是 nightly-only 选项，在 stable 上被忽略，故 `cargo fmt --check` 于基线即红，**不要跑 `cargo fmt`**（会整体重排十几个文件、覆盖既定风格）；新代码照抄邻近既有写法即可。
  2. **按职责分层控体量**：核心骨架（`main.rs` + `agent.rs` + `app.rs` + `mod.rs` + `history.rs`）合计软上限 **≤ 1,000 行**；单文件超过 **~500 行**时，继续加功能前先评估抽重复或拆分（非测试总量仍受 `docs/ARCHITECTURE.md` 上限约束）。
  3. **复杂度红线**：`Cargo.toml` 新增依赖必须说明为何无法复用现有 `rig` / `std`；**rumi TUI 的能力一律由 rumi 自己实现**（输入/粘贴、剪贴板、跨设备会话、链接打开、显示与交互等），不靠外挂脚本、`~/.rumi/bin` 钩子或外部常驻进程；为这些能力在内核里起的、随进程生命周期存在的轻量线程/轮询（如 land 期的 Cmd+V 检测）不算「塞常驻监听」；`scripts/` 只留纯一次性运维胶水（如 `tmux.conf`）；新增路径时同步删掉旧路，不叠兼容层。

## 5. 验证
- 构建缓存共享：靠各机环境变量 `export CARGO_TARGET_DIR=$HOME/Documents/GitHub/rumi/target`（写进 shell rc），**仓库内 `.cargo/config.toml` 不写机器绝对路径**（换机即编译失败，cargo 也不展开 `~`）；设了变量则 worktree 直接复用主仓依赖产物（不再各自冷编译）；多 worktree 同时构建会在 cargo 文件锁上排队。
- 每次改动后在 worktree 内跑 `scripts/gate.sh`（内即 `cargo test` 全过 + `cargo clippy --all-targets` 不新增 warning，基线 14，`CLIPPY_MAX_WARN` 可盖）+ 核对非测试代码行数（排除 `#[cfg(test)]` 段，确认未超上限且未靠压行凑预算）；版本号已按 §6 bump 且 `Cargo.lock` 跟着改。
- 合入后收尾：`git worktree list` 无残留、`git branch` 只剩 `main` 与在办任务分支；`git push origin main`，确认 `origin/main` 已含该提交（`git rev-list --count origin/main..main` 为 0）才算做完；同一轮按 §6 打 tag 并推上去。

## 6. 版本号（semver，每轮自动演进）
- **唯一事实源**：`Cargo.toml` 的 `version`（`rumi --version`、preamble、TUI 底栏 `vX.Y.Z` 都读 `env!("CARGO_PKG_VERSION")`；短 sha 只编给 `update.rs` 比更新，不外显）；文档与源码里不写死当前版本号（例示可以），**测试里的版本断言一律用 `env!CARGO_PKG_VERSION` 拼**，不许写 `v0.4.0` 这种硬字。
- **不用等用户提，每轮自动 bump 一位**（本轮多条改动取**最高**级别）：
  - `patch`（Z+1）：修缺陷（`fix(...)`）、纯文档/文案/间距/颜色微调、内部重构与性能优化、纪律/流程/注释本身——对外行为不变。
  - `minor`（Y+1、Z 归零）：新增或改变用户可见能力（`feat(...)`：新命令、新交互、底栏/面板新项、执行器新能力），以及 **0.y.z 阶段的口径/格式不兼容变更**（历史文件字段、`--trace` 契约、CLI 参数语义）。
  - `major`（X+1、Y/Z 归零）：**1.0.0 之后**的对外不兼容破坏；0.y.z 阶段一律落成 minor。
- **同批提交**：bump 写进本轮改动的同一条提交（改 `Cargo.toml`，`Cargo.lock` 随之更新），不单提 release 提交、不为此另开 worktree；同一轮里反复试验不重复 bump，回滚则版本号也回退。
- **打 tag**：合入推送后 `git tag vX.Y.Z <合入提交> && git push origin vX.Y.Z`，tag 就是发布点（`rumi update` 跟的是 `origin/main`，不看 tag）；`git tag --points-at origin/main` 应能看到本轮版本。
- 版本号变动会改变底栏与 `rumi --version` 的输出，也会让 `↑` 更新提示因为 sha 不同而亮起——这是预期，不是 bug。
