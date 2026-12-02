# Core 后续改造事项

记录日期：2026-10-27

状态：待实施的改造记录，不代表本次已经修改 core。

## 1. 结论与范围

**当前文件工具（含新增 stat/mkdir/remove/copy）可以通过现有 `core.Tool` 和 `BuilderHook` 接入，不存在必须先修改 core 才能使用的阻塞项。**

本文件记录此前讨论中需要宿主配合的能力，以及它们真正需要改动的位置。区分已确认的后续需求与可选增强，避免把架构完善项误写成当前开发前置条件。

| 编号 | 事项 | 状态与必要性 |
| --- | --- | --- |
| C1 | 会话取消贯通到模型请求、工具循环和具体工具 | 已确认后续实现；要实现真正的会话取消，需要改 core |
| C2 | 工具失败时保留非空结果和部分操作回执 | 建议增强；目前由扩展错误类型兼容，不阻塞使用 |
| C3 | 明确区分项目 workdir 与会话存储目录 | 如需 core 统一提供工作目录，应实施；当前显式构造工具即可 |
| C4 | 工具定义安装失败可观察、可向上传递 | 建议增强；当前正常安装不受影响 |

本次约束仍然有效：

- 返回值先兼容现有 `(string, error)`，不要求立即引入结构化 `ToolResult`。
- 不实现权限流程，不新增工具释放钩子。
- 不实现 LSP 或外部语言服务器。
- 文件操作边界不能突破 workdir。
- 本次只编写文档，不修改 core 或扩展的运行时代码。

当前文件工具的实际接入、行为和限制见 [README](./README.md)。

## 2. 当前接口与事实依据

现有 [Tool 接口](../core/tool_manager.go)：

```go
type Tool interface {
    NameSpace() string
    Execute(action, callId, arguments string, timeout time.Duration) (string, error)
    Functions() ([]ToolDescriptor, error)
}
```

| 位置 | 当前行为 | 后续改造的直接原因 |
| --- | --- | --- |
| [Session.Post / after](../core/session.go) | 没有 context 参数，工具执行后还会继续请求模型；Post 持有会话互斥锁 | 不能从一次用户请求传递取消信号，也不能只改首轮请求而遗漏后续循环 |
| [ModelClient.Run](../core/model.go) | 内部使用 `context.Background()` 发起流式请求，并持有模型互斥锁 | 外部取消无法终止模型流或取消排队等待 |
| [LoopPlugin](../core/loop.go) | 固定传入 30 秒，启动并发工具后通过无缓冲 channel 等待全部结果 | timeout 只是传参；循环本身没有取消通道 |
| [ToolManager.Call](../core/tool_manager.go) | 原样转发 `(result, err)`，没有父 context | 管理器这一层没有丢结果，但不能传递会话取消 |
| [LoopPlugin.OnToolCall](../core/loop.go) | err 非空时把 result 替换成 `"error: " + err.Error()` | 工具同时返回的非空结果会被丢弃 |
| [SessionManager.CreateSession](../core/session_manager.go) | 创建 sessionDir，并把它传给 NewSession | core 内名为 workDir 的路径不应直接推断为用户项目根 |
| [ToolManager.InstallTool](../core/tool_manager.go) | Functions 或 Schema 编码失败时直接跳过，没有返回错误 | 会话可能在缺少部分工具定义的情况下继续运行 |

扩展当前的适配方式：

- [FileTool.Execute](./file_tool.go) 从 Background 派生内部超时，支持本地超时检查，但接收不到会话取消。
- `ToolError.Error()` 包含完整错误和部分操作回执，弥补循环覆盖 result 的行为。
- `NewFileTool(workdir, readOnlyDirs...)` 显式绑定唯一写入根和可选只读目录，所有文件操作通过所选根的 `os.Root` 完成，不依赖 core 的私有 workDir；单参数调用保持原有边界。
- 每次调用自行关闭根目录和文件，不依赖宿主释放钩子。

## 3. C1：贯通会话取消

### 3.1 目标

由请求调用方提供取消信号，并沿以下链路传递：

