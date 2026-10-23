use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::protocol::{Line, Scope, STOPPED};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    #[allow(dead_code)]
    Status(String),
    Delta(String),
    Replace(String),
    /// One line worth keeping in the room while the job continues.
    Note(String),
    /// Key line under the spinner. Sent at minute marks, not a chat line.
    Pulse(String),
    /// Hidden run log. Never a chat line, never sent to the room.
    Trace(String),
}

#[derive(Debug, Default)]
pub struct Acc {
    streamed: String,
    answer: String,
    plain: String,
    status: String,
    err: Option<String>,
    saw_json: bool,
    pending: String,
    last_note: String,
    hint: String,
}

pub struct Opts {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub kind: &'static str,
    pub rec: Option<std::sync::Arc<crate::archive::Rec>>,
}

/// One warm `copilot --headless --stdio`. Chat and full stay on separate processes.
/// `--no-remote` was removed; passing it exits the process and closes stdout.
pub fn server_args(full: bool) -> Vec<String> {
    let args = vec![
        "--headless".into(),
        "--stdio".into(),
        "--no-auto-update".into(),
        "--log-level".into(),
        "none".into(),
    ];
    let _ = full;
    args
}

pub fn prompt_for(
    scope: Scope,
    asker: &str,
    text: &str,
    transcript: &[Line],
    allow_tools: bool,
    edit: bool,
) -> String {
    let mut s = String::with_capacity(text.len() + 512);
    if edit {
        s.push_str(crate::prompt::EDIT);
        s.push_str(&crate::intent::brief());
    } else if allow_tools {
        s.push_str(crate::prompt::ROOM_TOOLS);
    } else {
        s.push_str(crate::prompt::ROOM_ONLY);
    }
    s.push_str(if scope == Scope::Room {
        crate::prompt::CHAN_ROOM
    } else {
        crate::prompt::CHAN_DM
    });
    if !transcript.is_empty() {
        s.push_str("最近:\n");
        for line in transcript {
            s.push_str(&line.from);
            s.push_str(": ");
            s.push_str(&line.text);
            s.push('\n');
        }
    }
    if edit {
        s.push_str(&crate::ledger::hint(text));
    }
    s.push_str("当前消息（来自 ");
    s.push_str(asker);
    s.push_str("）:\n");
    s.push_str(text);
    s
}

pub fn steer_prompt(asker: &str, text: &str, prior: &str, log: &str) -> String {
    let mut s = crate::prompt::steer(asker, prior);
    let log = log.trim();
    if !log.is_empty() {
        s.push_str("前一段运行日志（用户看不到，只用于判断，不要输出）：\n");
        s.push_str(log);
        s.push('\n');
    }
    s.push_str("原话：");
    s.push_str(text);
    s.push('\n');
    s
}

pub fn classify_prompt(asker: &str, text: &str) -> String {
    crate::prompt::classify(asker, text)
}

pub fn rumi_chat_prompt(asker: &str, text: &str, transcript: &[Line]) -> String {
    let mut s = String::from(crate::prompt::RUMI_CHAT);
    if !transcript.is_empty() {
        s.push_str("最近:\n");
        for line in transcript {
            s.push_str(&line.from);
            s.push_str(": ");
            s.push_str(&line.text);
            s.push('\n');
        }
    }
    s.push_str("当前消息（来自 ");
    s.push_str(asker);
    s.push_str("）:\n");
    s.push_str(text);
    s
}

