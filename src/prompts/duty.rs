use std::borrow::Cow;

#[cfg(unix)]
pub(crate) const REPOSITORY_DUTY_DIR: &str = "src/prompts/duties";
pub(crate) const EMBEDDED_RUMI_DUTY: &str = include_str!("duties/rumi/duty.md");
pub(crate) const REPOSITORY_DUTIES: &[(&str, &str)] =
    include!(concat!(env!("OUT_DIR"), "/bot_duties.rs"));

pub(crate) fn repository_duty(bot: &str) -> Option<&'static str> {
    REPOSITORY_DUTIES
        .iter()
        .find_map(|(name, duty)| (*name == bot).then_some(*duty))
}

pub(crate) fn attach_duty<'a>(duty: &str, prompt: &'a str) -> Cow<'a, str> {
    let duty = duty.trim();
    if duty.is_empty() {
        Cow::Borrowed(prompt)
    } else {
        Cow::Owned(format!("执行器职责：\n{duty}\n\n{prompt}"))
    }
}

pub(crate) fn prompt_for(
    bot: &str,
    scope: String,
    duty: Option<String>,
    repository_duty: Option<&str>,
) -> (String, String) {
    let bot = bot.trim();
    if bot.is_empty() {
        return (String::new(), String::new());
    }
    if let Some(duty) = duty {
        return (duty, scope);
    }
    if rumi_core::protocol::is_rumi(bot) {
        return (EMBEDDED_RUMI_DUTY.to_string(), scope);
    }
    (repository_duty.unwrap_or_default().to_string(), scope)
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
