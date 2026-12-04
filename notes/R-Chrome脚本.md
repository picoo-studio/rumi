---
priority: 29
entry: true
summary: 用 AppleScript 控制 Chrome 的写法
date: 2026-12-02
---
# 用 AppleScript 操作 Chrome（macOS）

执行方式：`osascript -e '...'` 或 `osascript file.scpt`；多行用 heredoc：`osascript <<'EOS' ... EOS`。
应用名：`Google Chrome`（Chromium 系用 `Chromium`、`Microsoft Edge`，字典基本一致）。

## 权限（只配一次）
1. 首次调用会弹「想控制 Google Chrome」，到 系统设置 → 隐私与安全性 → 自动化，允许运行脚本的 App（Terminal / rumi）。
2. 要在页面里执行 JS：Chrome 菜单 查看 → 开发者 → **允许 Apple 事件中的 JavaScript**。没开会报错 "Executing JavaScript through AppleScript is turned off"。

## 读（只读，安全）
```applescript
tell application "Google Chrome"
  -- 当前标签
  set t to active tab of front window
  return (title of t) & linefeed & (URL of t)
end tell
```
列出所有窗口与标签：
```applescript
tell application "Google Chrome"
  set out to ""
  repeat with w in windows
    set i to 0
    repeat with t in tabs of w
      set i to i + 1
      set out to out & (id of w) & ":" & i & " " & (title of t) & " | " & (URL of t) & linefeed
    end repeat
  end repeat
  return out
end tell
```
读页面文本 / 选中内容（需开 JS 权限）：
```applescript
tell application "Google Chrome"
  return execute (active tab of front window) javascript "document.body.innerText"
end tell
```

## 写（会改变浏览器状态，先确认再做）
```applescript
tell application "Google Chrome"
  activate
  open location "https://example.com"                       -- 新开（在当前窗口新标签）
  set URL of active tab of front window to "https://example.com"  -- 当前标签跳转
  make new tab at end of tabs of front window with properties {URL:"https://example.com"}
  make new window                                            -- 新窗口
  set active tab index of front window to 2                  -- 切到第 2 个标签
  reload active tab of front window
  close active tab of front window
end tell
```
在页面里点击 / 填表（需开 JS 权限）：
```applescript
tell application "Google Chrome"
  tell active tab of front window
    execute javascript "document.querySelector('#q').value='rumi'; document.querySelector('form').submit()"
  end tell
end tell
```
注意：`execute` 的返回值只有字符串/数字；复杂结果用 `JSON.stringify(...)`。

## 在 shell / rumi 里调用
```sh
osascript -e 'tell application "Google Chrome" to return URL of active tab of front window'
```
含引号的 JS 放进单独文件，用 `osascript -e "$(cat script.scpt)"` 或 `osascript script.scpt`，避免 shell 转义。

## 限制
- 不能点 Chrome 自身界面（地址栏、扩展、权限弹窗）；那要用 System Events 的 UI 脚本，需要「辅助功能」权限，脆弱。
- 无头 / 多 Profile：AppleScript 只控制当前正在运行的那个 Chrome 进程；Profile 用 `windows` 区分，没有 profile 属性。
- 需要读到登录后的页面、截图、网络请求时，AppleScript 不够，改用 Chrome DevTools Protocol（`--remote-debugging-port=9222`）。
- 不要往交互式页面里自动提交付款 / 发送类操作，除非用户明确要求。
