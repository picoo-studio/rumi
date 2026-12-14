pub(crate) const PREFIX_SEP: char = '-';

pub(crate) fn stem(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

/// A note type prefix is ASCII letters followed by `-` and a nonempty topic.
pub(crate) fn prefix_badge(stem: &str) -> Option<&str> {
    let (head, rest) = stem.split_once(PREFIX_SEP)?;
    (!head.is_empty() && !rest.is_empty() && head.bytes().all(|c| c.is_ascii_alphabetic()))
        .then_some(head)
}

pub(crate) fn is_rule(stem: &str) -> bool {
    prefix_badge(stem).is_some_and(|prefix| prefix.eq_ignore_ascii_case("R"))
}

pub(crate) fn is_archived(stem: &str) -> bool {
    prefix_badge(stem).is_some_and(|prefix| prefix.eq_ignore_ascii_case("Archive"))
}
