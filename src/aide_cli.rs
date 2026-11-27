use serde_json::json;

pub(crate) async fn entry(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Action::Help) => {
            print_help();
            0
        }
        Ok(Action::Create { title, as_json }) => run_create(&title, as_json).await,
        Ok(Action::Send {
            session_id,
            magic_link,
            text,
        }) => run_send(session_id.as_deref(), magic_link.as_deref(), &text).await,
        Ok(Action::Answer {
            session_id,
            magic_link,
            text,
        }) => run_answer(session_id.as_deref(), magic_link.as_deref(), &text).await,
        Ok(Action::Stop {
            session_id,
            magic_link,
        }) => run_stop(session_id.as_deref(), magic_link.as_deref()).await,
        Err(message) => {
            eprintln!("rumi aide: {message}");
            2
        }
    }
}

enum Action {
    Help,
    Create {
        title: String,
        as_json: bool,
    },
    Send {
        session_id: Option<String>,
        magic_link: Option<String>,
        text: String,
    },
    Answer {
        session_id: Option<String>,
        magic_link: Option<String>,
        text: String,
    },
    Stop {
        session_id: Option<String>,
        magic_link: Option<String>,
    },
}

fn parse(args: &[String]) -> Result<Action, String> {
    if args.is_empty() {
        return Ok(Action::Help);
    }
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        return Ok(Action::Help);
    }
    let Some(command) = args.first().map(String::as_str) else {
        return Ok(Action::Help);
    };
    match command {
        "create" => parse_create(&args[1..]),
        "send" => parse_send_like(&args[1..], true),
        "answer" => parse_send_like(&args[1..], false),
        "stop" => parse_stop(&args[1..]),
        _ => Err("不再支持 `rumi aide TEXT` 发卡；请改用 `rumi task`，并在任务内使用原生 AIDE（rumi aide create/send/answer/stop）".into()),
    }
}

fn parse_create(args: &[String]) -> Result<Action, String> {
    let mut title = None;
    let mut as_json = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--title" => {
                title = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --title 值".to_string())?
                        .to_string(),
                );
            }
            "--json" => as_json = true,
            "-h" | "--help" => return Ok(Action::Help),
            "--host" | "--port" | "--token" | "--data" => {
                it.next().ok_or_else(|| format!("缺少 {arg} 值"))?;
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let title = title
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "create 需要 --title".to_string())?;
    Ok(Action::Create { title, as_json })
}

fn parse_send_like(args: &[String], send: bool) -> Result<Action, String> {
    let mut session_id = None;
    let mut magic_link = None;
    let mut text = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--session-id" => {
                session_id = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --session-id 值".to_string())?
                        .to_string(),
                );
            }
            "--magic-link" => {
                magic_link = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --magic-link 值".to_string())?
                        .to_string(),
                );
            }
            "--text" => {
                text = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --text 值".to_string())?
                        .to_string(),
                );
            }
            "-h" | "--help" => return Ok(Action::Help),
            "--host" | "--port" | "--token" | "--data" => {
                it.next().ok_or_else(|| format!("缺少 {arg} 值"))?;
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let text = text
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "缺少 --text".to_string())?;
    let session_id = session_id.filter(|value| !value.trim().is_empty());
    let magic_link = magic_link.filter(|value| !value.trim().is_empty());
    if session_id.is_none() && magic_link.is_none() {
        return Err("send/answer 需要 --session-id 或 --magic-link".to_string());
    }
    if send {
        Ok(Action::Send {
            session_id,
            magic_link,
            text,
        })
    } else {
        Ok(Action::Answer {
            session_id,
            magic_link,
            text,
        })
    }
}

