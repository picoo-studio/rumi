use std::path::{Path, PathBuf};

pub(crate) fn entry(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Action::Help) => {
            print_help();
            0
        }
        Ok(Action::List { data, person }) => match crate::prefs::list(&data, person.as_deref()) {
            Ok(entries) => {
                for entry in entries {
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        entry.person,
                        entry.id,
                        entry.status,
                        entry.ts_ms,
                        entry.source_session_id,
                        entry.source_task_id,
                        entry.content
                    );
                }
                0
            }
            Err(error) => {
                eprintln!("rumi prefs list: {error}");
                1
            }
        },
        Ok(Action::Add {
            data,
            person,
            content,
            source_session_id,
            source_task_id,
            applies_to,
        }) => match crate::prefs::add_active(
            &data,
            &person,
            &content,
            source_session_id.as_deref(),
            source_task_id.as_deref(),
            &applies_to,
        ) {
            Ok(entry) => {
                println!("已写入偏好：{} {} {}", entry.person, entry.id, entry.status);
                0
            }
            Err(error) => {
                eprintln!("rumi prefs add: {error}");
                1
            }
        },
        Ok(Action::Forget { data, person, id }) => {
            match crate::prefs::forget(&data, &person, &id) {
                Ok(()) => {
                    println!("已标记为已取代：{person} {id}");
                    0
                }
                Err(error) => {
                    eprintln!("rumi prefs forget: {error}");
                    1
                }
            }
        }
        Ok(Action::Import { data, person, path }) => {
            match crate::prefs::import_jsonl(&data, &person, &path) {
                Ok(count) => {
                    println!("导入完成：{person} {count} 条");
                    0
                }
                Err(error) => {
                    eprintln!("rumi prefs import: {error}");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("rumi prefs: {error}");
            2
        }
    }
}

enum Action {
    Help,
    List {
        data: PathBuf,
        person: Option<String>,
    },
    Add {
        data: PathBuf,
        person: String,
        content: String,
        source_session_id: Option<String>,
        source_task_id: Option<String>,
        applies_to: Vec<String>,
    },
    Forget {
        data: PathBuf,
        person: String,
        id: String,
    },
    Import {
        data: PathBuf,
        person: String,
        path: PathBuf,
    },
}

fn parse(args: &[String]) -> Result<Action, String> {
    let mut it = args.iter();
    let action = it.next().map(String::as_str).unwrap_or("help");
    let rest: Vec<String> = it.cloned().collect();
    match action {
        "help" | "-h" | "--help" => Ok(Action::Help),
        "list" => parse_list(&rest),
        "add" => parse_add(&rest),
        "forget" => parse_forget(&rest),
        "import" => parse_import(&rest),
        _ => Err(format!("未知子命令 {action}")),
    }
}

fn parse_list(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut person = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--data" => data = Some(next(it.next(), "--data")?.to_string()),
            "--person" => person = Some(next(it.next(), "--person")?.to_string()),
            "-h" | "--help" => return Ok(Action::Help),
            other => return Err(format!("list 不支持参数 {other}")),
        }
    }
    Ok(Action::List {
        data: crate::cli::data_dir(data.as_deref()),
        person,
    })
}

fn parse_add(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut source_session_id = None;
    let mut source_task_id = None;
    let mut applies_to = Vec::new();
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--data" => data = Some(next(it.next(), "--data")?.to_string()),
            "--session" => source_session_id = Some(next(it.next(), "--session")?.to_string()),
            "--task" => source_task_id = Some(next(it.next(), "--task")?.to_string()),
            "--when" => applies_to.push(next(it.next(), "--when")?),
            "-h" | "--help" => return Ok(Action::Help),
            other if other.starts_with('-') => return Err(format!("add 不支持参数 {other}")),
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() < 2 {
        return Err(
            "用法: rumi prefs add PERSON CONTENT [--when TERM] [--session ID] [--task ID]".into(),
        );
    }
    let person = positional.remove(0);
    let content = positional.join(" ");
    Ok(Action::Add {
        data: crate::cli::data_dir(data.as_deref()),
        person,
        content,
        source_session_id,
        source_task_id,
        applies_to,
    })
}

fn parse_forget(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--data" => data = Some(next(it.next(), "--data")?.to_string()),
            "-h" | "--help" => return Ok(Action::Help),
            other if other.starts_with('-') => return Err(format!("forget 不支持参数 {other}")),
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() != 2 {
        return Err("用法: rumi prefs forget PERSON PREF_ID".into());
    }
    Ok(Action::Forget {
        data: crate::cli::data_dir(data.as_deref()),
        person: positional[0].clone(),
        id: positional[1].clone(),
    })
}

fn parse_import(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--data" => data = Some(next(it.next(), "--data")?.to_string()),
            "-h" | "--help" => return Ok(Action::Help),
            other if other.starts_with('-') => return Err(format!("import 不支持参数 {other}")),
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() != 2 {
        return Err("用法: rumi prefs import PERSON FILE".into());
    }
    Ok(Action::Import {
        data: crate::cli::data_dir(data.as_deref()),
        person: positional[0].clone(),
        path: Path::new(&positional[1]).to_path_buf(),
    })
}

fn next(value: Option<&String>, flag: &str) -> Result<String, String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("缺少 {flag} 值"))
}

fn print_help() {
    println!(
        "用法:\n\
         rumi prefs list [--person NAME] [--data DIR]\n\
         rumi prefs add PERSON CONTENT [--when TERM]... [--session ID] [--task ID] [--data DIR]\n\
         rumi prefs forget PERSON PREF_ID [--data DIR]\n\
         rumi prefs import PERSON FILE [--data DIR]\n\
         \n\
         偏好按人落盘到 ~/.rumi/prefs/<person>.jsonl；只存候选/生效/已取代，不存 token 等机密。\n\
         --when 设置适用目标词，任一命中才注入；未设置则只归档、不自动注入。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_injection_cli_accepts_repeatable_conditions() {
        let args: Vec<_> = [
            "fiction-pilot",
            "先验收",
            "--when",
            "星砂",
            "--when",
            "月影",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let Action::Add {
            person,
            content,
            applies_to,
            ..
        } = parse_add(&args).unwrap()
        else {
            panic!("expected add");
        };
        assert_eq!(person, "fiction-pilot");
        assert_eq!(content, "先验收");
        assert_eq!(applies_to, ["星砂", "月影"]);
        assert!(parse_add(&["fiction-pilot".into(), "先验收".into(), "--when".into()]).is_err());
    }
}
