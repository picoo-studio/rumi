use std::collections::{HashMap, HashSet};

use rumi_core::protocol::{RuminationKind as Kind, RuminationTerm, Task};

use super::{dictionary::Dictionary, net_apply, notes, tasks, UiState};
use crate::ruminations::{excerpt, LABEL_MAX, REFLECTION};

const RECENT_MS: u64 = 7 * 24 * 60 * 60 * 1000;

pub(super) fn collect(ui: &UiState, now: u64) -> Vec<RuminationTerm> {
    let since = now.saturating_sub(RECENT_MS);
    let mut objects = Vec::new();
    let mut recent_tasks: Vec<_> = ui
        .tasks
        .records()
        .iter()
        .filter(|task| {
            task.updated_ms >= since
                || matches!(
                    task.status.as_str(),
                    "queued" | "running" | "paused" | "planned" | "inflight"
                )
        })
        .collect();
    recent_tasks.sort_by_key(|task| std::cmp::Reverse(task.updated_ms));
    recent_tasks.truncate(6);
    let preferred_task = ui
        .focus
        .task_id()
        .and_then(|id| ui.tasks.records().iter().find(|task| task.id == id))
        .or_else(|| {
            tasks::task_focused(ui)
                .then(|| ui.tasks.selected_task())
                .flatten()
        });
    if let Some(task) = preferred_task {
        recent_tasks.retain(|other| other.id != task.id);
        recent_tasks.insert(0, task);
    }

    let selected_note = tasks::note_focused(ui)
        .then(|| ui.tasks.notes.selected_entry())
        .flatten();
    let mut recent_notes: Vec<_> = ui
        .tasks
        .notes
        .entries
        .iter()
        .filter(|entry| entry.mtime >= (since / 1000) as i64)
        .collect();
    recent_notes.sort_by_key(|entry| std::cmp::Reverse(entry.mtime));
    recent_notes.truncate(5);
    if let Some(entry) = selected_note {
        recent_notes.retain(|other| other.name != entry.name);
        recent_notes.insert(0, entry);
    }
    let mut notes = recent_notes.into_iter().map(|entry| {
        let name = notes::stem(&entry.name);
        let preview = ui.tasks.notes.cached_text(entry).unwrap_or_default();
        (
            object(Kind::Note, "笔记", name, name, preview),
            format!("「{name}」 {}", excerpt(preview)),
        )
    });
    if selected_note.is_some() {
        objects.extend(notes.next().filter(valid_note));
    }
    if let Some(task) = preferred_task {
        objects.push(task_object(task));
    }
    let mut conversation: Vec<_> = ui
        .bubbles
        .iter()
        .rev()
        .filter(|b| {
            net_apply::visible(b)
                && b.ts >= since
                && b.task_id.is_empty()
                && b.tag.is_empty()
                && (b.kind == super::state::Kind::Human
                    || (b.kind == super::state::Kind::Llm
                        && b.phase == rumi_core::protocol::Phase::Done))
                && !b.text.trim().is_empty()
        })
        .take(3)
        .collect();
    if !conversation.is_empty() {
        conversation.reverse();
        let mut lines = Vec::new();
        let mut extract = Vec::new();
        for b in conversation {
            let text = crate::clip_head(&b.text, 95);
            lines.push(format!("{}：{text}", b.from));
            extract.push(text);
        }
        objects.push((
            object(
                Kind::Conversation,
                "对话",
                "当前",
                "近期房间对话",
                &lines.join("；"),
            ),
            extract.join("；"),
        ));
    }
    objects.extend(
        recent_tasks
            .iter()
            .skip(usize::from(preferred_task.is_some()))
            .map(|t| task_object(t)),
    );
    objects.extend(notes.filter(valid_note));
    let keywords = keywords(&ui.dictionary, &objects);
    let mut objects: Vec<_> = objects.into_iter().map(|(term, _)| term).collect();
    let mut seen = HashSet::new();
    for agent in ui
        .agents
        .iter()
        .map(String::as_str)
        .chain(recent_tasks.iter().map(|task| task.runner.as_str()))
        .filter(|name| !name.trim().is_empty())
        .filter(|name| seen.insert(*name))
        .take(5)
    {
        let evidence = recent_tasks
            .iter()
            .filter(|task| task.runner == agent)
            .take(2)
            .map(|task| format!("{}（{}）", crate::clip_head(&task.title, 75), task.status))
            .collect::<Vec<_>>()
            .join("；");
        let excerpt = if evidence.is_empty() {
            "没有这位执行器的近期任务证据"
        } else {
            &evidence
        };
        objects.push(object(Kind::Executor, "执行器", agent, agent, excerpt));
    }
    objects.extend(keywords);
    objects
}

fn valid_note((term, _): &(RuminationTerm, String)) -> bool {
    crate::agent::tools::note::valid_name(&term.source)
}

fn task_object(task: &Task) -> (RuminationTerm, String) {
    let delivery = if task.delivery_result.is_empty() {
        &task.result
    } else {
        &task.delivery_result
    };
    let goal = crate::clip_head(&task.goal, 90);
    let delivery = crate::clip_head(delivery, 160);
    let text = format!(
        "状态：{}；执行器：{}；目标：{goal}；结果：{delivery}",
        task.status, task.runner
    );
    let title = if task.title.trim().is_empty() {
        &task.id
    } else {
        &task.title
    };
    (
        object(
            Kind::Task,
            "任务",
            title,
            &format!("任务 {}", task.id),
            &text,
        ),
        format!("「{}」 {goal} {delivery}", excerpt(&task.title)),
    )
}

