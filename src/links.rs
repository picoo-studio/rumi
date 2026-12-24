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