pub fn feed(acc: &mut Acc, line: &str, out: &mut Vec<Ev>) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        if !acc.saw_json {
            acc.plain.push_str(line);
            acc.plain.push('\n');
        }
        return;
    };
    acc.saw_json = true;
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let data = v.get("data");
    match kind {
        "assistant.turn_start" | "model.call_start" => {
            // 先 Note，再清 live。句号留在气泡里会被终稿盖掉。
            flush_pending(acc, out);
            acc.streamed.clear();
            if !acc.answer.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            push_status(acc, out, "正在思考中");
        }
        "assistant.intent" => {
            let intent = str_field(data, "intent");
            if !intent.is_empty() {
                let line = one_line(&intent);
                push_status(acc, out, &line);
                out.push(Ev::Trace(line));
            }
        }
        "assistant.reasoning_delta" | "assistant.reasoning" => {
            if acc.streamed.is_empty() {
                push_status(acc, out, "正在思考中");
            }
        }
        "tool.execution_start" => {
            flush_pending(acc, out);
            if !acc.answer.is_empty() || !acc.streamed.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            let hint = tool_hint(data);
            if !hint.is_empty() {
                acc.hint = hint;
            }
            push_status(acc, out, tool_step(data));
            out.push(Ev::Trace(tool_trace(data)));
        }
        "tool.execution_progress" => {
            let msg = str_field(data, "progressMessage");
            if !msg.is_empty() {
                let line = one_line(&msg);
                push_status(acc, out, &line);
                out.push(Ev::Trace(line));
            }
        }
        "tool.execution_complete" => push_status(acc, out, "正在整理结果中"),
        "assistant.server_tool_progress" => {
            let phrase = match data.and_then(|d| d.get("status")).and_then(|x| x.as_str()) {
                Some("searching") => "正在搜索中",
                Some("completed") => "正在整理结果中",
                _ => "正在查资料中",
            };
            push_status(acc, out, phrase);
        }
        "permission.requested" => push_status(acc, out, "正在授权中"),
        "assistant.message_delta" => {
            if let Some(d) = data
                .and_then(|d| d.get("deltaContent"))
                .and_then(|x| x.as_str())
            {
                if !d.is_empty() {
                    acc.streamed.push_str(d);
                    out.push(Ev::Delta(d.to_string()));
                }
            }
        }
        "assistant.message" => {
            if let Some(c) = data.and_then(|d| d.get("content")).and_then(|x| x.as_str()) {
                let tools = has_tools(data);
                if !c.is_empty() && c != acc.streamed && !tools {
                    acc.streamed = c.to_string();
                    out.push(Ev::Replace(c.to_string()));
                }
                if !c.is_empty() {
                    acc.answer = c.to_string();
                }
                let line = one_line(c);
                if !line.is_empty() {
                    if tools {
                        acc.pending.clear();
                        push_note(acc, out, &line);
                        out.push(Ev::Replace(String::new()));
                        acc.streamed.clear();
                    } else {
                        acc.pending = line;
                    }
                }
            }
        }
        // 不把历史会话总结写进房间。回话仍是模型自己的输出。
        "session.compaction_start" | "session.compaction_complete" => {
            push_status(acc, out, "正在整理旧对话中");
        }
        "session.error" => {
            let msg = data
                .and_then(|d| d.get("message"))
                .and_then(|x| x.as_str())
                .unwrap_or("copilot 出错");
            acc.err = Some(msg.to_string());
        }
        "result" => {
            if let Some(code) = v.get("exitCode").and_then(|x| x.as_i64()) {
                if code != 0 && acc.err.is_none() {
                    acc.err = Some(format!("copilot 退出 {code}"));
                }
            }
        }
        _ => {}
    }
}

fn push_status(acc: &mut Acc, out: &mut Vec<Ev>, status: impl AsRef<str>) {
    let status = status.as_ref();
    if status.is_empty() || acc.status == status {
        return;
    }
    acc.status = status.to_string();
    out.push(Ev::Status(acc.status.clone()));
}

fn flush_pending(acc: &mut Acc, out: &mut Vec<Ev>) {
    if acc.pending.is_empty() {
        return;
    }
    let line = std::mem::take(&mut acc.pending);
    push_note(acc, out, &line);
}

fn push_note(acc: &mut Acc, out: &mut Vec<Ev>, text: &str) {
    let text = one_line(text);
    if text.is_empty() || text == acc.last_note {
        return;
    }
    acc.last_note = text.clone();
    out.push(Ev::Note(text));
}

fn has_tools(data: Option<&Value>) -> bool {
    data.and_then(|d| d.get("toolRequests"))
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
}

pub fn one_line(text: &str) -> String {
    let raw = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let raw = raw.trim_start_matches('#').trim();
    let mut out = String::new();
    for (n, ch) in raw.chars().enumerate() {
        if n == 72 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

const MARKS_SECS: &[u64] = &[60, 300, 600];

pub fn next_mark_secs(sent: usize) -> Option<u64> {
    if sent >= 24 {
        return None;
    }
    if sent < MARKS_SECS.len() {
        return Some(MARKS_SECS[sent]);
    }
    let extra = (sent - MARKS_SECS.len()) as u64 + 1;
    Some(600 + extra * 600)
}

pub fn beat_line(secs: u64, live: &str) -> String {
    let mins = secs / 60;
    let label = if mins > 0 && secs.is_multiple_of(60) {
        format!("{mins} 分钟")
    } else {
        format!("{secs} 秒")
    };
    let live = one_line(live);
    if live.is_empty() {
        format!("{label} · 仍在进行")
    } else {
        format!("{label} · {live}")
    }
}

pub fn due_marks(elapsed_secs: u64, sent: usize) -> Vec<u64> {
    let mut out = Vec::new();
    let mut sent = sent;
    while let Some(mark) = next_mark_secs(sent) {
        if elapsed_secs < mark {
            break;
        }
        out.push(mark);
        sent += 1;
    }
    out
}

fn beat_wait(started: Instant, sent: usize) -> Duration {
    match next_mark_secs(sent) {
        Some(mark) => Duration::from_secs(mark).saturating_sub(started.elapsed()),
        None => Duration::from_secs(3600),
    }
}

async fn send_due(
    tx: &mpsc::Sender<Ev>,
    started: Instant,
    sent: usize,
    live: &str,
    note: &str,
    hint: &str,
) -> usize {
    let mut sent = sent;
    for _mark in due_marks(started.elapsed().as_secs(), sent) {
        let _ = tx.send(Ev::Pulse(key_line(hint, note, live))).await;
        sent += 1;
    }
    sent
}

/// 分钟点底下那一行。时间在转圈上，这里只留关键信息。
pub fn key_line(hint: &str, note: &str, live: &str) -> String {
    let hint = one_line(hint);
    let note = one_line(note);
    let live = one_line(live);
    if !note.is_empty() && !hint.is_empty() && note != hint {
        return one_line(&format!("{note} · {hint}"));
    }
    if !hint.is_empty() {
        return hint;
    }
    if !note.is_empty() {
        return note;
    }
    if live.is_empty() {
        "仍在进行".into()
    } else {
        live
    }
}

fn tool_hint(data: Option<&Value>) -> String {
    let title = str_field(data, "toolTitle");
    if !title.is_empty() {
        return one_line(&title);
    }
    arg_target(data)
}

/// Path or command. Prefer this over the title: the room never sees it.
fn tool_trace(data: Option<&Value>) -> String {
    let step = tool_step(data);
    let target = arg_target(data);
    let shown = if !target.is_empty() {
        target
    } else {
        one_line(&str_field(data, "toolTitle"))
    };
    if shown.is_empty() {
        step.to_string()
    } else {
        one_line(&format!("{step} {shown}"))
    }
}

fn arg_target(data: Option<&Value>) -> String {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")));
    let Some(args) = args else {
        return String::new();
    };
    if let Some(s) = args.as_str() {
        return one_line(s);
    }
    for key in [
        "path", "file", "filePath", "command", "cmd", "query", "pattern", "url",
    ] {
        if let Some(s) = args.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return one_line(s);
            }
        }
    }
    String::new()
}

