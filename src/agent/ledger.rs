//! 行为账本。手写。过期就删这一行，不要留错指向。
//! 只注入 edit prompt。没有命中就说没有，再搜。

struct Row {
    phrases: &'static [&'static str],
    at: &'static str,
    note: &'static str,
}

const ROWS: &[Row] = &[
    Row {
        phrases: &["光标", "输入框", "输入行", "占位", "ghost"],
        at: "src/client/tui/composer.rs",
        note: "只画输入行。回车发送不在这。",
    },
    Row {
        phrases: &["回车", "回车发送", "快捷键"],
        at: "src/client/tui/mod.rs",
        note: "键盘在 room_key。这里不要加绘制。",
    },
    Row {
        phrases: &["任意", "当作", "没写", "默认"],
        at: "src/client/tui/mod.rs",
        note: "房间里没 @ 的输入当作 @rumi。斜杠命令、已有 @、私信不动。",
    },
    Row {
        phrases: &["补全", "补全候选"],
        at: "src/client/tui/mod.rs",
        note: "候选在这里定。菜单样子在 src/client/tui/suggest.rs。",
    },
    Row {
        phrases: &["补全", "补全菜单"],
        at: "src/client/tui/suggest.rs",
        note: "只画补全菜单。候选不在这。",
    },
    Row {
        phrases: &["气泡", "思考态", "空态"],
        at: "src/client/tui/transcript.rs",
        note: "对话气泡。折行不在这。",
    },
    Row {
        phrases: &["第一句", "关键信息", "另起一条"],
        at: "src/client/tui/mod.rs",
        note: "被@后的首句不另起一条。关键信息由 rumi 发，不插到转圈上面。",
    },
    Row {
        phrases: &["第二次", "问询", "运行日志", "对话列表"],
        at: "src/client/tui/mod.rs",
        note: "第二次问询读前一段运行日志，不复述对话列表。日志不进房间。",
    },
    Row {
        phrases: &["第二次", "问询", "运行日志"],
        at: "src/agent/copilot.rs",
        note: "工具目标进 Trace，不进房间。",
    },
    Row {
        phrases: &["比例", "布局"],
        at: "src/client/tui/frame.rs",
        note: "上对话，下底栏。改比例才动这里。",
    },
    Row {
        phrases: &["在线", "底栏提示"],
        at: "src/client/tui/status.rs",
        note: "在线行和底栏提示。提示文案多在 src/client/tui/mod.rs。",
    },
    Row {
        phrases: &["折行", "裁切", "对齐"],
        at: "src/client/tui/paint.rs",
        note: "对齐、折行、裁切。部位共用，少改。",
    },
    Row {
        phrases: &["颜色", "主题", "色深", "分割线"],
        at: "src/client/theme.rs",
        note: "主题和色深。分割线在这。",
    },
    Row {
        phrases: &["系统信息", "灰字", "灰色", "进入", "离开"],
        at: "src/client/tui/transcript.rs",
        note: "只有系统行为单行用灰。对话里的话，包括跟 rumi 说的，是正常正文。",
    },
    Row {
        phrases: &["修改权限", "编辑权限"],
        at: "src/hub.rs",
        note: "谁能让 rumi 改代码。Grant 和 editors。",
    },
    Row {
        phrases: &["断连", "断线", "重连"],
        at: "src/hub.rs",
        note: "坏帧和未知阶段不断线。旧进程不认识的枚举会踢人。",
    },
    Row {
        phrases: &["断连", "断线", "重连"],
        at: "src/client/tui/mod.rs",
        note: "重连在这。短连接不清失败次数。",
    },
    Row {
        phrases: &["意图", "触发", "反例"],
        at: "src/agent/intent.rs",
        note: "意图拆解。文案在 agents/rumi.md 的 INTENT 节。旧 intent.txt 在首次生成描述时迁入。",
    },
    Row {
        phrases: &["日志", "留档", "上一轮"],
        at: "src/agent/archive.rs",
        note: "对话追加在 log/chat，copilot 全文在 log/t/<毫秒时间戳>-<id>。index 记上一轮。不进房间。",
    },
    Row {
        phrases: &["派发", "任务记录", "jobs"],
        at: "src/jobs.rs",
        note: "派发追加在 log/jobs。rumi jobs 列出，rumi jobs ID 看一条。不改 log/chat，不改 hist.json。",
    },
    Row {
        phrases: &["clear", "清空", "重开"],
        at: "src/client/tui/mod.rs",
        note: "/clear 清空当前房间或私信这一列，并停掉这列上的任务。hub 丢掉这段历史。重连不回来。下一句没有最近。不改 log/chat。",
    },
];

pub(crate) fn hint(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::new();
    for row in ROWS {
        if row.phrases.iter().any(|p| contains(text, &lower, p)) {
            if out.is_empty() {
                out.push_str("账本:\n");
            }
            out.push_str("- ");
            out.push_str(row.at);
            out.push('：');
            out.push_str(row.note);
            out.push('\n');
        }
    }
    if out.is_empty() {
        "账本没有命中。\n".into()
    } else {
        out
    }
}

fn contains(text: &str, lower: &str, phrase: &str) -> bool {
    if phrase.is_ascii() {
        lower.contains(&phrase.to_ascii_lowercase())
    } else {
        text.contains(phrase)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_points_at_composer() {
        let h = hint("把光标改成块状");
        assert!(h.contains("src/client/tui/composer.rs"), "{h}");
        assert!(!h.contains("room_key"), "{h}");
        assert!(hint("改 Ghost").contains("composer.rs"));
    }

    #[test]
    fn enter_does_not_point_at_composer() {
        let h = hint("回车发送改成 ctrl-enter");
        assert!(h.contains("src/client/tui/mod.rs"), "{h}");
        assert!(h.contains("room_key"), "{h}");
        assert!(!h.contains("composer.rs"), "{h}");
    }

    #[test]
    fn completion_names_both_sites() {
        let h = hint("补全菜单太高");
        assert!(h.contains("src/client/tui/mod.rs"), "{h}");
        assert!(h.contains("src/client/tui/suggest.rs"), "{h}");
    }

    #[test]
    fn intent_points_at_its_text() {
        let h = hint("改意图拆解");
        assert!(h.contains("src/agent/intent.rs"), "{h}");
        assert!(h.contains("intent.txt"), "{h}");
    }

    #[test]
    fn log_points_at_archive() {
        let h = hint("上一轮日志在哪");
        assert!(h.contains("src/agent/archive.rs"), "{h}");
        assert!(h.contains("log/t"), "{h}");
    }

    #[test]
    fn jobs_point_at_the_index() {
        let h = hint("派发记录在哪");
        assert!(h.contains("src/jobs.rs"), "{h}");
        assert!(h.contains("log/jobs"), "{h}");
        assert!(h.contains("rumi jobs"), "{h}");
    }

    #[test]
    fn miss_says_so() {
        let h = hint("写一首诗");
        assert!(h.contains("没有命中"), "{h}");
        assert!(!h.contains("src/"), "{h}");
    }
}
