//! `rumi jobs` / `rumi log` 兼容入口：统一映射到 `rumi task`。

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut mapped = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return help(),
            "cancel" => mapped.push("stop".to_string()),
            "--limit" | "--data" | "--host" | "--port" | "--token" | "--from" => {
                mapped.push(arg.clone());
                let Some(value) = it.next() else {
                    eprintln!("rumi jobs: 缺少 {arg}");
                    return 2;
                };
                mapped.push(value.clone());
            }
            "list" => mapped.push("list".to_string()),
            "show" => mapped.push("show".to_string()),
            other if other.starts_with('-') => {
                eprintln!("rumi jobs: 未知参数 {other}");
                return 2;
            }
            other => mapped.push(other.to_string()),
        }
    }
    if mapped.is_empty() {
        mapped.push("list".to_string());
    } else {
        let mut positionals = Vec::new();
        let mut skip_next = false;
        for token in &mapped {
            if skip_next {
                skip_next = false;
                continue;
            }
            match token.as_str() {
                "--limit" | "--data" | "--host" | "--port" | "--token" | "--from" => {
                    skip_next = true;
                }
                value if value.starts_with('-') => {}
                value => positionals.push(value),
            }
        }
        if let Some(first) = positionals.first() {
            if !matches!((*first).as_ref(), "list" | "show" | "stop") {
                mapped.insert(0, "show".to_string());
            }
        }
    }
    crate::task_cli::entry(&mapped).await
}

fn help() -> i32 {
    println!(
        "rumi jobs / rumi log 已并入 rumi task\n\
         \n\
         兼容映射：\n\
           rumi jobs            -> rumi task list\n\
           rumi jobs ID         -> rumi task show ID\n\
           rumi jobs cancel ID  -> rumi task stop ID\n\
           rumi log ...         -> 与 rumi jobs 相同\n\
         \n\
         详情请用：rumi task --help"
    );
    0
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn bare_job_id_maps_to_task_show() {
        let data = crate::test_util::scratch();
        let record = crate::jobs::task::TaskRecord {
            id: "fictional-task".into(),
            title: "fictional".into(),
            ..Default::default()
        };
        crate::jobs::task::save(&data, &record).unwrap();
        let code = super::entry(&[
            "fictional-task".into(),
            "--data".into(),
            data.to_string_lossy().into_owned(),
        ])
        .await;
        assert_eq!(code, 0);
        std::fs::remove_dir_all(data).unwrap();
    }
}
