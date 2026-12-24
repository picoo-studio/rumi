pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut action = "list";
    let mut subaction = "";
    let mut data: Option<String> = None;
    let mut device = String::new();
    let mut role = String::new();
    let mut roles = String::new();
    let mut i = 0usize;
    if let Some(first) = args.first() {
        if !first.starts_with('-') {
            action = first;
            i = 1;
            if action == "role" && i < args.len() && !args[i].starts_with('-') {
                subaction = &args[i];
                i += 1;
            }
        }
    }
    while i < args.len() {
        match args[i].as_str() {
            "--data" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --data 参数");
                    return 1;
                }
                data = Some(args[i].clone());
            }
            "--device" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --device 参数");
                    return 1;
                }
                device = args[i].clone();
            }
            "--role" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --role 参数");
                    return 1;
                }
                role = args[i].clone();
            }
            "--roles" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --roles 参数");
                    return 1;
                }
                roles = args[i].clone();
            }
            other => {
                eprintln!("未知参数 {other}");
                return 1;
            }
        }
        i += 1;
    }
    match action {
        "list" => {
            let dir = crate::cli::data_dir(data.as_deref());
            let linked = crate::client::device::load_linked_devices(&dir);
            if linked.devices.is_empty() {
                println!("没有设备配置");
                return 0;
            }
            for name in linked.devices {
                let roles = linked.roles.get(&name).cloned().unwrap_or_default();
                if roles.is_empty() {
                    println!("{name}");
                } else {
                    println!("{name}\troles={}", roles.join(","));
                }
            }
            0
        }
        "status" => {
            if !role.is_empty()
                || !roles.is_empty()
            {
                eprintln!("{action} 不接受 --role/--roles/端口参数");
                return 1;
            }
            let dir = crate::cli::data_dir(data.as_deref());
            let result = crate::device_rpc::device_status(&dir, &device).await;
            match result {
                Ok(result) => {
                    println!("{result}");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        "role" => {
            let dir = crate::cli::data_dir(data.as_deref());
            match subaction {
                "set" => {
                    if device.trim().is_empty() {
                        eprintln!("role set 需要 --device");
                        return 1;
                    }
                    let roles: Vec<String> = roles
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect();
                    match crate::client::device::set_device_roles(&dir, &device, roles) {
                        Ok(()) => {
                            let current = crate::client::device::device_roles(&dir, &device);
                            if current.is_empty() {
                                println!("已清空 {} 的 roles", device.trim());
                            } else {
                                println!(
                                    "已设置 {} 的 roles: {}",
                                    device.trim(),
                                    current.join(",")
                                );
                            }
                            0
                        }
                        Err(error) => {
                            eprintln!("{error}");
                            1
                        }
                    }
                }
                "add" | "remove" => {
                    if device.trim().is_empty() || role.trim().is_empty() {
                        eprintln!("role {subaction} 需要 --device 和 --role");
                        return 1;
                    }
                    let mut current = crate::client::device::device_roles(&dir, &device);
                    if subaction == "add" {
                        current.push(role.clone());
                    } else {
                        current.retain(|item| !item.eq_ignore_ascii_case(role.trim()));
                    }
                    match crate::client::device::set_device_roles(&dir, &device, current) {
                        Ok(()) => {
                            let updated = crate::client::device::device_roles(&dir, &device);
                            println!(
                                "{} {} role 成功：{}",
                                device.trim(),
                                if subaction == "add" {
                                    "添加"
                                } else {
                                    "移除"
                                },
                                if updated.is_empty() {
                                    "(空)".into()
                                } else {
                                    updated.join(",")
                                }
                            );
                            0
                        }
                        Err(error) => {
                            eprintln!("{error}");
                            1
                        }
                    }
                }
                _ => {
                    eprintln!(
                        "用法: rumi device role set --device NAME --roles a,b [--data DIR]\n      rumi device role add --device NAME --role ROLE [--data DIR]\n      rumi device role remove --device NAME --role ROLE [--data DIR]"
                    );
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "用法: rumi device list [--data DIR]\n      rumi device status [--device TARGET] [--data DIR]\n      rumi device role <set|add|remove> ..."
            );
            1
        }
    }
}

