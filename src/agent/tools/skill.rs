//! `rumi_skill`：列本机技能、加载命中技能的正文，并按相对路径读它自带的分册。
//!
//! 只读，不经 Hub：技能是本机目录里的外部数据，发现与读取口径在 `agent::skills`。

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::agent::skills;
use crate::prompts::tools::skill as prompt;

pub(crate) const NAME: &str = "rumi_skill";

pub struct Skill;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(default)]
    skill: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

impl Tool for Skill {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> String {
        prompt::DESCRIPTION.into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "skill":{"type":"string","description":prompt::SKILL},
                "path":{"type":"string","description":prompt::PATH}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: Args = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_skill 参数无效：{error}"))?;
        let name = args.skill.unwrap_or_default();
        let name = name.trim();
        if name.is_empty() {
            let listed: Vec<Value> = skills::discover()
                .into_iter()
                .map(|skill| json!({"name":skill.name,"description":skill.description}))
                .collect();
            return Ok(json!({"skills":listed}));
        }
        let skill = skills::find(name)
            .ok_or_else(|| format!("没有技能 {name}；不带 skill 参数调用可列全"))?;
        let path = args.path.unwrap_or_default();
        let text = skills::read_file(&skill.dir, &path)?;
        if path.trim().is_empty() {
            let (files, total) = skills::files(&skill.dir);
            let mut out = json!({
                "skill":skill.name,
                "dir":skill.dir.display().to_string(),
                "content":skills::body(&text),
                "files":files,
            });
            if total > files.len() {
                out["files_truncated"] = json!(total - files.len());
            }
            return Ok(out);
        }
        Ok(json!({"skill":skill.name,"path":path.trim(),"content":text}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_skill_and_fields_are_rejected_without_reading() {
        let reply = Skill.call(&json!({"skill":"rumi-没有这个技能"}));
        assert!(reply.unwrap_err().contains("没有技能"));
        assert!(Skill.call(&json!({"action":"list"})).is_err());
    }

    #[test]
    fn schema_only_advertises_skill_and_path() {
        let schema = Skill.parameters();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["path", "skill"]
        );
        assert!(schema.get("required").is_none());
    }
}