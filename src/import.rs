use std::io::Read;

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    BookSource,
    RssSource,
    ReplaceRule,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Origin {
    Url,
    #[default]
    Inline,
    Base64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: Option<String>,
    pub src: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Imported {
    pub declared_kind: Option<String>,
    pub url: Option<String>,
    pub origin: Origin,
    pub book_sources: Vec<Value>,
    pub rss_sources: Vec<Value>,
    pub replace_rules: Vec<Value>,
    pub unknown: usize,
}

impl Imported {
    fn total(&self) -> usize {
        self.book_sources.len() + self.rss_sources.len() + self.replace_rules.len()
    }
}

pub fn parse_share_text(text: &str) -> Option<Link> {
    let text = text.trim();
    if text.starts_with('{') || text.starts_with('[') {
        return None;
    }
    if let Some(link) = find_scheme_link(text) {
        return Some(link);
    }
    find_http_url(text).map(|src| Link { kind: None, src })
}

const SCHEMES: [&str; 2] = ["legado://", "yuedu://"];

fn find_scheme_link(text: &str) -> Option<Link> {
    let lower = text.to_ascii_lowercase();
    let (start, scheme) = SCHEMES
        .iter()
        .filter_map(|scheme| lower.find(scheme).map(|at| (at, *scheme)))
        .min_by_key(|(at, _)| *at)?;
    let rest = &text[start..];
    let at_start = start == 0;
    let end = rest
        .find(|ch: char| {
            ch.is_whitespace()
                || (!at_start && matches!(ch, '"' | '\'' | '<' | '>' | '，' | '。' | ')' | '）'))
        })
        .unwrap_or(rest.len());
    Some(parse_scheme_link(&rest[..end], scheme))
}

fn parse_scheme_link(raw: &str, scheme: &str) -> Link {
    let rest = &raw[scheme.len().min(raw.len())..];
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let kind = path
        .split('/')
        .rev()
        .find(|segment| {
            !segment.is_empty()
                && !segment.eq_ignore_ascii_case("import")
                && !segment.eq_ignore_ascii_case("importonline")
        })
        .map(|segment| segment.trim().to_string())
        .filter(|segment| !segment.is_empty());
    let src = query
        .map(|query| {
            for key in ["src=", "url="] {
                if let Some(index) = query.to_ascii_lowercase().find(key) {
                    let raw = &query[index + key.len()..];
                    return percent_decode(raw);
                }
            }
            query.to_string()
        })
        .unwrap_or_default();
    Link { kind, src }
}

fn percent_decode(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

fn find_http_url(text: &str) -> Option<String> {
    for token in text.split(|ch: char| ch.is_whitespace() || matches!(ch, '，' | '。' | '、')) {
        let token = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '(' | '['
                    | '{'
                    | '<'
                    | '"'
                    | '\''
                    | ','
                    | '，'
                    | ')'
                    | ']'
                    | '}'
                    | '>'
                    | '。'
                    | '：'
                    | ':'
                    | '；'
                    | ';'
            )
        });
        let lower = token.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(token.to_string());
        }
    }
    None
}

pub fn import_inline(src: &str) -> Result<Imported> {
    let (body, origin) = decode_payload(src)?;
    let mut imported = split_sources(&body)?;
    imported.origin = origin;
    Ok(imported)
}

pub fn is_remote(src: &str) -> bool {
    let src = src.trim();
    src.starts_with("http://") || src.starts_with("https://")
}

pub fn import_text(text: &str) -> Result<Imported> {
    let text = text.trim();
    if text.is_empty() {
        return Err(anyhow!("the import text is empty"));
    }
    match parse_share_text(text) {
        Some(link) if is_remote(&link.src) => Err(anyhow!(
            "this share link points at {} ; opening it needs the engine handle",
            link.src
        )),
        Some(link) => {
            let mut imported = import_inline(&link.src)?;
            imported.declared_kind = link.kind;
            Ok(imported)
        }
        None => import_inline(text),
    }
}

