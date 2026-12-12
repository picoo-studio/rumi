use reqwest::Url;

pub(crate) fn without_sensitive_query(link: &str) -> &str {
    let Some((base, query)) = link.split_once('?') else {
        return link;
    };
    let sensitive = query.split('&').any(|pair| {
        let key = pair
            .split_once('=')
            .map(|(key, _)| key)
            .unwrap_or(pair)
            .to_ascii_lowercase();
        ["token", "secret", "sig", "signature", "auth", "key"]
            .iter()
            .any(|needle| key.contains(needle))
    });
    if sensitive {
        base
    } else {
        link
    }
}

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
