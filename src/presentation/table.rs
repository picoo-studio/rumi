use std::fmt::{self, Write};

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct TableIntent {
    rows: String,
    title: String,
    columns: Vec<Column>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Column {
    key: String,
    label: String,
}

impl TableIntent {
    pub(crate) fn markdown(
        &self,
        raw: &str,
        unchanged_structure: Option<&Value>,
        max_bytes: usize,
    ) -> Option<String> {
        if !(1..=8).contains(&self.columns.len()) {
            return None;
        }
        if let Some(value) = unchanged_structure {
            return self.render(value, max_bytes, true);
        }
        let value: Value = serde_json::from_str(raw).ok()?;
        self.render(&value, max_bytes, false)
    }

    fn render(&self, value: &Value, max_bytes: usize, from_structure: bool) -> Option<String> {
        let rows = value.get(&self.rows)?.as_array()?;
        let mut out = TableOutput {
            text: String::new(),
            limit: max_bytes,
        };
        out.write_str("**").ok()?;
        out.literal(&self.title).ok()?;
        if let Some(page) = value["page"].as_u64() {
            write!(out, " · 第 {page} 页 · 本页 {} 条", rows.len()).ok()?;
        } else {
            write!(out, " · {} 条", rows.len()).ok()?;
        }
        if let Some(total) = value["total"].as_u64() {
            write!(out, " · 共 {total} 条").ok()?;
        }
        out.write_str("**\n\n").ok()?;
        if rows.is_empty() {
            out.write_str("本页没有记录。").ok()?;
            return Some(out.text);
        }
        let mut found = false;
        out.write_str("|").ok()?;
        for column in &self.columns {
            out.write_str(" ").ok()?;
            out.literal(&column.label).ok()?;
            out.write_str(" |").ok()?;
        }
        out.write_str("\n|").ok()?;
        for _ in &self.columns {
            out.write_str(" --- |").ok()?;
        }
        for row in rows {
            let row = row.as_object()?;
            out.write_str("\n|").ok()?;
            for column in &self.columns {
                let field = row.get(&column.key);
                found |= field.is_some();
                out.write_str(" ").ok()?;
                match field {
                    Some(Value::String(text)) if !text.trim().is_empty() => out.literal(text),
                    Some(Value::Bool(value)) => write!(out, "{value}"),
                    Some(Value::Number(value)) if from_structure && value.is_f64() => {
                        // Keep the text path's JSON round trip for displayed floats.
                        let number = value.to_string().parse::<serde_json::Number>().ok()?;
                        write!(out, "{number}")
                    }
                    Some(Value::Number(value)) => write!(out, "{value}"),
                    None | Some(Value::Null | Value::String(_)) => out.write_str("—"),
                    _ => return None,
                }
                .ok()?;
                out.write_str(" |").ok()?;
            }
        }
        // Optional columns can be absent, but an entirely unmatched layout is not a table.
        found.then_some(out.text)
    }
}

struct TableOutput {
    text: String,
    limit: usize,
}

impl Write for TableOutput {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > self.limit - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

impl TableOutput {
    fn literal(&mut self, text: &str) -> fmt::Result {
        for ch in text.chars() {
            let ch = if ch.is_control() { ' ' } else { ch };
            let escape = ch.is_ascii_punctuation();
            if ch.len_utf8() + usize::from(escape) > self.limit - self.text.len() {
                return Err(fmt::Error);
            }
            if escape {
                self.text.push('\\');
            }
            self.text.push(ch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::markdown::DisplayMarkdown;
    use pulldown_cmark::{Event, Tag};
    use serde_json::json;

    #[test]
    fn table_does_not_interpret_cell_data_as_markup() {
        let intent: TableIntent = serde_json::from_value(json!({
            "title": "会话", "rows": "items", "columns": [{"key":"name","label":"标题"}]
        }))
        .unwrap();
        let raw = r#"{"items":[{"name":"[链接](https://example.test)|标题\n续行"}]}"#;
        let markdown = intent.markdown(raw, None, 4096).unwrap();
        let document = DisplayMarkdown::new(&markdown);
        let events: Vec<_> = document.events().collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Start(Tag::TableCell)))
                .count(),
            2
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, Event::Start(Tag::Link { .. }))));
        assert!(intent
            .markdown(r#"{"items":[{"other":"value"}]}"#, None, 4096)
            .is_none());
    }

    #[test]
    fn table_limit_counts_escaped_markdown_bytes_and_keeps_fallback() {
        let intent: TableIntent = serde_json::from_value(json!({
            "title": "会话", "rows": "items", "columns": [
                {"key":"name","label":"标题"}, {"key":"number","label":"页"},
                {"key":"done","label":"结束"}, {"key":"missing","label":"备注"}
            ]
        }))
        .unwrap();
        let raw =
            r#"{"page":2,"total":12,"items":[{"name":"中文|\u0085续行","number":2,"done":false}]}"#;
        let expected = "**会话 · 第 2 页 · 本页 1 条 · 共 12 条**\n\n\
                        | 标题 | 页 | 结束 | 备注 |\n\
                        | --- | --- | --- | --- |\n\
                        | 中文\\| 续行 | 2 | false | — |";
        assert_eq!(
            intent.markdown(raw, None, expected.len()).as_deref(),
            Some(expected)
        );
        assert!(intent.markdown(raw, None, expected.len() - 1).is_none());

        let oversized = json!({"items":[{"name":"界|".repeat(25_000)}]}).to_string();
        assert!(intent.markdown(&oversized, None, 24 * 1024).is_none());
    }
}
