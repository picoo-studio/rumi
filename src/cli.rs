use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, bail};
use rig_agent::agent::Agent;
use rig_core::message::CallId;
use tokio::sync::mpsc;

use crate::turn::{self, AgentMsg, StatsHandle};

pub(crate) const RUN_HELP: &str = "用法: rumi run --headless [--cwd <目录>] [--trace <文件>] -- <消息>";
pub(crate) const SEND_HELP: &str = "用法: rumi send --session <会话 ID> -- <消息>";

fn split_prompt<'a>(args: &'a [String], usage: &str) -> anyhow::Result<(&'a [String], &'a str)> {
    let (opts, prompt) = args.split_at(args.iter().position(|v| v == "--").context(usage.to_string())?);
    match prompt {
        [_, msg] if !msg.trim().is_empty() => Ok((opts, msg)),
        _ => bail!("{usage}（消息须为一个非空参数）"),
    }
}

/// 选项顺序无关；`--headless` 必给，`--cwd` 定工作目录，`--trace` 把这一轮的耗时与 token 落成一份 JSON。
pub(crate) fn run_args(args: &[String]) -> anyhow::Result<(PathBuf, Option<PathBuf>, &str)> {
    let (opts, prompt) = split_prompt(args, RUN_HELP)?;
    let (mut headless, mut cwd, mut trace) = (false, None, None);
    let mut it = opts.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--headless" => headless = true,
            "--cwd" => cwd = Some(PathBuf::from(it.next().context(RUN_HELP)?)),
            "--trace" => trace = Some(PathBuf::from(it.next().context(RUN_HELP)?)),
            _ => bail!(RUN_HELP),
        }
    }
    anyhow::ensure!(headless, "{RUN_HELP}");
    let cwd = cwd.unwrap_or(std::env::current_dir()?);
    let cwd = cwd.canonicalize().with_context(|| format!("找不到工作目录：{}", cwd.display()))?;
    anyhow::ensure!(cwd.is_dir(), "工作路径不是目录：{}", cwd.display());
    Ok((cwd, trace, prompt))
}

pub(crate) fn send(args: &[String]) -> anyhow::Result<()> {
    let (opts, prompt) = split_prompt(args, SEND_HELP)?;
    let [flag, id] = opts else { bail!("{SEND_HELP}") };
    anyhow::ensure!(flag == "--session", "{SEND_HELP}");
    crate::inbox::send(id, prompt)?;
    println!("已入队：{id}（不代表执行完成）");
    Ok(())
}

/// 一轮 headless 的观测值：首字、答复字数、重试次数、每个工具的耗时与成败。模型侧的调用数与 token 在 [`StatsHandle`]。
#[derive(Default)]
struct Trace {
    ttfb_ms: Option<u64>,
    output_chars: usize,
    retried: usize,
    /// 已结束的工具：名字、耗时、是否报错。
    tools: Vec<(String, u64, bool)>,
    /// 已开始未结束的工具：call id、名字、起始时刻。
    open: Vec<(CallId, String, Instant)>,
}

impl Trace {
    /// 只认终态两类事件；别的就地记下或忽略，返回 `Some` 表示这一轮有结果了。
    fn on_event(&mut self, event: AgentMsg, started: Instant) -> Option<Result<String, String>> {
        match event {
            AgentMsg::TextDelta(delta) => {
                self.ttfb_ms.get_or_insert(started.elapsed().as_millis() as u64);
                self.output_chars += delta.chars().count();
            }
            AgentMsg::ToolStart(call) => self.open.push((call.id, call.function.name.to_string(), Instant::now())),
            AgentMsg::ToolDone(result) => {
                let (name, ms) = match self.open.iter().position(|(id, ..)| id == &result.call).map(|i| self.open.remove(i)) {
                    Some((_, name, at)) => (name, at.elapsed().as_millis() as u64),
                    None => (result.name.to_string(), 0),
                };
                self.tools.push((name, ms, result.is_error));
            }
            AgentMsg::Retried => self.retried += 1,
            AgentMsg::Finished { output, .. } => return Some(Ok(output)),
            AgentMsg::Failed(err) => return Some(Err(err)),
            _ => {}
        }
        None
    }
}

pub(crate) async fn headless(agent: &Agent, prompt: &str, model: &str, trace: Option<&Path>, stats: &StatsHandle) -> anyhow::Result<()> {
    let started = Instant::now();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let work = async move { turn::run(agent, prompt.into(), Vec::new(), &tx).await };
    let mut seen = Trace::default();
    let result = async {
        while let Some(event) = rx.recv().await {
            if let Some(done) = seen.on_event(event, started) {
                return done;
            }
        }
        Err("运行结束，但未收到最终回执".to_string())
    };
    let (_, result) = tokio::join!(work, result);
    if let Some(path) = trace {
        write_trace(path, &seen, model, prompt, started, &result, stats)?;
    }
    match result {
        Ok(output) => {
            writeln!(io::stdout().lock(), "{output}")?;
            Ok(())
        }
        Err(err) => bail!("{err}"),
    }
}