fn object(kind: Kind, prefix: &str, name: &str, source: &str, text: &str) -> RuminationTerm {
    let label = format!(
        "{prefix} · {}",
        name.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    RuminationTerm {
        kind,
        label: crate::clip_head(&label, LABEL_MAX),
        source: source.into(),
        excerpt: excerpt(text),
    }
}

fn keywords(dictionary: &Dictionary, objects: &[(RuminationTerm, String)]) -> Vec<RuminationTerm> {
    let dictionary = dictionary.entry_completions("");
    let mut weights = HashMap::<String, (usize, usize, usize)>::new();
    for (index, (_, text)) in objects.iter().enumerate() {
        let lower = text.to_lowercase();
        let mut words = HashMap::<String, usize>::new();
        for term in &dictionary {
            if useful(term.name) && lower.contains(&term.name.to_lowercase()) {
                words.insert(term.name.into(), 6);
            }
        }
        for (start, end) in [('`', '`'), ('「', '」')] {
            let mut rest = text.as_str();
            while let Some((_, tail)) = rest.split_once(start) {
                let Some((term, next)) = tail.split_once(end) else {
                    break;
                };
                let term = term.trim();
                if useful(term) {
                    words.entry(term.into()).or_insert(4);
                }
                rest = next;
            }
        }
        for term in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))) {
            if useful(term) && term.chars().any(|c| c.is_ascii_alphabetic()) {
                words.entry(term.to_lowercase()).or_insert(2);
            }
        }
        for span in text.split(|c| !matches!(c, '\u{3400}'..='\u{9fff}')) {
            let chars: Vec<_> = span.chars().collect();
            for size in 2..=4 {
                for part in chars.windows(size) {
                    let term: String = part.iter().collect();
                    if useful(&term) {
                        words.entry(term).or_insert(1);
                    }
                }
            }
        }
        for (term, score) in words {
            let weight = weights.entry(term).or_insert((0, 0, index));
            weight.0 += 1;
            weight.1 = weight.1.max(score);
        }
    }
    let mut ranked: Vec<_> = weights
        .into_iter()
        .filter(|(_, (count, strength, _))| *strength > 1 || *count >= 2)
        .collect();
    ranked.sort_by(
        |(left, (l_count, l_strength, l_source)), (right, (r_count, r_strength, r_source))| {
            (r_strength, r_count, right.chars().count())
                .cmp(&(l_strength, l_count, left.chars().count()))
                .then(l_source.cmp(r_source))
                .then(left.cmp(right))
        },
    );
    let mut accepted: Vec<RuminationTerm> = Vec::new();
    for (label, (_, strength, index)) in ranked {
        if accepted.iter().any(|term| {
            term.label.eq_ignore_ascii_case(&label)
                || (strength == 1 && term.label.contains(&label))
        }) {
            continue;
        }
        let (material, _) = &objects[index];
        accepted.push(RuminationTerm {
            label,
            kind: Kind::Keyword,
            source: material.source.clone(),
            excerpt: material.excerpt.clone(),
        });
        if accepted.len() == 18 {
            break;
        }
    }
    accepted
}

fn useful(term: &str) -> bool {
    let count = term.chars().count();
    (2..=LABEL_MAX).contains(&count)
        && !term.chars().any(char::is_control)
        && !matches!(
            term,
            REFLECTION
                | "对话"
                | "当前"
                | "任务"
                | "执行器"
                | "笔记"
                | "状态"
                | "目标"
                | "结果"
                | "一个"
                | "这个"
                | "可以"
                | "没有"
                | "我们"
                | "应该"
                | "需要"
                | "就是"
                | "the"
                | "and"
                | "for"
                | "in"
                | "to"
                | "of"
                | "md"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::state::{bare, Bubble, Kind as BubbleKind};
    use rumi_core::protocol::{Phase, Scope};

    #[test]
    fn cloud_extracts_visible_recent_material_without_synthetic_keywords() {
        let mut ui = bare("tester");
        let now = RECENT_MS * 2;
        let bubble = |scope, ts, text: &str| Bubble {
            job_id: None,
            scope,
            peer: None,
            kind: BubbleKind::Human,
            from: "speaker".into(),
            text: text.into(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts,
            tag: String::new(),
            task_id: String::new(),
        };
        ui.bubbles
            .push(bubble(Scope::Room, now, "试试「星图导航」"));
        ui.bubbles.push(bubble(Scope::Dm, now, "private_token"));
        ui.bubbles.push(bubble(Scope::Room, 1, "stale_token"));
        ui.tasks.notes.entries.push(notes::Entry {
            name: "星图导航.md".into(),
            bytes: 42,
            mtime: (now / 1000) as i64,
            priority: 0,
        });
        ui.agents.push("runner".into());
        let terms = collect(&ui, now);
        for kind in [
            Kind::Keyword,
            Kind::Conversation,
            Kind::Note,
            Kind::Executor,
        ] {
            assert!(terms.iter().any(|term| term.kind == kind));
        }
        assert!(terms
            .iter()
            .any(|term| term.kind == Kind::Keyword && term.label == "星图导航"));
        assert!(!terms.iter().any(|term| {
            term.excerpt.contains("private_token")
                || term.excerpt.contains("stale_token")
                || (term.kind == Kind::Keyword
                    && matches!(term.label.as_str(), "runner" | "speaker"))
        }));
    }
}
