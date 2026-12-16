use std::path::{Path, PathBuf};
#[cfg(test)]
use std::{collections::BTreeSet, fs, io};

use rumi_core::protocol::{MullEvidence, MullEvidenceKind, MullKind, MullLink, MullTerm};
#[cfg(test)]
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) const TEMPLATE_MAX: usize = 2_000;
pub(crate) const LABEL_MAX: usize = 48;
pub(crate) const REFLECTION: &str = "反思";
const EXCERPT_MAX: usize = 320;

pub(crate) fn storage_dir(data: &Path) -> PathBuf {
    // Keep the on-disk location shared with older Rumi versions.
    data.join("ruminations")
}

#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cloud {
    pub(crate) name: String,
    pub(crate) terms: Vec<MullTerm>,
    pub(crate) links: Vec<SavedLink>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) removed_labels: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) prompt_template: String,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedLink {
    pub(crate) term: MullTerm,
    pub(crate) inputs: [String; 2],
}

fn one_line(text: &str, max: usize, field: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > max || text.chars().any(char::is_control) {
        return Err(format!("{field}须为 1–{max} 个字符的单行文本"));
    }
    Ok(text.into())
}

#[cfg(test)]
fn cloud_key(name: &str) -> String {
    crate::sha256_hex(name.as_bytes())
}

#[cfg(test)]
fn read(path: &Path) -> Result<Option<Cloud>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("词云配置无效：{error}")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("词云读取失败：{error}")),
    }
}

#[cfg(test)]
fn update(
    data: &Path,
    name: &str,
    change: impl FnOnce(Option<Cloud>) -> Result<Cloud, String>,
) -> Result<Cloud, String> {
    let dir = storage_dir(data);
    let key = cloud_key(name);
    fs::create_dir_all(&dir).map_err(|error| format!("创建词云目录失败：{error}"))?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{key}.lock")))
        .map_err(|error| format!("打开词云锁失败：{error}"))?;
    lock.lock()
        .map_err(|error| format!("锁定词云失败：{error}"))?;
    let path = dir.join(format!("{key}.json"));
    let cloud = change(read(&path)?)?;
    let bytes = serde_json::to_vec_pretty(&cloud).map_err(|error| error.to_string())?;
    let temp = dir.join(format!("{key}.tmp"));
    fs::write(&temp, bytes)
        .and_then(|_| fs::rename(&temp, &path))
        .map_err(|error| format!("词云保存失败：{error}"))?;
    Ok(cloud)
}

#[cfg(test)]
pub(crate) fn open(data: &Path, name: &str) -> Result<Cloud, String> {
    let name = one_line(name, LABEL_MAX, "云名")?;
    read(&storage_dir(data).join(format!("{}.json", cloud_key(&name))))
        .map(|current| current.unwrap_or_else(|| empty_cloud(&name)))
}

#[cfg(test)]
fn empty_cloud(name: &str) -> Cloud {
    Cloud {
        name: name.into(),
        ..Cloud::default()
    }
}

#[cfg(test)]
pub(crate) fn save_template(data: &Path, cloud: &str, template: &str) -> Result<Cloud, String> {
    let template = template.trim();
    template_parts(template, |_, _| {})?;
    update(data, cloud, |current| {
        let mut current = current.unwrap_or_else(|| empty_cloud(cloud));
        current.prompt_template = template.into();
        Ok(current)
    })
}

#[cfg(test)]
pub(crate) fn add_term(data: &Path, cloud: &str, label: &str) -> Result<Cloud, String> {
    let label = one_line(label, LABEL_MAX, "词")?;
    if label == REFLECTION {
        return Err("「反思」已常驻".into());
    }
    let key = label.to_lowercase();
    update(data, cloud, |current| {
        let mut current = current.unwrap_or_else(|| empty_cloud(cloud));
        if current
            .terms
            .iter()
            .chain(current.links.iter().map(|link| &link.term))
            .any(|term| term.label.to_lowercase() == key)
        {
            return Err("此词已在云中".into());
        }
        current.removed_labels.remove(&key);
        current.terms.push(MullTerm {
            label,
            source: "手动录入".into(),
            excerpt: String::new(),
            kind: MullKind::Keyword,
        });
        Ok(current)
    })
}

