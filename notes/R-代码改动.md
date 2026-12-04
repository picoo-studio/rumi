---
priority: 38
entry: true
summary: 代码改动的 worktree 与落地门禁
date: 2026-12-02
---
# R-code-workflow

适用：任何改动 Rumi 代码的任务。取代旧边界「不改本仓库代码、不建分支/worktree」。

1. **一任务一 worktree。** `git worktree add ../rumi-worktrees/<task> -b <type>/<slug> main`（或平台 `prepare_task_worktree`），全程在该 worktree 内改，各会话互不争抢。主 checkout 只做 `git pull --ff-only`、编译、跑 rumi；不在主 checkout 改代码、merge、rebase、stash。主 checkout 出现未提交改动（可能是别的会话留下的）就是被占用：只读并汇报，不 checkout/stash/merge。平台侧门禁（`7c03715`，`src/client/runner.rs`）已硬性收口：**有 task id 的 edit job 一律进该任务 worktree，含对话任务；只有缺 task id 才落主 checkout**。
2. **落地只在 worktree 内。** `rumi worktree land`（`src/repo_policy.rs::land`）：要求当前是 linked worktree 且工作区干净 → fetch → rebase 到 origin/main（冲突自动 abort）→ `git push origin HEAD:main`。主 checkout 不做 merge。手工作业同理。代价案例：2026-12-02 两个会话抢主 checkout 做 merge，`status.rs` UU 冲突连标记进 main，卡死不能结案。
3. **按范围跑测。** 只跑改动涉及的点，接口或类型有变才补跑下游模块；不跑全量 `cargo test`——陈旧断言会淹没本次结果。`cargo fmt --check` 同理只对本轮改的文件跑。
   - **编译不许吃满全机**（2026-12-04 用户反馈：一次 rustc 把 Mac Studio 按死，其它事全停）。仓库根 `.cargo/config.toml` 已钉 `build.jobs = 4`（14 逻辑核），`land-check.py` 再套 `nice -n 10`；手跑一律走 `scripts/land-check.py`，不直接 `cargo build`。临时提速才用 `CARGO_BUILD_JOBS=8`，且只在用户点头的空档。
   - 会话 lane 里不做长编译：一次全量 build 约 50s（`-j4`），会话轮次里跑会占住唯一会话槽；编译要么并进已有 worktree 的一次落地，要么等空档。
4. **push main 才算结束。** 本地 commit 不算完成；`scripts/land-check.py` 末行给落地命令，落地后 `rev-list --count origin/main..HEAD` 应为 0。
5. **提交前体检，别盲加。** 不用 `git add -A`，只加本轮动过的文件；编译、`diff --check`、冲突标记、落后计数四项由 `scripts/land-check.py` 查（2026-12-02 `7525e64` 把冲突原文连 `-A` 提交进 main，编译门才拦住）。
6. **工具路径别用错。** `read`/`write`/`edit`/`search`/`list` 只作用主 checkout；改 worktree 里的文件必须走 `shell`（`cwd` 指向 worktree），否则改动会写进主 checkout——实战踩过，改完再从主 checkout 拷进 worktree 并 `git checkout --` 复原。
7. **核对基线先分清工作区与 origin/main。** 主 checkout 可能落后 `origin/main`（2026-12-03：工作区 HEAD `c3eece3`，`origin/main` 已 `af59c0d` 未拉）；hub 二进制跟工作区 HEAD 走，行号按哪份算要写明。同一 HEAD 连跑 `cargo test --lib` 会因并发争用首跑红、重跑绿，报数必须注明连跑次数与红项名，别把偶发当回归。
8. **性能类先量后改。** 只读扫代码得出的判断会被实测推翻，写卡只标「可疑点 + file:line」，不写结论。
   - 先算量级：单条大小 × 条数 vs 上限（实例 300 × 1.85 KB = 543 KB，`MAX_FRAME` 16 MB，需约 8000 条才触发）；顺序固定 fixture → 基线 → profile → 只改热点。
   - 渲染类用 release 复核（debug 慢 5-10 倍）；缓存护栏按字节预算设，不按条数——条数过界后逐帧全 miss，比不缓存更慢。
   - 结论改错落笔记（`rumi_task.update` 无 text 参数，卡上错结论改不掉）。

9. **两套生效路径别混。** `R-` 是运行期数据，改完当轮生效；`src/`、`crates/`、`agents/`（`include_str!`）是编译期，改完必须重编并重启 hub/tui 才生效。落地后跑 `scripts/deploy-check.py`：它报「二进制停在哪个提交、落后几个、其中几个要重编、在跑的 hub 是不是这个二进制（build 戳 mtime_ms+size）」。只改了不参与构建的文件就不必重编；戳不一致就是 hub 还在跑被覆盖前的旧二进制。

自检：`scripts/land-check.py --test <过滤串>` 一次给全（worktree 归属、分支、脏文件、`diff --check`、冲突标记、领先/落后、`cargo build`、定向测试），它拦的每一项就是一条判据，不另抄。
- 收尾 `rumi worktree prune --apply`；报完成时列改动文件、跑过的测试、commit 短 hash；性能类加量级算式与 release／debug 各一条耗时。

细节与候选改法见 `Archive-界面-TUI大任务量卡顿-2026-12-02`。