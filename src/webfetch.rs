//! 内置 `web_fetch`：抓一个 http/https 网页，把 HTML 转成可读纯文本。
//! 支持 PDF（调用本机 `pdftotext` 抽正文）；另提供 `web_search`（零密钥网页搜索）。
//! 正文过长时整份落 `cache/web/fetch-<hash>.txt`，只把开头和文件路径交给模型。

use std::time::Duration;
use tokio::process::Command;

use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};

const MAX_BODY: usize = 4 * 1024 * 1024;
const INLINE_CHARS: usize = 12_000;
const EXCERPT_CHARS: usize = 4_000;

pub(crate) fn web_fetch_tool() -> DynamicTool {
    DynamicTool::new(
        ToolName::new("web_fetch").expect("合法工具名"),
        "抓取一个 http/https 网址并返回可读正文（HTML 去标签、脚本与样式）。正文超过 12000 字时整份存到本机缓存文件并给路径。只读。",
        serde_json::json!({"type":"object","properties":{
            "url":{"type":"string","description":"要抓取的 http/https 网址"}
        },"required":["url"],"additionalProperties":false}),
        |args| {
            Box::pin(async move {
                let url = args.get("url").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
                if url.is_empty() { return Err(ToolExecutionError::invalid_args("缺 url")); }
                let lower = url.to_ascii_lowercase();
                if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                    return Err(ToolExecutionError::invalid_args("只支持 http:// 或 https:// 网址"));
                }
                let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent(format!("rumi/{}", env!("CARGO_PKG_VERSION"))).build()
                    .map_err(|e| ToolExecutionError::invalid_args(format!("HTTP 客户端创建失败：{e}")))?;
                let resp = client.get(url).send().await.map_err(|e| ToolExecutionError::invalid_args(format!("抓取失败：{e}")))?;
                let status = resp.status();
                let final_url = resp.url().to_string();
                let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
                if !status.is_success() { return Ok(ToolOutput::text(format!("抓取失败：HTTP {status}（{final_url}）"))); }
                let bytes = resp.bytes().await.map_err(|e| ToolExecutionError::invalid_args(format!("读响应失败：{e}")))?;
                let truncated_fetch = bytes.len() > MAX_BODY;
                let is_pdf = content_type.contains("application/pdf")
                    || bytes.starts_with(b"%PDF-")
                    || final_url.to_ascii_lowercase().split('?').next().unwrap_or("").ends_with(".pdf");
                if is_pdf {
                    let pdf_path = save_bytes(&final_url, "pdf", &bytes[..bytes.len().min(MAX_BODY)])
                        .map_err(|e| ToolExecutionError::invalid_args(format!("存 PDF 失败：{e}")))?;
                    let extracted = extract_pdf_text(&pdf_path).await;
                    let mut head = format!("网址：{final_url}\nPDF 文件：{}\n\n", pdf_path.display());
                    let Some(raw_pdf) = extracted.map(|s| normalize_text(&s)).filter(|s| !s.is_empty()) else {
                        head.push_str("（未能抽取 PDF 正文：可能未安装 pdftotext 或为纯图片扫描件，可直接用本地路径处理）");
                        return Ok(ToolOutput::text(head));
                    };
                    let total = raw_pdf.chars().count();
                    if total <= INLINE_CHARS {
                        head.push_str(&raw_pdf);
                        return Ok(ToolOutput::text(head));
                    }
                    let txt_path = save_full(&final_url, &raw_pdf).map_err(|e| ToolExecutionError::invalid_args(format!("存正文失败：{e}")))?;
                    let excerpt: String = raw_pdf.chars().take(EXCERPT_CHARS).collect();
                    return Ok(ToolOutput::text(format!("{head}正文共 {total} 字，只给开头 {EXCERPT_CHARS} 字；整份存在 {}\n\n{excerpt}\n\n…（余下见上面的文件）", txt_path.display())));
                }
                let raw = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BODY)]).into_owned();
                let (title, text) = if content_type.contains("html") || raw.trim_start().to_ascii_lowercase().starts_with("<!doctype") || raw.trim_start().to_ascii_lowercase().starts_with("<html") {
                    html_to_text(&raw)
                } else { (String::new(), raw) };
                let text = normalize_text(&text);
                let mut head = String::new();
                if !title.is_empty() { head.push_str(&format!("# {title}\n\n")); }
                head.push_str(&format!("网址：{final_url}\n\n"));
                if text.is_empty() { head.push_str("（页面没有可读正文——可能全靠脚本渲染，或内容为空）"); return Ok(ToolOutput::text(head)); }
                let total = text.chars().count();
                if total <= INLINE_CHARS {
                    let mut out = head; out.push_str(&text); if truncated_fetch { out.push_str("\n\n（响应过大，只读了前 4MB）"); }
                    return Ok(ToolOutput::text(out));
                }
                let path = save_full(&final_url, &text).map_err(|e| ToolExecutionError::invalid_args(format!("存正文失败：{e}")))?;
                let excerpt: String = text.chars().take(EXCERPT_CHARS).collect();
                Ok(ToolOutput::text(format!("{head}正文共 {total} 字，只给开头 {EXCERPT_CHARS} 字；整份存在 {}\n\n{excerpt}\n\n…（余下见上面的文件）", path.display())))
            })
        },
    )
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() { h ^= *b as u64; h = h.wrapping_mul(0x100000001b3); }
    h
}

