//! 后台作业：`shell` 的 `background: true` 起的命令留在本进程里跑，模型用 `job_output` 查、`job_kill` 停。
//! 底栏只看运行中的数量（不另做面板，详情由模型转述）。

use std::collections::HashMap;
use std::process::Stdio;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_core::completion::ToolAnnotations;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::oneshot;

/// 单个作业保留的输出上限（字节，只留最新的这一段）。
const MAX_OUTPUT: usize = 64 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Jobs { inner: Arc<Mutex<State>> }

#[derive(Default)]
struct State { next: u64, jobs: HashMap<String, Job>, finished: Vec<JobInfo> }

struct Job {
    command: String,
    status: String,
    started: Instant,
    output: Arc<Mutex<Vec<u8>>>,
    kill: Option<oneshot::Sender<()>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobInfo {
    pub(crate) id: String,
    pub(crate) command: String,
    pub(crate) status: String,
    pub(crate) running: bool,
    pub(crate) elapsed_secs: u64,
    pub(crate) tail: String,
}

impl Job {
    fn running(&self) -> bool { self.kill.is_some() }
}

impl Jobs {
    pub(crate) fn new() -> Self { Self::default() }

    /// 正在跑的作业数（底栏徽标用）。
    pub(crate) fn running(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).jobs.values().filter(|j| j.running()).count()
    }

