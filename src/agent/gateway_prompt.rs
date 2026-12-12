use std::path::Path;

use super::llm::Opts;
use super::local_model::ChatConfig;
use super::tools::{bot, note};

pub(super) const PREAMBLE_LINE: &str = "你是 rumi 的执行助手。输出可读结论，必要时给出下一步。";

pub(super) fn duty_body_in(data: Option<&Path>, opts: &Opts) -> String {
    let duty = opts.duty.trim();
    if !duty.is_empty() {
        return duty.to_string();
    }
    data.and_then(|dir| bot::read_duty(dir, rumi_core::protocol::RUMI))
        .as_deref()
        .unwrap_or(bot::EMBEDDED_RUMI_DUTY)
        .trim()
        .to_string()
}

pub(super) fn system_prompt(config: &ChatConfig, opts: &Opts) -> String {
    compose_prompt(
        &note::notes_dir(),
        config,
        &duty_body_in(crate::data_dir(), opts),
        &opts.rules_scope,
    )
}

pub(super) fn compose_prompt(
    notes: &Path,
    config: &ChatConfig,
    duty: &str,
    rules_scope: &str,
) -> String {
    let mut text = format!("{PREAMBLE_LINE}\n{duty}");
    let mut render = config.rule_notes_opts();
    let scope = rules_scope.trim().to_ascii_lowercase();
    if !scope.is_empty() {
        render.scope = scope;
    }
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    let block = super::rule_notes::preamble_block_with(notes, cap, &render);
    if !block.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&block);
    }
    text
}