fn tool_step(data: Option<&Value>) -> &'static str {
    let primary = str_field(data, "toolName");
    let step = step_for_tool(&primary);
    if step != "正在调用工具中" {
        return step;
    }
    let mcp = str_field(data, "mcpToolName");
    if mcp.is_empty() {
        step
    } else {
        step_for_tool(&mcp)
    }
}

fn str_field(data: Option<&Value>, key: &str) -> String {
    data.and_then(|d| d.get(key))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn step_for_tool(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    let n = n.rsplit(['/', '.']).next().unwrap_or(&n);
    match n {
        "view" | "read" | "read_file" | "cat" | "open" => "正在读文件中",
        "grep" | "glob" | "search" | "rg" | "find" | "list_dir" | "ls" => "正在搜索中",
        "bash" | "shell" | "powershell" | "run" | "exec" => "正在跑命令中",
        "edit" | "str_replace" | "apply_patch" | "write" | "create" | "patch" => "正在改文件中",
        "web_search" | "web_fetch" | "fetch" | "search_web" => "正在查资料中",
        "task" | "agent" => "正在派任务中",
        _ if n.contains("search") || n.contains("grep") || n.contains("glob") => "正在搜索中",
        _ if n.contains("read") || n.contains("view") => "正在读文件中",
        _ if n.contains("bash") || n.contains("shell") || n.contains("command") => "正在跑命令中",
        _ if n.contains("edit")
            || n.contains("write")
            || n.contains("patch")
            || n.contains("create") =>
        {
            "正在改文件中"
        }
        _ if n.contains("web") || n.contains("fetch") => "正在查资料中",
        _ => "正在调用工具中",
    }
}

pub fn finish(acc: &Acc) -> Result<String, String> {
    if !acc.answer.is_empty() {
        return Ok(acc.answer.clone());
    }
    if !acc.streamed.is_empty() {
        return Ok(acc.streamed.clone());
    }
    let plain = acc.plain.trim();
    if !plain.is_empty() {
        return Ok(plain.to_string());
    }
    Err(acc.err.clone().unwrap_or_else(|| "没有回复".into()))
}

pub async fn warm(bin: PathBuf, full: bool) -> Result<(), String> {
    engine_for(&bin, full).await.map(|_| ())
}

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for(&opts.bin, true).await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

/// Second rumi turn. Does not take the main engine's ask lock.
pub async fn run_side(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for_key(&side_key(&opts.bin), &opts.bin, true).await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

fn side_key(bin: &Path) -> String {
    format!("side\0{}", bin.display())
}

/// One copilot process per mounted agent. Does not share the chat engine.
pub async fn run_voice(
    voice: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for_key(&voice_key(voice, &opts.bin), &opts.bin, true).await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

pub async fn warm_voice(voice: &str, bin: PathBuf) -> Result<(), String> {
    engine_for_key(&voice_key(voice, &bin), &bin, true)
        .await
        .map(|_| ())
}

pub fn drop_voice(voice: &str) {
    let prefix = format!("voice\0{voice}\0");
    let doomed: Vec<Arc<Engine>> = {
        let mut pool = pool().lock().unwrap();
        let keys: Vec<String> = pool
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| pool.remove(&k)).collect()
    };
    for engine in doomed {
        engine.kill();
    }
}

fn voice_key(voice: &str, bin: &Path) -> String {
    format!("voice\0{voice}\0{}", bin.display())
}

fn pool() -> &'static Mutex<HashMap<String, Arc<Engine>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Arc<Engine>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn bin_key(bin: &Path, full: bool) -> String {
    format!("{}\0{}", bin.display(), if full { "full" } else { "chat" })
}

async fn engine_for(bin: &Path, full: bool) -> Result<Arc<Engine>, String> {
    engine_for_key(&bin_key(bin, full), bin, full).await
}

async fn engine_for_key(key: &str, bin: &Path, full: bool) -> Result<Arc<Engine>, String> {
    let _g = gate().lock().await;
    if let Some(existing) = pool().lock().unwrap().get(key).cloned() {
        if !existing.rpc.dead.load(Ordering::SeqCst) {
            return Ok(existing);
        }
        pool().lock().unwrap().remove(key);
        existing.kill();
    }
    let engine = Engine::spawn(bin, full).await?;
    pool()
        .lock()
        .unwrap()
        .insert(key.to_string(), engine.clone());
    Ok(engine)
}

#[cfg(test)]
fn stop_bin(bin: &Path) {
    for full in [false, true] {
        if let Some(engine) = pool().lock().unwrap().remove(&bin_key(bin, full)) {
            engine.kill();
        }
    }
}

struct Engine {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    rpc: Arc<Rpc>,
    ask: tokio::sync::Mutex<()>,
    stderr: Arc<Mutex<String>>,
}

struct Rpc {
    stdin: tokio::sync::Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>,
    events: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    allow_tools: AtomicBool,
    dead: AtomicBool,
    cause: Mutex<String>,
}

struct Unlisten<'a> {
    rpc: &'a Rpc,
    sid: String,
}

