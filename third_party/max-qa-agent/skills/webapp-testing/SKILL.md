---
name: webapp-testing
description: 使用宿主配置的 Playwright MCP（playwright_browser_*）对门店/总部 Web 管理后台与扫码点餐 H5 开展功能执行、UI 设计走查、接口往返核对与异常模拟测试。
license: Complete terms in LICENSE.txt
---

# Web 与 H5 自动化测试指南（Playwright MCP）

当测试任务涉及 **Web 管理后台（门店视角 `/branch/...`、总部视角 `/headquarters/...`）**、**扫码点餐 / 报表 H5** 或本地前端页面时加载本技能。

> 若当前轮次工具列表中尚未下发 `playwright_browser_*` 工具，先调用 `tool_load({"family": "web"})` 补发 Web 工具族。

## 1. 基本运行原则

1. **优先使用宿主挂载的 `playwright` MCP 工具（25 个 `browser_*` 动作）**：
   - 不要为了普通页面测试自行安装 Python Playwright、启动离线无头脚本或拉起额外本地进程；直接使用当前会话已连接的 `playwright_browser_*` 工具，确保每一步操作都产生可审计的宿主工具回执（`qa_receipts`）。
   - `skills/webapp-testing/scripts/` 与 `examples/` 下的 Python 脚本仅作本地静态开发自测备选，日常业务沙箱测试不调用。
2. **会话级隔离浏览器（`--isolated`）**：
   - 每个测试会话运行在独立的空白 Chrome 上下文中，不共享本机日常浏览器的 Cookie/登录态；新建或恢复会话后需按目标项目的测试账号登录，核对落点门店无误后再执行用例。
3. **严禁死等 `networkidle`**：
   - 餐饮全球主线与 GPOS 等后台存在轮询、埋点或长连接，等待 `networkidle` 极易无限卡死；导航或点击后统一使用 `playwright_browser_wait_for` 等待明确业务文本/元素出现（或消失），并保持有界超时。

## 2. 核心工具与推荐调用顺序

| 阶段 | 工具名（前缀 `playwright_`） | 标准用法与注意事项 |
| --- | --- | --- |
| **视口初始化** | `browser_resize` | **进入管理后台走查或测试前，先调 `width: 1440, height: 1100`**，防止低代码内层固定高度容器裁掉底部「保存/取消」操作栏导致误判缺失。H5 移动端页面可按需切为 `390×844`。 |
| **页面导航** | `browser_navigate`、`browser_navigate_back`、`browser_tabs` | 切换页面或做整页刷新核验后，先核对实际 URL 与关键门店/标题文本，不凭点击动作成功推断已跳转。 |
| **结构观察** | `browser_snapshot`、`browser_find` | `browser_snapshot` 获取可访问性树与元素 `ref`；页面较大且只需局部定位时优先用 `browser_find`，减少上下文消耗（旧快照中的 `ref` 在页面重绘后不可复用）。 |
| **常规交互** | `browser_click`、`browser_fill_form`、`browser_type`、`browser_select_option`、`browser_press_key`、`browser_hover`、`browser_drag` | 多字段表单优先用 `browser_fill_form` 一次填齐；每次改变业务状态的操作后必须重新观察验证。 |
| **弹窗与上传** | `browser_handle_dialog`、`browser_file_upload` | 点击上传入口后先观察是否生成 `input[type=file]`（含动态创建节点），有则用 `browser_file_upload` 传绝对路径；若弹出自定义 SDK 系统原生文件框且无 `file input`，如实记为沙箱注入阻塞，不编造大小/格式校验通过。 |
| **网络与日志取证** | `browser_network_requests`、`browser_network_request`、`browser_console_messages` | 保存、启用、删除、查询列表时，用 `browser_network_requests` 核对真实业务接口是否发出及响应状态；疑似前端静默拦截时立即查 `browser_console_messages`（MAX 低代码常将校验失败输出在 `message>>>>>>>>>` 日志中）。 |
| **DOM 诊断与异常注入** | `browser_evaluate` | 用于测量 `getBoundingClientRect()`、`elementFromPoint(x, y)` 遮挡检测、内层容器滚动，以及可撤销的 `window.fetch` 失败模拟（刷新页面即恢复，零服务端污染）。 |
| **截图留证** | `browser_take_screenshot` | 保存证据到 `${SESSION_USER_DIR}/browser-artifacts`（或任务指定目录），文件命名带「主题-版本-时间」。注意宿主配置 `--image-responses omit` 时回执不含图片字节，不得声称已肉眼审阅截图内容，视觉/样式核验须结合 `browser_snapshot` 与 `browser_evaluate` 计算样式。 |

## 3. MAX 低代码（React `max-render-*`）必守防坑规范

1. **判「保存/修改已生效」必须整页刷新回读（铁律）**：
   - 低代码页面退出编辑再进入，极可能读到前端 React state 内存缓存假象（曾因此把未落库的 P0 缺陷误判为通过）。
   - 任何配置保存结论，必须重新 `browser_navigate` 刷新当前 URL（或重登）并结合 `browser_network_requests` 确认数据来自服务端最新返回。
2. **判「没有某按钮/字段」前必须查内层滚动**：
   - 首屏快照未见目标按钮时，先用 `browser_evaluate` 检查页面内 `overflow: auto/scroll` 的内层容器（如 `.max-render-column`、抽屉或弹窗内容区）并滚到底部重新 `browser_snapshot`，严禁仅凭首屏静态快照断言功能缺失。
3. **1 秒内捕抓瞬时提示与内联红字**：
   - 顶部成功/错误 Toast 通常 1–2 秒即自动消失；触发保存或非法输入后立即快照并同步检查表单项下方的内联红字与 `browser_console_messages`。
4. **点击无反应的受控诊断与强制披露**：
   - 若常规 `browser_click` 连续 2 次无反应且无网络请求发出：
     1. 先用 `browser_evaluate` 检查目标中心坐标 `document.elementFromPoint(cx, cy)` 是否被顶部导航栏、语言下拉浮层或悬浮球遮挡；
     2. 排除遮挡后，若确属 MAX 低代码受控组件（带稳定 `data-debugcode`）未响应常规点击，允许仅做一次 `__reactProps` 诊断触发验证下游逻辑；
     3. **必须在结果报告中如实披露**：“常规用户路径点击无响应（本身作为交互问题证据记录），后续步骤系通过 `__reactProps` 诊断绕过测得”，严禁隐瞒交互失效直接报用例通过。
5. **可撤销的接口失败模拟（测异常提示类用例）**：
   - 需要验证“保存失败/网络异常是否有错误提示”时，用 `browser_evaluate` 临时拦截目标接口 `window.fetch` 返回 `Promise.reject(new TypeError('Failed to fetch'))`，触发操作后**先回读服务端确认确实未写成功**，再核对页面错误提示；测完立即刷新页面恢复原始 `fetch`。
6. **测试收尾恢复现场**：
   - 在共用沙箱门店（如 `test0716`、`teststore0227！`）临时修改的启用模板、语言、营业设置或测试数据，收尾前必须恢复原状并刷新回读确认。
