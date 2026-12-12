use reqwest::Url;

pub(crate) fn urls(text: &str) -> impl Iterator<Item = Url> + '_ {
    text.split_whitespace()
        .map(clean_url_candidate)
        .filter(|candidate| candidate.starts_with("http://") || candidate.starts_with("https://"))
        .filter_map(|candidate| Url::parse(candidate).ok())
}

fn clean_url_candidate(token: &str) -> &str {
    token.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '（'
                | '）'
                | '，'
                | '。'
                | '！'
                | '？'
                | '；'
                | ','
                | '.'
                | '!'
                | '?'
                | ';'
        )
    })
}