    /// 起一个后台命令；返回作业号（`p1`、`p2`…）。进程放独立进程组，停时整组收掉。
    pub(crate) fn start(&self, command: &str, cwd: &std::path::Path) -> String {
        let (id, output, kill_rx) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.next += 1;
            let id = format!("p{}", st.next);
            let output = Arc::new(Mutex::new(Vec::new()));
            let (kill_tx, kill_rx) = oneshot::channel();
            st.jobs.insert(id.clone(), Job {
                command: command.to_string(), status: "running".to_string(),
                started: Instant::now(),
                output: output.clone(), kill: Some(kill_tx),
            });
            // 超过 100 个时丢掉最早结束的，别让表无限长。
            if st.jobs.len() > 100
                && let Some(old) = st.jobs.iter().find(|(_, j)| !j.running()).map(|(k, _)| k.clone())
            {
                st.jobs.remove(&old);
            }
            (id, output, kill_rx)
        };
        let jobs = self.clone();
        let id2 = id.clone();
        let cmd = command.to_string();
        let dir = cwd.to_path_buf();
        tokio::spawn(async move {
            let mut child = match Command::new("sh").arg("-c").arg(&cmd).current_dir(&dir)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .process_group(0).kill_on_drop(false).spawn() {
                Ok(c) => c,
                Err(e) => { jobs.finish(&id2, format!("failed: {e}")); return; }
            };
            let pid = child.id().unwrap_or(0);
            let out = child.stdout.take();
            let err = child.stderr.take();
            let r1 = tokio::spawn(pump(out, output.clone()));
            let r2 = tokio::spawn(pump(err, output.clone()));
            let mut kill_rx = kill_rx;
            let status = tokio::select! {
                res = child.wait() => match res { Ok(st) => format!("exited: {}", st.code().map_or_else(|| "signal".to_string(), |c| c.to_string())), Err(e) => format!("failed: {e}") },
                _ = &mut kill_rx => {
                    if pid > 0 { let _ = Command::new("/bin/kill").arg("-TERM").arg(format!("-{pid}")).status().await; }
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                    if child.try_wait().ok().flatten().is_none() { let _ = child.kill().await; }
                    let _ = child.wait().await;
                    "killed".to_string()
                }
            };
            let _ = r1.await;
            let _ = r2.await;
            jobs.finish(&id2, status);
        });
        id
    }

    /// 起一个异步后台任务（如后台 subagent）：与 shell 后台作业共用编号、面板和结束提醒。
    pub(crate) fn spawn_task<F, Fut>(&self, label: &str, f: F) -> String
    where
        F: FnOnce(Arc<Mutex<Vec<u8>>>) -> Fut + Send + 'static,
        Fut: Future<Output = String> + Send + 'static,
    {
        let (id, output, kill_rx) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.next += 1;
            let id = format!("p{}", st.next);
            let output = Arc::new(Mutex::new(Vec::new()));
            let (kill_tx, kill_rx) = oneshot::channel();
            st.jobs.insert(id.clone(), Job {
                command: label.to_string(), status: "running".to_string(),
                started: Instant::now(), output: output.clone(), kill: Some(kill_tx),
            });
            if st.jobs.len() > 100
                && let Some(old) = st.jobs.iter().find(|(_, j)| !j.running()).map(|(k, _)| k.clone())
            {
                st.jobs.remove(&old);
            }
            (id, output, kill_rx)
        };
        let jobs = self.clone();
        let id2 = id.clone();
        tokio::spawn(async move {
            let mut kill_rx = kill_rx;
            let status = tokio::select! {
                st = f(output) => st,
                _ = &mut kill_rx => "killed".to_string(),
            };
            jobs.finish(&id2, status);
        });
        id
    }

    fn finish(&self, id: &str, status: String) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let info = if let Some(job) = st.jobs.get_mut(id) {
            job.status = status;
            job.kill = None;
            let cmd = job.command.lines().next().unwrap_or("").chars().take(60).collect();
            let bytes = job.output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let text = String::from_utf8_lossy(&bytes);
            let tail = tail_text(text.trim(), 800);
            Some(JobInfo {
                id: id.to_string(), command: cmd, status: job.status.clone(),
                running: false, elapsed_secs: job.started.elapsed().as_secs(), tail,
            })
        } else { None };
        if let Some(info) = info { st.finished.push(info); }
    }

    /// 取出上次查询之后刚结束的后台作业（给 TUI 落一行轻量提示，不进对话历史）。
    pub(crate) fn take_finished(&self) -> Vec<JobInfo> {
        std::mem::take(&mut self.inner.lock().unwrap_or_else(|e| e.into_inner()).finished)
    }

    /// 当前全部后台作业快照（按编号升序），给右侧「后台」面板画。
    pub(crate) fn snapshot(&self) -> Vec<JobInfo> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<JobInfo> = st.jobs.iter().map(|(id, j)| {
            let bytes = j.output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let text = String::from_utf8_lossy(&bytes);
            let tail = text.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().chars().take(100).collect()).unwrap_or_default();
            JobInfo {
                id: id.clone(),
                command: j.command.lines().next().unwrap_or("").chars().take(80).collect(),
                status: j.status.clone(),
                running: j.running(),
                elapsed_secs: j.started.elapsed().as_secs(),
                tail,
            }
        }).collect();
        rows.sort_by_key(|r| r.id.trim_start_matches('p').parse::<u64>().unwrap_or(0));
        rows
    }

    pub(crate) fn kill(&self, id: &str) -> Result<String, String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(job) = st.jobs.get_mut(id) else { return Err(format!("没有作业 {id}")); };
        let Some(tx) = job.kill.take() else { return Ok(format!("{id} 已经结束（{}）", job.status)); };
        job.status = "stopping".to_string();
        let _ = tx.send(());
        Ok(format!("已发送停止信号：{id}（{}）", job.command))
    }

    fn describe(&self, id: &str) -> Option<(String, bool, String, String)> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let job = st.jobs.get(id)?;
        let bytes = job.output.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Some((job.status.clone(), job.running(), job.command.clone(), text))
    }

    fn list(&self) -> Vec<(String, String, bool, String)> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(String, String, bool, String)> = st.jobs.iter()
            .map(|(id, j)| (id.clone(), j.status.clone(), j.running(), j.command.lines().next().unwrap_or("").chars().take(80).collect()))
            .collect();
        rows.sort_by_key(|(id, ..)| id.trim_start_matches('p').parse::<u64>().unwrap_or(0));
        rows
    }

    /// 生成 `job_output` 与 `job_kill` 两个工具。
    pub(crate) fn tools(&self) -> Vec<DynamicTool> {
        let jobs = self.clone();
        let output = DynamicTool::new(
            ToolName::new("job_output").expect("合法工具名"),
            "查看后台作业的输出与状态。给 id 返回该作业；省略 id 列出全部作业。可带 wait_secs 等它结束再返回。",
            serde_json::json!({"type":"object","properties":{
                "id":{"type":"string","description":"作业号，如 p1；省略列出全部"},
                "wait_secs":{"type":"integer","minimum":0,"description":"最多等这么多秒到它结束"}
            },"additionalProperties":false}),
            move |args| {
                let jobs = jobs.clone();
                Box::pin(async move {
                    let (id, wait) = parse_out_args(&args)?;
                    if id.is_empty() {
                        let rows = jobs.list();
                        if rows.is_empty() { return Ok(ToolOutput::text("没有后台作业。")); }
                        let text = rows.into_iter().map(|(id, status, running, cmd)| format!("{id}  {status}  {}  {cmd}", if running { "running" } else { "done" })).collect::<Vec<_>>().join("\n");
                        return Ok(ToolOutput::text(text));
                    }
                    if let Some(secs) = wait {
                        let deadline = Instant::now() + Duration::from_secs(secs);
                        loop {
                            match jobs.describe(&id) { Some((_, false, ..)) => break, None => return Err(ToolExecutionError::invalid_args(format!("没有作业 {id}"))), _ => {} }
                            if Instant::now() >= deadline { break; }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                    match jobs.describe(&id) {
                        None => Err(ToolExecutionError::invalid_args(format!("没有作业 {id}"))),
                        Some((status, running, command, text)) => {
                            let mut msg = format!("{id}  {status}（{}）\n$ {command}", if running { "running" } else { "done" });
                            if !text.trim().is_empty() { msg.push_str("\n--- 输出（末尾，最多 64KB）---\n"); msg.push_str(&tail_text(&text, 12_000)); }
                            else { msg.push_str("\n（还没有输出）"); }
                            Ok(ToolOutput::text(msg))
                        }
                    }
                })
            },
        );
        let jobs = self.clone();
        let kill = DynamicTool::new(
            ToolName::new("job_kill").expect("合法工具名"),
            "停止一个后台作业（连同它的进程组）。参数 id 是作业号。",
            serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}),
            move |args| {
                let jobs = jobs.clone();
                Box::pin(async move {
                    let id = args.get("id").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                    if id.is_empty() { return Err(ToolExecutionError::invalid_args("缺 id（如 p1）")); }
                    jobs.kill(id).map(ToolOutput::text).map_err(ToolExecutionError::invalid_args)
                })
            },
        ).with_annotations(ToolAnnotations::default().with_title("Job Kill"));
        vec![output, kill]
    }
}