```text
调用方 context
  -> Session 的当前轮次
     -> ModelClient 的首轮流式请求
     -> 插件处理 / LoopPlugin
        -> ToolManager
           -> 具体工具
     -> 工具结束后的后续模型请求
```

只给 Tool 增加一个 context 参数，或者只取消模型的首轮 HTTP 请求，都不算完成。

### 3.2 建议的兼容迁移方式

保留现有入口，增加上下文版本。以下名称是拟议 API，并非当前已经存在：

```go
func (s *Session) PostContext(
    ctx context.Context, input, modelName string, streaming Streaming,
) (*ModelResponse, error)

func (mc *ModelClient) RunContext(
    ctx context.Context, data *Snapshot, model string, streaming Streaming,
) (*ModelResponse, error)

func (tm *ToolManager) CallContext(
    ctx context.Context, action, callID, arguments string, timeout time.Duration,
) (string, error)

type ToolWithContext interface {
    ExecuteContext(
        ctx context.Context, action, callID, arguments string, timeout time.Duration,
    ) (string, error)
}
```

旧入口可以委托上下文版本并传入 `context.Background()`。ToolManager 优先识别可选的 `ToolWithContext`，旧 Tool 继续兼容，不要求一次性迁移所有实现。

注意：core 已有名为 `ContextTool` 的[上下文管理工具](../core/memory.go)，不要用同名类型定义这个新接口。

### 3.3 必须同时处理的环节

1. **会话和模型的排队等待。** 当前 Session 与 ModelClient 使用 `sync.Mutex`。若声明“等待中的调用也可取消”，串行入口本身必须支持 context；仅在获取锁之后检查 ctx 不足以满足该要求。
2. **后续模型请求。** Session.after 中每一轮都必须使用同一轮次的 context，取消后不再开启新请求。
3. **插件边界。** 当前 Plugin.OnAssistant 没有 context。需要为内置循环提供上下文入口，并由 Session 显式传入；可以采用可选接口保留旧插件兼容。不要在共享 PluginManager 中临时塞入“当前 context”来绕开参数传递。
4. **具体工具。** 文件工具的锁等待、遍历、读取、匹配和提交检查点应继承父 context；如同时迁移 [MCPTool.Execute](../core/mcp.go)，也必须从父 context 派生，而不是重新从 Background 开始。
5. **deadline 合并。** 生效截止时间取父 context、调用 timeout 和工具自身上限中的最早者，子调用不得延长父 deadline。
6. **结果收集。** 当前无缓冲 channel 不能在接收方取消退出后遗留永久阻塞的发送者。应明确结果 channel 容量、完成信号和收尾所有权；取消路径也要覆盖它们。
7. **取消与已提交副作用。** 取消不等于回滚。已完成提交必须留在回执中；进行中的修改必须完成必要收尾，再报告实际 effect，不能统一改写成“没有修改”。
8. **停止语义。** 不能把 Execute 放进 goroutine，再 select 超时就宣称工具已经停止。对不支持 context 的旧工具只能声明尽力兼容，不能保证返回后不会继续执行。

如果后续让 Session.Close 触发取消，发出取消信号不能等待当前 Post 已持有的同一把锁，否则无法唤醒正在运行的调用。这不要求本次实现任何资源释放钩子。

本轮请求取消不应永久污染会话；除非明确关闭会话，后续 Post 应能使用新的 context 正常执行。

### 3.4 错误与副作用规则

- 通过 `errors.Is` 能区分 `context.Canceled` 和 `context.DeadlineExceeded`；工具包装错误也要保留错误链。
- 会话取消后不自动重试副作用工具，尤其不能更换 callID 后重新执行。
- 多文件补丁在取消前可能已经应用部分操作，必须保留 applied、failedOperation、remaining 等事实。
- 对已启动的协作式工具，要明确如何等到停止或完成收尾；不能返回后仍让它们修改 Snapshot。
- 不承诺强制中断任意文件系统调用，也不承诺强制终止不配合的第三方代码。

### 3.5 涉及文件

