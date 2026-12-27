//! 可调提示词文案：读 `{data}/rumi.config.json` 的 `prompts` 节。
//!
//! 提示词模块只留装配骨架（分区顺序、标题、动态字段与机器协议），这几段可调
//! 文案从这里取，改配置即生效、不重新编译。节缺失用内建缺省；写了但非法
//! （缺字段、空串、多写字段）整表回退内建缺省并提示一次，不做逐条兜底。
//! 机器协议（`RUMI_SELFCHECK`／`RUMI_COMMIT` 的 JSON 形状）不在这里，属冻结面。

use std::path::Path;

use serde::Deserialize;

/// 接卡侧内置工具速查（开场 task 轮的一段）。
pub(crate) const DEFAULT_TASK_TOOL_GUIDE: &str =
    "## 工具选择\n先用内置工具与 MCP 会话直达：rumi_task（任务卡）、rumi_note（笔记）、rumi_cron（定时）；够不到才用 shell。优先 read/shell，少用 grep/sed 切片；摸底一轮并发 2–3 个独立取数（可同轮发出）。\n异步外部工作（已受理、结果要再查）用 rumi_task action=defer 登记复查，到点由调度续跑同一张卡，不靠用户催。";
/// 交互类改动（输入框、粘贴、TUI）的验收固定句。
pub(crate) const DEFAULT_INTERACTIVE_ACCEPTANCE: &str =
    "交互类改动（输入框、粘贴、TUI）的验收要求实机操作一次的可见现象；编译与单测通过不算完成。";
/// 执行侧取数与验收环境口径（一轮多取、本机验收摩擦）：任务线交付固定段，模板级都会带。
pub(crate) const TASK_EXEC_ENV_GUIDE: &str = "## 取数与验收环境\n- 一轮多取：摸底阶段每轮并发发 2–3 个互相独立的取数（read/shell 可同轮发出），不要一轮只 grep 一条、看一段、再 grep 一条；优先用 read/shell，少用 grep/sed 切片。\n- 本机约束：sleep 被禁、后台进程会被清；不要动 main 与共享 target；并行卡会改 main。\n- 临时 hub/runner 的起停用现成命令，不要现搭：`scripts/tmp-hub.sh -- <命令>`（隔离 data 目录起 hub+runner，跑完自动收掉；命令里可用 $RUMI_DATA、$RUMI_TMP_HUB_PORT、$RUMI_TMP_HUB_TOKEN）。";
/// 交付格式（带 dispatch 的卡）：基线与回执、TODO 写回。
pub(crate) const DEFAULT_DELIVERY_DISPATCH: &str =
    "涉及改写或删除，先留变更前基线。交付坐标 worktree: 后的路径相对本卡 worktree。回执写清实际交付物。收工前把本轮每条 TODO 如实写回：completed 并带摘要，failed 或 skipped 并带具体原因，或 no_change 并附理由和依据。失败、阻塞、跳过不要写成 completed 或 no_change；受阻时在 RUMI_SELFCHECK 写 blocked（reason/evidence），它们都不会自动结案。只在回执里说无改动、TODO 留空，不算了结。收工前写在 RUMI_SELFCHECK 的 todos 里，按 n 或 title 匹配已有步骤，不新建、不删除。";
/// 交付格式（无 dispatch 的卡）。
pub(crate) const DEFAULT_DELIVERY_PLAIN: &str =
    "回执写清实际做了什么、结果如何；卡住就把原因一行写进结果或 TODO 备注，不新增结构化字段。";
/// 自检句（`RUMI_SELFCHECK`／`RUMI_COMMIT` 协议骨架之前的那句）。
pub(crate) const DEFAULT_SELF_CHECK: &str =
    "交付前核对交付物在盘上且与目标一致。不要启动 Rumi TUI 或重启工作区 Hub。";
/// 新建任务缺三要素（或撞在途卡）时的提示模板，`{verb}` 与 `{reasons}` 由调用方替换。
pub(crate) const DEFAULT_CREATE_REMINDER: &str =
    "未落卡（{verb}）：{reasons}。同事项优先改用 action=continue task_id=<在途卡号> 续到原卡；确认仍要新建，同参数加 confirm=true 重调一次即落卡。";

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromptTexts {
    pub task_tool_guide: String,
    pub interactive_acceptance: String,
    pub delivery_dispatch: String,
    pub delivery_plain: String,
    pub self_check: String,
    pub create_reminder: String,
}

impl PromptTexts {
    /// 内建缺省整表：配置缺失或非法时的兜底。
    pub(crate) fn builtin() -> Self {
        Self {
            task_tool_guide: DEFAULT_TASK_TOOL_GUIDE.into(),
            interactive_acceptance: DEFAULT_INTERACTIVE_ACCEPTANCE.into(),
            delivery_dispatch: DEFAULT_DELIVERY_DISPATCH.into(),
            delivery_plain: DEFAULT_DELIVERY_PLAIN.into(),
            self_check: DEFAULT_SELF_CHECK.into(),
            create_reminder: DEFAULT_CREATE_REMINDER.into(),
        }
    }

