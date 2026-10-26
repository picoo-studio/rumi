//! 示例工具 `rumi.echo`。只把 `text` 原样交回，不访问网络。
//! GitHub / Teambition / DingTalk 不在这个文件里实现。

use serde_json::{json, Value};

use super::Tool;

pub struct Echo;

impl Tool for Echo {
    fn name(&self) -> &'static str {
        "rumi.echo"
    }

    fn description(&self) -> &'static str {
        "Echo a string. Demo local tool (rumi.echo); does not call an external service."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "Text to echo back"
                }
            },
            "required": ["text"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        match args.get("text").and_then(Value::as_str) {
            Some(text) => Ok(Value::String(text.to_string())),
            None => Err("rumi.echo 需要字符串参数 text".into()),
        }
    }
}