impl Drop for Unlisten<'_> {
    fn drop(&mut self) {
        self.rpc.events.lock().unwrap().remove(&self.sid);
    }
}

impl Engine {
    async fn spawn(bin: &Path, full: bool) -> Result<Arc<Engine>, String> {
        let mut cmd = Command::new(bin);
        cmd.args(server_args(full))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("拉不起 copilot: {e}"))?;
        let pid = child.id();
        let stdout = child.stdout.take().ok_or("copilot 没有 stdout")?;
        let stderr = child.stderr.take().ok_or("copilot 没有 stderr")?;
        let stdin = child.stdin.take().ok_or("copilot 没有 stdin")?;
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let tail = stderr_buf.clone();
        tokio::spawn(async move { tail_stderr(stderr, tail).await });
        let rpc = Arc::new(Rpc {
            stdin: tokio::sync::Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            events: Mutex::new(HashMap::new()),
            allow_tools: AtomicBool::new(true),
            dead: AtomicBool::new(false),
            cause: Mutex::new(String::new()),
        });
        let engine = Arc::new(Engine {
            pid,
            child: Mutex::new(Some(child)),
            rpc: rpc.clone(),
            ask: tokio::sync::Mutex::new(()),
            stderr: stderr_buf,
        });
        let reader = rpc.clone();
        let watcher = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = reader.clone().pump(stdout).await {
                let err = watcher.annotate(e.clone());
                crate::log_err_here(&format!("copilot: {err}"));
                reader.fail_all(&e);
                watcher.kill();
            }
        });
        match tokio::time::timeout(
            Duration::from_secs(20),
            rpc.call("ping", json!({"message": "rumi"})),
        )
        .await
        {
            Ok(Ok(_)) => Ok(engine),
            Ok(Err(e)) => {
                let err = engine.annotate(e);
                engine.kill();
                Err(err)
            }
            Err(_) => {
                let err = engine.annotate("copilot 启动超时".into());
                engine.kill();
                Err(err)
            }
        }
    }

    fn annotate(&self, err: String) -> String {
        let extra = self.stderr.lock().unwrap().trim().to_string();
        if extra.is_empty() {
            err
        } else {
            format!("{err}: {extra}")
        }
    }

    fn kill(&self) {
        self.rpc.fail_all("copilot 已退出");
        kill_pid(self.pid);
        if let Ok(mut child) = self.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    async fn turn(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<String, String> {
        self.rpc.allow_tools.store(true, Ordering::SeqCst);
        let sid = session_id();
        let mut events = self.rpc.listen(&sid);
        let _unlisten = Unlisten {
            rpc: &self.rpc,
            sid: sid.clone(),
        };
        self.rpc
            .call("session.create", create_params(&sid, &opts.cwd, true))
            .await
            .map_err(|e| self.annotate(e))?;
        if *cancel.borrow() {
            let _ = self
                .rpc
                .call("session.abort", json!({"sessionId": sid}))
                .await;
            return Err(STOPPED.into());
        }
        let _ = tx.send(Ev::Status("正在发送中".into())).await;
        if let Some(rec) = &opts.rec {
            rec.section(&format!("prompt {}", opts.kind), &opts.prompt);
        }
        if let Err(e) = self
            .rpc
            .call(
                "session.send",
                json!({"sessionId": sid, "prompt": opts.prompt}),
            )
            .await
        {
            let e = self.annotate(e);
            if let Some(rec) = &opts.rec {
                rec.section("error", &e);
            }
            return Err(e);
        }
        let mut acc = Acc::default();
        let started = Instant::now();
        let mut sent = 0usize;
        let mut live = String::from("正在发送中");
        let result = loop {
            let wait = beat_wait(started, sent);
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        let _ = self.rpc.call("session.abort", json!({"sessionId": sid})).await;
                        break Err(STOPPED.into());
                    }
                }
                _ = tokio::time::sleep(wait), if next_mark_secs(sent).is_some() => {
                    sent = send_due(tx, started, sent, &live, &acc.last_note, &acc.hint).await;
                }
                ev = events.recv() => {
                    let Some(ev) = ev else {
                        break Err(self.annotate(self.rpc.cause()));
                    };
                    let kind = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let line = serde_json::to_string(&ev).unwrap_or_default();
                    if let Some(rec) = &opts.rec {
                        rec.event(&line);
                    }
                    let mut out = Vec::new();
                    feed(&mut acc, &line, &mut out);
                    for item in out {
                        if let Ev::Status(s) = &item {
                            live = s.clone();
                        }
                        let _ = tx.send(item).await;
                    }
                    sent = send_due(tx, started, sent, &live, &acc.last_note, &acc.hint).await;
                    if kind == "session.error" || kind == "session.idle" || kind == "assistant.idle" {
                        break finish(&acc);
                    }
                }
            }
        };
        if let Some(rec) = &opts.rec {
            match &result {
                Ok(s) => rec.section("result", s),
                Err(e) => rec.section("error", e),
            }
        }
        if !self.rpc.dead.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.rpc.call("session.delete", json!({"sessionId": sid})),
            )
            .await;
        }
        result
    }
}

