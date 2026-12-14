use std::path::Path;
#[cfg(test)]
use std::{collections::BTreeSet, fs, io};

use rumi_core::protocol::{RuminationKind, RuminationLink, RuminationTerm};
#[cfg(test)]
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) const TEMPLATE_MAX: usize = 2_000;
pub(crate) const LABEL_MAX: usize = 48;
#[cfg(test)]
pub(crate) const REFLECTION: &str = "反思";
const EXCERPT_MAX: usize = 320;

#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cloud {
    pub(crate) name: String,
    pub(crate) terms: Vec<RuminationTerm>,
    pub(crate) links: Vec<SavedLink>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) removed_labels: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) prompt_template: String,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedLink {
    pub(crate) term: RuminationTerm,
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
            .map_err(|error| format!("思考云配置无效：{error}")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("思考云读取失败：{error}")),
    }
}

#[cfg(test)]
fn update(
    data: &Path,
    name: &str,
    change: impl FnOnce(Option<Cloud>) -> Result<Cloud, String>,
) -> Result<Cloud, String> {
    let dir = data.join("ruminations");
    let key = cloud_key(name);
    fs::create_dir_all(&dir).map_err(|error| format!("创建思考云目录失败：{error}"))?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{key}.lock")))
        .map_err(|error| format!("打开思考云锁失败：{error}"))?;
    lock.lock()
        .map_err(|error| format!("锁定思考云失败：{error}"))?;
    let path = dir.join(format!("{key}.json"));
    let cloud = change(read(&path)?)?;
    let bytes = serde_json::to_vec_pretty(&cloud).map_err(|error| error.to_string())?;
    let temp = dir.join(format!("{key}.tmp"));
    fs::write(&temp, bytes)
        .and_then(|_| fs::rename(&temp, &path))
        .map_err(|error| format!("思考云保存失败：{error}"))?;
    Ok(cloud)
}

