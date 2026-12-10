//! Connections for the same person, device, and capability share one execution seat.

use super::*;
use crate::client::runner::SESSION;

impl Inner {
    pub(super) fn execution_job_host(&self, job: &Job) -> Option<String> {
        if job.chat {
            return Some(HUB_CHAT_HOST.into());
        }
        let host = self.runner_host(&shown_runner(job))?;
        if job.foreground {
            return Some(host);
        }
        let rejected = |key: &str| {
            self.toolless_seats.get(key).is_some_and(|generation| {
                self.seats.get(key).map(|seat| seat.gen).unwrap_or_default() == *generation
            })
        };
        if !rejected(&host) {
            return Some(host);
        }
        let seat = self
            .seats
            .get(&host)
            .filter(|seat| !seat.device.is_empty())?;
        self.seats
            .iter()
            .filter(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && (if job.rumi { other.editor } else { other.agent })
                    && self.clients.contains_key(*key)
                    && !self.silent.contains(*key)
                    && !self.draining_runners.contains(*key)
                    && !rejected(key)
            })
            .min_by_key(|(_, other)| (other.session != SESSION, other.gen))
            .map(|(key, _)| key.clone())
    }

    pub(super) fn reject_toolless_job(&mut self, host: &str, id: &str) {
        let generation = self
            .seats
            .get(host)
            .map(|seat| seat.gen)
            .unwrap_or_default();
        self.toolless_seats.insert(host.into(), generation);
        let job = self.jobs.get_mut(id).expect("validated inflight job");
        job.runner = pinned_runner(job);
        job.life = Life::Queued;
        job.host.clear();
        job.answer.clear();
        job.execution = Default::default();
        job.status = "执行席位无工具，等待同设备带工具席位".into();
        let job = job.clone();
        crate::dispatch_log::task::append_log(
            &self.data,
            id,
            "routing",
            None,
            host,
            crate::agent::llm::EXECUTION_TOOLS_REQUIRED,
        );
        self.archive(&job, "queued", &job.status);
        self.promote(&job.runner);
    }

    pub(super) fn idle_runner_host(&self, hosts: Vec<String>, editor: bool) -> Option<String> {
        let mut hosts: Vec<_> = hosts
            .into_iter()
            .filter(|host| self.clients.contains_key(host) && !self.silent.contains(host))
            .map(|host| self.execution_host(host, editor))
            .collect();
        hosts.sort();
        hosts.dedup();
        let mut ranked = Vec::new();
        for host in hosts {
            let limit = match self.node_background_limit(&host) {
                Ok(limit) => limit,
                Err(error) => {
                    crate::log_err(&self.data, &error);
                    return None;
                }
            };
            let count = self.node_background_count(&host);
            let generation = self
                .seats
                .get(&host)
                .map(|seat| seat.gen)
                .unwrap_or_default();
            ranked.push((count >= limit, count, generation, host));
        }
        ranked.into_iter().min().map(|(_, _, _, host)| host)
    }

    pub(super) fn has_runner_pair(&self, host: &str) -> bool {
        let Some(seat) = self.seats.get(host) else {
            return false;
        };
        !seat.device.is_empty()
            && self.seats.iter().any(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && other.session == SESSION
                    && self.clients.contains_key(key)
            })
    }
}

impl Inner {
    pub(super) fn execution_host(&self, host: String, editor: bool) -> String {
        let Some(seat) = self.seats.get(&host).filter(|seat| !seat.device.is_empty()) else {
            return host;
        };
        // Keep the first capable connection until it leaves; a second login
        // must not move running jobs or steal the next slot.
        self.seats
            .iter()
            .filter(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && (if editor { other.editor } else { other.agent })
                    && self.clients.contains_key(*key)
            })
            .min_by_key(|(_, other)| other.gen)
            .map(|(key, _)| key.clone())
            .unwrap_or(host)
    }

    pub(super) fn requeue_runner_host(&mut self, host: &str) {
        let mut jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.host == host && job.life == Life::Inflight)
            .cloned()
            .collect();
        jobs.sort_by_key(|job| job.seq);
        for mut job in jobs {
            self.send_to(
                host,
                &ServerMsg::Cancel {
                    job_id: job.id.clone(),
                },
            );
            job.life = Life::Queued;
            job.host.clear();
            job.execution_device.clear();
            job.answer.clear();
            job.execution = Default::default();
            job.status = "执行端断线，已回到任务池".into();
            self.jobs.insert(job.id.clone(), job.clone());
            self.archive(&job, "queued", &job.status);
        }
        if let Err(error) = self.save_queue() {
            crate::log_err(&self.data, &format!("runner 断线回池未持久化：{error}"));
            self.note(&error);
        }
    }
}
