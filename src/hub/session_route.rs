use std::collections::BTreeSet;

use rumi_core::protocol::Scope;

use crate::agent::tools::task_read::{self, ExecutorTask};

pub(crate) const RETIRED_COMMAND: &str =
    "!rumi 会话命令已移除；管理执行器请在终端运行 rumi executor。";

pub(crate) fn retired_command(text: &str) -> bool {
    let text = rumi_core::protocol::replayed_text(text)
        .unwrap_or(text)
        .trim_start();
    let text = if let Some((target, _)) = crate::client::mention::leading_room_mention(text) {
        text[1 + target.len()..]
            .trim_start_matches(|c: char| c.is_whitespace() || "，。！？、,?:：;；".contains(c))
    } else {
        text
    };
    text.split_whitespace().next() == Some("!rumi")
}

pub(super) fn visible_executor_tasks(
    hub: &super::Inner,
    scope: Scope,
    asker: &str,
    channel: Option<&str>,
) -> Vec<ExecutorTask> {
    use rumi_core::protocol::{device_agent_parts, RUMI};

    let Some(access) = task_read::Access::for_session(scope, asker) else {
        return Vec::new();
    };
    let qualified = channel.and_then(device_agent_parts);
    let mut jobs: Vec<_> = hub
        .jobs
        .values()
        .filter(|job| job.life == super::Life::Inflight)
        .collect();
    jobs.sort_unstable_by_key(|job| std::cmp::Reverse(job.seq));
    let mut seen = BTreeSet::new();
    jobs.into_iter()
        .filter_map(|job| {
            let (task_id, title) = super::types::inspect_job_card(&hub.data, job, |record| {
                access
                    .can_read(record)
                    .then(|| (record.id.clone(), record.title.clone()))
            })
            .flatten()?;
            let address = device_agent_parts(&job.runner);
            let runner_name = address
                .as_ref()
                .map_or(job.runner.as_str(), |(_, _, agent)| agent);
            let runner_name = if runner_name == "llm" {
                RUMI
            } else {
                runner_name
            };
            let matches = match (channel, &qualified) {
                (None, _) => true,
                (Some(name), None) => runner_name == if name == "llm" { RUMI } else { name },
                (_, Some((owner, device, agent))) => {
                    let seat = hub.seats.get(super::job_host(job));
                    let dispatched_owner = address.as_ref().map(|(owner, _, _)| owner.as_str());
                    let dispatched_device = address.as_ref().map(|(_, device, _)| device.as_str());
                    let actual_owner = dispatched_owner
                        .filter(|owner| *owner != "*")
                        .or_else(|| seat.map(|seat| seat.person.as_str()));
                    let actual_device = dispatched_device.unwrap_or(&job.execution_device);
                    (*owner == "*" || actual_owner == Some(owner.as_str()))
                        && device == actual_device
                        && (agent == runner_name || (agent == "llm" && runner_name == RUMI))
                }
            };
            if !matches || !seen.insert(task_id.clone()) {
                return None;
            }
            Some(ExecutorTask {
                task_id,
                title,
                executor: runner_name.into(),
                runner: job.runner.clone(),
            })
        })
        .collect()
}