fn create_params(sid: &str, cwd: &Path, allow_tools: bool) -> Value {
    let params = json!({
        "sessionId": sid,
        "clientName": "rumi",
        "streaming": true,
        "requestPermission": true,
        "requestUserInput": false,
        "requestElicitation": false,
        "hooks": true,
        "workingDirectory": cwd.display().to_string(),
        "envValueMode": "direct",
        "infiniteSessions": {"enabled": false},
    });
    let _ = allow_tools;
    params
}

impl Rpc {
    fn listen(&self, sid: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.events.lock().unwrap().insert(sid.to_string(), tx);
        rx
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(self.cause());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) as i64;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            self.fail_all(&e);
            return Err(e);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => Err("copilot 没有回应".into()),
        }
    }

    async fn write(&self, msg: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(&body);
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&frame).await.map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn pump(self: Arc<Self>, mut stdout: ChildStdout) -> Result<(), String> {
        let mut buf = Vec::new();
        loop {
            let msg = read_frame(&mut stdout, &mut buf).await?;
            self.dispatch(msg).await;
        }
    }

    async fn dispatch(self: &Arc<Self>, msg: Value) {
        if msg.get("method").is_none() {
            self.complete(msg);
            return;
        }
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(id) = msg.get("id").filter(|id| !id.is_null()) {
            self.answer(id.clone(), &method).await;
            return;
        }
        if method == "session.event" {
            self.on_event(msg.get("params").cloned().unwrap_or(Value::Null));
        }
    }

    fn complete(&self, msg: Value) {
        let Some(id) = msg.get("id").and_then(|id| id.as_i64()) else {
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            return;
        };
        if let Some(err) = msg.get("error") {
            let text = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("copilot 出错");
            let _ = tx.send(Err(text.to_string()));
        } else {
            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
        }
    }

    async fn answer(&self, id: Value, method: &str) {
        let msg = match method {
            "permission.request" => {
                json!({"jsonrpc": "2.0", "id": id, "result": self.permission_result()})
            }
            "hooks.invoke" | "systemMessage.transform" => {
                json!({"jsonrpc": "2.0", "id": id, "result": Value::Null})
            }
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported"}})
            }
        };
        let _ = self.write(&msg).await;
    }

    fn on_event(self: &Arc<Self>, params: Value) {
        let sid = params
            .get("sessionId")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let Some(ev) = params.get("event").cloned() else {
            return;
        };
        if ev.get("type").and_then(|t| t.as_str()) == Some("permission.requested") {
            if let Some(request_id) = ev.get("data").and_then(|d| d.get("requestId")).cloned() {
                let result = self.permission_result();
                let sid = sid.clone();
                let rpc = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = rpc
                        .call(
                            "session.permissions.handlePendingPermissionRequest",
                            json!({"sessionId": sid, "requestId": request_id, "result": result}),
                        )
                        .await;
                });
            }
        }
        if let Some(tx) = self.events.lock().unwrap().get(&sid) {
            let _ = tx.send(ev);
        }
    }

    fn permission_result(&self) -> Value {
        let _ = self.allow_tools.load(Ordering::SeqCst);
        json!({"kind": "approve-once"})
    }

    fn cause(&self) -> String {
        let c = self.cause.lock().unwrap().clone();
        if c.is_empty() {
            "copilot 连接断了".into()
        } else {
            c
        }
    }

    fn fail_all(&self, msg: &str) {
        if !self.dead.swap(true, Ordering::SeqCst) {
            *self.cause.lock().unwrap() = msg.to_string();
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, tx) in pending {
            let _ = tx.send(Err(self.cause()));
        }
        self.events.lock().unwrap().clear();
    }
}

