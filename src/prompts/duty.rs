use std::borrow::Cow;

#[cfg(unix)]
pub(crate) const RUMI_DUTY_PATH: &str = "src/prompts/duties/rumi/duty.md";
pub(crate) const EMBEDDED_RUMI_DUTY: &str = include_str!("duties/rumi/duty.md");

pub(crate) fn attach_duty<'a>(duty: &str, prompt: &'a str) -> Cow<'a, str> {
    let duty = duty.trim();
    if duty.is_empty() {
        Cow::Borrowed(prompt)
    } else {
        Cow::Owned(format!("执行器职责：\n{duty}\n\n{prompt}"))
    }
}

pub(crate) fn prompt_for(executor: &str, scope: String, duty: Option<String>) -> (String, String) {
    let executor = executor.trim();
    if executor.is_empty() {
        return (String::new(), String::new());
    }
    if let Some(duty) = duty {
        return (duty, scope);
    }
    if rumi_core::protocol::is_rumi(executor) {
        return (EMBEDDED_RUMI_DUTY.to_string(), scope);
    }
    (String::new(), scope)
}

pub(crate) fn executor_name(rumi: bool, voice: &str, runner: &str) -> String {
    let qualified = rumi_core::protocol::device_agent_parts(runner).map(|(_, _, agent)| agent);
    if rumi {
        return rumi_core::protocol::RUMI.to_string();
    }
    if !voice.trim().is_empty() {
        return voice.trim().to_string();
    }
    qualified.as_deref().unwrap_or(runner).trim().to_string()
}