- [session.go](../core/session.go)：轮次 context、首轮和后续模型调用、取消后的继续策略。
- [model.go](../core/model.go)：模型流 context、等待与返回错误。
- [plugin_manager.go](../core/plugin_manager.go)、[loop.go](../core/loop.go)：上下文插件入口、并发调用与结果收尾。
- [tool_manager.go](../core/tool_manager.go)：CallContext 与新旧工具兼容分派。
- [mcp.go](../core/mcp.go)：如果纳入统一取消范围，迁移具体执行入口。
- [file_tool.go](./file_tool.go)：core 接口到位后补充上下文入口，复用现有执行逻辑。

工具枚举、MCP 建连等初始化阶段是否也支持取消，可在实现时另行确定；不能仅完成调用阶段就宣称整个生命周期均可取消。

## 4. C2：失败时保留结果与部分回执

### 4.1 问题所在

ToolManager.Call 已经保留两个返回值，实际丢失发生在 LoopPlugin.OnToolCall：

```go
result, err := toolManager.Call(...)
if err != nil {
    result = "error: " + err.Error()
}
```

例如返回 `"文件 A 已修改，文件 B 失败"` 和一个非空 error 时，模型只能看到 error，无法知道文件 A 已经改变。

当前文件工具将回执同时写进 result 和 ToolError.Error，因此没有因此阻塞交付，但其它工具不一定采用相同约定。

### 4.2 建议改法

- 先保留 `(string, error)`，不为了这一问题强制引入新的返回类型。
- 在循环中集中处理失败输出：保留失败标识、错误原因和非空 result，而不是无条件覆盖。
- 错误为空时，成功字符串维持原样；错误非空且 result 为空时，保持现有错误输出兼容。
- 不把非空 result 当作成功，也不通过检查正文是否含有某个关键词来猜测状态。
- core 不应导入 extend 或依赖具体的 ToolError 类型；extend 已经依赖 core，反向依赖还会形成循环。
- 错误字符串与结果都包含同一回执时，需要防止不必要的重复包装，但不能为去重而删除不同内容。

**最终错误消息格式需要在实施时确定并同步更新测试。** 若采用新的 JSON envelope，应作为明确的协议变化，而不是假定所有旧工具已经返回 JSON。当前文档不擅自替换既定返回规则。

在 core 的所有执行路径和回归测试都证明回执不会丢失前，保留扩展当前的错误兼容方式。

## 5. C3：区分项目 workdir 与会话存储目录

### 5.1 当前风险

SessionManager 创建的 sessionDir 承载会话数据，并继续传给 Snapshot、ModelClient、ToolManager 和 PluginManager。因此：

- `PluginManager.WorkDir()` 虽然公开，但在该创建链路里返回的是会话存储目录。
- 仅给 ToolManager 增加一个 WorkDir getter，不能解决项目根语义不明确的问题。
- 不能把内部字段改成项目路径而不检查旧用法，内置上下文、日志和快照仍需要原来的存储位置。

### 5.2 建议改法

如果未来希望 core 统一向插件和工具提供项目根：

1. 分开表达 `StorageDir` 与 `WorkspaceDir`，名字仅作建议；前者保存会话数据，后者对应文件工具的 workdir。
2. 在创建和恢复会话时显式传入或恢复项目根绑定，不能偷偷使用进程 cwd。
3. 持久化绑定时说明路径解析规则；恢复时若根不存在或绑定冲突，应显式报错或要求重新绑定，不能退回更宽目录。
4. 向 BuilderHook 或 ToolManager 提供只读项目根信息；保持旧存储目录的用途不变。
5. 即使 core 提供了路径，也仍由文件工具执行 `os.Root` 等实际约束；“提供一个字符串”不是访问隔离。

**当前无需为此修改 core。** 宿主在构造 `NewFileTool(workdir)` 后，通过现有 BuilderHook 注册即可。注册由宿主完成，不应让 core 直接 import extend。

## 6. C4：工具安装错误可观察

### 6.1 当前行为

ToolManager.InstallTool 对以下两类错误直接 continue：

- 工具 Functions 返回错误。
- InputSchema 无法编码为 JSON。

该方法没有错误返回值，NewSession / ResumeSession 无法据此判断工具是否安装完整。

