use std::process::Stdio;
use std::time::Duration;

use rumi_core::protocol::{Phase, ServerMsg};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

use super::types::LocalJobEvent;
use crate::executor::{Process, PythonAdapter};

pub(super) enum Backend {
    Process(std::path::PathBuf, Process),
    Python(PythonAdapter),
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
enum Reply {
    Note(String),
    Done(String),
    Error(String),
}

pub(super) async fn run(
    job_id: String,
    backend: Result<Backend, String>,
    request: ServerMsg,
    duty: String,
    mut cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<LocalJobEvent>,
) {
    let publish = |phase, text| {
        events.send(LocalJobEvent::Prog {
            job_id: job_id.clone(),
            phase,
            text,
            gateway_diag: None,
        })
    };
    let work = async {
        let backend = backend?;
        let ServerMsg::Job {
            text,
            transcript,
            chat,
            foreground,
            images,
            ..
        } = request
        else {
            return Err("执行器未收到任务请求；未执行".into());
        };
        if chat || foreground || !images.is_empty() {
            return Err("该执行器只接普通文本任务；未执行".into());
        }
        let adapter = match backend {
            Backend::Process(directory, process) => {
                return process.run(&directory, &process.argv(&text)?).await;
            }
            Backend::Python(adapter) => adapter,
        };
        let transcript: Vec<_> = transcript
            .into_iter()
            .filter(|line| {
                matches!(
                    line.from.as_str(),
                    crate::ledger::context::STATE_FROM | crate::task_ops::CONTINUE_FROM
                )
            })
            .collect();
        let input = serde_json::to_vec(&serde_json::json!({
            "job_id": job_id, "text": text, "transcript": transcript, "duty": duty
        }))
        .map_err(|error| format!("编码执行器输入失败：{error}"))?;

        let mut command = tokio::process::Command::new("python3");
        command
            .args(["-IB", "-c", include_str!("external_executor.py")])
            .arg(adapter.runtime)
            .arg(adapter.script)
            .envs(adapter.env_files)
            .current_dir(adapter.directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动 Python 执行器失败：{error}"))?;
        let pid_file = record_task_pid(&job_id, child.id());
        let _group = ProcessGroup(child.id(), pid_file);
        let mut stdin = child.stdin.take().expect("piped adapter stdin");
        stdin
            .write_all(&input)
            .await
            .map_err(|error| format!("传递任务失败：{error}"))?;
        drop(stdin);
        let mut stdout = child.stdout.take().expect("piped adapter stdout");
        let output = loop {
            match rumi_core::wire::read_msg::<Reply>(&mut stdout).await {
                Ok(Reply::Note(text)) => {
                    if publish(Phase::Note, text).is_err() {
                        return Err("Hub 已停止接收执行器进度".into());
                    }
                }
                Ok(Reply::Done(text)) => break Ok(text),
                Ok(Reply::Error(text)) => break Err(text),
                Err(error) => {
                    return Err(format!(
                        "未收到有效执行器回执：{error}；请核对远端状态，勿盲目重发"
                    ))
                }
            }
        };
        let status = child
            .wait()
            .await
            .map_err(|error| format!("等待执行器退出失败：{error}"))?;
        if !status.success() {
            return Err(format!(
                "执行器异常退出（{status}）；请核对远端状态，勿盲目重发"
            ));
        }
        output
    };

    let outcome = tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => return,
        result = tokio::time::timeout(Duration::from_secs(3600), work) => {
            result.unwrap_or_else(|_| Err("执行器超时；请核对远端状态，勿盲目重发".into()))
        }
    };
    let (phase, text) = match outcome {
        Ok(text) => (Phase::Done, text),
        Err(error) => (Phase::Error, error),
    };
    let _ = publish(phase, text);
}

fn record_task_pid(job_id: &str, pid: Option<u32>) -> Option<std::path::PathBuf> {
    let pid = pid?;
    let data = crate::data_dir()?;
    let dir = data.join("runtime").join("task-pids");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{job_id}.pid"));
    let _ = std::fs::write(&path, pid.to_string());
    Some(path)
}

struct ProcessGroup(Option<u32>, Option<std::path::PathBuf>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        crate::agent::llm::kill_pid(self.0);
        if let Some(path) = self.1.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
