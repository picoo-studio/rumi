use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;

pub struct Assign;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    target: String,
    text: String,
}

impl Tool for Assign {
    fn name(&self) -> &'static str {
        "rumi_assign"
    }

    fn description(&self) -> &'static str {
        "Assign a task to one exact device target on the current hub."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "target":{"type":"string","description":"Exact agent target copied from rumi_devices list"},
                "text":{"type":"string","description":"Task text to queue on target"}
            },
            "required":["target","text"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: Args = serde_json::from_value(args.clone())
            .map_err(|error| format!("派发参数无效：{error}"))?;
        if args.target.trim().is_empty() {
            return Err("派发缺少 target；请从 rumi_devices list 复制精确目标".into());
        }
        if args.text.trim().is_empty() {
            return Err("派发缺少 text".into());
        }
        crate::agent::tools::devices::assign_device(&args.target, &args.text)
    }
}