### 6.2 建议改法

- 增加可返回安装错误的路径，并带上 namespace、action、失败阶段和原始 cause。
- 必需工具安装失败时允许宿主终止初始化；可选工具如果继续跳过，也必须有明确的错误通知或标准日志。
- 区分完整安装、部分安装和失败，不能仅凭 Session 非空判断全部工具可用。
- 如保留旧 InstallTool 入口，兼容包装不能继续静默吞错。
- 不趁此修改 AddTool 的覆盖语义、默认工具清单或其它无关行为。

不要求现在大改所有构造函数；先确定错误如何从安装路径到达宿主，再选择兼容入口。该项属于可靠性增强，不是文件工具当前的前置条件。

## 7. 不需要再列为 core 必改项的内容

| 事项 | 结论 |
| --- | --- |
| strict 与副作用标记分离 | ToolDescriptor 已有 `Strict *bool`，扩展已显式设置；不需要再新增相同字段 |
| 结构化 ToolResult / 多媒体返回 | 当前按字符串返回规则兼容，暂不迁移 |
| 权限授权、确认弹窗、权限状态机 | 用户已明确本次不考虑，不列入当前待办 |
| Tool.Close、释放钩子、常驻资源托管 | 用户已明确暂不考虑；文件工具按调用关闭资源 |
| LSP / 外部进程的隔离 | 当前选择纯文本检索，不以改 core 为由重新引入 |
| 文件边界与修改一致性 | 当前由 extend 实现；不能因为 core 将来提供 workdir 就移除真实路径约束 |
| 文件工具注册 | 已有 BuilderHook；当前不需要新增核心注册机制 |

## 8. 实施顺序与验收

建议顺序：优先按后续会话取消计划实施 C1；C2、C3、C4 可独立推进，无需为了其中一项同时重构全部接口。

| 事项 | 最少验收内容 |
| --- | --- |
| C1 模型请求 | 复用 [model_test.go](../core/model_test.go) 的本地 HTTP/SSE fixture，取消后服务器观察到请求取消；不使用真实模型服务 |
| C1 后续轮次 | 在工具执行期间取消，不再发起下一次模型请求；已有首轮和续轮行为保持一致 |
| C1 工具执行 | 等待会话入口、等待修改入口、搜索和补丁提交之间分别覆盖取消；检查 error chain 和实际副作用 |
| C1 并发收尾 | 多个工具乱序结束时仍按调用顺序关联 callID；取消不能留下阻塞发送或丢失已完成回执 |
| C1 旧接口 | 不支持 context 的 Tool/Plugin 仍能运行，其取消限制明确；旧 Post/Run/Call 保持兼容 |
| C2 失败输出 | 覆盖空结果错误、非空部分结果错误、扩展富错误、普通成功；回执和失败标识都能进入工具消息 |
| C3 目录绑定 | 项目与会话目录不同时正确读写项目；恢复不会改绑到会话目录或进程 cwd |
| C3 边界保持 | 路径穿越、外部符号链接、根替换等现有扩展测试继续通过 |
| C4 安装失败 | Functions 错误和不可编码 Schema 均可被宿主观察，且不误报完整安装成功 |
| 已有契约 | Strict 覆盖、副作用描述、callID、timeout 和正常模型流行为不被无意改变 |

相关现有测试位置：[tool_manager_test.go](../core/tool_manager_test.go)、[loop_test.go](../core/loop_test.go)、[session_test.go](../core/session_test.go)、[model_test.go](../core/model_test.go)、[扩展测试](./file_tool_test.go)。

其中现有循环测试断言了失败时仅输出 `error: ...`；C2 实施时要显式更新该断言，而不是把消息变化当作无影响的内部重构。现有工具安装测试也覆盖了跳过不可用定义的行为，C4 需要补充错误可观察性的断言。

未来实施后的建议验证命令：

```bash
go test -mod=readonly ./core ./extend
go test -mod=readonly -race ./core ./extend
go vet -mod=readonly ./core ./extend
```

以上是后续实现的验收要求和命令，不代表本次文档工作已经实现或验证这些新能力。
