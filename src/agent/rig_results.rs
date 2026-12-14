use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rig_core::message::{ToolName, ToolResultContent};
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{json, Value};

use crate::result_page::text_page;

const INLINE_CHARS: usize = 1_000_000;

#[derive(Clone, Default)]
pub(super) struct TurnResults(Arc<Mutex<HashMap<String, String>>>);

impl TurnResults {
    pub(super) fn tool(&self) -> DynamicTool {
        let results = self.clone();
        DynamicTool::new(
            ToolName::new("rumi_result_page").expect("valid tool name"),
            "Read the next page of an oversized tool result in this turn. Pass the result_id and next_offset from the previous page. Concatenate content for the original text or JSON.",
            json!({
                "type":"object", "required":["result_id", "offset"], "additionalProperties":false,
                "properties":{
                    "result_id":{"type":"string"},
                    "offset":{"type":"integer","minimum":0}
                }
            }),
            move |args| {
                let results = results.clone();
                Box::pin(async move {
                    let id = args["result_id"].as_str().ok_or_else(|| {
                        ToolExecutionError::invalid_args("缺少 result_id")
                    })?;
                    let offset = args["offset"].as_u64().ok_or_else(|| {
                        ToolExecutionError::invalid_args("offset 必须是非负整数")
                    })?;
                    let page = results
                        .page(id, offset)
                        .map_err(ToolExecutionError::invalid_args)?;
                    Ok(ToolOutput::text(page.to_string()))
                })
            },
        )
    }

    fn page(&self, id: &str, offset: u64) -> Result<Value, String> {
        let results = self.0.lock().unwrap();
        let text = results.get(id).ok_or("当前轮次没有该工具结果")?;
        page_value(id, text, offset)
    }

    fn first_page(&self, text: String) -> ToolResultContent {
        let id = rumi_core::protocol::nid();
        let page = page_value(&id, &text, 0).expect("zero is a valid UTF-8 offset");
        self.0.lock().unwrap().insert(id, text);
        ToolResultContent::text(page.to_string())
    }

    pub(super) fn paginate(&self, output: &ToolOutput) -> Option<ToolOutput> {
        let text_chars: usize = output
            .as_content()
            .iter()
            .map(|block| match block {
                ToolResultContent::Text(text) => text.text.chars().count(),
                ToolResultContent::Json { value } => value.to_string().chars().count(),
                ToolResultContent::Image(_) => 0,
            })
            .sum();
        if text_chars <= INLINE_CHARS {
            return None;
        }
        let blocks = if output
            .as_content()
            .iter()
            .all(|block| !matches!(block, ToolResultContent::Image(_)))
        {
            vec![self.first_page(output.render())]
        } else {
            let mut blocks = Vec::new();
            let mut text = Vec::new();
            for block in output.as_content() {
                match block {
                    ToolResultContent::Text(part) => text.push(part.text.clone()),
                    ToolResultContent::Json { value } => text.push(value.to_string()),
                    ToolResultContent::Image(_) => {
                        if !text.is_empty() {
                            blocks.push(self.first_page(text.join("\n")));
                            text.clear();
                        }
                        blocks.push(block.clone());
                    }
                }
            }
            if !text.is_empty() {
                blocks.push(self.first_page(text.join("\n")));
            }
            blocks
        };
        Some(ToolOutput::content(blocks).expect("oversized tool result is nonempty"))
    }
}

fn page_value(id: &str, text: &str, offset: u64) -> Result<Value, String> {
    let page = text_page(text, offset)?;
    Ok(json!({
        "result_id": id,
        "offset": offset,
        "next_offset": page.next_offset,
        "content": page.content,
        "detail_hint": "Call rumi_result_page with result_id and next_offset until next_offset is null.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::ImageMediaType;

    #[test]
    fn oversized_text_is_reassembled_without_losing_images_or_utf8() {
        let text = format!("{}尾", "界".repeat(INLINE_CHARS + 1));
        let image = ToolResultContent::image_base64("AAAA", Some(ImageMediaType::PNG), None);
        let output = ToolOutput::content(vec![image, ToolResultContent::text(&text)]).unwrap();
        let results = TurnResults::default();
        let first = results.paginate(&output).unwrap();
        assert!(matches!(first.as_content()[0], ToolResultContent::Image(_)));
        let mut page: Value =
            serde_json::from_str(first.as_content()[1].as_text().unwrap()).unwrap();
        let id = page["result_id"].as_str().unwrap().to_owned();
        let mut assembled = String::new();
        loop {
            assembled.push_str(page["content"].as_str().unwrap());
            let Some(offset) = page["next_offset"].as_u64() else {
                break;
            };
            page = results.page(&id, offset).unwrap();
        }
        assert_eq!(assembled, text);
        assert!(TurnResults::default().page(&id, 0).is_err());
        assert!(results.page(&id, 1).is_err());
    }
}
