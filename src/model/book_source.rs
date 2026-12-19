use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};

use crate::model::rule::{BookInfoRule, ContentRule, ExploreRule, ReviewRule, SearchRule, TocRule};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BookSource {
    pub book_source_name: String,
    pub book_source_group: Option<String>,
    pub book_source_url: String,
    pub book_source_type: Option<i32>,
    pub book_url_pattern: Option<String>,
    pub custom_order: Option<i32>,
    pub enabled: Option<bool>,
    pub enabled_explore: Option<bool>,
    pub enabled_cookie_jar: Option<bool>,
    pub js_lib: Option<String>,
    pub concurrent_rate: Option<String>,
    pub header: Option<String>,
    pub login_url: Option<String>,
    #[serde(deserialize_with = "deserialize_login_ui")]
    pub login_ui: Option<String>,
    pub login_check_js: Option<String>,
    pub cover_decode_js: Option<String>,
    #[serde(deserialize_with = "deserialize_i64_option")]
    pub last_update_time: Option<i64>,
    pub weight: Option<i32>,
    pub explore_url: Option<String>,
    pub explore_screen: Option<String>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_explore: Option<ExploreRule>,
    pub search_url: Option<String>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_search: Option<SearchRule>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_book_info: Option<BookInfoRule>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_toc: Option<TocRule>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_content: Option<ContentRule>,
    #[serde(deserialize_with = "deserialize_rule_option")]
    pub rule_review: Option<ReviewRule>,
    pub book_source_comment: Option<String>,
    pub variable_comment: Option<String>,
    #[serde(deserialize_with = "deserialize_i64_option")]
    pub respond_time: Option<i64>,
    pub load_with_base_url: Option<bool>,
    pub single_url: Option<bool>,
}