fn save_full(url: &str, text: &str) -> Result<std::path::PathBuf, String> {
    let dir = crate::config::dir("cache", "cache").ok_or_else(|| "拿不到缓存目录".to_string())?.join("web");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("fetch-{:016x}.txt", fnv1a(url)));
    std::fs::write(&path, format!("来源：{url}\n\n{text}")).map_err(|e| e.to_string())?;
    Ok(path)
}

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0usize;
    for raw in s.lines() {
        let line = raw.trim();
        if line.is_empty() { blank += 1; continue; }
        if blank > 0 && !out.is_empty() { out.push_str(if blank > 1 { "\n\n" } else { "\n" }); }
        blank = 0;
        out.push_str(line); out.push('\n');
    }
    out.trim().to_string()
}

/// HTML → (标题, 正文)：去 script/style/head 噪声与标签，块级元素换行，常见实体解码。
pub(crate) fn html_to_text(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let title = extract_between(&lower, html, "<title", "</title>").map(|s| decode_entities(&s)).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let start = i;
            if let Some(gt) = html[i..].find('>') {
                let end = i + gt + 1;
                let tag_full = &lower[start..end];
                let tag = tag_full.trim_start_matches('<').split(|c: char| c.is_whitespace() || c == '>' || c == '/').next().unwrap_or("");
                if matches!(tag, "script" | "style" | "noscript" | "svg" | "head") {
                    let close = format!("</{tag}");
                    if let Some(off) = lower[end..].find(&close)
                        && let Some(gt2) = lower[end + off..].find('>')
                    {
                        i = end + off + gt2 + 1;
                        continue;
                    }
                    i = end; continue;
                }
                if tag == "title" {
                    let close = "</title";
                    if let Some(off) = lower[end..].find(close)
                        && let Some(gt2) = lower[end + off..].find('>')
                    {
                        i = end + off + gt2 + 1;
                        continue;
                    }
                }
                let newline = matches!(tag, "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "section" | "article" | "header" | "footer" | "blockquote" | "pre" | "table" | "ul" | "ol");
                if newline { out.push('\n'); }
                if tag == "td" || tag == "th" { out.push(' '); }
                i = end; continue;
            }
        }
        // 跳过注释
        if html[i..].starts_with("<!--") && let Some(off) = html[i + 4..].find("-->") { i += 4 + off + 3; continue; }
        let ch = html[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    let text = decode_entities(&out);
    (title, collapse_spaces(&text))
}

fn extract_between(lower: &str, original: &str, open: &str, close: &str) -> Option<String> {
    let a = lower.find(open)?;
    let gt = a + lower[a..].find('>')? + 1;
    let b = lower[gt..].find(close)? + gt;
    Some(original.get(gt..b).unwrap_or("").to_string())
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for line in s.split('\n') {
        let mut l = String::new();
        for w in line.split_whitespace() {
            if !l.is_empty() { l.push(' '); }
            l.push_str(w);
        }
        let l = l.trim();
        if l.is_empty() { if !prev_space { out.push('\n'); prev_space = true; } }
        else {
            if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
            out.push_str(l); out.push('\n'); prev_space = false;
        }
    }
    out.trim().to_string()
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some(semi) = tail.find(';').filter(|n| *n <= 10) {
            let ent = &tail[1..semi];
            let decoded = match ent {
                "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'), "apos" | "#39" => Some('\''), "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(c) = decoded { out.push(c); rest = &tail[semi + 1..]; continue; }
        }
        out.push('&'); rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn web_search_tool() -> DynamicTool {
    DynamicTool::new(
        ToolName::new("web_search").expect("合法工具名"),
        "搜索公开网页并返回标题、链接和摘要。只读；需要全文时配合 web_fetch 抓取对应链接。",
        serde_json::json!({"type":"object","properties":{
            "query":{"type":"string","description":"搜索关键词"},
            "limit":{"type":"integer","minimum":1,"maximum":15,"description":"最多返回几条，默认 8"}
        },"required":["query"],"additionalProperties":false}),
        |args| {
            Box::pin(async move {
                let query = args.get("query").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
                if query.is_empty() { return Err(ToolExecutionError::invalid_args("缺 query")); }
                let limit = args.get("limit").and_then(serde_json::Value::as_u64).unwrap_or(8).clamp(1, 15) as usize;
                let encoded = url_encode(query);
                let url = match std::env::var("RUMI_SEARCH_URL").ok().filter(|s| !s.trim().is_empty()) {
                    Some(tpl) if tpl.contains("{query}") => tpl.replace("{query}", &encoded),
                    Some(base) => format!("{base}{encoded}"),
                    None => format!("https://cn.bing.com/search?q={encoded}"),
                };
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(15))
                    .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
                    .build()
                    .map_err(|e| ToolExecutionError::invalid_args(format!("HTTP 客户端创建失败：{e}")))?;
                let resp = client.get(&url).send().await.map_err(|e| ToolExecutionError::invalid_args(format!("搜索请求失败：{e}")))?;
                let status = resp.status();
                if !status.is_success() { return Ok(ToolOutput::text(format!("搜索失败：HTTP {status}"))); }
                let html = resp.text().await.map_err(|e| ToolExecutionError::invalid_args(format!("读搜索结果失败：{e}")))?;
                let hits = parse_bing_html(&html, limit);
                if hits.is_empty() { return Ok(ToolOutput::text(format!("没有搜到 `{query}` 的结果（可能被搜索源限流或无匹配）。"))); }
                let mut out = format!("搜索 `{query}`（{} 条）：\n", hits.len());
                for (i, (title, link, snip)) in hits.into_iter().enumerate() {
                    out.push_str(&format!("\n{}. [{}]({})", i + 1, title, link));
                    if !snip.is_empty() { out.push_str(&format!("\n   {snip}")); }
                }
                Ok(ToolOutput::text(out))
            })
        },
    )
}

async fn extract_pdf_text(pdf_path: &std::path::Path) -> Option<String> {
    let out = Command::new("pdftotext").arg(pdf_path).arg("-").output().await.ok()?;
    if !out.status.success() { return None; }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn save_bytes(url: &str, ext: &str, bytes: &[u8]) -> Result<std::path::PathBuf, String> {
    let dir = crate::config::dir("cache", "cache").ok_or_else(|| "拿不到缓存目录".to_string())?.join("web");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("fetch-{:016x}.{ext}", fnv1a(url)));
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { out.push(b as char); }
        else if b == b' ' { out.push('+'); }
        else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

fn parse_bing_html(html: &str, limit: usize) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for chunk in html.split("<li class=\"b_algo\"").skip(1) {
        let block = chunk.split("</li>").next().unwrap_or(chunk);
        let lower = block.to_ascii_lowercase();
        let Some(h2_start) = lower.find("<h2") else { continue };
        let Some(a_rel) = lower[h2_start..].find("<a ") else { continue };
        let a_start = h2_start + a_rel;
        let Some(a_end) = lower[a_start..].find("</a>") else { continue };
        let a_tag_end = match block[a_start..a_start + a_end].find('>') { Some(i) => a_start + i + 1, None => continue };
        let href = extract_attr(&block[a_start..a_tag_end], "href").unwrap_or_default();
        let link = decode_entities(&href);
        if !(link.starts_with("http://") || link.starts_with("https://")) { continue; }
        let (_, title) = html_to_text(&block[a_tag_end..a_start + a_end]);
        if title.is_empty() { continue; }
        let snip = if let Some(p_rel) = lower.find("<p") {
            let p_end = lower[p_rel..].find("</p>").map(|i| p_rel + i + 4).unwrap_or(block.len());
            html_to_text(&block[p_rel..p_end]).1
        } else { String::new() };
        out.push((title, link, snip));
        if out.len() >= limit { break; }
    }
    out
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let pat = format!("{name}=\"");
    let start = lower.find(&pat)? + pat.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text_and_drops_noise() {
        let html = "<html><head><title>标题 &amp; 副</title><style>p{color:red}</style><script>alert(1)</script></head><body><h1>主标题</h1><p>第一段<br>第二行 &lt;tag&gt; &#20320;&#x597d;</p><!-- secret --><ul><li>甲</li><li>乙</li></ul></body></html>";
        let (title, text) = html_to_text(html);
        assert_eq!(title, "标题 & 副");
        assert!(text.contains("主标题"));
        assert!(text.contains("第一段"));
        assert!(text.contains("第二行 <tag> 你好"));
        assert!(text.contains("甲") && text.contains("乙"));
        assert!(!text.contains("alert"), "script 去掉");
        assert!(!text.contains("color"), "style 去掉");
        assert!(!text.contains("secret"), "注释去掉");
        assert!(!text.contains("<p>"));
    }

    #[test]
    fn entities_decode_named_and_numeric() {
        assert_eq!(decode_entities("a&amp;b &lt;c&gt; &quot;d&quot; &#39;e&#39; &nbsp;f &#20320; &#x4f60; &bad; & x"), "a&b <c> \"d\" 'e'  f 你 你 &bad; & x");
    }

    #[test]
    fn bing_html_parser_extracts_results_and_skips_non_http() {
        let sample = r#"
        <ol id="b_results">
          <li class="b_algo"><h2><a href="https://example.com/a?x=1&amp;y=2"><strong>Rust</strong> 指南</a></h2><p>第一条摘要</p></li>
          <li class="b_algo"><h2><a href="/internal">跳过相对链接</a></h2></li>
          <li class="b_algo"><h2><a href="https://example.org/b">第二条</a></h2><div class="b_caption"><p>第二条摘要</p></div></li>
        </ol>"#;
        let hits = parse_bing_html(sample, 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0], ("Rust 指南".into(), "https://example.com/a?x=1&y=2".into(), "第一条摘要".into()));
        assert_eq!(hits[1].0, "第二条");
        assert_eq!(url_encode("rust 中文"), "rust+%E4%B8%AD%E6%96%87");
    }
}