pub fn decode_payload(src: &str) -> Result<(String, Origin)> {
    let trimmed = src.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(anyhow!("the import link has no src"));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok((trimmed.to_string(), Origin::Inline));
    }
    let encoded = trimmed
        .strip_prefix("base64:")
        .or_else(|| trimmed.strip_prefix("BASE64:"))
        .or_else(|| data_url_payload(trimmed))
        .unwrap_or(trimmed);
    let bytes = decode_base64(encoded).ok_or_else(|| {
        anyhow!(
            "the payload is neither JSON, base64 nor a URL: {}",
            preview(trimmed)
        )
    })?;
    Ok((decode_bytes(&bytes, None)?, Origin::Base64))
}

fn preview(text: &str) -> String {
    text.chars().take(40).collect()
}

fn data_url_payload(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with("data:") {
        return None;
    }
    let index = lower.find(";base64,")? + ";base64,".len();
    Some(&text[index..])
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.len() < 8 {
        return None;
    }
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(compact.as_bytes()) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

pub fn decode_bytes(bytes: &[u8], content_type: Option<&str>) -> Result<String> {
    let bytes = if bytes.starts_with(&[0x1F, 0x8B]) {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut decoded)
            .context("gunzip the import payload")?;
        decoded
    } else {
        bytes.to_vec()
    };
    if bytes.is_empty() {
        return Err(anyhow!("the import payload is empty"));
    }
    let charset = crate::pipeline::detect_charset(&bytes, content_type);
    let encoding =
        encoding_rs::Encoding::for_label(charset.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(&bytes);
    Ok(text.into_owned())
}

pub fn split_sources(body: &str) -> Result<Imported> {
    let body = body.trim().trim_start_matches('\u{feff}').trim();
    if body.starts_with('<') {
        return Err(anyhow!(
            "the import payload is a web page, not JSON; use the raw file URL \
             (on GitHub that is the raw.githubusercontent.com link)"
        ));
    }
    let value: Value = serde_json::from_str(body)
        .map_err(|error| anyhow!("the import payload is not JSON: {error}"))?;
    let mut imported = Imported::default();
    collect(&value, &mut imported, 0);
    if imported.total() == 0 {
        return Err(anyhow!(
            "no book sources, RSS sources or replace rules in this payload"
        ));
    }
    Ok(imported)
}

fn collect(value: &Value, out: &mut Imported, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect(item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(kind) = classify(map) {
                match kind {
                    Kind::BookSource => out.book_sources.push(value.clone()),
                    Kind::RssSource => out.rss_sources.push(value.clone()),
                    Kind::ReplaceRule => out.replace_rules.push(value.clone()),
                }
                return;
            }
            let has_nested = map
                .values()
                .any(|value| matches!(value, Value::Array(_) | Value::Object(_)));
            if depth <= 1 && !map.is_empty() && !has_nested {
                out.unknown += 1;
            }
            for inner in map.values() {
                collect(inner, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn classify(map: &Map<String, Value>) -> Option<Kind> {
    let has = |key: &str| map.contains_key(key);
    if has("sourceUrl")
        || has("sourceName")
        || has("ruleArticles")
        || has("ruleArticleList")
        || has("sortUrl")
    {
        return Some(Kind::RssSource);
    }
    if has("bookSourceUrl")
        || has("bookSourceName")
        || has("searchUrl")
        || has("exploreUrl")
        || has("ruleSearch")
        || has("ruleToc")
        || has("ruleBookInfo")
    {
        return Some(Kind::BookSource);
    }
    if has("pattern") && (has("replacement") || has("isRegex")) {
        return Some(Kind::ReplaceRule);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_link_is_split_into_kind_and_src() {
        let link = parse_share_text(
            "今天更新啦 legado://import/rssSource?src=https://a.test/r.json 快导入",
        )
        .unwrap();
        assert_eq!(link.kind.as_deref(), Some("rssSource"));
        assert_eq!(link.src, "https://a.test/r.json");
    }

    #[test]
    fn an_unescaped_query_inside_src_survives() {
        let link = parse_share_text("legado://import/bookSource?src=https://a.test/b.json?x=1&y=2")
            .unwrap();
        assert_eq!(link.src, "https://a.test/b.json?x=1&y=2");
    }

    #[test]
    fn a_bare_link_has_no_declared_kind() {
        let link = parse_share_text("https://a.test/b.json").unwrap();
        assert_eq!(link.kind, None);
        assert_eq!(link.src, "https://a.test/b.json");
    }

    #[test]
    fn json_is_not_mistaken_for_a_link() {
        assert!(parse_share_text(r#"{"bookSourceUrl":"https://a.test"}"#).is_none());
    }

    #[test]
    fn the_kind_is_read_from_the_path() {
        assert_eq!(
            parse_scheme_link("legado://import/bookSource?src=x", "legado://")
                .kind
                .as_deref(),
            Some("bookSource")
        );
        assert_eq!(
            parse_scheme_link("legado:///import/replaceRule?src=x", "legado://")
                .kind
                .as_deref(),
            Some("replaceRule")
        );
    }

    #[test]
    fn a_yuedu_link_is_a_share_link_too() {
        let link = parse_share_text(
            "https://yuedu.example 一键导入 yuedu://booksource/importonline?src=https://a.test/b.json",
        )
        .unwrap();
        assert_eq!(link.kind.as_deref(), Some("booksource"));
        assert_eq!(link.src, "https://a.test/b.json");
        let legacy =
            parse_share_text("legado://import/bookSource?src=https://a.test/b.json").unwrap();
        assert_eq!(legacy.src, link.src);
    }

    #[test]
    fn sources_are_classified_by_shape() {
        let body = r#"[
          {"bookSourceUrl":"https://a.test","bookSourceName":"A"},
          {"sourceUrl":"https://b.test","sourceName":"Feed","ruleArticles":".item"},
          {"name":"删广告","pattern":"广告","replacement":""}
        ]"#;
        let imported = split_sources(body).unwrap();
        assert_eq!(imported.book_sources.len(), 1);
        assert_eq!(imported.rss_sources.len(), 1);
        assert_eq!(imported.replace_rules.len(), 1);
        assert_eq!(imported.unknown, 0);
    }

    #[test]
    fn a_wrapper_object_is_opened() {
        let body = r#"{"bookSources":[{"bookSourceUrl":"https://a.test"}]}"#;
        let imported = split_sources(body).unwrap();
        assert_eq!(imported.book_sources.len(), 1);
    }

    #[test]
    fn base64_payloads_decode() {
        let body = r#"[{"bookSourceUrl":"https://a.test"}]"#;
        let encoded = STANDARD.encode(body);
        let (text, origin) = decode_payload(&format!("base64:{encoded}")).unwrap();
        assert_eq!(origin, Origin::Base64);
        assert_eq!(text, body);
        let (text, _) = decode_payload(&encoded).unwrap();
        assert_eq!(text, body);
    }

    #[test]
    fn a_byte_order_mark_is_not_json_syntax() {
        let imported = split_sources("\u{feff}[{\"bookSourceUrl\":\"https://a.test\"}]").unwrap();
        assert_eq!(imported.book_sources.len(), 1);
        let (text, _) = decode_payload("\u{feff}[{\"bookSourceUrl\":\"https://a.test\"}]").unwrap();
        assert!(text.starts_with('['));
    }

    #[test]
    fn an_html_page_says_how_to_fix_it() {
        let error = split_sources("<!DOCTYPE html><html><body>404</body></html>").unwrap_err();
        assert!(
            error.to_string().contains("raw.githubusercontent.com"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_payload_says_so() {
        let error = split_sources(r#"[{"name":"x","rule":".a"}]"#).unwrap_err();
        assert!(error.to_string().contains("no book sources"), "{error}");
    }
}
