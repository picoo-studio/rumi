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

pub(crate) fn is_mind_endpoint(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("mind.maxiot-inc.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

pub(crate) fn mind_document_id(url: &Url) -> Option<&str> {
    if !is_mind_endpoint(url) {
        return None;
    }
    let path = url.path().strip_prefix("/docs/")?;
    let id = path.strip_suffix('/').unwrap_or(path);
    let mut parts = id.split('-');
    let valid = [8, 4, 4, 4, 12].into_iter().all(|len| {
        parts
            .next()
            .is_some_and(|part| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    (valid && parts.next().is_none()).then_some(id)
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
