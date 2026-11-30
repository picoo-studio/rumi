//! 工具失败签名与按签名的确定性汇总（不调模型）。
//!
//! 签名 = 工具名 + action + 归一化报错 的 sha256 前缀。归一化去掉会随调用变化的部分
//! （含数字或路径的词、引号/书名号里的值），让同一根因的失败落到同一签名。

/// 签名取 sha256 十六进制前缀的长度。
pub const SIG_HEX_LEN: usize = 12;
/// 参与签名的归一化报错最多保留的字符数。
const SIG_TEXT_MAX_CHARS: usize = 160;

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~' | ':')
}

fn closing(ch: char) -> Option<char> {
    match ch {
        '「' => Some('」'),
        '『' => Some('』'),
        '“' => Some('”'),
        '‘' => Some('’'),
        '"' | '\'' | '`' => Some(ch),
        _ => None,
    }
}

/// 归一化报错：引号里的值、含数字或路径分隔的词替换成 `#`，空白折叠，截断。
pub fn normalize_error(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(close) = closing(ch) {
            let rest: String = chars.clone().collect();
            if let Some(end) = rest.find(close) {
                out.push('#');
                let skip = rest[..end].chars().count() + 1;
                for _ in 0..skip {
                    chars.next();
                }
                continue;
            }
        }
        if is_word(ch) {
            let mut word = String::from(ch);
            while let Some(&next) = chars.peek() {
                if !is_word(next) {
                    break;
                }
                word.push(next);
                chars.next();
            }
            if word.chars().any(|c| c.is_ascii_digit()) || word.contains('/') {
                out.push('#');
            } else {
                out.push_str(&word.to_lowercase());
            }
            continue;
        }
        if ch.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out.trim().chars().take(SIG_TEXT_MAX_CHARS).collect()
}

/// 工具失败签名；同一工具、同一 action、同类报错得到同一个值。
pub fn failure_sig(tool: &str, action: &str, error: &str) -> String {
    let key = format!("{}\n{}\n{}", tool.trim(), action.trim(), normalize_error(error));
    let hex = super::archive_clean::sha256_hex(key.as_bytes());
    hex.chars().take(SIG_HEX_LEN).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_cause_with_different_ids_shares_signature() {
        let a = failure_sig("fictional_tool", "show", "任务 1a2b3c-4 不存在：「甲」无权");
        let b = failure_sig("fictional_tool", "show", "任务 9f8e7d-1 不存在：「乙」无权");
        assert_eq!(a, b);
        assert_eq!(a.len(), SIG_HEX_LEN);
        assert_ne!(a, failure_sig("fictional_tool", "list", "任务 1a2b3c-4 不存在：「甲」无权"));
    }
}