#[cfg(test)]
pub(crate) fn remove_term(data: &Path, cloud: &str, label: &str) -> Result<Cloud, String> {
    let key = one_line(label, LABEL_MAX, "词")?.to_lowercase();
    if key == REFLECTION {
        return Err("「反思」是常驻词，不能移除".into());
    }
    update(data, cloud, |current| {
        let mut current = current.unwrap_or_else(|| empty_cloud(cloud));
        current
            .terms
            .retain(|term| term.label.to_lowercase() != key);
        current
            .links
            .retain(|link| link.term.label.to_lowercase() != key);
        current.removed_labels.insert(key);
        Ok(current)
    })
}

#[cfg(test)]
pub(crate) fn save(
    data: &Path,
    cloud: &Cloud,
    id: &str,
    pair: &[MullTerm; 2],
    link: &MullLink,
) -> Result<Cloud, String> {
    let subject: String = link
        .label
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .take(20)
        .collect();
    let key = cloud_key(id);
    // This name is also the persisted deduplication key for previously saved links.
    let note = format!("思考云-{subject}-{}", &key[..24]);
    let basis = if link.evidence.is_empty() {
        "模型联想，未核实（推断，无依据）".to_string()
    } else {
        let refs = link
            .evidence
            .iter()
            .map(|item| {
                let kind = match item.kind {
                    MullEvidenceKind::Task => "账本卡",
                    MullEvidenceKind::Note => "笔记",
                    MullEvidenceKind::Git => "git",
                };
                format!("{kind}：{}", item.reference)
            })
            .collect::<Vec<_>>()
            .join("；");
        format!("已挂可回读依据：{refs}")
    };
    let content = format!(
        "# {}\n\n词云：{}\n\n材料：{}（{}） × {}（{}）\n\n{}：\n\n{}\n",
        link.label,
        cloud.name,
        pair[0].label,
        pair[0].source,
        pair[1].label,
        pair[1].source,
        basis,
        link.insight
    );
    update(data, &cloud.name, |current| {
        let mut current = current.unwrap_or_else(|| empty_cloud(&cloud.name));
        if current.links.iter().any(|saved| saved.term.source == note) {
            return Ok(current);
        }
        crate::agent::tools::note::create_note_once(&data.join("notes"), &note, &content)?;
        current.removed_labels.remove(&link.label.to_lowercase());
        current.links.insert(
            0,
            SavedLink {
                term: MullTerm {
                    label: link.label.clone(),
                    source: note.clone(),
                    excerpt: excerpt(&link.insight),
                    kind: MullKind::Keyword,
                },
                inputs: [pair[0].label.clone(), pair[1].label.clone()],
            },
        );
        Ok(current)
    })
    .map_err(|error| format!("{error}（笔记标识：{note}）"))
}

pub(crate) fn excerpt(text: &str) -> String {
    crate::clip_head(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        EXCERPT_MAX,
    )
}

pub(crate) fn validate_pair(pair: &[MullTerm; 2]) -> Result<(), String> {
    if pair[0].label.trim().to_lowercase() == pair[1].label.trim().to_lowercase() {
        return Err("请选择两个不同的词或对象".into());
    }
    if (pair[0].kind == MullKind::Reflection && !pair[1].kind.is_object())
        || (pair[1].kind == MullKind::Reflection && !pair[0].kind.is_object())
    {
        return Err("为「反思」选择任务、笔记、对话或执行器".into());
    }
    Ok(())
}

fn template_parts(
    template: &str,
    mut part: impl FnMut(&str, Option<(usize, bool)>),
) -> Result<(), String> {
    if template.chars().count() > TEMPLATE_MAX
        || template.chars().any(|ch| ch != '\n' && ch.is_control())
    {
        return Err(format!("提示词最多 {TEMPLATE_MAX} 字，不能包含控制字符"));
    }
    let mut rest = template;
    while let Some((text, tail)) = rest.split_once("{{") {
        part(text, None);
        let (key, tail) = tail.split_once("}}").ok_or("提示词变量缺少 }}")?;
        let slot = match key.trim() {
            "词A" => (0, false),
            "词B" => (1, false),
            "描述A" => (0, true),
            "描述B" => (1, true),
            key => return Err(format!("未知提示词变量：{key}")),
        };
        part("", Some(slot));
        rest = tail;
    }
    part(rest, None);
    Ok(())
}

pub(crate) fn prepare_pair(pair: &mut [MullTerm; 2]) -> Result<(), String> {
    validate_pair(pair)?;
    for term in pair {
        term.label = one_line(&term.label, LABEL_MAX, "词")?;
        term.source = one_line(&term.source, 180, "来源")?;
        term.excerpt = excerpt(&term.excerpt);
    }
    Ok(())
}

