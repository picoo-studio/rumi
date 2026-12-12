use reqwest::Url;

pub(crate) fn matches_endpoint(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("mind.maxiot-inc.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

pub(crate) fn document_id(url: &Url) -> Option<&str> {
    if !matches_endpoint(url) {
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