/// `--trace` 的内容：`wall_ms` 是端到端，`model_ms`/`calls` 是模型自己的耗时与次数，`prefix_tokens` 是提交的历史估算。
/// 失败也写，`ok`/`error` 随之变化——量性能不能只量成功的那一半。
fn write_trace(path: &Path, seen: &Trace, model: &str, prompt: &str, started: Instant, result: &Result<String, String>, stats: &StatsHandle) -> anyhow::Result<()> {
    let s = stats.lock().unwrap_or_else(|e| e.into_inner());
    let tools: Vec<serde_json::Value> = seen.tools.iter().map(|(name, ms, err)| serde_json::json!({ "name": name, "ms": ms, "error": err })).collect();
    let doc = serde_json::json!({
        "model": model,
        "ok": result.is_ok(),
        "error": result.as_ref().err(),
        "prompt_chars": prompt.chars().count(),
        "wall_ms": started.elapsed().as_millis() as u64,
        "ttfb_ms": seen.ttfb_ms,
        "calls": s.calls,
        "model_ms": s.model_ms,
        "clipped_calls": s.clipped_calls,
        "prefix_tokens": s.prefix_tokens,
        "input_tokens": s.input_tokens,
        "output_tokens": s.output_tokens,
        "output_chars": seen.output_chars,
        "retried": seen.retried,
        "tools": tools,
    });
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("创建 trace 目录失败：{}", parent.display()))?;
    }
    std::fs::write(path, format!("{doc}\n")).with_context(|| format!("写 trace 失败：{}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_explicit_workspace_and_preserves_a_single_multiline_prompt() {
        let args = ["--headless", "--cwd", ".", "--", "查状态\n仅只读"].map(str::to_owned);
        let (cwd, trace, prompt) = run_args(&args).unwrap();
        assert_eq!(cwd, std::env::current_dir().unwrap().canonicalize().unwrap());
        assert_eq!(prompt, "查状态\n仅只读");
        assert!(trace.is_none());
        assert!(run_args(&args[..4]).is_err());
        assert!(run_args(&["--headless".into(), "--".into(), "  ".into()]).is_err());
    }

    #[test]
    fn parses_trace_in_any_position_and_rejects_unknown_flags() {
        let args = ["--trace", "/tmp/t.json", "--headless", "--cwd", ".", "--", "hi"].map(str::to_owned);
        let (_, trace, prompt) = run_args(&args).unwrap();
        assert_eq!(trace, Some(PathBuf::from("/tmp/t.json")));
        assert_eq!(prompt, "hi");
        let missing = ["--cwd", ".", "--", "hi"].map(str::to_owned);
        assert!(run_args(&missing).is_err(), "缺少 --headless 须报错");
        assert!(run_args(&["--headless", "--nope", "--", "hi"].map(str::to_owned)).is_err());
        assert!(run_args(&["--headless", "--trace"].map(str::to_owned)).is_err(), "选项缺值须报错");
    }

    #[test]
    fn trace_records_tool_duration_and_retry() {
        use rig_core::message::{AssistantContent, ToolCall, ToolFunction, ToolName, ToolResult};
        let call = |id: &str, name: &str| {
            AssistantContent::ToolCall(ToolCall {
                id: CallId::from_wire(id),
                function: ToolFunction { name: ToolName::new(name).unwrap(), arguments: Default::default(), invalid_arguments: None },
                native: None,
            })
        };
        let (AssistantContent::ToolCall(a), AssistantContent::ToolCall(b)) = (call("c1", "shell"), call("c2", "read")) else { unreachable!() };
        let result = |c: &ToolCall, is_error: bool| ToolResult { call: c.id.clone(), name: c.function.name.clone(), content: Default::default(), is_error };
        let mut seen = Trace::default();
        let started = Instant::now();
        assert!(seen.on_event(AgentMsg::Retried, started).is_none());
        assert!(seen.on_event(AgentMsg::ToolStart(a.clone()), started).is_none());
        assert!(seen.on_event(AgentMsg::ToolStart(b.clone()), started).is_none());
        assert!(seen.on_event(AgentMsg::ToolDone(result(&a, false)), started).is_none());
        assert!(seen.on_event(AgentMsg::ToolDone(result(&b, true)), started).is_none());
        assert!(seen.on_event(AgentMsg::TextDelta("好".into()), started).is_none());
        let done = seen.on_event(AgentMsg::Finished { output: "好".into(), messages: Vec::new() }, started).unwrap();
        assert_eq!(done.unwrap(), "好");
        assert_eq!(seen.retried, 1);
        assert_eq!(seen.output_chars, 1);
        assert!(seen.ttfb_ms.is_some(), "收到正文后才记首字");
        assert!(seen.open.is_empty());
        assert_eq!(seen.tools.iter().map(|(n, _, e)| (n.as_str(), *e)).collect::<Vec<_>>(), [("shell", false), ("read", true)]);
    }
}