#[cfg(test)]
pub(crate) fn open(data: &Path, name: &str) -> Result<Cloud, String> {
    let name = one_line(name, LABEL_MAX, "云名")?;
    read(
        &data
            .join("ruminations")
            .join(format!("{}.json", cloud_key(&name))),
    )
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
        current.terms.push(RuminationTerm {
            label,
            source: "手动录入".into(),
            excerpt: String::new(),
            kind: RuminationKind::Keyword,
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
    pair: &[RuminationTerm; 2],
    link: &RuminationLink,
) -> Result<Cloud, String> {
    let subject: String = link
        .label
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .take(20)
        .collect();
    let key = cloud_key(id);
    let note = format!("思考云-{subject}-{}", &key[..24]);
    let content = format!(
        "# {}\n\n思考云：{}\n\n材料：{}（{}） × {}（{}）\n\n模型联想，未核实：\n\n{}\n",
        link.label,
        cloud.name,
        pair[0].label,
        pair[0].source,
        pair[1].label,
        pair[1].source,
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
                term: RuminationTerm {
                    label: link.label.clone(),
                    source: note.clone(),
                    excerpt: excerpt(&link.insight),
                    kind: RuminationKind::Keyword,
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

pub(crate) fn validate_pair(pair: &[RuminationTerm; 2]) -> Result<(), String> {
    if pair[0].label.trim().to_lowercase() == pair[1].label.trim().to_lowercase() {
        return Err("请选择两个不同的词或对象".into());
    }
    if (pair[0].kind == RuminationKind::Reflection && !pair[1].kind.is_object())
        || (pair[1].kind == RuminationKind::Reflection && !pair[0].kind.is_object())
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

pub(crate) fn prepare_pair(pair: &mut [RuminationTerm; 2]) -> Result<(), String> {
    validate_pair(pair)?;
    for term in pair {
        term.label = one_line(&term.label, LABEL_MAX, "词")?;
        term.source = one_line(&term.source, 180, "来源")?;
        term.excerpt = excerpt(&term.excerpt);
    }
    Ok(())
}

pub(crate) fn render_instruction(
    template: &str,
    pair: &[RuminationTerm; 2],
) -> Result<String, String> {
    let mut instruction = String::new();
    template_parts(template.trim(), |text, slot| {
        instruction.push_str(match slot {
            Some((i, true)) => &pair[i].excerpt,
            Some((i, false)) => &pair[i].label,
            None => text,
        });
    })?;
    if instruction.trim().is_empty() {
        return Err("提示词为空，不能运行".into());
    }
    Ok(instruction)
}

pub(crate) fn prompt(template: &str, mut pair: [RuminationTerm; 2]) -> Result<String, String> {
    prepare_pair(&mut pair)?;
    let instruction = render_instruction(template, &pair)?;
    Ok(json!({ "instruction": instruction, "terms": pair }).to_string())
}

fn parse_link(raw: &str) -> Result<RuminationLink, String> {
    let mut link: RuminationLink =
        crate::parse_model_report(raw).map_err(|_| "模型未返回有效联结 JSON")?;
    link.label = one_line(&link.label, LABEL_MAX, "联结名称")?;
    link.insight = link.insight.trim().to_owned();
    if link.insight.is_empty()
        || link.insight.chars().count() > 2_000
        || link.insight.chars().any(|ch| ch != '\n' && ch.is_control())
    {
        return Err("联结正文须为 1–2000 个字符，且不能包含控制字符".into());
    }
    Ok(link)
}

pub(crate) async fn collide(data: &Path, payload: &str) -> Result<RuminationLink, String> {
    use crate::agent::{llm, model_gateway, rig_loop};
    use crate::prompts::system::RUMINATION_LINK;

    let mut config = model_gateway::config_from(data)?.ok_or("Hub 未配置思考所需的模型网关")?;
    if let Some(model) = &config.model_routing.background {
        config.model = model.trim().into();
    }
    let timeout = model_gateway::gateway_timeout(&config).map_err(llm::gateway_error)?;
    let content = tokio::time::timeout(timeout, async {
        if config.enable_rig_loop {
            rig_loop::complete_once(data, &config, RUMINATION_LINK, payload).await
        } else {
            model_gateway::chat_completion(
                &config,
                json!([
                    {"role": "system", "content": RUMINATION_LINK},
                    {"role": "user", "content": payload},
                ]),
            )
            .await
            .map_err(llm::gateway_error)
        }
    })
    .await
    .map_err(|_| "思考云模型请求超时")??;
    parse_link(&content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(label: &str, source: &str) -> RuminationTerm {
        RuminationTerm {
            label: label.into(),
            source: source.into(),
            excerpt: "材料".into(),
            kind: RuminationKind::Keyword,
        }
    }

    #[tokio::test]
    async fn rumination_direct_gateway_reports_non_loopback_http_as_configuration_error() {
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
        let data = std::env::temp_dir().join(format!(
            "rumination-remove-link-{}",
            rumi_core::protocol::nid()
        ));
        let cloud = add_term(&data, "云", "手动词").unwrap();
        let saved = save(
            &data,
            &cloud,
            "receipt",
            &[term("手动词", "手动录入"), term("另一个词", "词典")],
            &RuminationLink {
                label: "联结".into(),
                insight: "应该保留的正文".into(),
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
        let data = std::env::temp_dir().join(format!("ruminations-{}", rumi_core::protocol::nid()));
        let initial = open(&data, "甲").unwrap();
        assert!(!data.exists());
        let pair = [term("A", "note-a"), term("B", "note-b")];
        let link = RuminationLink {
            label: "联结".into(),
            insight: "新想法".into(),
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
        assert!(parse_link("```json\n{\"label\":\"联结\",\"insight\":\"具体想法\"}\n```").is_ok());
        assert!(parse_link("{\"label\":\"联结\",\"insight\":\" \"}").is_err());
    }

    #[test]
    fn reflection_requires_an_object_but_does_not_override_the_instruction() {
        let mut reflect = term(REFLECTION, "常驻词");
        reflect.kind = RuminationKind::Reflection;
        assert!(prompt("比较", [reflect.clone(), term("关键词", "材料")]).is_err());
        let mut target = term("笔记 · 对象", "对象");
        target.kind = RuminationKind::Note;
        target.excerpt = "本轮可预览的摘要".into();
        let payload = prompt("给 {{词B}} 换个名字", [reflect, target]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["instruction"], "给 笔记 · 对象 换个名字");
        assert_eq!(value["terms"][1]["excerpt"], "本轮可预览的摘要");
    }

    #[test]
    fn cloud_default_template_is_optional_persistent_and_clearable() {
        let data = std::env::temp_dir().join(format!(
            "rumination-template-{}",
            rumi_core::protocol::nid()
        ));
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
}
