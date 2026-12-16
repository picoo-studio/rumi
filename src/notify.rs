use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use crate::ledger::task::{TaskRecord, TaskStatus};
use rumi_core::protocol::now_ms;

const MAX_ATTEMPTS: u32 = 6;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    hooks: Vec<Hook>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hook {
    name: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    events: Vec<String>,
}

impl Hook {
    fn headers(&self) -> Result<HeaderMap, &'static str> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| "通知配置包含无效 header 名称（已脱敏）")?;
            let mut value =
                HeaderValue::from_str(value).map_err(|_| "通知配置包含无效 header 值（已脱敏）")?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(headers)
    }

    fn subscribes(&self, event: &str) -> bool {
        self.events.iter().any(|name| name == event)
    }

    fn enabled(&self) -> bool {
        self.subscribes("confirmation") || self.subscribes("task_status")
    }
}

fn config(data: &Path) -> Result<Config, String> {
    // 合并文件的 notify 节优先；没有这一节才读单独的 notify.json。
    let legacy = crate::config::NOTIFY.1.expect("notify 保留 notify.json 回落");
    let (config, source): (Config, &str) = if let Some(value) =
        crate::config::section(data, crate::config::NOTIFY)
    {
        let config = serde_json::from_value(value).map_err(|_| {
            format!(
                "{} 的 notify 节格式无效（详情已脱敏）",
                crate::config::CONFIG_FILE
            )
        })?;
        (config, "notify 节")
    } else {
        let bytes = match std::fs::read(data.join(legacy)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(_) => return Err("无法读取 notify.json（详情已脱敏）".into()),
        };
        // serde/reqwest 错误可能带原始值，绝不将其传给日志或 CLI。
        let config: Config =
            serde_json::from_slice(&bytes).map_err(|_| "notify.json 格式无效（详情已脱敏）")?;
        (config, legacy)
    };
    let mut names = HashSet::new();
    for hook in &config.hooks {
        if hook.name.trim().is_empty() || !names.insert(&hook.name) {
            return Err(format!("{source} 的 hook name 须非空且唯一"));
        }
        let url =
            reqwest::Url::parse(&hook.url).map_err(|_| format!("{source} URL 无效（已脱敏）"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(format!(
                "{source} URL 须为无内嵌凭据的 HTTP(S) 地址（已脱敏）"
            ));
        }
        hook.headers()?;
    }
    Ok(config)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OptionText {
    id: String,
    text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Event {
    task_id: String,
    created_ms: u64,
    hub: String,
    #[serde(flatten)]
    kind: EventKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum EventKind {
    Confirmation {
        title: String,
        question: String,
        options: Vec<OptionText>,
        question_id: String,
        version: String,
        runner: String,
    },
    TaskStatus {
        status: TaskStatus,
        dispatch_id: String,
        awaiting_verification: bool,
        #[serde(default)]
        needs_orchestrator: bool,
    },
}

impl Event {
    fn confirmation(rec: &TaskRecord) -> Option<Self> {
        if rec.deleted || !rec.archived.is_empty() {
            return None;
        }
        let confirmation = crate::ledger::control::pending_confirmation(rec)?;
        let question = &confirmation.question;
        if question.id.is_empty()
            || question.version.is_empty()
            || question.prompt.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            task_id: rec.id.clone(),
            created_ms: rec.updated_ms,
            hub: String::new(),
            kind: EventKind::Confirmation {
                title: rec.title.clone(),
                question: question.prompt.clone(),
                options: question
                    .options
                    .iter()
                    .map(|option| OptionText {
                        id: option.id.clone(),
                        text: option.label.clone(),
                    })
                    .collect(),
                question_id: question.id.clone(),
                version: question.version.clone(),
                runner: rec.runner.clone(),
            },
        })
    }

    fn task_status(rec: &TaskRecord, previous: Option<TaskStatus>) -> Option<Self> {
        if previous == Some(rec.status) || rec.deleted || rec.archive_moved() {
            return None;
        }
        match rec.status {
            TaskStatus::Done if rec.auto_archived() => {}
            TaskStatus::Paused if crate::ledger::control::pending_confirmation(rec).is_some() => {
                return None;
            }
            TaskStatus::Paused | TaskStatus::Failed | TaskStatus::NotExecuted => {}
            _ => return None,
        }
        Some(Self {
            task_id: rec.id.clone(),
            created_ms: rec.updated_ms,
            hub: String::new(),
            kind: EventKind::TaskStatus {
                status: rec.status,
                dispatch_id: rec.dispatch_id.clone(),
                awaiting_verification: rec.awaiting_receipt_review(),
                needs_orchestrator: rec.needs_orchestrator,
            },
        })
    }

    fn name(&self) -> &'static str {
        match self.kind {
            EventKind::Confirmation { .. } => "confirmation",
            EventKind::TaskStatus { .. } => "task_status",
        }
    }

    fn outbox_key(&self, hook: &str) -> serde_json::Result<Vec<u8>> {
        match &self.kind {
            // Preserve the key for existing confirmation outbox entries.
            EventKind::Confirmation {
                question_id,
                version,
                ..
            } => serde_json::to_vec(&(&self.task_id, question_id, version, hook)),
            EventKind::TaskStatus {
                status,
                dispatch_id,
                ..
            } => serde_json::to_vec(&(
                self.name(),
                &self.task_id,
                status,
                dispatch_id,
                self.created_ms,
                hook,
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    hook: String,
    payload: Event,
    attempts: u32,
    state: String,
    next_ms: u64,
    updated_ms: u64,
    result: String,
}

pub(crate) fn outbox(data: &Path) -> PathBuf {
    let path = data.join("runtime/notify/outbox");
    let legacy = data.join("notify/outbox");
    if !path.exists() && legacy.exists() {
        return legacy;
    }
    path
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn save(path: &Path, delivery: &Delivery) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = open_private(&tmp)?;
    file.set_len(0)?;
    serde_json::to_writer(&mut file, delivery).map_err(io::Error::other)?;
    file.flush()?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("通知路径无父目录"))?,
    )?
    .sync_all()
}

fn read(path: &Path) -> io::Result<Delivery> {
    serde_json::from_reader(File::open(path)?).map_err(|_| io::Error::other("通知投递记录损坏"))
}

fn paths(data: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(outbox(data)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    entries
        .filter_map(|entry| match entry {
            Ok(entry) if entry.path().extension().is_some_and(|ext| ext == "json") => {
                Some(Ok(entry.path()))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

fn enqueue(
    data: &Path,
    event: &Event,
    config: &Config,
    name: Option<&str>,
) -> io::Result<Vec<PathBuf>> {
    let hooks: Vec<_> = config
        .hooks
        .iter()
        .filter(|hook| hook.subscribes(event.name()) && name.is_none_or(|name| hook.name == name))
        .collect();
    if hooks.is_empty() {
        return Ok(Vec::new());
    }
    private_dir(&outbox(data))?;
    let mut queued = Vec::new();
    for hook in hooks {
        let key = event.outbox_key(&hook.name)?;
        let path = outbox(data).join(format!("{}.json", crate::sha256_hex(&key)));
        let lock = open_private(&path.with_extension("lock"))?;
        lock.lock()?;
        if !path.exists() {
            save(
                &path,
                &Delivery {
                    hook: hook.name.clone(),
                    payload: event.clone(),
                    attempts: 0,
                    state: "pending".into(),
                    next_ms: 0,
                    updated_ms: now_ms(),
                    result: String::new(),
                },
            )?;
        }
        queued.push(path);
    }
    Ok(queued)
}

fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

async fn deliver(
    path: &Path,
    config: &Config,
    client: &reqwest::Client,
    now: u64,
) -> io::Result<()> {
    let lock = open_private(&path.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    let mut delivery = read(path)?;
    // 崩溃发生在 POST 与落盘之间时，无法知道远端是否接收；保留不确定态，禁止盲重放。
    if delivery.state == "sending" {
        delivery.state = "uncertain".into();
        delivery.result = "上次投递中断，远端接收情况未知；未重发".into();
        delivery.updated_ms = now;
        return save(path, &delivery);
    }
    if delivery.state != "pending" || delivery.next_ms > now {
        return Ok(());
    }
    let Some(hook) = config
        .hooks
        .iter()
        .find(|hook| hook.name == delivery.hook && hook.subscribes(delivery.payload.name()))
    else {
        return Ok(());
    };
    let headers = hook.headers().map_err(io::Error::other)?;
    delivery.attempts += 1;
    delivery.state = "sending".into();
    delivery.updated_ms = now;
    save(path, &delivery)?;
    let response = client
        .post(&hook.url)
        .headers(headers)
        .json(&delivery.payload)
        .send()
        .await;
    let success = response
        .as_ref()
        .is_ok_and(|response| response.status().is_success());
    delivery.result = match response {
        Ok(response) => format!("HTTP {}", response.status().as_u16()),
        Err(error) if error.is_timeout() => "请求超时（详情已脱敏）".into(),
        Err(_) => "请求失败（详情已脱敏）".into(),
    };
    delivery.updated_ms = now_ms();
    if success {
        delivery.state = "delivered".into();
    } else if delivery.attempts >= MAX_ATTEMPTS {
        delivery.state = "failed".into();
    } else {
        delivery.state = "pending".into();
        delivery.next_ms = delivery.updated_ms + 1_000 * (1 << (delivery.attempts - 1));
    }
    save(path, &delivery)
}

struct Subscription {
    sender: mpsc::Sender<Event>,
    desktop: Option<tokio::sync::mpsc::UnboundedSender<TaskNotice>>,
    stop: Arc<AtomicBool>,
}

pub(crate) struct TaskNotice {
    pub(crate) owner: String,
    pub(crate) task_id: String,
    pub(crate) status: TaskStatus,
    pub(crate) awaiting_verification: bool,
    pub(crate) needs_orchestrator: bool,
    pub(crate) created_ms: u64,
}

static SUBSCRIBERS: OnceLock<Mutex<HashMap<PathBuf, Subscription>>> = OnceLock::new();

pub(crate) struct Service {
    data: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Service {
    fn disconnect(&self) {
        if let Some(subscribers) = SUBSCRIBERS.get() {
            let mut subscribers = subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if subscribers
                .get(&self.data)
                .is_some_and(|sub| Arc::ptr_eq(&sub.stop, &self.stop))
            {
                subscribers.remove(&self.data);
            }
        }
        self.stop.store(true, Ordering::Relaxed);
    }

    pub(crate) async fn shutdown(&mut self) {
        self.disconnect();
        if let Some(worker) = self.worker.take() {
            if !matches!(
                tokio::task::spawn_blocking(move || worker.join()).await,
                Ok(Ok(()))
            ) {
                crate::log_err(&self.data, "出站通知线程退出失败（详情已脱敏）");
            }
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.disconnect();
    }
}

pub(crate) fn saved(data: &Path, rec: &TaskRecord, previous: Option<TaskStatus>) {
    let Some(subscribers) = SUBSCRIBERS.get() else {
        return;
    };
    let subscribers = subscribers
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(sub) = subscribers.get(data) {
        let status_event = Event::task_status(rec, previous);
        if let (Some(desktop), Some(event)) = (&sub.desktop, &status_event) {
            if let EventKind::TaskStatus {
                status,
                awaiting_verification,
                needs_orchestrator,
                ..
            } = event.kind
            {
                if desktop
                    .send(TaskNotice {
                        owner: rec.source.from.clone(),
                        task_id: event.task_id.clone(),
                        status,
                        awaiting_verification,
                        needs_orchestrator,
                        created_ms: event.created_ms,
                    })
                    .is_err()
                {
                    crate::log_err(data, "任务状态未送达桌面通知队列");
                }
            }
        }
        for event in [Event::confirmation(rec), status_event]
            .into_iter()
            .flatten()
        {
            if sub.sender.send(event).is_err() {
                crate::log_err(data, "出站通知后台线程已退出，事件未入队");
            }
        }
    }
}

pub(crate) fn start(
    data: PathBuf,
    desktop: Option<tokio::sync::mpsc::UnboundedSender<TaskNotice>>,
) -> io::Result<Service> {
    let (sender, receiver) = mpsc::channel::<Event>();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker_data = data.clone();
    let mut service = Service {
        data: data.clone(),
        stop: stop.clone(),
        worker: None,
    };
    SUBSCRIBERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            data.clone(),
            Subscription {
                sender,
                desktop,
                stop: stop.clone(),
            },
        );
    service.worker = Some(
        std::thread::Builder::new()
            .name("rumi-notify".into())
            .spawn(move || {
                let result = run_worker(&worker_data, &worker_stop, receiver);
                if let Err(error) = result {
                    crate::log_err(&worker_data, &format!("出站通知线程失败：{error}"));
                }
            })?,
    );
    Ok(service)
}

fn run_worker(data: &Path, stop: &AtomicBool, receiver: mpsc::Receiver<Event>) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = {
        let _entered = runtime.enter();
        client().map_err(|_| io::Error::other("无法建立出站通知 HTTP 客户端"))?
    };
    let mut hub = None;
    let mut recovery = true;
    let mut previous_error = String::new();
    loop {
        let mut events = Vec::new();
        if !stop.load(Ordering::Relaxed) {
            match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(event) => events.push(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        events.extend(receiver.try_iter());
        if events.is_empty() && stop.load(Ordering::Relaxed) {
            break;
        }
        let config = match config(data) {
            Ok(config) => {
                previous_error.clear();
                config
            }
            Err(error) => {
                if previous_error != error {
                    crate::log_err(data, &error);
                    previous_error = error;
                }
                recovery = true;
                continue;
            }
        };
        if !config.hooks.iter().any(Hook::enabled) {
            recovery = true;
            continue;
        }
        let hub = hub.get_or_insert_with(|| crate::client::device::stable_device(data));
        let confirmations = config
            .hooks
            .iter()
            .any(|hook| hook.subscribes("confirmation"));
        if recovery && confirmations {
            let records = crate::ledger::task::matching(data, |_| true);
            events.extend(records.iter().filter_map(Event::confirmation));
        }
        recovery = !confirmations;
        for mut event in events {
            event.hub = hub.clone();
            if let Err(error) = enqueue(data, &event, &config, None) {
                crate::log_err(data, &format!("出站通知入队失败：{error}"));
            }
        }
        if stop.load(Ordering::Relaxed) {
            continue;
        }
        match paths(data) {
            Ok(paths) => {
                for path in paths {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Err(error) = runtime.block_on(deliver(&path, &config, &client, now_ms()))
                    {
                        crate::log_err(data, &format!("出站通知投递记录失败：{error}"));
                    }
                }
            }
            Err(error) => {
                crate::log_err(data, &format!("读取出站通知队列失败：{error}"));
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct Status {
    hook: String,
    task_id: String,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    question_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_status: Option<TaskStatus>,
    attempts: u32,
    state: String,
    next_ms: u64,
    updated_ms: u64,
    result: String,
}

fn status(data: &Path) -> io::Result<Vec<Status>> {
    let mut deliveries = paths(data)?
        .iter()
        .map(|path| read(path))
        .collect::<io::Result<Vec<_>>>()?;
    deliveries.sort_by_key(|delivery| std::cmp::Reverse(delivery.updated_ms));
    Ok(deliveries
        .into_iter()
        .take(20)
        .map(|delivery| {
            let event = delivery.payload.name();
            let (question_id, version, task_status) = match delivery.payload.kind {
                EventKind::Confirmation {
                    question_id,
                    version,
                    ..
                } => (Some(question_id), Some(version), None),
                EventKind::TaskStatus { status, .. } => (None, None, Some(status)),
            };
            Status {
                hook: delivery.hook,
                task_id: delivery.payload.task_id,
                event,
                question_id,
                version,
                task_status,
                attempts: delivery.attempts,
                state: delivery.state,
                next_ms: delivery.next_ms,
                updated_ms: delivery.updated_ms,
                result: delivery.result,
            }
        })
        .collect())
}

pub(crate) async fn entry(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    const TEST_USAGE: &str =
        "用法：rumi notify test [--name NAME] [--event confirmation|task_status]";
    let data = crate::cli::data_dir(None);
    match args.first().map(String::as_str) {
        Some("status") if args.len() == 1 => {
            let config = config(&data)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "enabled": config.hooks.iter().any(Hook::enabled),
                    "recent": status(&data)?,
                }))?
            );
        }
        Some("test") => {
            let mut name = None;
            let mut topic = None;
            for pair in args[1..].chunks(2) {
                match pair {
                    [flag, value] if flag == "--name" && name.is_none() && !value.is_empty() => {
                        name = Some(value.as_str());
                    }
                    [flag, value]
                        if flag == "--event"
                            && topic.is_none()
                            && matches!(value.as_str(), "confirmation" | "task_status") =>
                    {
                        topic = Some(value.as_str());
                    }
                    _ => return Err(TEST_USAGE.into()),
                }
            }
            let config = config(&data)?;
            let id = rumi_core::protocol::nid();
            let kind = if topic == Some("task_status") {
                EventKind::TaskStatus {
                    status: TaskStatus::Paused,
                    dispatch_id: id.clone(),
                    awaiting_verification: true,
                    needs_orchestrator: false,
                }
            } else {
                EventKind::Confirmation {
                    title: "出站通知测试".into(),
                    question: "这是一条测试通知，无需回答。".into(),
                    options: Vec::new(),
                    question_id: id.clone(),
                    version: "1".into(),
                    runner: String::new(),
                }
            };
            let event = Event {
                task_id: format!("notify-test-{id}"),
                created_ms: now_ms(),
                hub: crate::client::device::stable_device(&data),
                kind,
            };
            let queued = enqueue(&data, &event, &config, name)?;
            if queued.is_empty() {
                return Err(format!(
                    "未找到启用 {} 的 webhook；请检查本机通知配置（notify 节或 notify.json）和 --name",
                    event.name()
                )
                .into());
            }
            let client = client().map_err(|_| "无法建立出站通知 HTTP 客户端")?;
            let mut failed = false;
            for path in queued {
                loop {
                    deliver(&path, &config, &client, now_ms()).await?;
                    let delivery = read(&path)?;
                    if delivery.state != "pending" && delivery.state != "sending" {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "hook": delivery.hook,
                                "state": delivery.state,
                                "attempts": delivery.attempts,
                                "result": delivery.result,
                            }))?
                        );
                        failed |= delivery.state != "delivered";
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            if failed {
                return Err("测试通知投递失败；用 rumi notify status 查看脱敏结果".into());
            }
        }
        _ => return Err(format!("用法：rumi notify status；{TEST_USAGE}").into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::task;
    use axum::{extract::State, routing::post, Json, Router};
    use serde_json::{json, Value};

    #[test]
    fn upgrade_keeps_pending_legacy_notifications_visible() {
        let data = std::env::temp_dir().join(format!("rumi-notify-{}", rumi_core::protocol::nid()));
        let legacy = data.join("notify/outbox");
        std::fs::create_dir_all(&legacy).unwrap();
        let pending = legacy.join("pending.json");
        std::fs::write(&pending, b"{}").unwrap();

        assert_eq!(paths(&data).unwrap(), vec![pending]);
        assert!(!data.join("runtime").exists());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn saved_task_pushes_block_and_verified_completion_once() {
        let data = std::env::temp_dir().join(format!("rumi-notify-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/",
                post(
                    |State(sent): State<tokio::sync::mpsc::UnboundedSender<Value>>,
                     Json(payload): Json<Value>| async move {
                        sent.send(payload).unwrap();
                        axum::http::StatusCode::NO_CONTENT
                    },
                ),
            )
            .with_state(sent);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        std::fs::write(
            data.join("notify.json"),
            json!({"hooks":[{"name":"status-only", "url":url, "events":["task_status"]}]})
                .to_string(),
        )
        .unwrap();
        let mut service = start(data.clone(), None).unwrap();

        let mut record = TaskRecord {
            id: "card-1".into(),
            title: "not sent to webhook".into(),
            status: TaskStatus::Running,
            dispatch_id: "dispatch-1".into(),
            acceptance: vec!["check".into()],
            updated_ms: 1,
            ..TaskRecord::default()
        };
        task::save(&data, &record).unwrap();
        record.status = TaskStatus::Paused;
        record.delivery_dispatch_id = record.dispatch_id.clone();
        record.delivery_job = "receipt-1".into();
        record.delivery_result = "not sent to webhook".into();
        record.verification_repair_attempted = true;
        record.updated_ms = 2;
        task::save(&data, &record).unwrap();
        record.updated_ms = 3;
        task::save(&data, &record).unwrap();
        let mut unverified = record.clone();
        unverified.id = "unverified-card".into();
        unverified.status = TaskStatus::Done;
        task::save(&data, &unverified).unwrap();
        record.status = TaskStatus::Done;
        record.updated_ms = 5;
        record.verification_repair_attempted = false;
        record.acceptance_result = vec![rumi_core::protocol::AcceptanceResult {
            text: "check".into(),
            result: "pass".into(),
            evidence: "confirmed".into(),
            step: 0,
        }];
        task::save(&data, &record).unwrap();
        assert!(task::load(&data, &record.id).unwrap().auto_archived());
        service.shutdown().await;
        let mut service = start(data.clone(), None).unwrap();

        let mut payloads = Vec::new();
        for _ in 0..2 {
            payloads.push(
                tokio::time::timeout(Duration::from_secs(5), received.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        payloads.sort_by_key(|payload| payload["created_ms"].as_u64().unwrap());
        for (payload, (status, at, awaiting)) in payloads
            .iter()
            .zip([("paused", 2, true), ("done", 5, false)])
        {
            assert_eq!(
                *payload,
                json!({
                    "event": "task_status",
                    "task_id": "card-1",
                    "status": status,
                    "dispatch_id": "dispatch-1",
                    "awaiting_verification": awaiting,
                    "needs_orchestrator": false,
                    "created_ms": at,
                    "hub": payload["hub"],
                })
            );
        }
        service.shutdown().await;
        let delivered = status(&data).unwrap();
        assert_eq!(delivered.len(), 2);
        assert!(!data.join("notify").exists());
        assert!(delivered.iter().all(|row| row.state == "delivered"));
        assert!(received.try_recv().is_err());
        server.abort();
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn existing_confirmation_payload_and_dedup_key_are_unchanged() {
        let old = json!({
            "event": "confirmation", "task_id": "card-1", "title": "Title",
            "question": "Proceed?", "options": [{"id":"yes","text":"Yes"}],
            "question_id": "q", "version": "7", "runner": "runner",
            "created_ms": 42, "hub": "hub",
        });
        let event: Event = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(
            event.outbox_key("bridge").unwrap(),
            br#"["card-1","q","7","bridge"]"#
        );
        assert_eq!(serde_json::to_value(event).unwrap(), old);
    }

    /// 合并文件的 notify 节生效。
    #[test]
    fn config_reads_notify_section() {
        let dir = std::env::temp_dir().join(format!("rumi-notify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"notify":{"hooks":[{"name":"a","url":"https://example.invalid/hook","events":["task"]}]}}"#,
        )
        .expect("写配置");
        let config = config(&dir).expect("读到 notify 节");
        assert_eq!(config.hooks.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
