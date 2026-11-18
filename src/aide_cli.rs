use serde_json::json;

pub(crate) async fn entry(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Action::Help) => {
            print_help();
            0
        }
        Ok(Action::LegacySend(legacy)) => crate::client::send::entry(&legacy).await,
        Ok(Action::Create { title, as_json }) => run_create(&title, as_json).await,
        Ok(Action::Send { magic_link, text }) => run_send(&magic_link, &text).await,
        Ok(Action::Answer { magic_link, text }) => run_answer(&magic_link, &text).await,
        Ok(Action::Stop { magic_link }) => run_stop(&magic_link).await,
        Err(message) => {
            eprintln!("rumi aide: {message}");
            2
        }
    }
}

enum Action {
    Help,
    LegacySend(Vec<String>),
    Create { title: String, as_json: bool },
    Send { magic_link: String, text: String },
    Answer { magic_link: String, text: String },
    Stop { magic_link: String },
}

fn parse(args: &[String]) -> Result<Action, String> {
    if args.is_empty() {
        return Ok(Action::LegacySend(vec!["--type".into(), "aide".into()]));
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
        _ => {
            let mut legacy = vec!["--type".into(), "aide".into()];
            legacy.extend(args.iter().cloned());
            Ok(Action::LegacySend(legacy))
        }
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
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let title = title
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "create 需要 --title".to_string())?;
    Ok(Action::Create { title, as_json })
}

fn parse_send_like(args: &[String], send: bool) -> Result<Action, String> {
    let mut magic_link = None;
    let mut text = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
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
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let magic_link = magic_link
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "缺少 --magic-link".to_string())?;
    let text = text
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "缺少 --text".to_string())?;
    if send {
        Ok(Action::Send { magic_link, text })
    } else {
        Ok(Action::Answer { magic_link, text })
    }
}

fn parse_stop(args: &[String]) -> Result<Action, String> {
    let mut magic_link = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--magic-link" => {
                magic_link = Some(
                    it.next()
                        .ok_or_else(|| "缺少 --magic-link 值".to_string())?
                        .to_string(),
                );
            }
            "-h" | "--help" => return Ok(Action::Help),
            other => return Err(format!("未知参数 {other}")),
        }
    }
    let magic_link = magic_link
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "stop 需要 --magic-link".to_string())?;
    Ok(Action::Stop { magic_link })
}

async fn run_create(title: &str, as_json: bool) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => match client.create_session(title).await {
            Ok(session) => {
                if as_json {
                    println!(
                        "{}",
                        json!({"session_id":session.session_id,"magic_link":session.magic_link})
                    );
                } else {
                    println!("session_id={}", session.session_id);
                    println!("magic_link={}", session.magic_link);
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

async fn run_send(magic_link: &str, text: &str) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => match client.send_prompt(magic_link, text).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("rumi aide send: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("rumi aide send: {error}");
            1
        }
    }
}

async fn run_answer(magic_link: &str, text: &str) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => match client.send_answer(magic_link, text).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("rumi aide answer: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("rumi aide answer: {error}");
            1
        }
    }
}

async fn run_stop(magic_link: &str) -> i32 {
    match crate::aide::Client::configured() {
        Ok(client) => match client.interrupt(magic_link).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("rumi aide stop: {error}");
                1
            }
        },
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
  rumi aide create --title TEXT [--json]
  rumi aide send --magic-link URL --text TEXT
  rumi aide answer --magic-link URL --text TEXT
  rumi aide stop --magic-link URL

兼容
  其余参数沿用旧行为：等价于 rumi send --type aide ...
"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_new_subcommands() {
        assert!(matches!(
            parse(&["create".into(), "--title".into(), "fictional".into()]).unwrap(),
            Action::Create { .. }
        ));
        assert!(matches!(
            parse(&[
                "send".into(),
                "--magic-link".into(),
                "ws://127.0.0.1/fictional".into(),
                "--text".into(),
                "hi".into()
            ])
            .unwrap(),
            Action::Send { .. }
        ));
        assert!(matches!(
            parse(&[
                "answer".into(),
                "--magic-link".into(),
                "ws://127.0.0.1/fictional".into(),
                "--text".into(),
                "ok".into()
            ])
            .unwrap(),
            Action::Answer { .. }
        ));
        assert!(matches!(
            parse(&[
                "stop".into(),
                "--magic-link".into(),
                "ws://127.0.0.1/fictional".into()
            ])
            .unwrap(),
            Action::Stop { .. }
        ));
    }

    #[test]
    fn parse_preserves_legacy_mode() {
        match parse(&["fictional task".into()]).unwrap() {
            Action::LegacySend(args) => {
                assert_eq!(
                    args,
                    vec![
                        "--type".to_string(),
                        "aide".to_string(),
                        "fictional task".to_string()
                    ]
                );
            }
            _ => panic!("expected legacy mode"),
        }
    }
}