fn parse_stop(args: &[String]) -> Result<Action, String> {
    let mut session_id = None;
    let mut magic_link = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--session-id" => {
                session_id = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --session-id 值".to_string())?
                        .to_string(),
                );
            }
            "--magic-link" => {
                magic_link = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --magic-link 值".to_string())?
                        .to_string(),
                );
            }
            "-h" | "--help" => return Ok(Action::Help),
            "--host" | "--port" | "--token" | "--data" => {
                it.next().ok_or_else(|| format!("缺少 {arg} 值"))?;
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let session_id = session_id.filter(|value| !value.trim().is_empty());
    let magic_link = magic_link.filter(|value| !value.trim().is_empty());
    if session_id.is_none() && magic_link.is_none() {
        return Err("stop 需要 --session-id 或 --magic-link".to_string());
    }
    Ok(Action::Stop {
        session_id,
        magic_link,
    })
}

async fn run_create(title: &str, as_json: bool) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => match client.create_session(title).await {
            Ok(session) => {
                if as_json {
                    println!("{}", json!({"session_id":session.session_id}));
                } else {
                    println!("session_id={}", session.session_id);
                }
                0
            }
            Err(error) => {
                eprintln!("rumi aide create: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("rumi aide create: {error}");
            1
        }
    }
}

async fn run_send(session_id: Option<&str>, magic_link: Option<&str>, text: &str) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => {
            let result = match (session_id, magic_link) {
                (Some(session_id), _) => client.send_prompt(session_id, text).await,
                (None, Some(magic_link)) => {
                    client.send_prompt_with_magic_link(magic_link, text).await
                }
                (None, None) => Err(crate::aide::Error::InvalidRequest(
                    "send 需要 --session-id 或 --magic-link",
                )),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("rumi aide send: {error}");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("rumi aide send: {error}");
            1
        }
    }
}

async fn run_answer(session_id: Option<&str>, magic_link: Option<&str>, text: &str) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => {
            let result = match (session_id, magic_link) {
                (Some(session_id), _) => client.send_answer(session_id, text).await,
                (None, Some(magic_link)) => {
                    client.send_answer_with_magic_link(magic_link, text).await
                }
                (None, None) => Err(crate::aide::Error::InvalidRequest(
                    "answer 需要 --session-id 或 --magic-link",
                )),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("rumi aide answer: {error}");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("rumi aide answer: {error}");
            1
        }
    }
}

async fn run_stop(session_id: Option<&str>, magic_link: Option<&str>) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => {
            let result = match (session_id, magic_link) {
                (Some(session_id), _) => client.interrupt(session_id).await,
                (None, Some(magic_link)) => client.interrupt_with_magic_link(magic_link).await,
                (None, None) => Err(crate::aide::Error::InvalidRequest(
                    "stop 需要 --session-id 或 --magic-link",
                )),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("rumi aide stop: {error}");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("rumi aide stop: {error}");
            1
        }
    }
}

fn print_help() {
    println!(
        "\
rumi aide

用法
  rumi aide sessions [--page N] [--size N]
  rumi aide show SESSION_ID [--since TIMESTAMP]
  rumi aide create --title TEXT [--json]
  rumi aide send --session-id ID --text TEXT
  rumi aide answer --session-id ID --text TEXT
  rumi aide stop --session-id ID
  # 兼容：也可传 --magic-link（仅 ws/wss）
"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_create_accepts_forwarded_hub_flags() {
        let args = vec![
            "create".to_string(),
            "--title".to_string(),
            "test".to_string(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            "8787".to_string(),
            "--token".to_string(),
            "secret".to_string(),
        ];
        let action = parse(&args).expect("create should parse");
        assert!(matches!(action, Action::Create { .. }));
    }

    #[test]
    fn parse_send_accepts_forwarded_hub_flags() {
        let args = vec![
            "send".to_string(),
            "--session-id".to_string(),
            "fictional-session".to_string(),
            "--text".to_string(),
            "hello".to_string(),
            "--data".to_string(),
            "/tmp/rumi".to_string(),
        ];
        let action = parse(&args).expect("send should parse");
        assert!(matches!(action, Action::Send { .. }));
    }

    #[test]
    fn parse_rejects_legacy_send_usage() {
        match parse(&["legacy".into()]) {
            Ok(_) => panic!("legacy send must fail"),
            Err(error) => assert!(error.contains("不再支持 `rumi aide TEXT` 发卡")),
        }
    }
}
