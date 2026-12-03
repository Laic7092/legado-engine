use regex::Regex;

pub fn strip_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn apply_regex_replace(input: &str, pattern: &str, replace: &str) -> String {
    match Regex::new(pattern) {
        Ok(re) => re.replace_all(input, replace).to_string(),
        // Java patterns the Rust engine rejects (lookbehind, possessive
        // quantifiers, back references) used to make the rule silently do
        // nothing. Run them through the JavaScript processor instead — the
        // same one `legado_replace` uses — and say so in `warnings`.
        Err(rust_error) => {
            match crate::parser::replace::replace_all_with_js(input, pattern, replace) {
                Ok(replaced) => {
                    crate::warning::push(format!(
                        "the rule regex `{pattern}` is not supported by the Rust engine ({rust_error}); it ran in JavaScript instead"
                    ));
                    replaced
                }
                Err(js_error) => {
                    crate::warning::push(format!(
                        "the rule regex `{pattern}` could not run ({rust_error}; {js_error}); the text was left unchanged"
                    ));
                    input.to_string()
                }
            }
        }
    }
}

pub fn normalize_source_url(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn visible_char_count(content: &str) -> usize {
    let without_scripts = SCRIPT_RE.replace_all(content, " ");
    let without_styles = STYLE_RE.replace_all(&without_scripts, " ");
    let without_tags = TAG_RE.replace_all(&without_styles, " ");
    let decoded = ENTITY_RE.replace_all(&without_tags, |captures: &regex::Captures| {
        decode_entity(&captures[0])
    });
    decoded.chars().filter(|ch| !ch.is_whitespace()).count()
}

static SCRIPT_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("script 正则固定可用")
});

static STYLE_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("style 正则固定可用")
});

static TAG_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").expect("标签正则固定可用"));

static ENTITY_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"&(#\d+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);").expect("实体正则固定可用")
});

fn decode_entity(entity: &str) -> String {
    let body = entity.trim_start_matches('&').trim_end_matches(';');
    let decoded = match body {
        "nbsp" | "ensp" | "emsp" | "thinsp" => Some(' '),
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "hellip" => Some('…'),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        "lsquo" => Some('‘'),
        "rsquo" => Some('’'),
        _ => None,
    };
    if let Some(ch) = decoded {
        return ch.to_string();
    }
    let codepoint = if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
        u32::from_str_radix(hex, 16).ok()
    } else if let Some(decimal) = body.strip_prefix('#') {
        decimal.parse::<u32>().ok()
    } else {
        None
    };
    match codepoint.and_then(char::from_u32) {
        Some(ch) => ch.to_string(),
        None => entity.to_string(),
    }
}

pub fn repair_encoded_url(input: &str) -> String {
    let normalized = normalize_source_url(input);
    if !(normalized.contains("%3F")
        || normalized.contains("%3f")
        || normalized.contains("%26")
        || normalized.contains("%26")
        || normalized.contains("%3D")
        || normalized.contains("%3d"))
    {
        return normalized;
    }

    normalized
        .replace("%3F", "?")
        .replace("%3f", "?")
        .replace("%26", "&")
        .replace("%3D", "=")
        .replace("%3d", "=")
        .replace("%23", "#")
        .replace("%23", "#")
}

#[cfg(test)]
mod tests {
    use super::visible_char_count;

    #[test]
    fn counts_plain_text_without_whitespace() {
        assert_eq!(visible_char_count("你好\n　　世界"), 4);
    }

    #[test]
    fn ignores_html_tags() {
        assert_eq!(visible_char_count("<p>你好</p>"), 2);
        assert_eq!(
            visible_char_count("<div class=\"con\"><p>一二三</p><p>四五六</p></div>"),
            6
        );
    }

    #[test]
    fn ignores_comment_markers_and_scripts() {
        let content = "<p>正文</p><img src=\"x.svg\" click=\"showCmt()\"><script>var a=1;</script>";
        assert_eq!(visible_char_count(content), 2);
    }

    #[test]
    fn decodes_entities_before_counting() {
        assert_eq!(visible_char_count("a&nbsp;b"), 2);
        assert_eq!(visible_char_count("A&amp;B"), 3);
        assert_eq!(visible_char_count("&#8212;"), 1);
        assert_eq!(visible_char_count("&#x4E00;"), 1);
    }

    #[test]
    fn keeps_unknown_entities_verbatim() {
        assert!(visible_char_count("&unknownentity;") > 0);
    }
}