pub(crate) fn render_instruction(template: &str, pair: &[MullTerm; 2]) -> Result<String, String> {
    let mut instruction = String::new();
    template_parts(template.trim(), |text, slot| {
        instruction.push_str(match slot {
            Some((i, true)) => &pair[i].excerpt,
            Some((i, false)) => &pair[i].label,
            None => text,
        });
    })?;
    if instruction.trim().is_empty() {
        return Err("提示词为空，不能琢磨".into());
    }
    Ok(instruction)
}

pub(crate) fn prompt(template: &str, mut pair: [MullTerm; 2]) -> Result<String, String> {
    prepare_pair(&mut pair)?;
    let instruction = render_instruction(template, &pair)?;
    Ok(json!({ "instruction": instruction, "terms": pair }).to_string())
}

const EVIDENCE_MAX: usize = 12;
const SEARCH_MAX: usize = 6;

/// 检索核心词：剥掉一层「前缀：」或「前缀 · 」展示前缀，取小写核心词。
fn search_key(label: &str) -> String {
    let label = label.trim();
    let core = label
        .split_once('：')
        .map(|(_, tail)| tail)
        .or_else(|| label.split_once(" · ").map(|(_, tail)| tail))
        .unwrap_or(label);
    core.trim().to_lowercase()
}

/// 从来源／名称里拆出可能是卡号的 token（按账本卡号合法性过滤）。
fn id_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .filter(|token| crate::ledger::task::safe(token))
        .map(str::to_owned)
        .collect()
}