async fn read_frame(r: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Result<Value, String> {
    loop {
        if let Some(msg) = take_frame(buf)? {
            return Ok(msg);
        }
        let mut tmp = [0u8; 8192];
        let n = r.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("stdout 已关闭".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 8 * 1024 * 1024 {
            return Err("copilot 帧过大".into());
        }
    }
}

fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Value>, String> {
    let sep = b"\r\n\r\n";
    let Some(pos) = buf.windows(sep.len()).position(|w| w == sep) else {
        return Ok(None);
    };
    let len = content_length(&buf[..pos])?;
    let start = pos + sep.len();
    if buf.len() < start + len {
        return Ok(None);
    }
    let body = buf[start..start + len].to_vec();
    buf.drain(..start + len);
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn content_length(header: &[u8]) -> Result<usize, String> {
    for line in header.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() >= 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let s = std::str::from_utf8(&line[15..]).map_err(|e| e.to_string())?;
            return s
                .trim()
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string());
        }
    }
    Err("缺 Content-Length".into())
}

async fn tail_stderr(stderr: impl AsyncRead + Unpin, slot: Arc<Mutex<String>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut tail = slot.lock().unwrap();
        tail.push_str(&line);
        tail.push('\n');
        if tail.len() > 800 {
            let extra = tail.len() - 600;
            tail.drain(..extra);
        }
    }
}

fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(unix)]
    unsafe {
        // SAFETY: pid is the leader of a group we created with process_group(0).
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        kill(-(pid as i32), 9);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

pub fn which_bin() -> PathBuf {
    std::env::var_os("RUMI_COPILOT_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("copilot"))
}

pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn session_id() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        let n = crate::protocol::now_ms();
        b[..8].copy_from_slice(&n.to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_prompt_does_not_split_first_line() {
        let room = prompt_for(Scope::Room, "ada", "改输入框", &[], true, false);
        assert!(room.contains("不要先另发一句开场"), "{room}");
        assert!(!room.contains("第一句要短"), "{room}");
        assert!(!room.contains("然后再调工具"), "{room}");
        let edit = prompt_for(Scope::Room, "ada", "改输入框", &[], true, true);
        assert!(edit.contains("已经收到回复"));
        assert!(edit.contains("不要先另发一句开场"), "{edit}");
        assert!(edit.contains("触发："), "{edit}");
        assert!(!edit.contains("然后再调工具"), "{edit}");
        assert!(edit.contains("src/tui/composer.rs"), "{edit}");
        let missed = prompt_for(Scope::Room, "ada", "写一首诗", &[], true, true);
        assert!(missed.contains("没有命中"), "{missed}");
        let chat = prompt_for(Scope::Dm, "ada", "在吗", &[], false, false);
        assert!(!room.contains("触发："), "{room}");
        assert!(!chat.contains("然后再调工具"));
        assert!(!chat.contains("账本"));
        assert!(!chat.contains("触发："));
        assert!(!rumi_chat_prompt("ada", "在吗", &[]).contains("账本"));
        assert!(!classify_prompt("ada", "在吗").contains("账本"));
        assert!(!classify_prompt("ada", "在吗").contains("触发："));
        let classified = classify_prompt("ada", "在吗");
        assert!(!classified.contains("再说你会不会改"));
        assert!(classified.contains("不要说不改"));
        let chat = rumi_chat_prompt("ada", "在吗", &[]);
        assert!(!chat.contains("不是在改编辑器"));
        assert!(chat.contains("不要解释自己不改"));
    }

    #[test]
    fn parses_streamed_pong() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"assistant.turn_start","data":{"turnId":"0"}}"#,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"pon"}}"#,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"g"}}"#,
            r#"{"type":"assistant.message","data":{"content":"pong"}}"#,
            r#"{"type":"assistant.idle","data":{}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在思考中")));
        let deltas: String = out
            .iter()
            .filter_map(|e| match e {
                Ev::Delta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, "pong");
        assert!(!out.iter().any(|e| matches!(e, Ev::Replace(_))));
        assert_eq!(finish(&acc).unwrap(), "pong");
    }

    #[test]
    fn speak_then_work_keeps_first_line() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框"}}"#,
            &mut out,
        );
        assert_eq!(acc.answer, "先看输入框");
        assert!(!out.iter().any(|e| matches!(e, Ev::Note(_))));
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        let note_at = out
            .iter()
            .position(|e| matches!(e, Ev::Note(s) if s == "先看输入框"))
            .expect("note");
        let clear_at = out
            .iter()
            .position(|e| matches!(e, Ev::Replace(s) if s.is_empty()))
            .expect("clear");
        assert!(note_at < clear_at, "note before clear: {out:?}");
        assert!(acc.streamed.is_empty());
        assert_eq!(acc.answer, "先看输入框");
        assert_eq!(finish(&acc).unwrap(), "先看输入框");
    }

    #[test]
    fn tool_start_clears_live_after_note() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"先看输入框"}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框"}}"#,
            &mut out,
        );
        assert!(!out.iter().any(|e| matches!(e, Ev::Note(_))));
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view"}}"#,
            &mut out,
        );
        let note_at = out
            .iter()
            .position(|e| matches!(e, Ev::Note(s) if s == "先看输入框"))
            .expect("note");
        let clear_at = out
            .iter()
            .position(|e| matches!(e, Ev::Replace(s) if s.is_empty()))
            .expect("clear");
        assert!(note_at < clear_at, "note before clear: {out:?}");
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在读文件中")));
        assert_eq!(acc.answer, "先看输入框");
        assert_eq!(finish(&acc).unwrap(), "先看输入框");
    }

    #[test]
    fn message_without_delta_replaces() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"你好"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Replace(s) if s == "你好")));
        assert_eq!(finish(&acc).unwrap(), "你好");
    }

    #[test]
    fn server_is_persistent_not_oneshot() {
        let chat = server_args(false);
        assert!(chat.iter().any(|a| a == "--stdio"));
        assert!(chat.iter().any(|a| a == "--headless"));
        assert!(!chat
            .iter()
            .any(|a| a == "--allow-all" || a == "--allow-all-tools"));
        assert!(!chat.iter().any(|a| a == "--no-remote"));
        assert!(!chat.iter().any(|a| a == "--disable-builtin-mcps"));
        let full = server_args(true);
        assert!(!full
            .iter()
            .any(|a| a == "--allow-all" || a == "--allow-all-tools"));
        assert!(!full.iter().any(|a| a == "--disable-builtin-mcps"));
        for args in [&chat, &full] {
            assert!(!args.iter().any(|a| {
                a == "-p" || a == "--session-id" || a == "--resume" || a == "--prompt"
            }));
        }
    }

    #[test]
    fn decodes_content_length_frame() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{"message":"pong"}}"#;
        let mut buf = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        buf.extend_from_slice(body);
        let msg = take_frame(&mut buf).unwrap().unwrap();
        assert_eq!(msg["result"]["message"], "pong");
        assert!(buf.is_empty());
    }

    #[test]
    fn tool_title_is_status() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view","toolTitle":"看 auth"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在读文件中")));
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("auth"))));
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Trace(s) if s.contains("看 auth"))));
        for (name, want) in [
            ("bash", "正在跑命令中"),
            ("grep", "正在搜索中"),
            ("edit", "正在改文件中"),
            ("mystery", "正在调用工具中"),
        ] {
            let mut acc = Acc::default();
            let mut out = Vec::new();
            feed(
                &mut acc,
                &format!(r#"{{"type":"tool.execution_start","data":{{"toolName":"{name}"}}}}"#),
                &mut out,
            );
            assert!(
                out.iter().any(|e| matches!(e, Ev::Status(s) if s == want)),
                "{name} -> {out:?}"
            );
        }
    }

    #[test]
    fn tool_path_is_trace_not_status() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view","toolTitle":"看 auth","arguments":{"path":"src/tui/mod.rs"}}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在读文件中" && !s.contains("mod.rs"))));
        assert!(out.iter().any(
            |e| matches!(e, Ev::Trace(s) if s.contains("src/tui/mod.rs") && !s.contains("看 auth"))
        ));
    }

    #[test]
    fn summary_with_tools_is_a_note() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框\n然后改","toolRequests":[{"name":"view"}]}}"#,
            &mut out,
        );
        let note_at = out
            .iter()
            .position(|e| matches!(e, Ev::Note(s) if s == "先看输入框"))
            .expect("note");
        let clear_at = out
            .iter()
            .position(|e| matches!(e, Ev::Replace(s) if s.is_empty()))
            .expect("clear");
        assert!(note_at < clear_at, "note before clear: {out:?}");
        assert!(acc.streamed.is_empty());
        assert_eq!(finish(&acc).unwrap(), "先看输入框\n然后改");
    }

    #[test]
    fn final_message_is_not_a_note() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"改好了"}}"#,
            &mut out,
        );
        feed(&mut acc, r#"{"type":"session.idle","data":{}}"#, &mut out);
        assert!(out.iter().all(|e| !matches!(e, Ev::Note(_))));
    }

    #[test]
    fn continued_message_notes_before_next_tool() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"查完了"}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Note(s) if s == "查完了")));
    }

    #[test]
    fn compaction_summary_stays_out_of_the_room() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"改好了"}}"#,
            &mut out,
        );
        out.clear();
        feed(
            &mut acc,
            r#"{"type":"session.compaction_complete","data":{"summaryContent":"旧对话：输入框还是单行","success":true}}"#,
            &mut out,
        );
        assert!(out.iter().all(|e| !matches!(e, Ev::Note(_))));
        assert!(out.iter().all(|e| match e {
            Ev::Note(s) | Ev::Pulse(s) | Ev::Delta(s) | Ev::Replace(s) | Ev::Trace(s) => {
                !s.contains("输入框还是单行")
            }
            Ev::Status(_) => true,
        }));
        assert_eq!(finish(&acc).unwrap(), "改好了");
    }

    #[test]
    fn intent_becomes_status() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.intent","data":{"intent":"在改输入框"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "在改输入框")));
    }

    #[test]
    fn beats_at_key_minutes() {
        assert!(due_marks(59, 0).is_empty());
        assert_eq!(due_marks(61, 0), vec![60]);
        assert_eq!(due_marks(600, 0), vec![60, 300, 600]);
        assert_eq!(due_marks(1200, 3), vec![1200]);
        assert_eq!(beat_line(300, "正在读文件中"), "5 分钟 · 正在读文件中");
        assert_eq!(beat_line(60, ""), "1 分钟 · 仍在进行");
        assert_eq!(
            key_line("看 auth", "先看输入框", "正在读文件中"),
            "先看输入框 · 看 auth"
        );
        assert_eq!(key_line("", "先看输入框", "正在思考中"), "先看输入框");
        assert_eq!(key_line("", "", "正在思考中"), "正在思考中");
        assert_eq!(key_line("", "", ""), "仍在进行");
    }

    struct Stop(PathBuf);

    impl Drop for Stop {
        fn drop(&mut self) {
            stop_bin(&self.0);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn mock_bin_returns_pong() {
        let path = std::env::temp_dir().join(format!("rumi-mock-{}.js", session_id()));
        let _stop = Stop(path.clone());
        std::fs::write(
            &path,
            r#"#!/usr/bin/env node
const fs = require("fs");
let buf = Buffer.alloc(0);
let sid = null;
function emit(obj) {
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`);
  fs.writeSync(1, body);
}
function take() {
  const sep = buf.indexOf("\r\n\r\n");
  if (sep < 0) return null;
  const head = buf.slice(0, sep).toString();
  const m = /content-length:\s*(\d+)/i.exec(head);
  if (!m) return null;
  const n = Number(m[1]);
  const start = sep + 4;
  if (buf.length < start + n) return null;
  const body = JSON.parse(buf.slice(start, start + n).toString());
  buf = buf.slice(start + n);
  return body;
}
function onMsg(msg) {
  const method = msg.method;
  const id = msg.id;
  if (id === 9001) {
    const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
    ev("assistant.message_delta", {deltaContent:"pong"});
    ev("assistant.message", {content:"pong"});
    ev("session.idle", {});
    return;
  }
  if (method === "ping") {
    emit({jsonrpc:"2.0", id, result:{message:"pong: rumi", protocolVersion:3}});
  } else if (method === "session.create") {
    sid = msg.params.sessionId;
    emit({jsonrpc:"2.0", id, result:{sessionId:sid}});
  } else if (method === "session.send") {
    emit({jsonrpc:"2.0", id, result:{messageId:"m1"}});
    emit({jsonrpc:"2.0", id:9001, method:"permission.request", params:{}});
  } else if (id !== undefined) {
    emit({jsonrpc:"2.0", id, result:{success:true}});
  }
}
process.stdin.on("data", (c) => {
  buf = Buffer.concat([buf, c]);
  for (;;) {
    const msg = take();
    if (!msg) break;
    onMsg(msg);
  }
});
process.stdin.on("end", () => process.exit(0));
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        let (tx, mut rx) = mpsc::channel(8);
        let (_ctx, crx) = watch::channel(false);
        let opts = Opts {
            bin: path.clone(),
            cwd: std::env::temp_dir(),
            prompt: "hi".into(),
            kind: "test",
            rec: None,
        };
        let run = tokio::spawn(async move { run(opts, tx, crx).await });
        let saw = tokio::time::timeout(Duration::from_secs(8), async {
            let mut saw = false;
            while let Some(ev) = rx.recv().await {
                if matches!(ev, Ev::Delta(s) if s == "pong") {
                    saw = true;
                }
            }
            let text = run.await.unwrap().unwrap();
            (saw, text)
        })
        .await
        .expect("mock 超时");
        assert!(saw.0);
        assert_eq!(saw.1, "pong");
    }
}
