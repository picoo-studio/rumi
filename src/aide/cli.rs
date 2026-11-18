use super::Client;
use serde_json::Value;

const HELP: &str = "rumi aide sessions [--page N] [--size N]\nrumi aide show SESSION_ID [--since TIMESTAMP]\n使用本机 ~/.rumi/aide.json；只读，不连接 Hub。";

enum Read {
    Sessions { page: u32, size: u32 },
    Show { session: String, since: u64 },
}

fn parse(args: &[String]) -> Result<Read, String> {
    let mut it = args.iter().map(String::as_str);
    match it.next() {
        Some("sessions") => {
            let (mut page, mut size) = (1, 100);
            while let Some(flag) = it.next() {
                let value = it.next().ok_or("缺少分页值")?;
                let value: u32 = value.parse().map_err(|_| "分页值必须为正整数")?;
                match flag {
                    "--page" if value > 0 => page = value,
                    "--size" if value > 0 && value <= 100 => size = value,
                    _ => return Err(HELP.into()),
                }
            }
            Ok(Read::Sessions { page, size })
        }
        Some("show") => {
            let session = it
                .next()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                .ok_or(HELP)?
                .to_owned();
            let since = match it.next() {
                None => 0,
                Some("--since") => it.next().ok_or(HELP)?.parse().map_err(|_| HELP)?,
                _ => return Err(HELP.into()),
            };
            if it.next().is_some() {
                return Err(HELP.into());
            }
            Ok(Read::Show { session, since })
        }
        _ => Err(HELP.into()),
    }
}

pub(crate) fn is_read(args: &[String]) -> bool {
    matches!(args.first().map(String::as_str), Some("sessions" | "show"))
}

pub(crate) async fn entry(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!("{HELP}");
        return Ok(());
    }
    let read = parse(args)?;
    let value = execute(&Client::configured()?, read).await?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

async fn execute(client: &Client, read: Read) -> Result<Value, super::Error> {
    match read {
        Read::Sessions { page, size } => {
            serde_json::to_value(client.list_workspace_sessions(page, size, None).await?)
                .map_err(|_| super::Error::Response)
        }
        Read::Show { session, since } => client.get_aide_session(&session, since).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aide_cli_read_arguments_do_not_capture_task_shorthand() {
        let args = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert!(matches!(
            parse(&args("show fictional --since 42")).unwrap(),
            Read::Show { since: 42, .. }
        ));
        assert!(matches!(
            parse(&args("sessions --page 2 --size 20")).unwrap(),
            Read::Sessions { page: 2, size: 20 }
        ));
        for invalid in [
            "show",
            "show id --since no",
            "show id extra",
            "sessions --page 0",
            "sessions --size 101",
        ] {
            assert!(parse(&args(invalid)).is_err(), "{invalid}");
        }
        assert!(!is_read(&args("fictional task")));
    }
}
