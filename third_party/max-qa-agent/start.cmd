@echo off
setlocal
cd /d "%~dp0"

where go >nul 2>nul
if errorlevel 1 (
  echo [MAX QA Agent] 未检测到 Go 环境，请先安装 Go 1.26.8+ ^(https://go.dev/dl/^) 并加入系统 PATH。
  pause
  exit /b 1
)

echo 正在启动 MAX QA Agent 工作台（首次运行将在浏览器自动弹出一键初始化配置向导）...
go run ./cmd -config config.json -open
if errorlevel 1 pause
