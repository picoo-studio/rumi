use super::llm::Opts;
use super::local_model::ChatConfig;

pub(super) fn system_prompt(config: &ChatConfig, opts: &Opts) -> String {
    crate::prompts::system::system_prompt(config, opts)
}
