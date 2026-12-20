//! Matching text read off photos (OCR), spoken words in video transcripts,
//! and VLM scene/document captions & tags.

/// What text read off a photo must contain to match `text` (a Postgres
/// regex on the lowercased text): short words whole ("dog" is not in the
/// Croatian "događaji", but is in "dog's"), longer ones anywhere, so a word
/// is found inside a German compound ("vertretungsplan" in
/// "vertretungsplanänderung"). Spaces match any run of whitespace.
pub(super) fn text_pattern(text: &str) -> String {
    const WHOLE_BELOW: usize = 6;
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .map(regex_escape)
        .collect();
    let body = words.join(r"\s+");
    let short = text.chars().filter(|c| !c.is_whitespace()).count() < WHOLE_BELOW;
    if short { format!(r"\m{body}\M") } else { body }
}

pub(super) fn regex_escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            let special = r"\.+*?()|[]{}^$".contains(c);
            special
                .then_some('\\')
                .into_iter()
                .chain(std::iter::once(c))
        })
        .collect()
}

/// Extract a compact UTF-8 snippet (~60 chars each side) from a video
/// transcript around the best match for `query`.
///
/// Tries the full query phrase first, then the longest matching query word
/// (for multi-word FTS matches), and falls back to the leading excerpt when
/// the hit came from fuzzy trigram similarity.
pub(super) fn transcript_snippet(transcript: &str, query: &str) -> Option<String> {
    let trimmed = transcript.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Cap scan to 256 KB so very long recordings stay sub-millisecond.
    let capped = if trimmed.len() > 262_144 {
        let mut end = 262_144;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        &trimmed[..end]
    } else {
        trimmed
    };

    let lower_haystack = capped.to_lowercase();
    let query_trimmed = query.trim();

    let found = if !query_trimmed.is_empty() {
        let lower_query = query_trimmed.to_lowercase();
        if let Some(byte_pos) = lower_haystack.find(&lower_query) {
            Some((byte_pos, lower_query.chars().count()))
        } else {
            let mut tokens: Vec<String> = lower_query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect();
            tokens.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
            tokens.into_iter().find_map(|tok| {
                lower_haystack
                    .find(&tok)
                    .map(|pos| (pos, tok.chars().count()))
            })
        }
    } else {
        None
    };

    let (start_char, take_chars) = match found {
        Some((byte_pos, needle_chars)) => {
            let char_before = lower_haystack[..byte_pos].chars().count();
            let start = char_before.saturating_sub(60);
            let take = (char_before - start) + needle_chars + 60;
            (start, take)
        }
        None => (0, 120),
    };

    let mut iter = capped.chars().skip(start_char);
    let raw_slice: String = iter.by_ref().take(take_chars).collect();
    let has_more = iter.next().is_some() || capped.len() < trimmed.len();
    let normalized = raw_slice.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    Some(format!(
        "{}{}{}",
        if start_char > 0 { "…" } else { "" },
        normalized,
        if has_more { "…" } else { "" },
    ))
}

/// Extract deduplicated lowercase tokens from a search query for exact GIN
/// array containment (`tags @> $tokens`) against `asset_captions.tags`.
pub(super) fn query_tag_tokens(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .filter(|t| !t.is_empty())
    {
        let s = tok.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Extract a compact UTF-8 snippet (~60 chars each side) from a VLM caption
/// (or its tags if the caption is empty) around the best match for `query`.
pub(super) fn caption_snippet(caption: &str, tags: &[String], query: &str) -> Option<String> {
    if let Some(snippet) = transcript_snippet(caption, query) {
        return Some(snippet);
    }
    let joined = tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    transcript_snippet(&joined, query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_words_match_whole() {
        assert_eq!(text_pattern("Dog"), r"\mdog\M");
        assert_eq!(text_pattern("Vertretungsplan"), "vertretungsplan");
        assert_eq!(text_pattern("bus  stop"), r"bus\s+stop");
        assert_eq!(text_pattern("c++"), r"\mc\+\+\M");
    }

    #[test]
    fn transcript_snippet_highlights_phrase_and_multilingual_tokens() {
        let text = "Heute waren wir am See und haben über die Urlaubsplanung für nächsten Sommer gesprochen.";
        let snippet = transcript_snippet(text, "urlaubsplanung").unwrap();
        assert!(snippet.contains("Urlaubsplanung"));

        let multi = transcript_snippet(text, "sommer see").unwrap();
        assert!(multi.contains("Sommer"));

        // Fuzzy fallback when exact spelling differs (e.g. trigram hit)
        let fuzzy = transcript_snippet(text, "urlaubsplanng").unwrap();
        assert!(fuzzy.starts_with("Heute waren wir"));

        assert!(transcript_snippet("   ", "test").is_none());
    }

    #[test]
    fn caption_snippet_and_tag_tokens_handle_multilingual_queries() {
        assert_eq!(
            query_tag_tokens("Receipt  Steuererklärung receipt"),
            vec!["receipt", "steuererklärung"]
        );
        assert!(query_tag_tokens("   ").is_empty());

        let cap = "A paper receipt from a local bakery showing total amount and tax breakdown.";
        let tags = vec!["receipt".into(), "document".into()];
        let snippet = caption_snippet(cap, &tags, "bakery").unwrap();
        assert!(snippet.contains("bakery"));

        // Falls back to tags when caption is empty
        let tag_only = caption_snippet("  ", &tags, "receipt").unwrap();
        assert_eq!(tag_only, "receipt, document");
        assert!(caption_snippet("  ", &[], "receipt").is_none());
    }
}