    fn fields(&self) -> [(&str, &str); 6] {
        [
            ("task_tool_guide", &self.task_tool_guide),
            ("interactive_acceptance", &self.interactive_acceptance),
            ("delivery_dispatch", &self.delivery_dispatch),
            ("delivery_plain", &self.delivery_plain),
            ("self_check", &self.self_check),
            ("create_reminder", &self.create_reminder),
        ]
    }

    fn non_empty(&self) -> Result<(), String> {
        for (name, text) in self.fields() {
            if text.trim().is_empty() {
                return Err(format!("{name} 不能为空"));
            }
        }
        Ok(())
    }
}

/// 读数据目录下的 `prompts` 节：缺节用缺省；非法整表回退并提示一次。
pub(crate) fn texts_in(dir: &Path) -> PromptTexts {
    let Some(section) = crate::config::section(dir, crate::config::PROMPTS) else {
        return PromptTexts::builtin();
    };
    match parse_texts(section) {
        Ok(texts) => texts,
        Err(detail) => {
            crate::config::warn_section_error("prompts", &format!("{detail}；整表回退内建缺省"));
            PromptTexts::builtin()
        }
    }
}

/// 当前数据目录生效的文案。每次装配现读，改完配置下一轮就生效。
pub(crate) fn texts() -> PromptTexts {
    texts_in(&crate::data_dir_or_default())
}

fn parse_texts(section: serde_json::Value) -> Result<PromptTexts, String> {
    let texts: PromptTexts =
        serde_json::from_value(section).map_err(|error| format!("{error}"))?;
    texts.non_empty()?;
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-prompt-texts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn write_config(dir: &Path, value: serde_json::Value) {
        std::fs::write(
            crate::config::config_path(dir),
            serde_json::to_vec(&value).unwrap(),
        )
        .expect("写 rumi.config.json");
    }

    #[test]
    fn missing_prompts_section_falls_back_to_builtin() {
        let dir = temp_dir("missing");
        let texts = texts_in(&dir);
        assert_eq!(texts.task_tool_guide, DEFAULT_TASK_TOOL_GUIDE);
        assert_eq!(texts.create_reminder, DEFAULT_CREATE_REMINDER);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prompts_section_overrides_every_text() {
        let dir = temp_dir("override");
        let mut custom = serde_json::to_value(PromptTexts::builtin()).unwrap();
        custom["task_tool_guide"] = serde_json::json!("## 工具选择\n自定义工具速查");
        custom["interactive_acceptance"] = serde_json::json!("自定义交互验收句");
        custom["create_reminder"] = serde_json::json!("未落卡（{verb}）：{reasons}。自定义提示");
        write_config(&dir, serde_json::json!({ "prompts": custom }));

        let texts = texts_in(&dir);
        assert_eq!(texts.task_tool_guide, "## 工具选择\n自定义工具速查");
        assert_eq!(texts.interactive_acceptance, "自定义交互验收句");
        // 配置整表生效：没改的条目也取配置里的值，不混内建缺省。
        assert_eq!(texts.delivery_dispatch, DEFAULT_DELIVERY_DISPATCH);
        assert_eq!(texts.create_reminder, "未落卡（{verb}）：{reasons}。自定义提示");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalid_prompts_section_falls_back_as_a_whole_table() {
        // 缺一条字段：整表回退，已改的那条也不生效。
        let dir = temp_dir("partial");
        write_config(
            &dir,
            serde_json::json!({ "prompts": { "task_tool_guide": "只有一条" } }),
        );
        let texts = texts_in(&dir);
        assert_eq!(texts.task_tool_guide, DEFAULT_TASK_TOOL_GUIDE);

        // 空串：同样整表回退。
        let mut blank = serde_json::to_value(PromptTexts::builtin()).unwrap();
        blank["interactive_acceptance"] = serde_json::json!("   ");
        blank["task_tool_guide"] = serde_json::json!("改了但同表有空串");
        write_config(&dir, serde_json::json!({ "prompts": blank }));
        assert_eq!(texts_in(&dir).task_tool_guide, DEFAULT_TASK_TOOL_GUIDE);
        assert_eq!(texts_in(&dir).interactive_acceptance, DEFAULT_INTERACTIVE_ACCEPTANCE);

        // 多写字段：同样整表回退。
        let mut extra = serde_json::to_value(PromptTexts::builtin()).unwrap();
        extra["unknown_key"] = serde_json::json!("多写的键");
        write_config(&dir, serde_json::json!({ "prompts": extra }));
        assert_eq!(texts_in(&dir).self_check, DEFAULT_SELF_CHECK);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_edit_takes_effect_without_rebuild() {
        let dir = temp_dir("reread");
        write_config(
            &dir,
            serde_json::json!({ "prompts": { "task_tool_guide": "第一版" } }),
        );
        assert_eq!(texts_in(&dir).task_tool_guide, DEFAULT_TASK_TOOL_GUIDE);

        let mut custom = serde_json::to_value(PromptTexts::builtin()).unwrap();
        custom["self_check"] = serde_json::json!("自检第一版");
        write_config(&dir, serde_json::json!({ "prompts": custom }));
        assert_eq!(texts_in(&dir).self_check, "自检第一版");

        custom["self_check"] = serde_json::json!("自检第二版");
        write_config(&dir, serde_json::json!({ "prompts": custom }));
        assert_eq!(texts_in(&dir).self_check, "自检第二版");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
