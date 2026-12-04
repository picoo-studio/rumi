//! 历史加载时的旧数据修整（`normalize_tags`）回归测试。

use super::*;
use std::path::PathBuf;

fn write_hist(dir: &PathBuf, hist: serde_json::Value) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("hist.json"), serde_json::to_string(&hist).unwrap()).unwrap();
}

/// 以前按 agent 席位判 bot：人说的话被标成 `bot`、`assign` 里塞的是 job 号。加载时按新口径重算。
#[test]
fn load_disk_repairs_stale_bot_and_assign_tags() {
    let dir = crate::test_util::scratch();
    let bots = dir.join("log").join("bot");
    std::fs::create_dir_all(&bots).unwrap();
    std::fs::write(bots.join("bots.json"), r#"[{"bot":"ada"}]"#).unwrap();
    write_hist(
        &dir,
        serde_json::json!({
            "room": [
                {"t":"msg","id":"m1","scope":"room","from":"alice","to":null,"text":"人说的话","ts":1,"tag":"bot"},
                {"t":"msg","id":"m2","scope":"room","from":"ada","to":null,"text":"bot 之间","ts":2,"tag":"bot"},
                {"t":"msg","id":"m3","scope":"room","from":"alice","to":null,"text":"假指派","ts":3,"tag":"assign","task_id":"job-1"},
            ]
        }),
    );
    let (room, ..) = load_disk(&dir);
    let tag = |id: &str| {
        room.iter()
            .find(|h| matches!(h, Hist::Msg { id: key, .. } if key == id))
            .map(|h| (h.tag().to_string(), h.task_id().to_string()))
            .unwrap_or_else(|| panic!("缺少 {id}"))
    };
    assert_eq!(tag("m1"), (String::new(), String::new()), "人的话不留标记");
    assert_eq!(tag("m2").0, rumi_core::protocol::TAG_BOT, "bot 的话照旧");
    assert_eq!(
        tag("m3"),
        (String::new(), String::new()),
        "卡不存在就不挂指派"
    );
}
