use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct TableIntent {
    rows: String,
    title: String,
    columns: Vec<Column>,
}

#[derive(Deserialize)]
struct Column {
    key: String,
    label: String,
}

impl TableIntent {
    pub(crate) fn markdown(&self, raw: &str, max_bytes: usize) -> Option<String> {
        if !(1..=8).contains(&self.columns.len()) {
            return None;
        }
        let value: Value = serde_json::from_str(raw).ok()?;
        let rows = value.get(&self.rows)?.as_array()?;
        let mut out = format!("**{}", literal(&self.title));
        if let Some(page) = value["page"].as_u64() {
            out.push_str(&format!(" · 第 {page} 页 · 本页 {} 条", rows.len()));
        } else {
            out.push_str(&format!(" · {} 条", rows.len()));
        }
        if let Some(total) = value["total"].as_u64() {
            out.push_str(&format!(" · 共 {total} 条"));
        }
        out.push_str("**\n\n");
        if rows.is_empty() {
            out.push_str("本页没有记录。");
            return (out.len() <= max_bytes).then_some(out);
        }
        let mut found = vec![false; self.columns.len()];
        out.push('|');
        for column in &self.columns {
            cell(&mut out, &literal(&column.label));
        }
        out.push_str("\n|");
        for _ in &self.columns {
            cell(&mut out, "---");
        }
        for row in rows {
            let row = row.as_object()?;
            out.push_str("\n|");
            for (index, column) in self.columns.iter().enumerate() {
                let field = row.get(&column.key);
                found[index] |= field.is_some();
                let text = match field {
                    Some(Value::String(text)) if !text.trim().is_empty() => literal(text),
                    Some(value @ (Value::Bool(_) | Value::Number(_))) => value.to_string(),
                    None | Some(Value::Null | Value::String(_)) => "—".into(),
                    _ => return None,
                };
                cell(&mut out, &text);
            }
            if out.len() > max_bytes {
                return None;
            }
        }
        // Optional columns can be absent, but an entirely unmatched layout is not a table.
        found.into_iter().any(|matched| matched).then_some(out)
    }
}

fn cell(out: &mut String, text: &str) {
    out.push(' ');
    out.push_str(text);
    out.push_str(" |");
}

fn literal(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            out.push(' ');
        } else {
            if ch.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    out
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
        let markdown = intent.markdown(raw, 4096).unwrap();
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
            .markdown(r#"{"items":[{"other":"value"}]}"#, 4096)
            .is_none());
    }
}