/// Book sources the engine cannot read yet. Saying so up front beats returning
/// an empty chapter list and letting the host guess.
pub fn source_support(source: &BookSource) -> std::result::Result<(), String> {
    match source.book_source_type.unwrap_or(0) {
        1 => Err(
            "this is an audio book source (bookSourceType 1); audio sources are not supported yet"
                .to_string(),
        ),
        // 0 text, 2 comic (images), 3 file (downloadUrls) are supported.
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceCheck {
    pub supported: bool,
    /// Reasons this source will not work at all.
    pub issues: Vec<String>,
    /// Rules that are accepted but ignored, so a host can warn before reading.
    pub warnings: Vec<String>,
}

impl BookSource {
    /// What the engine can and cannot do with this source. Hosts use it to warn
    /// when a source is imported, instead of failing chapter by chapter.
    pub fn check_support(&self) -> SourceCheck {
        let mut issues = Vec::new();
        let mut warnings = Vec::new();
        if let Err(issue) = source_support(self) {
            issues.push(issue);
        }
        for (label, url) in [
            ("searchUrl", self.search_url.as_deref()),
            ("exploreUrl", self.explore_url.as_deref()),
        ] {
            if url.is_some_and(|url| url.contains("webView")) {
                warnings.push(format!(
                    "{label} asks for the host browser (webView); requests return browser_required"
                ));
            }
        }
        let content = self.rule_content.clone().unwrap_or_default();
        if content
            .pay_action
            .as_deref()
            .is_some_and(|rule| !rule.trim().is_empty())
        {
            warnings.push(
                "ruleContent.payAction is accepted but not applied by the engine".to_string(),
            );
        }
        if self
            .login_url
            .as_deref()
            .is_some_and(|rule| !rule.trim().is_empty())
        {
            warnings.push(
                "loginUrl is handled by the host browser flow (login/browser_required)".to_string(),
            );
        }
        if self.rule_review.as_ref().is_some_and(|rule| {
            !rule
                .review_url
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
        }) {
            warnings.push(
                "ruleReview (段评/书评) is accepted but the engine has no review API".to_string(),
            );
        }
        SourceCheck {
            supported: issues.is_empty(),
            issues,
            warnings,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }

    pub fn check_keyword(&self) -> String {
        self.rule_search
            .as_ref()
            .and_then(|rule| rule.check_key_word.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .filter(|value| {
                !["http", "::", "++", "--"]
                    .iter()
                    .any(|token| value.contains(token))
            })
            .unwrap_or(DEFAULT_CHECK_KEYWORD)
            .to_string()
    }
}

pub const DEFAULT_CHECK_KEYWORD: &str = "我的";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ExploreKind {
    pub title: String,
    pub url: Option<String>,
    #[serde(rename = "type")]
    pub kind_type: Option<String>,
    pub action: Option<String>,
    pub chars: Option<Vec<Option<String>>>,
    pub default: Option<String>,
    pub view_name: Option<String>,
    pub style: Option<Value>,
}

impl ExploreKind {
    pub fn kind_type(&self) -> ExploreKindType {
        match self.kind_type.as_deref().map(str::trim) {
            Some("text") => ExploreKindType::Text,
            Some("button") => ExploreKindType::Button,
            Some("toggle") => ExploreKindType::Toggle,
            Some("select") => ExploreKindType::Select,
            _ => ExploreKindType::Url,
        }
    }

    pub fn chars_list(&self) -> Vec<String> {
        self.chars
            .as_deref()
            .unwrap_or_default()
            .iter()
            .flatten()
            .map(|value| value.trim().to_string())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExploreKindType {
    Url,
    Text,
    Button,
    Toggle,
    Select,
}

fn deserialize_rule_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::String(raw) => {
            let raw = raw.trim();
            if raw.is_empty() || raw.eq_ignore_ascii_case("null") {
                Ok(None)
            } else {
                serde_json::from_str(raw)
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
        other => serde_json::from_value(other)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn deserialize_i64_option<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::Number(num) => num
            .as_i64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected i64-compatible number")),
        Value::String(raw) => {
            let raw = raw.trim();
            if raw.is_empty() || raw.eq_ignore_ascii_case("null") {
                Ok(None)
            } else {
                raw.parse::<i64>()
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
        other => Err(serde::de::Error::custom(format!(
            "expected i64-compatible value, got {other}"
        ))),
    }
}

fn deserialize_login_ui<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(value @ Value::Array(_)) => Ok(Some(value.to_string())),
        Some(_) => Err(serde::de::Error::custom(
            "loginUi must be a string or an array",
        )),
    }
}

fn normalize_string_fields(obj: &mut serde_json::Map<String, Value>) {
    const STRING_FIELDS: &[&str] = &[
        "bookSourceName",
        "bookSourceGroup",
        "bookSourceUrl",
        "bookSourceComment",
        "bookUrlPattern",
        "jsLib",
        "concurrentRate",
        "header",
        "loginUrl",
        "loginUi",
        "loginCheckJs",
        "coverDecodeJs",
        "exploreUrl",
        "exploreScreen",
        "searchUrl",
        "variableComment",
        "ruleSearchUrl",
        "ruleFindUrl",
        "httpUserAgent",
    ];
    for field in STRING_FIELDS {
        let Some(value) = obj.get(*field) else {
            continue;
        };
        let normalized = match value {
            Value::Object(_) | Value::Array(_) => Some(Value::String(value.to_string())),
            Value::Bool(flag) => Some(Value::String(flag.to_string())),
            Value::Number(number) => Some(Value::String(number.to_string())),
            _ => None,
        };
        if let Some(value) = normalized {
            obj.insert((*field).to_string(), value);
        }
    }
}

pub fn book_source_from_value(value: Value) -> serde_json::Result<BookSource> {
    serde_json::from_value(migrate_legacy_book_source_value(value))
}

pub fn migrate_legacy_book_source_value(mut value: Value) -> Value {
    let Some(obj) = value.as_object_mut() else {
        return value;
    };

    move_if_absent(obj, "ruleBookUrlPattern", "bookUrlPattern");
    move_if_absent(obj, "serialNumber", "customOrder");
    for (old, new) in [
        ("ruleFindUrl", "exploreUrl"),
        ("ruleSearchUrl", "searchUrl"),
    ] {
        if !obj.contains_key(new) {
            if let Some(raw) = obj.remove(old) {
                let converted = match raw {
                    Value::String(raw) => Value::String(convert_legacy_url_rule(&raw)),
                    other => other,
                };
                obj.insert(new.to_string(), converted);
            }
        }
    }
    move_if_absent(obj, "enable", "enabled");

    if let Some(Value::String(kind)) = obj.get("bookSourceType").cloned() {
        let mapped = if kind.eq_ignore_ascii_case("AUDIO") {
            1
        } else {
            0
        };
        obj.insert("bookSourceType".to_string(), json!(mapped));
    }

    if !obj.contains_key("header") {
        if let Some(ua) = obj.get("httpUserAgent").and_then(Value::as_str) {
            if !ua.trim().is_empty() {
                obj.insert(
                    "header".to_string(),
                    Value::String(json!({ "User-Agent": ua }).to_string()),
                );
            }
        }
    }
    normalize_string_fields(obj);

    migrate_rule_object(
        obj,
        "ruleSearch",
        &[
            ("ruleSearchList", "bookList"),
            ("ruleSearchName", "name"),
            ("ruleSearchAuthor", "author"),
            ("ruleSearchIntro", "intro"),
            ("ruleSearchKind", "kind"),
            ("ruleSearchLastChapter", "lastChapter"),
            ("ruleSearchUpdateTime", "updateTime"),
            ("ruleSearchNoteUrl", "bookUrl"),
            ("ruleSearchBookUrl", "bookUrl"),
            ("ruleSearchCoverUrl", "coverUrl"),
            ("ruleSearchWordCount", "wordCount"),
        ],
    );
    migrate_rule_object(
        obj,
        "ruleExplore",
        &[
            ("ruleFindList", "bookList"),
            ("ruleFindName", "name"),
            ("ruleFindAuthor", "author"),
            ("ruleFindIntro", "intro"),
            ("ruleFindKind", "kind"),
            ("ruleFindLastChapter", "lastChapter"),
            ("ruleFindUpdateTime", "updateTime"),
            ("ruleFindNoteUrl", "bookUrl"),
            ("ruleFindBookUrl", "bookUrl"),
            ("ruleFindCoverUrl", "coverUrl"),
            ("ruleFindWordCount", "wordCount"),
        ],
    );
    migrate_rule_object(
        obj,
        "ruleBookInfo",
        &[
            ("ruleBookInfoInit", "init"),
            ("ruleBookName", "name"),
            ("ruleBookAuthor", "author"),
            ("ruleIntroduce", "intro"),
            ("ruleBookIntro", "intro"),
            ("ruleBookKind", "kind"),
            ("ruleBookLastChapter", "lastChapter"),
            ("ruleBookUpdateTime", "updateTime"),
            ("ruleCoverUrl", "coverUrl"),
            ("ruleBookCoverUrl", "coverUrl"),
            ("ruleBookWordCount", "wordCount"),
            ("ruleChapterUrl", "tocUrl"),
            ("ruleBookTocUrl", "tocUrl"),
        ],
    );
    migrate_rule_object(
        obj,
        "ruleToc",
        &[
            ("ruleChapterList", "chapterList"),
            ("ruleChapterName", "chapterName"),
            ("ruleContentUrl", "chapterUrl"),
            ("ruleChapterUrl", "chapterUrl"),
            ("ruleChapterUpdateTime", "updateTime"),
            ("ruleChapterUrlNext", "nextTocUrl"),
            ("ruleTocUrlNext", "nextTocUrl"),
        ],
    );
    migrate_rule_object(
        obj,
        "ruleContent",
        &[
            ("ruleBookContent", "content"),
            ("ruleBookContentReplace", "replaceRegex"),
            ("ruleContentUrlNext", "nextContentUrl"),
            ("ruleContentTitle", "title"),
        ],
    );

    value
}

fn move_if_absent(obj: &mut Map<String, Value>, old: &str, new: &str) {
    if obj.contains_key(new) {
        return;
    }
    if let Some(value) = obj.remove(old) {
        obj.insert(new.to_string(), value);
    }
}

fn migrate_rule_object(obj: &mut Map<String, Value>, target: &str, fields: &[(&str, &str)]) {
    let mut target_obj = obj
        .get(target)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (old, new) in fields {
        if target_obj.contains_key(*new) {
            continue;
        }
        let value = target_obj.remove(*old).or_else(|| obj.remove(*old));
        if let Some(value) = value {
            if !value.as_str().map(str::trim).unwrap_or("x").is_empty() {
                target_obj.insert((*new).to_string(), value);
            }
        }
    }
    if !target_obj.is_empty() {
        normalize_rule_scalars(&mut target_obj);
        obj.insert(target.to_string(), Value::Object(target_obj));
    }
}

fn normalize_rule_scalars(fields: &mut Map<String, Value>) {
    for (_, value) in fields.iter_mut() {
        let converted = match &*value {
            Value::Bool(flag) => Some(Value::String(flag.to_string())),
            Value::Number(number) => Some(Value::String(number.to_string())),
            Value::Object(_) | Value::Array(_) => Some(Value::String(value.to_string())),
            _ => None,
        };
        if let Some(replacement) = converted {
            *value = replacement;
        }
    }
}

fn convert_legacy_url_rule(raw: &str) -> String {
    if raw.contains("@js:") || raw.contains("<js>") || raw.contains(",{\"") {
        return raw.to_string();
    }
    let mut url = raw.to_string();
    let mut option = Map::new();

    if let Some((start, end, header)) = extract_legacy_header(&url) {
        url.replace_range(start..end, "");
        if let Ok(value) = serde_json::from_str::<Value>(&header) {
            option.insert("headers".to_string(), value);
        } else {
            option.insert("headers".to_string(), Value::String(header));
        }
    }

    if let Some(idx) = url.find("|charset=") {
        let charset = url[idx + "|charset=".len()..].trim().to_string();
        url.truncate(idx);
        if !charset.is_empty() {
            option.insert("charset".to_string(), Value::String(charset));
        }
    }

    if let Some(idx) = url.find("@body") {
        let body = url[idx + "@body".len()..]
            .trim_start_matches([':', '='])
            .trim()
            .to_string();
        url.truncate(idx);
        option.insert("method".to_string(), Value::String("POST".to_string()));
        option.insert("body".to_string(), Value::String(body));
    }

    url = url
        .replace("searchKey", "{{key}}")
        .replace("searchPage", "{{page}}");
    url = convert_legacy_page_braces(&url);

    if option.is_empty() {
        url
    } else {
        format!("{},{}", url, Value::Object(option))
    }
}

fn extract_legacy_header(input: &str) -> Option<(usize, usize, String)> {
    let start = input.find("@Header:")?;
    let object_start = start + "@Header:".len();
    let rest = input.get(object_start..)?.trim_start();
    let skipped = input.get(object_start..)?.len() - rest.len();
    let open = object_start + skipped;
    if !input.get(open..)?.starts_with('{') {
        return None;
    }
    let mut depth = 0i32;
    for (offset, ch) in input[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let end = open + offset + ch.len_utf8();
                    return Some((start, end, input[open..end].to_string()));
                }
            }
            _ => {}
        }
    }
    None
}

fn convert_legacy_page_braces(input: &str) -> String {
    let re = regex::Regex::new(r"\{(\s*\d+(?:\s*,\s*\d+)+\s*)\}").unwrap();
    re.replace_all(input, "<$1>").into_owned()
}

#[cfg(test)]
mod check_keyword_tests {
    use super::*;

    fn source_with_check_key_word(value: Option<&str>) -> BookSource {
        BookSource {
            book_source_name: "kw test".to_string(),
            book_source_url: "https://kw.test".to_string(),
            rule_search: Some(crate::model::rule::SearchRule {
                check_key_word: value.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn falls_back_to_a_generic_keyword_that_actually_returns_books() {
        let source = source_with_check_key_word(None);
        assert_eq!(source.check_keyword(), "我的");

        for value in [Some(""), Some("   ")] {
            assert_eq!(
                source_with_check_key_word(value).check_keyword(),
                "我的",
                "空 checkKeyWord 应回退默认值"
            );
        }
    }

    #[test]
    fn prefers_source_configured_keyword() {
        let source = source_with_check_key_word(Some("  剑来  "));
        assert_eq!(source.check_keyword(), "剑来");
    }

    #[test]
    fn rejects_url_or_rule_syntax_keywords() {
        for value in [
            "https://example.com/search?q=1",
            "http://a.test",
            "{{key}}++{{page}}",
            "a--b",
            "class::name",
        ] {
            assert_eq!(
                source_with_check_key_word(Some(value)).check_keyword(),
                "我的",
                "无效关键词 {value:?} 应回退默认值"
            );
        }
    }

    #[test]
    fn works_without_search_rule() {
        let source = BookSource {
            book_source_name: "no rule".to_string(),
            book_source_url: "https://none.test".to_string(),
            rule_search: None,
            ..Default::default()
        };
        assert_eq!(source.check_keyword(), "我的");
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_legacy_keys_move_into_the_rule_object() {
        let source = book_source_from_value(json!({
            "bookSourceName": "旧版",
            "bookSourceUrl": "https://old.test",
            "ruleSearch": {
                "ruleSearchList": "div.book",
                "ruleSearchName": "a.name@text",
                "ruleSearchAuthor": "span.au@text",
                "ruleSearchBookUrl": "a@href"
            },
            "ruleToc": { "ruleChapterList": "#list a", "ruleChapterName": "text" },
            "ruleContent": { "ruleBookContent": "#content@html" }
        }))
        .unwrap();

        let search = source.rule_search.unwrap();
        assert_eq!(search.book_list.as_deref(), Some("div.book"));
        assert_eq!(search.name.as_deref(), Some("a.name@text"));
        assert_eq!(search.author.as_deref(), Some("span.au@text"));
        assert_eq!(search.book_url.as_deref(), Some("a@href"));

        let toc = source.rule_toc.unwrap();
        assert_eq!(toc.chapter_list.as_deref(), Some("#list a"));
        assert_eq!(toc.chapter_name.as_deref(), Some("text"));

        let content = source.rule_content.unwrap();
        assert_eq!(content.content.as_deref(), Some("#content@html"));
    }

    #[test]
    fn modern_keys_win_over_legacy_ones() {
        let source = book_source_from_value(json!({
            "bookSourceUrl": "https://x.test",
            "ruleSearch": { "bookList": "new", "ruleSearchList": "old" }
        }))
        .unwrap();
        assert_eq!(
            source.rule_search.unwrap().book_list.as_deref(),
            Some("new")
        );
    }

    #[test]
    fn top_level_legacy_keys_still_move() {
        let source = book_source_from_value(json!({
            "bookSourceUrl": "https://x.test",
            "ruleChapterList": "#list a",
            "ruleBookContent": "#content"
        }))
        .unwrap();
        assert_eq!(
            source.rule_toc.unwrap().chapter_list.as_deref(),
            Some("#list a")
        );
        assert_eq!(
            source.rule_content.unwrap().content.as_deref(),
            Some("#content")
        );
    }

    #[test]
    fn an_empty_legacy_value_does_not_create_a_rule() {
        let source = book_source_from_value(json!({
            "bookSourceUrl": "https://x.test",
            "ruleSearch": { "ruleSearchList": "   " }
        }))
        .unwrap();
        assert_eq!(source.rule_search.and_then(|rule| rule.book_list), None);
    }
}