/// git 依据须能当场回读：在卡记录的仓库里核对该提交真实存在。
fn git_commit_exists(repo: &str, sha: &str) -> bool {
    if repo.is_empty()
        || sha.len() < 7
        || !sha.chars().all(|c| c.is_ascii_hexdigit())
        || !Path::new(repo).is_dir()
    {
        return false;
    }
    std::process::Command::new("git")
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .current_dir(repo)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn push_unique(out: &mut Vec<MullEvidence>, evidence: MullEvidence) {
    if out.len() >= EVIDENCE_MAX
        || out
            .iter()
            .any(|item| item.kind == evidence.kind && item.reference == evidence.reference)
    {
        return;
    }
    out.push(evidence);
}

fn push_task(out: &mut Vec<MullEvidence>, record: &crate::ledger::task::TaskRecord) {
    push_unique(
        out,
        MullEvidence {
            kind: MullEvidenceKind::Task,
            reference: record.id.clone(),
            excerpt: excerpt(&format!("{}｜{}", record.title, record.goal)),
        },
    );
    if git_commit_exists(&record.repository, &record.commit_sha) {
        let summary = if record.commit_message.trim().is_empty() {
            record.commit_sha.clone()
        } else {
            record.commit_message.clone()
        };
        push_unique(
            out,
            MullEvidence {
                kind: MullEvidenceKind::Git,
                reference: record.commit_sha.clone(),
                excerpt: excerpt(&summary),
            },
        );
    }
}

/// 强制检索：从账本、笔记和 git 回读与所选词相关的真实依据，只收当场读到的材料。
/// 笔记按名精确回读（避免把名字相近的无关笔记正文带进上下文）；账本按核心词检索标题，
/// 能引到任务卡就给出卡号，卡上已核验的交付提交再作为 git 依据。读不到就不产出依据。
pub(crate) fn gather_evidence(data: &Path, pair: &[MullTerm; 2]) -> Vec<MullEvidence> {
    use crate::agent::tools::note::{read_note, valid_name};
    use crate::ledger::task::{load, matching};

    let notes = data.join("notes");
    let mut out: Vec<MullEvidence> = Vec::new();
    for term in pair {
        if out.len() >= EVIDENCE_MAX {
            break;
        }
        // 笔记按名精确回读：来源、名称与剥前缀后的核心词各试一遍，只收当场读到的正文。
        // 精确匹配避免把名字相近的无关笔记（如「未选中」之于「选中」）带进上下文。
        let key = search_key(&term.label);
        for name in [&term.source, &term.label, &key] {
            if valid_name(name) {
                if let Ok((_, content)) = read_note(&notes, name) {
                    push_unique(
                        &mut out,
                        MullEvidence {
                            kind: MullEvidenceKind::Note,
                            reference: name.clone(),
                            excerpt: excerpt(&content),
                        },
                    );
                }
            }
        }
        for text in [&term.source, &term.label] {
            for id in id_tokens(text) {
                if let Some(record) = load(data, &id) {
                    if !record.deleted {
                        push_task(&mut out, &record);
                    }
                }
            }
        }
        if key.chars().count() >= 2 {
            let mut hits = matching(data, |record| {
                !record.deleted && record.title.to_lowercase().contains(&key)
            });
            hits.truncate(SEARCH_MAX);
            for record in &hits {
                push_task(&mut out, record);
            }
        }
    }
    out
}

/// 模型回执里的依据只允许是 reference 字符串；类别与摘要一律取 Hub 检索结果，
/// 不取模型自述。引用了检索清单之外的 reference 即视为杜撰，整条拒收。
#[derive(serde::Deserialize)]
struct RawLink {
    label: String,
    insight: String,
    #[serde(default)]
    evidence: Vec<String>,
}

fn parse_link(raw: &str, candidates: &[MullEvidence]) -> Result<MullLink, String> {
    let raw: RawLink = crate::parse_model_report(raw).map_err(|_| "模型未返回有效联结 JSON")?;
    let label = one_line(&raw.label, LABEL_MAX, "联结名称")?;
    let insight = raw.insight.trim().to_owned();
    if insight.is_empty()
        || insight.chars().count() > 2_000
        || insight.chars().any(|ch| ch != '\n' && ch.is_control())
    {
        return Err("联结正文须为 1–2000 个字符，且不能包含控制字符".into());
    }
    let mut evidence: Vec<MullEvidence> = Vec::new();
    for reference in &raw.evidence {
        let reference = reference.trim();
        let found = candidates
            .iter()
            .find(|item| item.reference == reference)
            .ok_or_else(|| format!("依据引用「{reference}」不在检索结果中，拒绝未核实引用"))?;
        push_unique(&mut evidence, found.clone());
    }
    Ok(MullLink {
        label,
        insight,
        evidence,
    })
}

pub(crate) async fn mull(data: &Path, payload: &str) -> Result<MullLink, String> {
    use crate::agent::{llm, model_gateway, rig_loop};
    use crate::prompts::system::MULL_LINK;

    // 强制检索型：先回读真实依据，检索不到就不凭印象生成。
    let mut value: serde_json::Value =
        serde_json::from_str(payload).map_err(|_| "琢磨请求载荷无效")?;
    let pair: [MullTerm; 2] = serde_json::from_value(value["terms"].clone())
        .map_err(|_| "琢磨请求缺少所选词")?;
    let data_owned = data.to_path_buf();
    let candidates = tokio::task::spawn_blocking(move || gather_evidence(&data_owned, &pair))
        .await
        .map_err(|_| "琢磨依据检索失败")?;
    if candidates.is_empty() {
        return Err("未检索到可回读依据（账本卡／笔记／git），不凭印象生成联结".into());
    }
    value["evidence"] = json!(candidates);
    let payload = value.to_string();

    let mut config = model_gateway::config_from(data)?.ok_or("Hub 未配置琢磨所需的模型网关")?;
    if let Some(model) = &config.model_routing.background {
        config.model = model.trim().into();
    }
    let timeout = model_gateway::gateway_timeout(&config).map_err(llm::gateway_error)?;
    let content = tokio::time::timeout(timeout, async {
        if config.enable_rig_loop {
            rig_loop::complete_once(data, &config, MULL_LINK, &payload).await
        } else {
            model_gateway::chat_completion(
                &config,
                json!([
                    {"role": "system", "content": MULL_LINK},
                    {"role": "user", "content": payload},
                ]),
            )
            .await
            .map_err(llm::gateway_error)
        }
    })
    .await
    .map_err(|_| "琢磨模型请求超时")??;
    parse_link(&content, &candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(label: &str, source: &str) -> MullTerm {
        MullTerm {
            label: label.into(),
            source: source.into(),
            excerpt: "材料".into(),
            kind: MullKind::Keyword,
        }
    }

    #[tokio::test]
    async fn mull_direct_gateway_reports_non_loopback_http_as_configuration_error() {
        let config: crate::agent::model_gateway::ChatConfig =
            serde_json::from_value(json!({"url":"http://192.0.2.1/v1/chat/completions"})).unwrap();
        let error = crate::agent::model_gateway::chat_completion(&config, json!([]))
            .await
            .unwrap_err();
        assert!(
            matches!(error, crate::agent::model_gateway::ModelError::InvalidConfiguration(reason)
            if reason.contains("HTTPS 或本机 HTTP"))
        );
    }

    #[test]
    fn removing_saved_and_manual_terms_does_not_remove_the_saved_note() {
        let data =
            std::env::temp_dir().join(format!("mull-remove-link-{}", rumi_core::protocol::nid()));
        let cloud = add_term(&data, "云", "手动词").unwrap();
        let saved = save(
            &data,
            &cloud,
            "receipt",
            &[term("手动词", "手动录入"), term("另一个词", "词典")],
            &MullLink {
                label: "联结".into(),
                insight: "应该保留的正文".into(),
                evidence: Vec::new(),
            },
        )
        .unwrap();
        let path = data
            .join("notes")
            .join(format!("{}.md", saved.links[0].term.source));
        remove_term(&data, "云", "手动词").unwrap();
        remove_term(&data, "云", "联结").unwrap();
        let reopened = open(&data, "云").unwrap();
        assert!(reopened.terms.is_empty() && reopened.links.is_empty());
        assert!(fs::read_to_string(path).unwrap().contains("应该保留的正文"));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn cloud_opens_without_a_goal_and_saved_links_do_not_merge_clouds() {
        let data = std::env::temp_dir().join(format!("mulling-{}", rumi_core::protocol::nid()));
        let initial = open(&data, "甲").unwrap();
        assert!(!data.exists());
        let pair = [term("A", "note-a"), term("B", "note-b")];
        let link = MullLink {
            label: "联结".into(),
            insight: "新想法".into(),
            evidence: Vec::new(),
        };
        assert!(!data.join("notes").exists());
        let saved = save(&data, &initial, "receipt", &pair, &link).unwrap();
        assert_eq!(
            save(&data, &initial, "receipt", &pair, &link).unwrap(),
            saved
        );
        let note = data
            .join("notes")
            .join(format!("{}.md", saved.links[0].term.source));
        assert!(fs::read_to_string(note)
            .unwrap()
            .contains("模型联想，未核实"));
        assert!(open(&data, "乙").unwrap().links.is_empty());
        assert_eq!(open(&data, "甲").unwrap(), saved);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn collision_uses_only_custom_instruction_and_selected_snapshot() {
        let mut pair = [term("A", "note-a"), term("B", "note-b")];
        pair[0].excerpt = "{{词B}}".into();
        let payload: serde_json::Value = serde_json::from_str(
            &prompt("比较 {{词A}} 和 {{词B}}\n材料：{{描述A}}", pair.clone()).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["instruction"], "比较 A 和 B\n材料：{{词B}}");
        assert_eq!(payload["terms"][1]["source"], "note-b");
        assert_eq!(payload.as_object().unwrap().len(), 2);
        for invalid in ["  ", "{{目标}}", "{{词A"] {
            assert!(prompt(invalid, pair.clone()).is_err(), "{invalid}");
        }
        assert!(prompt("比较", [term("A", "one"), term("a", "two")]).is_err());
        assert!(parse_link("```json\n{\"label\":\"联结\",\"insight\":\"具体想法\"}\n```", &[]).is_ok());
        assert!(parse_link("{\"label\":\"联结\",\"insight\":\" \"}", &[]).is_err());
    }

    #[test]
    fn reflection_requires_an_object_but_does_not_override_the_instruction() {
        let mut reflect = term(REFLECTION, "常驻词");
        reflect.kind = MullKind::Reflection;
        assert!(prompt("比较", [reflect.clone(), term("关键词", "材料")]).is_err());
        let mut target = term("笔记 · 对象", "对象");
        target.kind = MullKind::Note;
        target.excerpt = "本轮可预览的摘要".into();
        let payload = prompt("给 {{词B}} 换个名字", [reflect, target]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["instruction"], "给 笔记 · 对象 换个名字");
        assert_eq!(value["terms"][1]["excerpt"], "本轮可预览的摘要");
    }

    #[test]
    fn cloud_default_template_is_optional_persistent_and_clearable() {
        let data =
            std::env::temp_dir().join(format!("mull-template-{}", rumi_core::protocol::nid()));
        add_term(&data, "甲", "材料").unwrap();
        save_template(&data, "甲", "比较 {{词A}} 和 {{词B}}").unwrap();
        assert!(save_template(&data, "甲", "{{无效}}").is_err());
        let cloud = open(&data, "甲").unwrap();
        assert_eq!(cloud.prompt_template, "比较 {{词A}} 和 {{词B}}");
        assert_eq!(cloud.terms.len(), 1);
        assert!(open(&data, "乙").unwrap().prompt_template.is_empty());
        save_template(&data, "甲", "").unwrap();
        assert!(open(&data, "甲").unwrap().prompt_template.is_empty());
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn gather_evidence_reads_notes_and_ledger_cards_and_skips_unreadable() {
        let data =
            std::env::temp_dir().join(format!("mull-evidence-{}", rumi_core::protocol::nid()));
        let notes = data.join("notes");
        crate::agent::tools::note::create_note_once(&notes, "选中", "所选笔记当前正文").unwrap();
        crate::agent::tools::note::create_note_once(&notes, "未选中", "未选中的笔记正文").unwrap();
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "card-1".into(),
                title: "回归测试卡".into(),
                goal: "建立回归".into(),
                created_ms: 1,
                ..Default::default()
            },
        )
        .unwrap();

        let mut note_term = term("笔记 · 选中", "选中");
        note_term.kind = MullKind::Note;
        let evidence = gather_evidence(&data, &[term("反思", "常驻词"), note_term]);
        assert!(evidence
            .iter()
            .any(|item| item.kind == MullEvidenceKind::Note && item.reference == "选中"));
        assert!(!evidence.iter().any(|item| item.reference == "未选中"));

        let evidence = gather_evidence(&data, &[term("反思", "常驻词"), term("回归测试", "词典")]);
        assert!(evidence
            .iter()
            .any(|item| item.kind == MullEvidenceKind::Task && item.reference == "card-1"));

        assert!(gather_evidence(&data, &[term("反思", "常驻词"), term("无关词", "词典")]).is_empty());
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn gather_evidence_surfaces_only_a_verified_git_commit_from_a_ledger_card() {
        let data =
            std::env::temp_dir().join(format!("mull-git-{}", rumi_core::protocol::nid()));
        let repo = data.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ]);
        let sha = git(&["rev-parse", "HEAD"]);
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "card-git".into(),
                title: "交付卡".into(),
                repository: repo.to_string_lossy().into_owned(),
                commit_sha: sha.clone(),
                commit_message: "fixture".into(),
                created_ms: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let evidence = gather_evidence(&data, &[term("反思", "常驻词"), term("交付卡", "词典")]);
        assert!(evidence
            .iter()
            .any(|item| item.kind == MullEvidenceKind::Git && item.reference == sha));

        // 回读不到的提交不冒充依据：换成不存在的 sha 后只剩账本卡。
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "card-git".into(),
                title: "交付卡".into(),
                repository: repo.to_string_lossy().into_owned(),
                commit_sha: "0000000000000000000000000000000000000000".into(),
                created_ms: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let evidence = gather_evidence(&data, &[term("反思", "常驻词"), term("交付卡", "词典")]);
        assert!(evidence
            .iter()
            .any(|item| item.kind == MullEvidenceKind::Task && item.reference == "card-git"));
        assert!(!evidence.iter().any(|item| item.kind == MullEvidenceKind::Git));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn parse_link_only_accepts_retrieved_references_and_keeps_hub_excerpt() {
        let candidates = vec![MullEvidence {
            kind: MullEvidenceKind::Task,
            reference: "card-1".into(),
            excerpt: "Hub 检索摘要".into(),
        }];
        let link = parse_link(
            "{\"label\":\"联结\",\"insight\":\"想法\",\"evidence\":[\"card-1\"]}",
            &candidates,
        )
        .unwrap();
        assert_eq!(link.evidence.len(), 1);
        assert_eq!(link.evidence[0].kind, MullEvidenceKind::Task);
        assert_eq!(link.evidence[0].excerpt, "Hub 检索摘要");

        let inferred =
            parse_link("{\"label\":\"联结\",\"insight\":\"找不到依据\"}", &candidates).unwrap();
        assert!(inferred.evidence.is_empty());

        assert!(parse_link(
            "{\"label\":\"联结\",\"insight\":\"想法\",\"evidence\":[\"card-999\"]}",
            &candidates
        )
        .is_err());
    }

    #[tokio::test]
    async fn mull_refuses_to_generate_without_retrievable_evidence() {
        let data =
            std::env::temp_dir().join(format!("mull-refuse-{}", rumi_core::protocol::nid()));
        let payload = prompt("比较", [term("甲", "词典"), term("乙", "词典")]).unwrap();
        let error = mull(&data, &payload).await.unwrap_err();
        assert!(error.contains("未检索到可回读依据"), "{error}");
        assert!(!data.exists());
    }
}