fn parse_out_args(args: &serde_json::Value) -> Result<(String, Option<u64>), ToolExecutionError> {
    let id = args.get("id").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    let wait = args.get("wait_secs").and_then(serde_json::Value::as_u64);
    Ok((id, wait))
}

fn tail_text(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars { s.to_string() } else { format!("…{}", s.chars().skip(n - max_chars).collect::<String>()) }
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(r: Option<R>, buf: Arc<Mutex<Vec<u8>>>) {
    let Some(mut r) = r else { return; };
    let mut chunk = [0u8; 4096];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut b = buf.lock().unwrap_or_else(|e| e.into_inner());
                b.extend_from_slice(&chunk[..n]);
                if b.len() > MAX_OUTPUT { let cut = b.len() - MAX_OUTPUT; b.drain(..cut); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_and_take_finished_track_job_lifecycle() {
        let jobs = Jobs::new();
        let id = jobs.start("echo hello-bg", std::path::Path::new("/tmp"));
        assert_eq!(id, "p1");
        for _ in 0..50 {
            if jobs.running() == 0 { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let done = jobs.take_finished();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, "p1");
        assert!(done[0].status.contains("0"));
        assert!(jobs.take_finished().is_empty(), "取过一次就清空");
        let snap = jobs.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].tail, "hello-bg");
    }
}
