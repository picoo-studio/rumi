use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::jobs::task::TaskRecord;
use crate::protocol::now_ms;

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
                .map_err(|_| "notify.json 包含无效 header 名称（已脱敏）")?;
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| "notify.json 包含无效 header 值（已脱敏）")?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(headers)
    }

    fn confirmation(&self) -> bool {
        self.events.iter().any(|event| event == "confirmation")
    }
}

fn config(data: &Path) -> Result<Config, String> {
    let bytes = match std::fs::read(data.join("notify.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(_) => return Err("无法读取 notify.json（详情已脱敏）".into()),
    };
    // serde/reqwest 错误可能带原始值，绝不将其传给日志或 CLI。
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|_| "notify.json 格式无效（详情已脱敏）")?;
    let mut names = HashSet::new();
    for hook in &config.hooks {
        if hook.name.trim().is_empty() || !names.insert(&hook.name) {
            return Err("notify.json 的 hook name 须非空且唯一".into());
        }
        let url = reqwest::Url::parse(&hook.url).map_err(|_| "notify.json URL 无效（已脱敏）")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("notify.json URL 须为无内嵌凭据的 HTTP(S) 地址（已脱敏）".into());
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
    event: String,
    task_id: String,
    title: String,
    question: String,
    options: Vec<OptionText>,
    question_id: String,
    version: String,
    runner: String,
    created_ms: u64,
    hub: String,
}

impl Event {
    fn task(rec: &TaskRecord) -> Option<Self> {
        if rec.deleted || !rec.archived.is_empty() {
            return None;
        }
        let confirmation = crate::jobs::control::pending_confirmation(rec)?;
        let question = &confirmation.question;
        if question.id.is_empty()
            || question.version.is_empty()
            || question.prompt.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            event: "confirmation".into(),
            task_id: rec.id.clone(),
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
            created_ms: rec.updated_ms,
            hub: String::new(),
        })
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

fn outbox(data: &Path) -> PathBuf {
    data.join("notify").join("outbox")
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
        .filter(|hook| hook.confirmation() && name.is_none_or(|name| hook.name == name))
        .collect();
    if hooks.is_empty() {
        return Ok(Vec::new());
    }
    private_dir(&outbox(data))?;
    let mut queued = Vec::new();
    for hook in hooks {
        let key = serde_json::to_vec(&(
            &event.task_id,
            &event.question_id,
            &event.version,
            &hook.name,
        ))?;
        let path = outbox(data).join(format!("{:x}.json", Sha256::digest(key)));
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
        .find(|hook| hook.name == delivery.hook && hook.confirmation())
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
    stop: Arc<AtomicBool>,
}

static SUBSCRIBERS: OnceLock<Mutex<HashMap<PathBuf, Subscription>>> = OnceLock::new();

pub(crate) struct Service {
    data: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Service {
    fn disconnect(&self) {
        self.stop.store(true, Ordering::Relaxed);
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

pub(crate) fn saved(data: &Path, rec: &TaskRecord) {
    let Some(subscribers) = SUBSCRIBERS.get() else {
        return;
    };
    let subscribers = subscribers
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(sub) = subscribers.get(data) {
        if let Some(event) = Event::task(rec) {
            if sub.sender.send(event).is_err() {
                crate::log_err(data, "出站通知后台线程已退出，事件未入队");
            }
        }
    }
}

pub(crate) fn start(data: PathBuf) -> io::Result<Service> {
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
    while !stop.load(Ordering::Relaxed) {
        let mut events = Vec::new();
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(event) => events.push(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        events.extend(receiver.try_iter());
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
        if !config.hooks.iter().any(Hook::confirmation) {
            recovery = true;
            continue;
        }
        let hub = hub.get_or_insert_with(|| crate::client::device::stable_device(data));
        if recovery {
            let records = crate::jobs::task::matching(data, |_| true);
            events.extend(records.iter().filter_map(Event::task));
            recovery = false;
        }
        for mut event in events {
            event.hub = hub.clone();
            if let Err(error) = enqueue(data, &event, &config, None) {
                crate::log_err(data, &format!("出站通知入队失败：{error}"));
            }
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
    question_id: String,
    version: String,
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
        .map(|delivery| Status {
            hook: delivery.hook,
            task_id: delivery.payload.task_id,
            question_id: delivery.payload.question_id,
            version: delivery.payload.version,
            attempts: delivery.attempts,
            state: delivery.state,
            next_ms: delivery.next_ms,
            updated_ms: delivery.updated_ms,
            result: delivery.result,
        })
        .collect())
}

pub(crate) async fn entry(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let data = crate::cli::data_dir(None);
    match args.first().map(String::as_str) {
        Some("status") if args.len() == 1 => {
            let config = config(&data)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "enabled": config.hooks.iter().any(Hook::confirmation),
                    "recent": status(&data)?,
                }))?
            );
        }
        Some("test") => {
            let name = match &args[1..] {
                [] => None,
                [flag, name] if flag == "--name" && !name.is_empty() => Some(name.as_str()),
                _ => return Err("用法：rumi notify test [--name NAME]".into()),
            };
            let config = config(&data)?;
            let id = crate::protocol::nid();
            let event = Event {
                event: "confirmation".into(),
                task_id: format!("notify-test-{id}"),
                title: "出站通知测试".into(),
                question: "这是一条测试通知，无需回答。".into(),
                options: Vec::new(),
                question_id: id,
                version: "1".into(),
                runner: String::new(),
                created_ms: now_ms(),
                hub: crate::client::device::stable_device(&data),
            };
            let queued = enqueue(&data, &event, &config, name)?;
            if queued.is_empty() {
                return Err(
                    "未找到启用 confirmation 的 webhook；请检查本机 notify.json 和 --name".into(),
                );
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
        _ => return Err("用法：rumi notify test [--name NAME] | status".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{json, Value};
    use tokio::sync::mpsc as async_mpsc;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            Self(crate::test_util::scratch())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn record() -> TaskRecord {
        TaskRecord {
            id: "fiction-task".into(),
            title: "虚构事项".into(),
            runner: "fiction-runner".into(),
            updated_ms: 123,
            confirmation: Some(crate::protocol::TaskConfirmation {
                withdrawn: false,
                step: 0,
                question: crate::protocol::TaskQuestion {
                    id: "fiction-question".into(),
                    version: "fiction-version".into(),
                    title: "虚构问题".into(),
                    prompt: "选择测试方案".into(),
                    options: vec![crate::protocol::TaskOption {
                        id: "fiction-choice".into(),
                        label: "测试方案".into(),
                        ..Default::default()
                    }],
                    allow_input: true,
                    ..Default::default()
                },
                answer: None,
            }),
            ..Default::default()
        }
    }

    fn write_config(data: &Path, url: &str) -> Config {
        std::fs::write(
            data.join("notify.json"),
            json!({"hooks":[{
                "name":"fiction-hook",
                "url":url,
                "headers":{"X-Fiction-Secret":"fiction-secret"},
                "events":["confirmation"]
            }]})
            .to_string(),
        )
        .unwrap();
        config(data).unwrap_or_else(|error| panic!("{error}"))
    }

    async fn server(
        status: StatusCode,
    ) -> (
        String,
        async_mpsc::UnboundedReceiver<(HeaderMap, Value)>,
        tokio::task::JoinHandle<()>,
    ) {
        let (sender, receiver) = async_mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/",
                post(
                    move |State(sender): State<async_mpsc::UnboundedSender<(HeaderMap, Value)>>,
                          headers: HeaderMap,
                          Json(body): Json<Value>| async move {
                        sender.send((headers, body)).unwrap();
                        // 响应正文和 Location 故意含虚构密钥，均不得落盘或出现在状态中。
                        (status, [("location", "/fiction-secret")], "fiction-secret")
                    },
                ),
            )
            .with_state(sender);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, receiver, task)
    }

    #[test]
    fn notify_extracts_only_unanswered_questions_including_blocked() {
        let mut rec = record();
        for state in [
            crate::jobs::task::TaskStatus::Running,
            crate::jobs::task::TaskStatus::Blocked,
        ] {
            rec.status = state;
            let event = Event::task(&rec).unwrap();
            assert_eq!(event.options[0].text, "测试方案");
            assert_eq!(event.version, "fiction-version");
        }
        rec.confirmation.as_mut().unwrap().withdrawn = true;
        assert!(Event::task(&rec).is_none());
        rec.confirmation.as_mut().unwrap().withdrawn = false;
        rec.confirmation.as_mut().unwrap().answer = Some(crate::protocol::TaskAnswer::default());
        assert!(Event::task(&rec).is_none());
        rec.confirmation = None;
        assert!(Event::task(&rec).is_none());
    }

    #[test]
    fn notify_missing_config_disabled_and_invalid_config_redacted() {
        let dir = Scratch::new();
        assert!(config(&dir.0)
            .unwrap_or_else(|error| panic!("{error}"))
            .hooks
            .is_empty());
        let event = Event::task(&record()).unwrap();
        assert!(enqueue(&dir.0, &event, &Config::default(), None)
            .unwrap()
            .is_empty());
        assert!(!outbox(&dir.0).exists());
        for value in [
            r#"{"hooks":[{"name":"fiction","url":"fiction-secret"}]}"#,
            r#"{"hooks":[{"name":"fiction","url":"http://127.0.0.1/","headers":{"X-Test":["fiction-secret"]},"events":["confirmation"]}]}"#,
            r#"{"hooks":[{"name":"fiction","url":"http://127.0.0.1/","headers":{"X-Test":"fiction-secret\n"},"events":["confirmation"]}]}"#,
        ] {
            std::fs::write(dir.0.join("notify.json"), value).unwrap();
            let error = config(&dir.0).err().unwrap();
            assert!(!error.contains("fiction-secret"), "{error}");
        }
    }

    #[tokio::test]
    async fn notify_posts_exact_payload_and_persistently_deduplicates_per_hook_version() {
        let dir = Scratch::new();
        let (url, mut receiver, server) = server(StatusCode::OK).await;
        let config = write_config(&dir.0, &url);
        let mut event = Event::task(&record()).unwrap();
        event.hub = "fiction-hub".into();
        let path = enqueue(&dir.0, &event, &config, None).unwrap().remove(0);
        let client = client().unwrap();
        deliver(&path, &config, &client, now_ms()).await.unwrap();
        let (headers, body) = receiver.recv().await.unwrap();
        assert_eq!(headers["x-fiction-secret"], "fiction-secret");
        assert_eq!(
            body,
            json!({
                "event":"confirmation", "task_id":"fiction-task", "title":"虚构事项",
                "question":"选择测试方案", "options":[{"id":"fiction-choice","text":"测试方案"}],
                "question_id":"fiction-question", "version":"fiction-version",
                "runner":"fiction-runner", "created_ms":123, "hub":"fiction-hub"
            })
        );
        let reloaded = super::config(&dir.0).unwrap_or_else(|error| panic!("{error}"));
        let again = enqueue(&dir.0, &event, &reloaded, None).unwrap();
        assert_eq!(again, vec![path.clone()]);
        deliver(&path, &reloaded, &client, u64::MAX).await.unwrap();
        assert_eq!(read(&path).unwrap().attempts, 1);
        assert!(receiver.try_recv().is_err());
        let disk = std::fs::read_to_string(&path).unwrap();
        let output = serde_json::to_string(&status(&dir.0).unwrap()).unwrap();
        for text in [disk, output] {
            assert!(!text.contains("fiction-secret"));
            assert!(!text.contains("headers"));
            assert!(!text.contains(&url));
        }
        event.version = "fiction-version-2".into();
        let next = enqueue(&dir.0, &event, &config, Some("fiction-hook"))
            .unwrap()
            .remove(0);
        assert_ne!(next, path);
        deliver(&next, &config, &client, now_ms()).await.unwrap();
        assert_eq!(
            receiver.recv().await.unwrap().1["version"],
            "fiction-version-2"
        );
        assert!(enqueue(&dir.0, &event, &config, Some("other-fiction-hook"))
            .unwrap()
            .is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn notify_retries_exponentially_at_most_five_times_and_survives_reload() {
        let dir = Scratch::new();
        let (url, mut receiver, server) = server(StatusCode::SERVICE_UNAVAILABLE).await;
        let config = write_config(&dir.0, &url);
        let path = enqueue(&dir.0, &Event::task(&record()).unwrap(), &config, None)
            .unwrap()
            .remove(0);
        let client = client().unwrap();
        for attempt in 1..=MAX_ATTEMPTS {
            let before = read(&path).unwrap();
            deliver(&path, &config, &client, before.next_ms)
                .await
                .unwrap();
            receiver.recv().await.unwrap();
            let after = read(&path).unwrap();
            assert_eq!(after.attempts, attempt);
            assert_eq!(after.result, "HTTP 503");
            if attempt < MAX_ATTEMPTS {
                assert_eq!(
                    after.next_ms - after.updated_ms,
                    1_000 * (1 << (attempt - 1))
                );
                assert_eq!(after.state, "pending");
                deliver(&path, &config, &client, after.next_ms - 1)
                    .await
                    .unwrap();
                assert!(receiver.try_recv().is_err());
            } else {
                assert_eq!(after.state, "failed");
            }
        }
        enqueue(&dir.0, &Event::task(&record()).unwrap(), &config, None).unwrap();
        deliver(&path, &config, &client, u64::MAX).await.unwrap();
        assert_eq!(read(&path).unwrap().attempts, 6);
        assert!(receiver.try_recv().is_err());
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn notify_disabled_pauses_retries_and_interrupted_send_is_not_replayed() {
        let dir = Scratch::new();
        let (url, mut receiver, server) = server(StatusCode::OK).await;
        let config = write_config(&dir.0, &url);
        let path = enqueue(&dir.0, &Event::task(&record()).unwrap(), &config, None)
            .unwrap()
            .remove(0);
        let client = client().unwrap();
        std::fs::remove_file(dir.0.join("notify.json")).unwrap();
        let disabled = super::config(&dir.0).unwrap_or_else(|error| panic!("{error}"));
        deliver(&path, &disabled, &client, u64::MAX).await.unwrap();
        assert_eq!(read(&path).unwrap().attempts, 0);
        let mut interrupted = read(&path).unwrap();
        interrupted.state = "sending".into();
        interrupted.attempts = 1;
        save(&path, &interrupted).unwrap();
        deliver(&path, &config, &client, now_ms()).await.unwrap();
        assert_eq!(read(&path).unwrap().state, "uncertain");
        assert!(receiver.try_recv().is_err());
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn notify_does_not_follow_redirect_or_log_response_secrets() {
        let dir = Scratch::new();
        let (url, mut receiver, server) = server(StatusCode::TEMPORARY_REDIRECT).await;
        let config = write_config(&dir.0, &url);
        let path = enqueue(&dir.0, &Event::task(&record()).unwrap(), &config, None)
            .unwrap()
            .remove(0);
        deliver(&path, &config, &client().unwrap(), now_ms())
            .await
            .unwrap();
        receiver.recv().await.unwrap();
        let delivery = read(&path).unwrap();
        assert_eq!(delivery.result, "HTTP 307");
        assert_eq!(delivery.state, "pending");
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("fiction-secret"));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn notify_hub_snapshot_changes_are_background_and_restart_safe() {
        let dir = Scratch::new();
        let (url, mut receiver, server) = server(StatusCode::OK).await;
        write_config(&dir.0, &url);
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), dir.0.clone())
            .await
            .unwrap();
        let mut rec = record();
        rec.status = crate::jobs::task::TaskStatus::Blocked;
        crate::jobs::task::save(&dir.0, &rec).unwrap();
        let (_, payload) = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload["task_id"], rec.id);
        assert!(!payload["hub"].as_str().unwrap().is_empty());
        // 模拟新问题版本；旧版本的重复任务保存不能再发。
        crate::jobs::task::save(&dir.0, &rec).unwrap();
        rec.confirmation.as_mut().unwrap().question.version = "fiction-v2".into();
        crate::jobs::task::save(&dir.0, &rec).unwrap();
        let (_, payload) = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload["version"], "fiction-v2");
        // 等结果落盘后重启，不能重新投递成功记录。
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if status(&dir.0)
                    .unwrap()
                    .iter()
                    .filter(|row| row.state == "delivered")
                    .count()
                    == 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        hub.shutdown().await;
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), dir.0.clone())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1200), receiver.recv())
                .await
                .is_err()
        );
        hub.shutdown().await;
        server.abort();
        let _ = server.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn notify_slow_webhook_does_not_block_hub_login_or_task_save() {
        let dir = Scratch::new();
        let (entered, mut received) = async_mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = release.clone();
        let app = Router::new().route(
            "/",
            post(move || {
                let entered = entered.clone();
                let gate = gate.clone();
                async move {
                    entered.send(()).unwrap();
                    let _permit = gate.acquire().await.unwrap();
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_config(
            &dir.0,
            &format!("http://{}/", listener.local_addr().unwrap()),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), dir.0.clone())
            .await
            .unwrap();
        let rec = record();
        crate::jobs::task::save(&dir.0, &rec).unwrap();
        tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut socket = tokio::net::TcpStream::connect(hub.addr).await.unwrap();
            crate::wire::write_msg(
                &mut socket,
                &crate::protocol::ClientMsg::Join {
                    name: "fiction-observer".into(),
                    token: String::new(),
                    agent: false,
                    editor: false,
                    silent: true,
                    device: "fiction-device".into(),
                    client_kind: crate::protocol::ClientKind::Desktop,
                    session: String::new(),
                },
            )
            .await
            .unwrap();
            crate::wire::read_msg::<crate::protocol::ServerMsg>(&mut socket)
                .await
                .unwrap();
            crate::jobs::task::save(&dir.0, &rec).unwrap();
        })
        .await
        .expect("webhook 等待期间 Hub 仍须可处理登录及任务保存");
        release.add_permits(1);
        hub.shutdown().await;
        server.abort();
        let _ = server.await;
    }
}
