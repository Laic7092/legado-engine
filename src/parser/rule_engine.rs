use crate::model::rule::{BookInfoRule, SearchRule, TocRule};
use crate::model::{
    book::Book, book_chapter::BookChapter, book_source::BookSource, search::SearchBook,
};
use crate::parser::{
    html,
    js::{eval_js, eval_js_with_bindings, push_js_log, with_book_url, with_source},
    jsonpath,
    rule_analyzer::split_top_level,
};
use crate::util::text::{apply_regex_replace, normalize_source_url};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use sxd_xpath::{Context as XPathContext, Factory as XPathFactory, Value as XPathValue};

fn inline_js_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\{\{([^}]+)\}\}").unwrap())
}

fn inline_js_lazy_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?s)\{\{(.*?)\}\}").unwrap())
}

fn get_template_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"@get:\{([^}]+)\}").unwrap())
}

fn placeholder_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\$(\d{1,2})").unwrap())
}

fn img_tag_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?is)<img\b[^>]*>").unwrap())
}

fn img_src_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?is)\b(src|data-src|data-original)\s*=\s*("([^"]*)"|'([^']*)'|([^\s>]+))"#,
        )
        .unwrap()
    })
}

fn img_style_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"(?is)\bstyle\s*=\s*("[^"]*"|'[^']*')"#).unwrap())
}

/// Pulls image URLs out of whatever a comic rule produced: `<img>` tags, a JSON
/// array of URLs, or one URL per line. Order is kept and duplicates dropped.
fn image_urls_from(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    fn push(urls: &mut Vec<String>, value: &str) {
        let value = value.trim().trim_matches('"').replace("&amp;", "&");
        if value.is_empty() {
            return;
        }
        let usable = value.starts_with("http://")
            || value.starts_with("https://")
            || value.starts_with("//")
            || value.starts_with('/')
            || value.starts_with("data:image");
        if usable && !urls.iter().any(|existing| existing == &value) {
            urls.push(value);
        }
    }

    let trimmed = text.trim();
    if trimmed.starts_with('[') {
        if let Ok(serde_json::Value::Array(items)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
        {
            for item in items {
                if let Some(url) = item.as_str() {
                    push(&mut urls, url);
                } else if let Some(url) = item.get("src").and_then(|value| value.as_str()) {
                    push(&mut urls, url);
                }
            }
            return urls;
        }
    }

    for tag in img_tag_re().find_iter(text) {
        if let Some(caps) = img_src_re().captures(tag.as_str()) {
            if let Some(value) = caps.get(3).or_else(|| caps.get(4)).or_else(|| caps.get(5)) {
                push(&mut urls, value.as_str());
            }
        }
    }
    if !urls.is_empty() {
        return urls;
    }
    for line in text.lines() {
        push(&mut urls, line);
    }
    urls
}

#[derive(Clone, Default)]
pub struct RuleEngine;

#[derive(Debug, Clone, PartialEq)]
enum ParseMode {
    Css,
    XPath,
    JsonPath,
    Regex,
    Js,
}

impl RuleEngine {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self)
    }

    fn detect_mode(&self, rule: &str, content: &str) -> ParseMode {
        let rule = rule.trim();

        if rule.starts_with("@css:") || rule.starts_with("@CSS:") {
            return ParseMode::Css;
        }
        if rule.starts_with("@xpath:") || rule.starts_with("@XPath:") || rule.starts_with("@XPATH:")
        {
            return ParseMode::XPath;
        }
        if rule.starts_with("@json:") || rule.starts_with("@Json:") || rule.starts_with("@JSON:") {
            return ParseMode::JsonPath;
        }
        if rule.starts_with("@regex:") || rule.starts_with("@Regex:") {
            return ParseMode::Regex;
        }
        if rule.starts_with("js:") || rule.starts_with("@js:") || rule.starts_with("<js>") {
            return ParseMode::Js;
        }

        if rule.starts_with('/') || rule.starts_with("./") {
            return ParseMode::XPath;
        }
        if rule.starts_with("$.") || rule.starts_with("$[") {
            return ParseMode::JsonPath;
        }
        if rule.starts_with(':') {
            return ParseMode::Regex;
        }

        let content_trimmed = content.trim();
        if content_trimmed.starts_with('{') || content_trimmed.starts_with('[') {
            if rule.starts_with("$.") || rule.starts_with("$[") {
                return ParseMode::JsonPath;
            }
            if serde_json::from_str::<Value>(content_trimmed).is_ok() {
                return ParseMode::JsonPath;
            }
        }

        ParseMode::Css
    }

    fn strip_mode_prefix<'a>(&self, rule: &'a str) -> &'a str {
        strip_mode_prefix(rule)
    }

    fn parse_search_list(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_rule: &str,
    ) -> Vec<SearchBook> {
        if matches!(self.detect_mode(list_rule, body), ParseMode::Js) {
            return self.search_books_js(source, body, base_url, rule, list_rule);
        }

        let combo = split_top_level(list_rule, &["&&", "||", "%%"]);
        if let Some(operator) = combo.delimiter.as_deref() {
            let parts = combo.parts;
            match operator {
                "||" => {
                    for part in &parts {
                        if part.trim().is_empty() {
                            continue;
                        }
                        let books = self.parse_search_list(source, body, base_url, rule, part);
                        if !books.is_empty() {
                            return books;
                        }
                    }
                    return Vec::new();
                }
                "&&" => {
                    let mut out = Vec::new();
                    for part in &parts {
                        if part.trim().is_empty() {
                            continue;
                        }
                        out.extend(self.parse_search_list(source, body, base_url, rule, part));
                    }
                    return out;
                }
                "%%" => {
                    let lists: Vec<Vec<SearchBook>> = parts
                        .iter()
                        .filter(|p| !p.trim().is_empty())
                        .map(|p| self.parse_search_list(source, body, base_url, rule, p))
                        .collect();
                    let max_len = lists.iter().map(Vec::len).max().unwrap_or(0);
                    let mut out = Vec::new();
                    for i in 0..max_len {
                        for list in &lists {
                            if let Some(book) = list.get(i) {
                                out.push(book.clone());
                            }
                        }
                    }
                    return out;
                }
                _ => {}
            }
        }

        if split_rule_segments(list_rule)
            .iter()
            .any(|segment| matches!(segment, RuleSegment::Script(_)))
        {
            return match eval_list_rule_chain(list_rule, body, base_url) {
                Some(output) => {
                    self.collect_search_books_from_html(source, &output, base_url, rule)
                }
                None => Vec::new(),
            };
        }

        match self.detect_mode(list_rule, body) {
            ParseMode::JsonPath => self.search_books_json(source, body, base_url, rule, list_rule),
            ParseMode::XPath => self.search_books_xpath(source, body, base_url, rule, list_rule),
            ParseMode::Js => self.search_books_js(source, body, base_url, rule, list_rule),
            ParseMode::Regex => self.search_books_regex(source, body, base_url, rule, list_rule),
            ParseMode::Css => self.search_books_html(source, body, base_url, rule, list_rule),
        }
    }

    fn collect_search_books_from_html(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
    ) -> Vec<SearchBook> {
        let doc = html::parse_document(body);
        let items = html::document_top_elements(&doc);
        self.build_search_books_from_items(source, base_url, rule, items)
    }

    #[doc(hidden)]
    pub fn field_probe_for_test(
        &self,
        rule: &str,
        item: &Value,
        base_url: &str,
        source: &BookSource,
    ) -> Option<String> {
        let mut ctx = HashMap::new();
        with_source(source, || {
            eval_field_json_with_ctx(rule, item, base_url, &mut ctx)
        })
    }

    pub fn search_books(&self, source: &BookSource, body: &str, base_url: &str) -> Vec<SearchBook> {
        with_source(source, || {
            if let Some(pattern) = source
                .book_url_pattern
                .as_deref()
                .filter(|p| !p.trim().is_empty())
            {
                match regex::Regex::new(&format!("^(?:{pattern})$")) {
                    Ok(pattern) if pattern.is_match(base_url) => {
                        return self
                            .search_detail_fallback(source, body, base_url)
                            .into_iter()
                            .collect();
                    }
                    Err(err) => push_js_log(format!("[书籍地址规则] {err}")),
                    _ => {}
                }
            }
            let rule = source.rule_search.clone().unwrap_or_default();
            let (list_rule, reverse) = normalize_list_rule(rule.book_list.as_deref().unwrap_or(""));
            let mut results = self.parse_search_list(source, body, base_url, &rule, list_rule);

            if results.is_empty()
                && source
                    .book_url_pattern
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                if let Some(detail_book) = self.search_detail_fallback(source, body, base_url) {
                    results.push(detail_book);
                }
            }
            let mut results = dedup_search_books(results);
            if reverse {
                results.reverse();
            }
            results
        })
    }

    pub fn explore_books(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
    ) -> Vec<SearchBook> {
        with_source(source, || {
            let rule = source
                .rule_explore
                .clone()
                .filter(|rule| {
                    rule.book_list
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                })
                .unwrap_or_else(|| source.rule_search.clone().unwrap_or_default());
            let (list_rule, reverse) = normalize_list_rule(rule.book_list.as_deref().unwrap_or(""));
            let mut results = self.parse_search_list(source, body, base_url, &rule, list_rule);
            // Explore has the same fallback as search: a page whose list rule
            // matches nothing may itself be a book detail page.
            if results.is_empty()
                && source
                    .book_url_pattern
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                if let Some(detail_book) = self.search_detail_fallback(source, body, base_url) {
                    results.push(detail_book);
                }
            }
            let mut results = dedup_search_books(results);
            if reverse {
                results.reverse();
            }
            results
        })
    }

    pub fn book_info(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        book_url: &str,
    ) -> Book {
        with_source(source, || {
            let rule = source.rule_book_info.clone().unwrap_or_default();
            let mut context = HashMap::new();

            let original_body = body;
            let prepared = rule
                .init
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .and_then(|init| self.prepare_rule_body(init, body, base_url).ok())
                .filter(|output| !output.trim().is_empty());
            let body = prepared.as_deref().unwrap_or(body);

            let mode = self.detect_mode(rule.name.as_deref().unwrap_or(""), body);
            match mode {
                ParseMode::JsonPath => {
                    if let Ok(v) = serde_json::from_str::<Value>(body) {
                        return parse_book_info_json(
                            source,
                            &v,
                            base_url,
                            &rule,
                            book_url,
                            &mut context,
                        );
                    }
                }
                ParseMode::XPath => {
                    return parse_book_info_xpath(
                        source,
                        body,
                        base_url,
                        &rule,
                        book_url,
                        &mut context,
                    );
                }
                _ => {}
            }
            let book = parse_book_info_html(source, body, base_url, &rule, book_url, &mut context);
            if book.name.trim().is_empty() && prepared.is_some() {
                let retry = parse_book_info_html(
                    source,
                    original_body,
                    base_url,
                    &rule,
                    book_url,
                    &mut HashMap::new(),
                );
                if !retry.name.trim().is_empty() {
                    return retry;
                }
            }
            book
        })
    }

    pub fn prepare_rule_body_for_test(
        &self,
        rule: &str,
        body: &str,
        base_url: &str,
    ) -> anyhow::Result<String> {
        self.prepare_rule_body(rule, body, base_url)
    }

    fn prepare_rule_body(&self, rule: &str, body: &str, base_url: &str) -> anyhow::Result<String> {
        match self.detect_mode(rule, body) {
            ParseMode::Js => {
                let (output, remaining_rule) = eval_leading_js_rule(rule, body, base_url)?;
                if remaining_rule.is_empty() {
                    Ok(output)
                } else {
                    self.prepare_rule_body(remaining_rule, &output, base_url)
                }
            }
            ParseMode::Css | ParseMode::XPath => Ok(Self::eval_rule_elements(rule, body)
                .first()
                .and_then(|value| value["outerHtml"].as_str())
                .unwrap_or("")
                .to_string()),
            _ => Ok(self.extract_content(rule, body)),
        }
    }

    fn parse_toc_list(
        &self,
        body: &str,
        base_url: &str,
        rule: &TocRule,
        list_rule: &str,
        context: &mut HashMap<String, String>,
    ) -> (Vec<BookChapter>, Vec<String>) {
        if has_trailing_script_segment(list_rule) {
            if let Some(text) = eval_list_rule_chain(list_rule, body, base_url) {
                let text = text.trim();
                if !text.is_empty() {
                    if let Ok(items) = serde_json::from_str::<Vec<Value>>(text) {
                        if items.iter().all(is_element_snapshot) {
                            return chapters_from_snapshots(items, base_url, rule, context, body);
                        }
                    }
                    let html = html_fragment_from_chain(text);
                    return parse_chapter_list_html(&html, base_url, rule, "", context);
                }
            }
        }
        match self.detect_mode(list_rule, body) {
            ParseMode::JsonPath => parse_chapter_list_json(
                body,
                base_url,
                rule,
                self.strip_mode_prefix(list_rule),
                context,
            ),
            ParseMode::XPath => parse_chapter_list_xpath(
                body,
                base_url,
                rule,
                self.strip_mode_prefix(list_rule),
                context,
            ),
            ParseMode::Js => self.parse_chapter_list_js(body, base_url, rule, list_rule, context),
            ParseMode::Regex => self.parse_chapter_list_regex(body, base_url, rule, list_rule),
            ParseMode::Css => parse_chapter_list_html(body, base_url, rule, list_rule, context),
        }
    }

    pub fn chapter_list(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        book_url: Option<&str>,
    ) -> (Vec<BookChapter>, Vec<String>) {
        with_source(source, || {
            with_book_url(book_url, || {
                let rule = source.rule_toc.clone().unwrap_or_default();
                let mut context = HashMap::new();
                let (list_rule, reverse) =
                    normalize_list_rule(rule.chapter_list.as_deref().unwrap_or(""));
                let prepared_body = prepare_toc_body(body, base_url, &rule);
                let (mut chapters, next_urls) =
                    self.parse_toc_list(&prepared_body, base_url, &rule, list_rule, &mut context);
                apply_toc_format_js(&mut chapters, rule.format_js.as_deref(), base_url);
                if reverse {
                    chapters.reverse();
                }
                for (index, chapter) in chapters.iter_mut().enumerate() {
                    chapter.index = index as i32;
                }
                (chapters, next_urls)
            })
        })
    }

    pub fn content(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        book_url: Option<&str>,
    ) -> String {
        with_source(source, || {
            with_book_url(book_url, || {
                let rule = source.rule_content.clone().unwrap_or_default();
                let mut content_body = body.to_string();

                if let Some(source_regex) = rule
                    .source_regex
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    content_body = apply_legado_regex(&content_body, source_regex);
                }
                if let Some(web_js) = rule.web_js.as_deref().filter(|s| !s.trim().is_empty()) {
                    match eval_js(self.strip_mode_prefix(web_js), &content_body, base_url) {
                        Ok(processed) if !processed.trim().is_empty() => content_body = processed,
                        Ok(_) => {}
                        Err(e) => push_js_log(format!("[webJs] {e}")),
                    }
                }

                if let Some(mut content_rule) = rule.content.clone() {
                    while matches!(
                        self.detect_mode(&content_rule, &content_body),
                        ParseMode::Js
                    ) {
                        match eval_leading_js_rule(&content_rule, &content_body, base_url) {
                            Ok((output, remaining_rule)) => {
                                content_body = output;
                                content_rule = remaining_rule.to_string();
                                if content_rule.is_empty() {
                                    break;
                                }
                            }
                            Err(err) => {
                                push_js_log(format!("[正文 JS] {err}"));
                                tracing::warn!(
                                    "content js failed for {}: {err}",
                                    source.book_source_name
                                );
                                content_body.clear();
                                content_rule.clear();
                                break;
                            }
                        }
                    }
                    let (pure, js) = extract_js(&content_rule);
                    let (selector_rule, script) = (pure.to_string(), js.map(str::to_string));

                    let mut content = if selector_rule.trim().is_empty() {
                        content_body.clone()
                    } else {
                        let selector_rule =
                            self.process_inline_js(&selector_rule, &content_body, base_url);
                        self.extract_content(&selector_rule, &content_body)
                    };

                    if let Some(script) = script.filter(|s| !s.trim().is_empty()) {
                        match eval_js(&script, &content, base_url) {
                            Ok(res) => content = res,
                            Err(e) => {
                                push_js_log(format!("[正文 JS] {e}"));
                                tracing::warn!(
                                    "content js failed for {}: {e}",
                                    source.book_source_name
                                );
                                if selector_rule.trim().is_empty() {
                                    content = String::new();
                                }
                            }
                        }
                    }

                    if let Some(replace) = rule.replace_regex.as_deref() {
                        if matches!(self.detect_mode(replace, &content), ParseMode::Js) {
                            match eval_js(self.strip_mode_prefix(replace), &content, base_url) {
                                Ok(result) => content = result,
                                Err(err) => push_js_log(format!("[正文替换] {err}")),
                            }
                        } else {
                            content = apply_legado_regex(&content, replace);
                        }
                    }

                    return self.apply_image_rules(&rule, content, base_url);
                }

                String::new()
            })
        })
    }

    /// `imageDecode` and `imageStyle` were parsed and then ignored, so hosts got
    /// encrypted / hotlink-protected `src` values and broken images.
    fn apply_image_rules(
        &self,
        rule: &crate::model::rule::ContentRule,
        content: String,
        base_url: &str,
    ) -> String {
        let decode = rule
            .image_decode
            .as_deref()
            .map(str::trim)
            .filter(|rule| !rule.is_empty());
        let style = rule
            .image_style
            .as_deref()
            .map(str::trim)
            .filter(|style| !style.is_empty());
        if decode.is_none() && style.is_none() {
            return content;
        }
        if !content.contains("<img") && !content.contains("<IMG") {
            return content;
        }

        img_tag_re()
            .replace_all(&content, |tag: &regex::Captures| {
                let mut tag = tag[0].to_string();
                if let Some(decode) = decode {
                    if let Some(caps) = img_src_re().captures(&tag) {
                        let raw = caps
                            .get(3)
                            .or_else(|| caps.get(4))
                            .or_else(|| caps.get(5))
                            .map(|value| value.as_str().to_string())
                            .unwrap_or_default();
                        if !raw.trim().is_empty() {
                            let decoded = self.decode_image_url(decode, &raw, base_url);
                            if !decoded.trim().is_empty() && decoded != raw {
                                let attr = caps.get(1).map(|m| m.as_str()).unwrap_or("src");
                                let replacement =
                                    format!("{attr}=\"{}\"", decoded.replace('"', "&quot;"));
                                tag = format!(
                                    "{}{}{}",
                                    &tag[..caps.get(0).unwrap().start()],
                                    replacement,
                                    &tag[caps.get(0).unwrap().end()..]
                                );
                            }
                        }
                    }
                }
                if let Some(style) = style {
                    let attr = format!("style=\"{}\"", style.replace('"', "&quot;"));
                    match img_style_re().find(&tag) {
                        Some(found) => {
                            tag =
                                format!("{}{}{}", &tag[..found.start()], attr, &tag[found.end()..]);
                        }
                        None => {
                            if let Some(end) = tag.rfind('>') {
                                tag.insert_str(end, &format!(" {attr}"));
                            }
                        }
                    }
                }
                tag
            })
            .into_owned()
    }

    fn decode_image_url(&self, rule: &str, value: &str, base_url: &str) -> String {
        let trimmed = rule.trim();
        let javascript = trimmed.starts_with("@js:") || trimmed.starts_with("<js>");
        if !javascript && trimmed.contains("##") {
            return apply_legado_regex(value, trimmed);
        }
        RuleEngine::eval_rule_on(trimmed, value, base_url, false)
            .into_iter()
            .find(|decoded| !decoded.trim().is_empty())
            .unwrap_or_else(|| value.to_string())
    }

    /// Comic sources (`bookSourceType: 2`) put image URLs where a novel puts
    /// text. Same pre-processing as `content`, but every match is kept instead
    /// of the first one, and `imageDecode` is applied per URL.
    pub fn content_images(&self, source: &BookSource, body: &str, base_url: &str) -> Vec<String> {
        with_source(source, || {
            let rule = source.rule_content.clone().unwrap_or_default();
            let mut content_body = body.to_string();
            if let Some(source_regex) = rule
                .source_regex
                .as_deref()
                .filter(|rule| !rule.trim().is_empty())
            {
                content_body = apply_legado_regex(&content_body, source_regex);
            }
            if let Some(web_js) = rule
                .web_js
                .as_deref()
                .filter(|rule| !rule.trim().is_empty())
            {
                match eval_js(self.strip_mode_prefix(web_js), &content_body, base_url) {
                    Ok(processed) if !processed.trim().is_empty() => content_body = processed,
                    Ok(_) => {}
                    Err(error) => push_js_log(format!("[webJs] {error}")),
                }
            }

            let raw = match rule
                .content
                .as_deref()
                .map(str::trim)
                .filter(|rule| !rule.is_empty())
            {
                Some(content_rule) => {
                    let (pure, script) = extract_js(content_rule);
                    let input = if pure.trim().is_empty() {
                        content_body.clone()
                    } else {
                        self.extract_content(pure, &content_body)
                    };
                    match script.filter(|script| !script.trim().is_empty()) {
                        Some(script) => match eval_js(script, &input, base_url) {
                            Ok(output) => output,
                            Err(error) => {
                                push_js_log(format!("[正文 JS] {error}"));
                                input
                            }
                        },
                        None => {
                            let values = RuleEngine::eval_rule_on(
                                content_rule,
                                &content_body,
                                base_url,
                                true,
                            );
                            if values.is_empty() {
                                input
                            } else {
                                values.join("\n")
                            }
                        }
                    }
                }
                None => content_body.clone(),
            };

            let mut images = image_urls_from(&raw);
            if let Some(decode) = rule
                .image_decode
                .as_deref()
                .map(str::trim)
                .filter(|rule| !rule.is_empty())
            {
                images = images
                    .iter()
                    .map(|url| {
                        let decoded = self.decode_image_url(decode, url, base_url);
                        if decoded.trim().is_empty() {
                            url.clone()
                        } else {
                            decoded
                        }
                    })
                    .collect();
            }
            // Relative paths only make sense against the page they came from.
            images
                .into_iter()
                .map(|url| {
                    if url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("data:")
                    {
                        url
                    } else if url.starts_with("//") {
                        format!("https:{url}")
                    } else {
                        crate::crawler::url_analyzer::absolute_url(base_url, &url)
                    }
                })
                .collect()
        })
    }

    pub fn eval_rule_on(rule: &str, content: &str, base_url: &str, list: bool) -> Vec<String> {
        let engine = RuleEngine;
        let rule = rule.trim();
        if rule.is_empty() {
            return Vec::new();
        }
        let (selector_rule, script) = extract_js(rule);
        let (selector_rule, script) = match script {
            Some(script) => (selector_rule.to_string(), Some(script.to_string())),
            None if matches!(engine.detect_mode(rule, content), ParseMode::Js) => {
                (String::new(), Some(rule.to_string()))
            }
            None => (selector_rule.to_string(), None),
        };
        let mut values = if selector_rule.trim().is_empty() {
            vec![content.to_string()]
        } else if list {
            engine.extract_content_list(&selector_rule, content)
        } else {
            vec![engine.extract_content(&selector_rule, content)]
        };
        if let Some(script) = script.filter(|s| !s.trim().is_empty()) {
            values = values
                .iter()
                .map(|value| eval_js(&script, value, base_url).unwrap_or_else(|_| value.clone()))
                .collect();
            if list {
                values = values
                    .iter()
                    .flat_map(|value| value.split('\n').map(str::to_string))
                    .collect();
            }
        }
        values
    }

    pub fn eval_rule_elements(rule: &str, content: &str) -> Vec<Value> {
        let engine = RuleEngine;
        let rule = rule.trim();
        if rule.is_empty() {
            return Vec::new();
        }
        match engine.detect_mode(rule, content) {
            ParseMode::Css => {
                let doc = html::parse_document(content);
                let selector = engine.strip_mode_prefix(rule).trim();
                html::select_list(&doc, selector)
                    .into_iter()
                    .map(|element| element_snapshot(&element))
                    .collect()
            }
            ParseMode::JsonPath => {
                let Ok(root) = serde_json::from_str::<Value>(content) else {
                    return Vec::new();
                };
                let path = engine.strip_mode_prefix(rule);
                jsonpath::jsonpath_query(&root, path)
                    .into_iter()
                    .filter(|item| !item.is_null())
                    .collect()
            }
            ParseMode::XPath => {
                let path = engine.strip_mode_prefix(rule).trim();
                let path = if path.contains("::") {
                    path.to_string()
                } else {
                    format!("{path}::outerHtml")
                };
                html::select_xpath(content, &path)
                    .into_iter()
                    .filter(|fragment| !fragment.trim().is_empty())
                    .map(|fragment| snapshot_from_fragment(&fragment))
                    .collect()
            }
            ParseMode::Js => {
                let script = engine.strip_mode_prefix(rule).to_string();
                match eval_js(&script, content, "") {
                    Ok(fragment) if !fragment.trim().is_empty() => {
                        vec![snapshot_from_fragment(&fragment)]
                    }
                    Ok(_) => Vec::new(),
                    Err(e) => {
                        push_js_log(format!("[getElements] {e}"));
                        Vec::new()
                    }
                }
            }
            _ => engine
                .extract_content_list(rule, content)
                .into_iter()
                .filter(|fragment| !fragment.trim().is_empty())
                .map(|fragment| snapshot_from_fragment(&fragment))
                .collect(),
        }
    }

    fn extract_content(&self, content_rule: &str, content_body: &str) -> String {
        let mode = self.detect_mode(content_rule, content_body);
        if matches!(mode, ParseMode::Js | ParseMode::Regex) {
            return self.extract_content_single(content_rule, content_body);
        }
        let (combinable, replace_part) = split_legado_regex(content_rule);
        let combo = split_top_level(&combinable, &["&&", "||", "%%"]);
        let Some(operator) = combo.delimiter.as_deref() else {
            let value = self.extract_content_single(&combinable, content_body);
            return match replace_part {
                Some(reg) => apply_legado_regex(&value, reg),
                None => value,
            };
        };
        let values: Vec<String> = combo
            .parts
            .iter()
            .filter(|part| !part.trim().is_empty())
            .map(|part| self.extract_content_single(part, content_body))
            .collect();
        let joined = match operator {
            "&&" => values
                .into_iter()
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
                .join(""),
            "||" => values
                .into_iter()
                .find(|v| !v.is_empty())
                .unwrap_or_default(),
            "%%" => values
                .into_iter()
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
                .join(""),
            _ => return self.extract_content_single(content_rule, content_body),
        };
        match replace_part {
            Some(reg) => apply_legado_regex(&joined, reg),
            None => joined,
        }
    }

    fn extract_content_single(&self, content_rule: &str, content_body: &str) -> String {
        match self.detect_mode(content_rule, content_body) {
            ParseMode::JsonPath => serde_json::from_str::<Value>(content_body)
                .ok()
                .map(|v| {
                    jsonpath::jsonpath_query(&v, self.strip_mode_prefix(content_rule))
                        .into_iter()
                        .filter_map(|item| jsonpath::value_to_string(&item))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default(),
            ParseMode::XPath => {
                html::select_xpath(content_body, self.strip_mode_prefix(content_rule))
                    .into_iter()
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            ParseMode::Regex => {
                let raw = self.strip_mode_prefix(content_rule);
                let (pattern, replace) = split_regex_rule(raw);
                let matched = regex_extract_first(content_body, pattern).unwrap_or_default();
                match replace {
                    Some(part) => apply_legado_regex(&matched, part),
                    None => matched,
                }
            }
            _ => {
                let doc = html::parse_document(content_body);
                html::select_all_text(&doc, self.strip_mode_prefix(content_rule))
                    .unwrap_or_default()
            }
        }
    }

    fn extract_content_list(&self, content_rule: &str, content_body: &str) -> Vec<String> {
        match self.detect_mode(content_rule, content_body) {
            ParseMode::JsonPath => serde_json::from_str::<Value>(content_body)
                .ok()
                .map(|value| {
                    jsonpath::jsonpath_query(&value, self.strip_mode_prefix(content_rule))
                        .iter()
                        .filter_map(jsonpath::value_to_string)
                        .collect()
                })
                .unwrap_or_default(),
            ParseMode::XPath => {
                html::select_xpath(content_body, self.strip_mode_prefix(content_rule))
            }
            ParseMode::Regex => {
                let raw = self.strip_mode_prefix(content_rule);
                let (pattern, replace) = split_regex_rule(raw);
                let matched = regex_extract_all(content_body, pattern);
                match replace {
                    Some(part) => matched
                        .into_iter()
                        .map(|value| apply_legado_regex(&value, part))
                        .collect(),
                    None => matched,
                }
            }
            _ => {
                let doc = html::parse_document(content_body);
                html::select_text_list(&doc, self.strip_mode_prefix(content_rule))
            }
        }
    }

    fn process_inline_js(&self, rule: &str, body: &str, base_url: &str) -> String {
        let mut result = rule.to_string();

        let re = inline_js_re();
        for cap in re.captures_iter(rule) {
            if let Some(js_code) = cap.get(1) {
                match eval_js(js_code.as_str(), body, base_url) {
                    Ok(js_result) => {
                        result = result.replace(cap.get(0).unwrap().as_str(), &js_result);
                    }
                    Err(e) => push_js_log(format!("[{{{{js}}}}] {e}")),
                }
            }
        }

        result
    }

    /// `ruleContent.title`: the page's own title, which Legado uses to rename a
    /// chapter (web novels add the real chapter name only on the page).
    pub fn content_title(&self, source: &BookSource, body: &str, base_url: &str) -> Option<String> {
        let rule = source.rule_content.clone().unwrap_or_default();
        let title_rule = rule
            .title
            .as_deref()
            .map(str::trim)
            .filter(|rule| !rule.is_empty())?
            .to_string();
        with_source(source, || {
            RuleEngine::eval_rule_on(&title_rule, body, base_url, false)
                .into_iter()
                .map(|value| crate::util::text::strip_whitespace(value.trim()))
                .find(|value| !value.is_empty())
        })
    }

    pub fn next_content_url(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
    ) -> Option<String> {
        let rule = source.rule_content.clone().unwrap_or_default();
        let next_rule = rule.next_content_url.as_deref()?;
        if next_rule.trim().is_empty() {
            return None;
        }

        let mode = self.detect_mode(next_rule, body);
        let next_url = match mode {
            ParseMode::JsonPath => serde_json::from_str::<Value>(body).ok().and_then(|v| {
                jsonpath::jsonpath_first_string(&v, self.strip_mode_prefix(next_rule))
            }),
            ParseMode::XPath => html::select_xpath(body, self.strip_mode_prefix(next_rule))
                .into_iter()
                .find(|value| !value.trim().is_empty()),
            ParseMode::Js | ParseMode::Regex => {
                RuleEngine::eval_rule_on(next_rule, body, base_url, false)
                    .into_iter()
                    .find(|value| !value.trim().is_empty())
            }
            ParseMode::Css => {
                let (pure, script) = extract_js(next_rule);
                let doc = html::parse_document(body);
                let extracted = if pure.trim().is_empty() {
                    String::new()
                } else {
                    html::select_text(&doc, self.strip_mode_prefix(pure)).unwrap_or_default()
                };
                match script {
                    Some(script) if !script.trim().is_empty() => {
                        match eval_js(script, &extracted, base_url) {
                            Ok(value) => Some(value),
                            Err(error) => {
                                push_js_log(format!("[nextContentUrl JS] {error}"));
                                None
                            }
                        }
                    }
                    _ => Some(extracted),
                }
            }
        };

        let next_url = next_url
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && value != "null" && value != "undefined")?;
        Some(resolve_url(base_url, &next_url))
    }

    fn search_detail_fallback(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
    ) -> Option<SearchBook> {
        let book = self.book_info(source, body, base_url, base_url);
        search_book_from_book(book)
    }

    fn search_books_js(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_rule: &str,
    ) -> Vec<SearchBook> {
        let (output, remaining_rule) = match eval_leading_js_rule(list_rule, body, base_url) {
            Ok(result) => result,
            Err(_) => return vec![],
        };
        if !remaining_rule.is_empty() {
            return self.parse_search_list(source, &output, base_url, rule, remaining_rule);
        }

        if let Some(items) = parse_js_output_items(&output) {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(book) = build_search_book_from_json(source, &item, base_url, rule) {
                    out.push(book);
                }
            }
            return out;
        }

        let doc = html::parse_document(&output);
        let mut out = Vec::new();
        for el in html::document_top_elements(&doc) {
            let name = rule
                .name
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let author = rule
                .author
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            let book_url = rule
                .book_url
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            let cover_url = rule
                .cover_url
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .map(|u| resolve_asset_url(base_url, &u));
            let intro = rule
                .intro
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let kind = rule
                .kind
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let last_chapter = rule
                .last_chapter
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let update_time = rule
                .update_time
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let word_count = rule
                .word_count
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            out.push(SearchBook {
                name,
                author,
                book_url: resolve_url(base_url, &book_url),
                origin: source.book_source_url.clone(),
                cover_url,
                intro,
                kind,
                last_chapter,
                update_time,
                word_count,
                book_source_urls: None,
            });
        }
        out
    }

    fn search_books_regex(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_rule: &str,
    ) -> Vec<SearchBook> {
        let pattern = self
            .strip_mode_prefix(list_rule)
            .trim_start_matches(':')
            .trim();
        let re = match regex::Regex::new(pattern) {
            Ok(re) => re,
            Err(_) => return vec![],
        };

        let mut out = Vec::new();
        for captures in re.captures_iter(body) {
            let name = capture_rule_value(rule.name.as_deref(), &captures).unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let author = capture_rule_value(rule.author.as_deref(), &captures).unwrap_or_default();
            let book_url =
                capture_rule_value(rule.book_url.as_deref(), &captures).unwrap_or_default();
            let cover_url = capture_rule_value(rule.cover_url.as_deref(), &captures)
                .map(|u| resolve_url(base_url, &u));
            let intro = capture_rule_value(rule.intro.as_deref(), &captures);
            let kind = capture_rule_value(rule.kind.as_deref(), &captures);
            let last_chapter = capture_rule_value(rule.last_chapter.as_deref(), &captures);
            let update_time = capture_rule_value(rule.update_time.as_deref(), &captures);
            let word_count = capture_rule_value(rule.word_count.as_deref(), &captures);
            out.push(SearchBook {
                name,
                author,
                book_url: resolve_url(base_url, &book_url),
                origin: source.book_source_url.clone(),
                cover_url,
                intro,
                kind,
                last_chapter,
                update_time,
                word_count,
                book_source_urls: None,
            });
        }
        out
    }

    fn parse_chapter_list_js(
        &self,
        body: &str,
        base_url: &str,
        rule: &TocRule,
        list_rule: &str,
        ctx: &mut HashMap<String, String>,
    ) -> (Vec<BookChapter>, Vec<String>) {
        let (output, remaining_rule) = match eval_leading_js_rule(list_rule, body, base_url) {
            Ok(result) => result,
            Err(_) => return (vec![], vec![]),
        };
        if !remaining_rule.is_empty() {
            return self.parse_toc_list(&output, base_url, rule, remaining_rule, ctx);
        }
        let next_urls = toc_next_urls(body, base_url, rule);

        if let Some(items) = parse_js_output_items(&output) {
            let mut out = Vec::with_capacity(items.len());
            let mut seen_urls = std::collections::HashSet::new();
            for item in items {
                for candidate in expand_toc_item(item) {
                    if let Some(chapter) =
                        build_chapter_from_json(&candidate, base_url, rule, ctx, out.len())
                    {
                        if seen_urls.insert(chapter.url.clone()) {
                            out.push(chapter);
                        }
                    }
                }
            }
            return (out, next_urls);
        }

        let doc = html::parse_document(&output);
        let mut out = Vec::new();
        let mut seen_urls = std::collections::HashSet::new();
        for el in html::document_top_elements(&doc) {
            let title = rule
                .chapter_name
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
                .unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let raw_url = rule
                .chapter_url
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
                .unwrap_or_default();
            let tag = rule
                .update_time
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx));
            let is_volume = rule
                .is_volume
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
                .map(is_truthy)
                .unwrap_or(false);
            let is_vip = rule
                .is_vip
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
                .map(is_truthy)
                .unwrap_or(false);
            let is_pay = rule
                .is_pay
                .as_ref()
                .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
                .map(is_truthy)
                .unwrap_or(false);
            let url = finalize_chapter_url(base_url, &raw_url, &title, is_volume, out.len());
            if !seen_urls.insert(url.clone()) {
                continue;
            }
            out.push(BookChapter {
                title,
                url,
                index: out.len() as i32,
                tag,
                is_vip,
                is_pay,
                is_volume,
            });
        }
        (out, next_urls)
    }

    fn parse_chapter_list_regex(
        &self,
        body: &str,
        base_url: &str,
        rule: &TocRule,
        list_rule: &str,
    ) -> (Vec<BookChapter>, Vec<String>) {
        let pattern = self
            .strip_mode_prefix(list_rule)
            .trim_start_matches(':')
            .trim();
        let re = match regex::Regex::new(pattern) {
            Ok(re) => re,
            Err(_) => return (vec![], vec![]),
        };

        let mut out = Vec::new();
        let mut seen_urls = std::collections::HashSet::new();
        for captures in re.captures_iter(body) {
            let title =
                capture_rule_value(rule.chapter_name.as_deref(), &captures).unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let raw_url =
                capture_rule_value(rule.chapter_url.as_deref(), &captures).unwrap_or_default();
            let tag = capture_rule_value(rule.update_time.as_deref(), &captures);
            let is_volume = capture_rule_value(rule.is_volume.as_deref(), &captures)
                .map(is_truthy)
                .unwrap_or(false);
            let is_vip = capture_rule_value(rule.is_vip.as_deref(), &captures)
                .map(is_truthy)
                .unwrap_or(false);
            let is_pay = capture_rule_value(rule.is_pay.as_deref(), &captures)
                .map(is_truthy)
                .unwrap_or(false);
            let url = finalize_chapter_url(base_url, &raw_url, &title, is_volume, out.len());
            if !seen_urls.insert(url.clone()) {
                continue;
            }
            out.push(BookChapter {
                title,
                url,
                index: out.len() as i32,
                tag,
                is_vip,
                is_pay,
                is_volume,
            });
        }
        (out, vec![])
    }

    fn search_books_html(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_sel: &str,
    ) -> Vec<SearchBook> {
        if list_sel.trim().is_empty() {
            return vec![];
        }
        let doc = html::parse_document(body);
        let items = html::select_list(&doc, self.strip_mode_prefix(list_sel));
        self.build_search_books_from_items(source, base_url, rule, items)
    }

    fn build_search_books_from_items<'a>(
        &self,
        source: &BookSource,
        base_url: &str,
        rule: &SearchRule,
        items: Vec<scraper::ElementRef<'a>>,
    ) -> Vec<SearchBook> {
        let mut out = Vec::with_capacity(items.len());

        for el in items {
            let name = rule
                .name
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            let author = rule
                .author
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            let book_url = rule
                .book_url
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url))
                .unwrap_or_default();
            let cover_url = rule
                .cover_url
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let intro = rule
                .intro
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let kind = rule
                .kind
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let last_chapter = rule
                .last_chapter
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let update_time = rule
                .update_time
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let word_count = rule
                .word_count
                .as_ref()
                .and_then(|r| eval_field_html(r, &el, base_url));
            let book_url_abs = resolve_url(base_url, &book_url);
            let cover_url_abs = cover_url.map(|u| resolve_asset_url(base_url, &u));
            out.push(SearchBook {
                name,
                author,
                book_url: book_url_abs,
                origin: source.book_source_url.clone(),
                cover_url: cover_url_abs,
                intro,
                kind,
                last_chapter,
                update_time,
                word_count,
                book_source_urls: None,
            });
        }
        out
    }

    fn search_books_xpath(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_rule: &str,
    ) -> Vec<SearchBook> {
        let package = match sxd_document::parser::parse(&html::html_to_xml(body)) {
            Ok(p) => p,
            Err(_) => return vec![],
        };
        let document = package.as_document();
        let items = xpath_select_nodes(
            sxd_xpath::nodeset::Node::Root(document.root()),
            self.strip_mode_prefix(list_rule),
        );
        let mut out = Vec::with_capacity(items.len());

        for item in items {
            let name = eval_field_xpath(rule.name.as_deref().unwrap_or(""), item, base_url);
            let author = eval_field_xpath(rule.author.as_deref().unwrap_or(""), item, base_url);
            let book_url = eval_field_xpath(rule.book_url.as_deref().unwrap_or(""), item, base_url);
            let cover_url =
                eval_field_xpath(rule.cover_url.as_deref().unwrap_or(""), item, base_url);
            let intro = eval_field_xpath(rule.intro.as_deref().unwrap_or(""), item, base_url);
            let kind = eval_field_xpath(rule.kind.as_deref().unwrap_or(""), item, base_url);
            let last_chapter =
                eval_field_xpath(rule.last_chapter.as_deref().unwrap_or(""), item, base_url);
            let update_time =
                eval_field_xpath(rule.update_time.as_deref().unwrap_or(""), item, base_url);
            let word_count =
                eval_field_xpath(rule.word_count.as_deref().unwrap_or(""), item, base_url);
            out.push(SearchBook {
                name: name.unwrap_or_default(),
                author: author.unwrap_or_default(),
                book_url: resolve_url(base_url, &book_url.unwrap_or_default()),
                origin: source.book_source_url.clone(),
                cover_url: cover_url.map(|u| resolve_asset_url(base_url, &u)),
                intro,
                kind,
                last_chapter,
                update_time,
                word_count,
                book_source_urls: None,
            });
        }

        out
    }

    fn search_books_json(
        &self,
        source: &BookSource,
        body: &str,
        base_url: &str,
        rule: &SearchRule,
        list_rule: &str,
    ) -> Vec<SearchBook> {
        let v: Value = match parse_json_body(body) {
            Some(v) => v,
            None => return vec![],
        };
        let items = jsonpath::jsonpath_query(&v, self.strip_mode_prefix(list_rule));
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let name = eval_field_json(rule.name.as_deref().unwrap_or(""), &item, base_url);
            let author = eval_field_json(rule.author.as_deref().unwrap_or(""), &item, base_url);
            let book_url = eval_field_json(rule.book_url.as_deref().unwrap_or(""), &item, base_url);
            let cover_url =
                eval_field_json(rule.cover_url.as_deref().unwrap_or(""), &item, base_url);
            let intro = eval_field_json(rule.intro.as_deref().unwrap_or(""), &item, base_url);
            let kind = eval_field_json(rule.kind.as_deref().unwrap_or(""), &item, base_url);
            let last_chapter =
                eval_field_json(rule.last_chapter.as_deref().unwrap_or(""), &item, base_url);
            let update_time =
                eval_field_json(rule.update_time.as_deref().unwrap_or(""), &item, base_url);
            let word_count =
                eval_field_json(rule.word_count.as_deref().unwrap_or(""), &item, base_url);
            let book_url = book_url.map(|u| resolve_url(base_url, &u));
            let cover_url = cover_url.map(|u| resolve_asset_url(base_url, &u));
            out.push(SearchBook {
                name: name.unwrap_or_default(),
                author: author.unwrap_or_default(),
                book_url: book_url.unwrap_or_default(),
                origin: source.book_source_url.clone(),
                cover_url,
                intro,
                kind,
                last_chapter,
                update_time,
                word_count,
                book_source_urls: None,
            });
        }
        out
    }
}

fn parse_book_info_html(
    source: &BookSource,
    body: &str,
    base_url: &str,
    rule: &BookInfoRule,
    book_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Book {
    let doc = html::parse_document(body);

    if let Some(init) = &rule.init {
        let _ = eval_field_html_doc_with_ctx(init, &doc, base_url, ctx);
    }

    let mut field = |rule: Option<&String>| -> Option<String> {
        let rule = rule?;
        eval_field_html_doc_with_ctx(rule, &doc, base_url, ctx).filter(|v| !v.trim().is_empty())
    };

    let name = field(rule.name.as_ref()).unwrap_or_default();
    let author = field(rule.author.as_ref()).unwrap_or_default();
    let intro = field(rule.intro.as_ref());
    let kind = field(rule.kind.as_ref());
    let last_chapter = field(rule.last_chapter.as_ref());
    let update_time = field(rule.update_time.as_ref());
    let cover_url = field(rule.cover_url.as_ref()).map(|u| resolve_asset_url(base_url, &u));
    let word_count = field(rule.word_count.as_ref());
    let toc_url = field(rule.toc_url.as_ref()).map(|u| resolve_url(base_url, &u));
    let can_re_name = rule
        .can_re_name
        .as_ref()
        .and_then(|r| eval_field_html_doc_with_ctx(r, &doc, base_url, ctx));
    let download_urls = rule
        .download_urls
        .as_ref()
        .and_then(|r| eval_field_html_doc_with_ctx(r, &doc, base_url, ctx));

    let final_toc_url = toc_url.or_else(|| Some(book_url.to_string()));

    Book {
        name,
        author,
        book_url: book_url.to_string(),
        origin: source.book_source_url.clone(),
        origin_name: Some(source.book_source_name.clone()),
        cover_url,
        toc_url: final_toc_url,
        intro,
        latest_chapter_title: last_chapter,
        word_count,
        info_html: None,
        toc_html: None,
        kind,
        update_time,
        can_re_name,
        download_urls,
        ..Default::default()
    }
}

fn parse_book_info_xpath(
    source: &BookSource,
    body: &str,
    base_url: &str,
    rule: &BookInfoRule,
    book_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Book {
    let package = match sxd_document::parser::parse(&html::html_to_xml(body)) {
        Ok(p) => p,
        Err(_) => return parse_book_info_html(source, body, base_url, rule, book_url, ctx),
    };
    let document = package.as_document();
    let scope = select_xpath_scope(
        sxd_xpath::nodeset::Node::Root(document.root()),
        rule.init.as_deref(),
    );

    let name = eval_field_xpath_with_ctx(rule.name.as_deref().unwrap_or(""), scope, base_url, ctx)
        .unwrap_or_default();
    let author =
        eval_field_xpath_with_ctx(rule.author.as_deref().unwrap_or(""), scope, base_url, ctx)
            .unwrap_or_default();
    let intro =
        eval_field_xpath_with_ctx(rule.intro.as_deref().unwrap_or(""), scope, base_url, ctx);
    let kind = eval_field_xpath_with_ctx(rule.kind.as_deref().unwrap_or(""), scope, base_url, ctx);
    let last_chapter = eval_field_xpath_with_ctx(
        rule.last_chapter.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    );
    let update_time = eval_field_xpath_with_ctx(
        rule.update_time.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    );
    let cover_url = eval_field_xpath_with_ctx(
        rule.cover_url.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    )
    .map(|u| resolve_url(base_url, &u));
    let word_count = eval_field_xpath_with_ctx(
        rule.word_count.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    );
    let toc_url =
        eval_field_xpath_with_ctx(rule.toc_url.as_deref().unwrap_or(""), scope, base_url, ctx)
            .map(|u| resolve_url(base_url, &u));
    let can_re_name = eval_field_xpath_with_ctx(
        rule.can_re_name.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    );
    let download_urls = eval_field_xpath_with_ctx(
        rule.download_urls.as_deref().unwrap_or(""),
        scope,
        base_url,
        ctx,
    );

    Book {
        name,
        author,
        book_url: book_url.to_string(),
        origin: source.book_source_url.clone(),
        origin_name: Some(source.book_source_name.clone()),
        cover_url,
        toc_url: toc_url.or_else(|| Some(book_url.to_string())),
        intro,
        latest_chapter_title: last_chapter,
        word_count,
        info_html: None,
        toc_html: None,
        kind,
        update_time,
        can_re_name,
        download_urls,
        ..Default::default()
    }
}

fn parse_book_info_json(
    source: &BookSource,
    v: &Value,
    base_url: &str,
    rule: &BookInfoRule,
    book_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Book {
    let scope = select_json_scope(v, rule.init.as_deref(), base_url, ctx);
    let name = eval_field_json_with_ctx(rule.name.as_deref().unwrap_or(""), &scope, base_url, ctx)
        .unwrap_or_default();
    let author =
        eval_field_json_with_ctx(rule.author.as_deref().unwrap_or(""), &scope, base_url, ctx)
            .unwrap_or_default();
    let intro =
        eval_field_json_with_ctx(rule.intro.as_deref().unwrap_or(""), &scope, base_url, ctx);
    let kind = eval_field_json_with_ctx(rule.kind.as_deref().unwrap_or(""), &scope, base_url, ctx);
    let last_chapter = eval_field_json_with_ctx(
        rule.last_chapter.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    );
    let update_time = eval_field_json_with_ctx(
        rule.update_time.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    );
    let cover_url = eval_field_json_with_ctx(
        rule.cover_url.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    )
    .map(|u| resolve_url(base_url, &u));
    let word_count = eval_field_json_with_ctx(
        rule.word_count.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    );
    let toc_url =
        eval_field_json_with_ctx(rule.toc_url.as_deref().unwrap_or(""), &scope, base_url, ctx)
            .map(|u| resolve_url(base_url, &u));
    let can_re_name = eval_field_json_with_ctx(
        rule.can_re_name.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    );
    let download_urls = eval_field_json_with_ctx(
        rule.download_urls.as_deref().unwrap_or(""),
        &scope,
        base_url,
        ctx,
    );
    Book {
        name,
        author,
        book_url: book_url.to_string(),
        origin: source.book_source_url.clone(),
        origin_name: Some(source.book_source_name.clone()),
        cover_url,
        toc_url: toc_url.or_else(|| Some(book_url.to_string())),
        intro,
        latest_chapter_title: last_chapter,
        word_count,
        info_html: None,
        toc_html: None,
        kind,
        update_time,
        can_re_name,
        download_urls,
        ..Default::default()
    }
}

fn parse_chapter_list_html(
    body: &str,
    base_url: &str,
    rule: &TocRule,
    list_sel: &str,
    ctx: &mut HashMap<String, String>,
) -> (Vec<BookChapter>, Vec<String>) {
    if list_sel.trim().is_empty() {
        return (vec![], vec![]);
    }
    let doc = html::parse_document(body);

    if let Some(init) = &rule.init {
        let _ = eval_field_html_doc_with_ctx(init, &doc, base_url, ctx);
    }

    let items = html::select_list(&doc, strip_mode_prefix(list_sel));

    chapters_from_elements(items, base_url, rule, ctx, body)
}

fn chapters_from_elements(
    items: Vec<scraper::ElementRef<'_>>,
    base_url: &str,
    rule: &TocRule,
    ctx: &mut HashMap<String, String>,
    next_url_body: &str,
) -> (Vec<BookChapter>, Vec<String>) {
    let mut seen_urls = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len());

    for el in items {
        let title = rule
            .chapter_name
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
            .unwrap_or_default();
        let url = rule
            .chapter_url
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
            .unwrap_or_default();
        let tag = rule
            .update_time
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx));
        let is_volume = rule
            .is_volume
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
            .map(is_truthy)
            .unwrap_or(false);
        let is_vip = rule
            .is_vip
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
            .map(is_truthy)
            .unwrap_or(false);
        let is_pay = rule
            .is_pay
            .as_ref()
            .and_then(|r| eval_field_html_with_ctx(r, &el, base_url, ctx))
            .map(is_truthy)
            .unwrap_or(false);
        let url_abs = finalize_chapter_url(base_url, &url, &title, is_volume, out.len());

        if seen_urls.contains(&url_abs) {
            continue;
        }

        seen_urls.insert(url_abs.clone());

        out.push(BookChapter {
            title,
            url: url_abs,
            index: out.len() as i32,
            tag,
            is_vip,
            is_pay,
            is_volume,
        });
    }

    let next_urls = toc_next_urls(next_url_body, base_url, rule);

    (out, next_urls)
}

fn toc_next_urls(body: &str, base_url: &str, rule: &TocRule) -> Vec<String> {
    let Some(rule_str) = rule.next_toc_url.as_deref().map(str::trim) else {
        return Vec::new();
    };
    if rule_str.is_empty() {
        return Vec::new();
    }
    let engine = RuleEngine;
    let values = match engine.detect_mode(rule_str, body) {
        ParseMode::Js | ParseMode::Regex | ParseMode::JsonPath => {
            RuleEngine::eval_rule_on(rule_str, body, base_url, true)
        }
        _ => {
            let doc = html::parse_document(body);
            html::select_text_list(&doc, engine.strip_mode_prefix(rule_str))
        }
    };
    values
        .into_iter()
        .filter(|u| !u.trim().is_empty())
        .map(|u| resolve_url(base_url, u.trim()))
        .collect()
}

fn chapters_from_snapshots(
    items: Vec<Value>,
    base_url: &str,
    rule: &TocRule,
    ctx: &mut HashMap<String, String>,
    next_url_body: &str,
) -> (Vec<BookChapter>, Vec<String>) {
    let html = items
        .iter()
        .map(|item| element_snapshot_html(item).0)
        .collect::<Vec<_>>()
        .join("\n");
    let doc = html::parse_document(&html);
    let elements = html::document_top_elements(&doc);
    chapters_from_elements(elements, base_url, rule, ctx, next_url_body)
}

fn html_fragment_from_chain(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with('<') {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn parse_chapter_list_xpath(
    body: &str,
    base_url: &str,
    rule: &TocRule,
    list_rule: &str,
    ctx: &mut HashMap<String, String>,
) -> (Vec<BookChapter>, Vec<String>) {
    let package = match sxd_document::parser::parse(&html::html_to_xml(body)) {
        Ok(p) => p,
        Err(_) => return parse_chapter_list_html(body, base_url, rule, list_rule, ctx),
    };
    let document = package.as_document();
    let scope = select_xpath_scope(
        sxd_xpath::nodeset::Node::Root(document.root()),
        rule.init.as_deref(),
    );
    let items = xpath_select_nodes(scope, list_rule);

    let mut seen_urls = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let title = eval_field_xpath_with_ctx(
            rule.chapter_name.as_deref().unwrap_or(""),
            item,
            base_url,
            ctx,
        )
        .unwrap_or_default();
        let url = eval_field_xpath_with_ctx(
            rule.chapter_url.as_deref().unwrap_or(""),
            item,
            base_url,
            ctx,
        )
        .unwrap_or_default();
        let tag = eval_field_xpath_with_ctx(
            rule.update_time.as_deref().unwrap_or(""),
            item,
            base_url,
            ctx,
        );
        let is_volume =
            eval_field_xpath_with_ctx(rule.is_volume.as_deref().unwrap_or(""), item, base_url, ctx)
                .map(is_truthy)
                .unwrap_or(false);
        let is_vip =
            eval_field_xpath_with_ctx(rule.is_vip.as_deref().unwrap_or(""), item, base_url, ctx)
                .map(is_truthy)
                .unwrap_or(false);
        let is_pay =
            eval_field_xpath_with_ctx(rule.is_pay.as_deref().unwrap_or(""), item, base_url, ctx)
                .map(is_truthy)
                .unwrap_or(false);
        let url_abs = finalize_chapter_url(base_url, &url, &title, is_volume, out.len());
        if seen_urls.contains(&url_abs) {
            continue;
        }
        seen_urls.insert(url_abs.clone());
        out.push(BookChapter {
            title,
            url: url_abs,
            index: out.len() as i32,
            tag,
            is_vip,
            is_pay,
            is_volume,
        });
    }

    let next_urls = rule
        .next_toc_url
        .as_deref()
        .map(|xpath| xpath_eval_strings(scope, xpath))
        .unwrap_or_default()
        .into_iter()
        .filter(|u| !u.is_empty())
        .map(|u| resolve_url(base_url, &u))
        .collect();

    (out, next_urls)
}

fn parse_json_body(body: &str) -> Option<Value> {
    serde_json::from_str(body)
        .ok()
        .or_else(|| serde_json::from_str(body.trim_start_matches('\u{feff}')).ok())
}

const TOC_PARALLEL_MIN_ITEMS: usize = 120;

const TOC_PARALLEL_CHUNK: usize = 400;

fn toc_parallel_thread_limit() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .div_ceil(2)
        .clamp(1, 8)
}

fn toc_rule_has_js(rule: &TocRule) -> bool {
    [
        rule.chapter_name.as_deref(),
        rule.chapter_url.as_deref(),
        rule.update_time.as_deref(),
        rule.is_volume.as_deref(),
        rule.is_vip.as_deref(),
        rule.is_pay.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| {
        let trimmed = value.trim();
        trimmed.contains("@js:") || trimmed.contains("<js>") || trimmed.starts_with("js:")
    })
}

struct RawChapter {
    title: String,
    url: String,
    tag: Option<String>,
    is_volume: bool,
    is_vip: bool,
    is_pay: bool,
}

fn eval_chapter_fields(
    rule: &TocRule,
    item: &Value,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> RawChapter {
    let title = eval_field_json_with_ctx(
        rule.chapter_name.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    )
    .unwrap_or_default();
    let url = eval_field_json_with_ctx(
        rule.chapter_url.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    )
    .unwrap_or_default();
    let tag = eval_field_json_with_ctx(
        rule.update_time.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    );
    let is_volume =
        eval_field_json_with_ctx(rule.is_volume.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    let is_vip =
        eval_field_json_with_ctx(rule.is_vip.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    let is_pay =
        eval_field_json_with_ctx(rule.is_pay.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    RawChapter {
        title,
        url,
        tag,
        is_volume,
        is_vip,
        is_pay,
    }
}

fn eval_chapter_fields_parallel(
    rule: &TocRule,
    items: &[Value],
    base_url: &str,
) -> Vec<RawChapter> {
    let total = items.len();
    if total == 0 {
        return Vec::new();
    }
    let thread_context = crate::parser::js::JsThreadContext::capture();
    let limit = toc_parallel_thread_limit();
    let chunk = TOC_PARALLEL_CHUNK.min(total.div_ceil(limit).max(1));

    let chunks: Vec<&[Value]> = items.chunks(chunk).collect();

    let mut parts: Vec<Vec<RawChapter>> = Vec::with_capacity(chunks.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|slice| {
                let context = thread_context.clone();
                scope.spawn(move || {
                    context.replay(|| {
                        let mut ctx: HashMap<String, String> = HashMap::new();
                        slice
                            .iter()
                            .map(|item| eval_chapter_fields(rule, item, base_url, &mut ctx))
                            .collect::<Vec<_>>()
                    })
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(part) => parts.push(part),
                Err(_) => parts.push(Vec::new()),
            }
        }
    });

    parts.into_iter().flatten().collect()
}

fn parse_chapter_list_json(
    body: &str,
    base_url: &str,
    rule: &TocRule,
    list_rule: &str,
    ctx: &mut HashMap<String, String>,
) -> (Vec<BookChapter>, Vec<String>) {
    let v: Value = match parse_json_body(body) {
        Some(v) => v,
        None => return (vec![], vec![]),
    };
    let scope = select_json_scope(&v, rule.init.as_deref(), base_url, ctx);
    let items = jsonpath::jsonpath_query(&scope, list_rule);

    let raw_chapters: Vec<RawChapter> =
        if items.len() >= TOC_PARALLEL_MIN_ITEMS && toc_rule_has_js(rule) {
            eval_chapter_fields_parallel(rule, &items, base_url)
        } else {
            items
                .iter()
                .map(|item| eval_chapter_fields(rule, item, base_url, ctx))
                .collect()
        };

    let mut seen_urls = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(raw_chapters.len());
    for raw in raw_chapters {
        let url_abs =
            finalize_chapter_url(base_url, &raw.url, &raw.title, raw.is_volume, out.len());

        if seen_urls.contains(&url_abs) {
            continue;
        }
        seen_urls.insert(url_abs.clone());

        out.push(BookChapter {
            title: raw.title,
            url: url_abs,
            index: out.len() as i32,
            tag: raw.tag,
            is_vip: raw.is_vip,
            is_pay: raw.is_pay,
            is_volume: raw.is_volume,
        });
    }

    let next_urls: Vec<String> = rule
        .next_toc_url
        .as_ref()
        .map(|r| jsonpath::jsonpath_query(&scope, r))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .filter(|u| !u.is_empty())
        .map(|u| resolve_url(base_url, &u))
        .collect();

    (out, next_urls)
}

fn select_json_scope(
    v: &Value,
    init_rule: Option<&str>,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Value {
    let Some(init_rule) = init_rule.map(str::trim).filter(|s| !s.is_empty()) else {
        return v.clone();
    };

    if let Some(res) = try_put_get_json(init_rule, v, base_url, ctx) {
        let _ = res;
        return v.clone();
    }

    let interpolated = interpolate_json_templates(init_rule, v, base_url, ctx);
    let (pure_rule, _) = split_legado_regex(&interpolated);
    let (pure, _) = extract_js(&pure_rule);
    if pure.is_empty() {
        return v.clone();
    }

    jsonpath::jsonpath_query(v, pure)
        .into_iter()
        .next()
        .unwrap_or_else(|| v.clone())
}

fn pick_json_field_composed(v: &Value, rule: &str) -> Option<String> {
    let alternatives = split_json_rule(rule);
    if alternatives.len() <= 1 {
        return jsonpath::jsonpath_first_string(v, rule);
    }
    let mut values = Vec::new();
    for part in &alternatives {
        if let Some(found) = jsonpath::jsonpath_first_string(v, part.trim()) {
            if !found.is_empty() {
                values.push(found);
            }
        }
    }
    if values.is_empty() {
        return None;
    }
    let is_or = rule.contains("||");
    if is_or {
        values.into_iter().next()
    } else {
        Some(values.join("\n"))
    }
}

fn split_json_rule(rule: &str) -> Vec<&str> {
    let bytes = rule.as_bytes();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut parts = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'|' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'|' => {
                parts.push(&rule[start..i]);
                i += 2;
                start = i;
                continue;
            }
            b'&' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                parts.push(&rule[start..i]);
                i += 2;
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if parts.is_empty() {
        return vec![rule];
    }
    parts.push(&rule[start..]);
    parts
}

pub fn pick_json_field_for_test(v: &Value, rule: &str) -> Option<String> {
    pick_json_field(v, Some(rule))
}

pub fn resolve_url_for_test(base: &str, url: &str) -> String {
    resolve_url(base, url)
}

fn pick_json_field(v: &Value, rule: Option<&str>) -> Option<String> {
    let rule = rule?;
    if rule.trim_start().starts_with('$') {
        return pick_json_field_composed(v, rule);
    }
    if let Some(arr) = v.as_array() {
        if let Ok(idx) = rule.trim().parse::<usize>() {
            return arr.get(idx).and_then(jsonpath::value_to_string);
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(val) = obj.get(rule) {
            return jsonpath::value_to_string(val);
        }
        let looks_like_snapshot =
            obj.contains_key("attrs") && obj.contains_key("tag") && obj.contains_key("outerHtml");
        if looks_like_snapshot {
            if let Some(attr) = obj.get("attrs").and_then(|a| a.get(rule)) {
                return jsonpath::value_to_string(attr);
            }
            if rule.eq_ignore_ascii_case("text") || rule.eq_ignore_ascii_case("ownText") {
                if let Some(text) = obj.get(rule) {
                    return jsonpath::value_to_string(text);
                }
            }
        }
    }
    None
}

fn resolve_asset_url(base: &str, url: &str) -> String {
    resolve_url(base, crate::crawler::url_analyzer::split_url_options(url).0)
}

pub fn resolve_url(base: &str, url: &str) -> String {
    let base = normalize_source_url(base);
    let (url_only, options) = crate::crawler::url_analyzer::split_url_options(url);
    let url_only = normalize_source_url(url_only);
    let with_options = |resolved: String| match options {
        Some(opts) if !opts.trim().is_empty() => format!("{resolved},{}", opts.trim()),
        _ => resolved,
    };

    if url_only.is_empty() {
        return base.to_string();
    }
    if url_only.starts_with("http://")
        || url_only.starts_with("https://")
        || url_only.starts_with("data:")
    {
        return normalize_source_url(url);
    }
    if url_only.starts_with("//") {
        return with_options(format!("https:{}", url_only));
    }

    let mut base_url = match url::Url::parse(&base) {
        Ok(u) => u,
        Err(_) => return normalize_source_url(url),
    };
    base_url.set_fragment(None);

    match base_url.join(&url_only) {
        Ok(u) => with_options(u.to_string()),
        Err(_) => {
            let base = base.trim_end_matches('/');
            with_options(format!("{}/{}", base, url_only.trim_start_matches('/')))
        }
    }
}

fn interpolate_json_templates(
    rule: &str,
    v: &Value,
    base_url: &str,
    ctx: &HashMap<String, String>,
) -> String {
    let re = inline_js_lazy_re();
    re.replace_all(rule, |caps: &regex::Captures| {
        let expr = caps.get(1).map(|m| m.as_str().trim()).unwrap_or_default();
        if expr.is_empty() {
            return String::new();
        }

        if let Some(key) = expr
            .strip_prefix("@get:{")
            .and_then(|s| s.strip_suffix('}'))
        {
            return ctx.get(key.trim()).cloned().unwrap_or_default();
        }

        let trimmed_rule = expr.trim_start_matches('@');
        if trimmed_rule.len() != expr.len() {
            if let Some(val) = pick_json_field(v, Some(trimmed_rule)) {
                return val;
            }
            let json_text = serde_json::to_string(v).unwrap_or_default();
            let values = RuleEngine::eval_rule_on(trimmed_rule, &json_text, base_url, false);
            return values
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
        }

        if expr.starts_with('$') {
            return pick_json_field(v, Some(expr)).unwrap_or_default();
        }

        if let Some(val) = ctx.get(expr) {
            return val.clone();
        }

        if let Some(val) = pick_json_field(v, Some(expr)) {
            return val;
        }

        eval_js(
            expr,
            &serde_json::to_string(v).unwrap_or_default(),
            base_url,
        )
        .unwrap_or_default()
    })
    .into_owned()
}

fn interpolate_common_templates(
    rule: &str,
    input: &str,
    base_url: &str,
    ctx: &HashMap<String, String>,
) -> String {
    let get_re = get_template_re();
    let with_get = get_re.replace_all(rule, |caps: &regex::Captures| {
        let key = caps.get(1).map(|m| m.as_str().trim()).unwrap_or_default();
        ctx.get(key).cloned().unwrap_or_default()
    });

    let js_re = inline_js_lazy_re();
    js_re
        .replace_all(&with_get, |caps: &regex::Captures| {
            let expr = caps.get(1).map(|m| m.as_str().trim()).unwrap_or_default();
            if expr.is_empty() {
                return String::new();
            }
            let trimmed_rule = expr.trim_start_matches('@');
            if trimmed_rule.len() != expr.len() {
                let values = RuleEngine::eval_rule_on(trimmed_rule, input, base_url, false);
                return values
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or_default();
            }
            if let Some(val) = ctx.get(expr) {
                return val.clone();
            }
            if let Some(json_path) = expr.strip_prefix("$.") {
                if let Ok(v) = serde_json::from_str::<Value>(input) {
                    if let Some(val) =
                        jsonpath::jsonpath_first_string(&v, &format!("$.{json_path}"))
                    {
                        return val;
                    }
                }
                return String::new();
            }
            if expr.starts_with('$') {
                return String::new();
            }
            eval_js(expr, input, base_url).unwrap_or_default()
        })
        .into_owned()
}

fn element_snapshot(element: &scraper::ElementRef) -> Value {
    let mut attrs = serde_json::Map::new();
    for (name, value) in element.value().attrs() {
        attrs.insert(name.to_string(), Value::String(value.to_string()));
    }
    json!({
        "tag": element.value().name(),
        "text": html::extract_text(element, "text").unwrap_or_default(),
        "ownText": html::extract_text(element, "ownText").unwrap_or_default(),
        "innerHtml": element.inner_html(),
        "outerHtml": element.html(),
        "attrs": attrs,
        "parent": element.parent().and_then(scraper::ElementRef::wrap).map(parent_snapshot),
    })
}

fn parent_snapshot(element: scraper::ElementRef) -> Value {
    let mut attrs = serde_json::Map::new();
    for (name, value) in element.value().attrs() {
        attrs.insert(name.to_string(), Value::String(value.to_string()));
    }
    json!({
        "tag": element.value().name(),
        "text": html::extract_text(&element, "ownText").unwrap_or_default(),
        "ownText": html::extract_text(&element, "ownText").unwrap_or_default(),
        "innerHtml": "",
        "outerHtml": "",
        "attrs": attrs,
        "parent": Value::Null,
    })
}

fn snapshot_from_fragment(fragment: &str) -> Value {
    let fragment = fragment.trim();
    let doc = html::parse_document(fragment);
    if let Some(element) = html::document_top_elements(&doc).into_iter().next() {
        return element_snapshot(&element);
    }
    json!({
        "tag": "",
        "text": fragment,
        "ownText": fragment,
        "innerHtml": fragment,
        "outerHtml": fragment,
        "attrs": serde_json::Map::<String, Value>::new(),
    })
}

fn split_regex_rule(rule: &str) -> (&str, Option<&str>) {
    match rule.find("##") {
        Some(index) => (rule[..index].trim(), Some(&rule[index..])),
        None => (rule.trim(), None),
    }
}

fn regex_extract_first(text: &str, pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    let re = regex::Regex::new(pattern).ok()?;
    let caps = re.captures(text)?;
    Some(
        caps.get(1)
            .or_else(|| caps.get(0))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default(),
    )
}

fn regex_extract_all(text: &str, pattern: &str) -> Vec<String> {
    if pattern.is_empty() {
        return Vec::new();
    }
    let Ok(re) = regex::Regex::new(pattern) else {
        return Vec::new();
    };
    re.captures_iter(text)
        .map(|caps| {
            caps.get(1)
                .or_else(|| caps.get(0))
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        })
        .collect()
}

fn extract_js(rule: &str) -> (&str, Option<&str>) {
    if let Some(idx) = rule.find("<js>") {
        if let Some(end_idx) = rule.rfind("</js>") {
            if end_idx > idx {
                let pure = rule[..idx].trim();
                let js = &rule[idx + 4..end_idx];
                return (pure, Some(js));
            }
        }
    }
    if let Some(idx) = rule.find("@js:") {
        let pure = rule[..idx].trim();
        let js = &rule[idx + 4..];
        return (pure, Some(js));
    }
    if let Some(script) = rule.trim().strip_prefix("js:") {
        return ("", Some(script));
    }
    (rule, None)
}

#[derive(Debug, PartialEq)]
enum RuleSegment<'a> {
    Rule(&'a str),
    Script(&'a str),
}

fn has_trailing_script_segment(rule: &str) -> bool {
    let trimmed = rule.trim_start();
    if trimmed.starts_with("@js:") || trimmed.starts_with("js:") || trimmed.starts_with("<js>") {
        return false;
    }
    rule.contains("<js>") || rule.contains("@js:")
}

fn split_rule_segments(rule: &str) -> Vec<RuleSegment<'_>> {
    let mut segments = Vec::new();
    let mut rest = rule;
    loop {
        let js_open = rest.find("<js>");
        let at_js = rest.find("@js:");
        let (start, open_len, close) = match (js_open, at_js) {
            (Some(i), Some(j)) if j < i => (j, 4, None),
            (Some(i), _) => (i, 4, Some("</js>")),
            (None, Some(j)) => (j, 4, None),
            (None, None) => {
                if !rest.trim().is_empty() {
                    segments.push(RuleSegment::Rule(rest));
                }
                break;
            }
        };
        let head = &rest[..start];
        if !head.trim().is_empty() {
            segments.push(RuleSegment::Rule(head));
        }
        let after = &rest[start + open_len..];
        match close {
            Some(close) => match after.find(close) {
                Some(end) => {
                    segments.push(RuleSegment::Script(&after[..end]));
                    rest = &after[end + close.len()..];
                }
                None => {
                    segments.push(RuleSegment::Script(after));
                    break;
                }
            },
            None => {
                segments.push(RuleSegment::Script(after));
                break;
            }
        }
    }
    segments
}

enum RuleChainValue {
    Text(String),
    Elements(Vec<Value>),
}

fn eval_list_rule_chain(rule: &str, body: &str, base_url: &str) -> Option<String> {
    let segments = split_rule_segments(rule);
    if segments.is_empty() {
        return None;
    }
    let mut current = RuleChainValue::Text(body.to_string());
    for segment in segments {
        match segment {
            RuleSegment::Script(script) => {
                if script.trim().is_empty() {
                    continue;
                }
                let output = match &current {
                    RuleChainValue::Elements(items) => {
                        let mut bindings = HashMap::new();
                        bindings.insert(
                            "result".to_string(),
                            crate::parser::js::elements_binding(items),
                        );
                        eval_js_with_bindings(script, "", base_url, &bindings)
                    }
                    RuleChainValue::Text(text) => eval_js(script, text, base_url),
                };
                current = match output {
                    Ok(value) => RuleChainValue::Text(value),
                    Err(err) => {
                        push_js_log(format!("[列表 JS] {err}"));
                        return None;
                    }
                };
            }
            RuleSegment::Rule(selector) => {
                let selector = selector.trim();
                if selector.is_empty() {
                    continue;
                }
                let source_text = match &current {
                    RuleChainValue::Text(text) => text.clone(),
                    RuleChainValue::Elements(items) => items
                        .iter()
                        .map(|item| {
                            item.get("outerHtml")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string()
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                let doc = html::parse_document(&source_text);
                let elements = html::select_list(&doc, selector);
                if elements.is_empty() {
                    current = RuleChainValue::Text(source_text);
                    continue;
                }
                let snapshots = elements
                    .iter()
                    .map(element_snapshot_json)
                    .collect::<Vec<_>>();
                current = RuleChainValue::Elements(snapshots);
            }
        }
    }
    Some(match current {
        RuleChainValue::Text(text) => text,
        RuleChainValue::Elements(items) => items
            .iter()
            .map(|item| {
                item.get("outerHtml")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

#[doc(hidden)]
pub fn eval_rule_chain_for_test(rule: &str, body: &str, base_url: &str) -> Option<String> {
    eval_list_rule_chain(rule, body, base_url)
}

fn element_snapshot_json(el: &scraper::ElementRef) -> Value {
    element_snapshot(el)
}

fn eval_field_html(rule: &str, el: &scraper::ElementRef, base_url: &str) -> Option<String> {
    eval_field_html_with_ctx(rule, el, base_url, &mut HashMap::new())
}

fn eval_field_html_with_ctx(
    rule: &str,
    el: &scraper::ElementRef,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if rule.trim().is_empty() {
        return None;
    }

    let has_combo = split_top_level(rule, &["&&", "||", "%%"])
        .delimiter
        .is_some();
    if has_combo {
        let (rule_body, regex_rule) = split_legado_regex(rule);
        let combo = split_top_level(&rule_body, &["&&", "||", "%%"]);
        let Some(operator) = combo.delimiter.as_deref() else {
            return eval_field_html_single_with_ctx(rule, el, base_url, ctx);
        };
        let mut results: Vec<String> = Vec::new();
        let mut or_results: Vec<String> = Vec::new();
        for part in combo.parts {
            let part_value = eval_field_html_single_with_ctx(&part, el, base_url, ctx);
            match operator {
                "&&" => {
                    if let Some(v) = part_value {
                        if !v.is_empty() {
                            results.push(v);
                        }
                    }
                }
                "||" => {
                    or_results.push(part_value.unwrap_or_default());
                }
                "%%" => {
                    results.push(part_value.unwrap_or_default());
                }
                _ => {}
            }
        }
        let combined = match operator {
            "&&" if !results.is_empty() => Some(results.join("")),
            "||" => or_results.into_iter().find(|v| !v.is_empty()),
            "%%" if !results.is_empty() => Some(results.join("")),
            _ => None,
        };
        return combined.map(|text| match regex_rule {
            Some(reg) => apply_legado_regex(&text, reg),
            None => text,
        });
    }

    eval_field_html_single_with_ctx(rule, el, base_url, ctx)
}

fn eval_field_html_single_with_ctx(
    rule: &str,
    el: &scraper::ElementRef,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    let rule = rule.trim();
    if rule.is_empty() {
        return None;
    }
    let (stripped, puts) = split_inline_put_rules(rule);
    for (key, val_rule) in puts {
        let val = eval_field_html_with_ctx(&val_rule, el, base_url, ctx).unwrap_or_default();
        ctx.insert(key.clone(), val.clone());
        put_rule_variable(&key, &val, base_url);
    }
    let rule = stripped.as_str();
    if let Some(pure) = rule.strip_prefix("@css:") {
        return eval_field_html_with_ctx(pure, el, base_url, ctx);
    }
    if rule.starts_with("@xpath:") {
        return None;
    }
    if rule.starts_with("@json:") {
        return None;
    }

    if let Some(res) = try_put_get_html(rule, el, base_url, ctx) {
        return Some(res);
    }

    let input = el.html();
    let interpolated_rule = interpolate_common_templates(rule, &input, base_url, ctx);
    let had_templates = interpolated_rule != rule;
    let (pure_rule, regex_part) = split_legado_regex(&interpolated_rule);
    let (pure, js) = extract_js(&pure_rule);

    let mut text = if pure.is_empty() {
        el.html()
    } else {
        html::select_text_from_element(el, pure).unwrap_or_default()
    };
    if text.is_empty() && had_templates && !pure.is_empty() {
        text = pure.to_string();
    }

    if let Some(script) = js {
        if script_uses_element_api(script) {
            let snapshot = element_binding_from_ref(el);
            let bindings = HashMap::from([("result".to_string(), snapshot)]);
            if let Ok(res) = eval_js_with_bindings(script, &text, base_url, &bindings) {
                text = res;
            }
        } else {
            let scoped = format!(
                "try{{java.setContent({});}}catch(e){{}}\n{script}",
                serde_json::to_string(&el.html()).unwrap_or_else(|_| "\"\"".to_string())
            );
            if let Ok(res) = eval_js(&scoped, &text, base_url) {
                text = res;
            }
        }
    }

    if let Some(reg) = regex_part {
        text = apply_legado_regex(&text, reg);
    }

    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn eval_field_html_doc_with_ctx(
    rule: &str,
    doc: &scraper::Html,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    let rule = rule.trim();
    if rule.is_empty() {
        return None;
    }
    if let Some(pure) = rule.strip_prefix("@css:") {
        return eval_field_html_doc_with_ctx(pure, doc, base_url, ctx);
    }
    if let Some(pure) = rule.strip_prefix("@xpath:") {
        return html::select_xpath(&doc.html(), pure)
            .into_iter()
            .find(|value| !value.trim().is_empty());
    }

    if let Some(res) = try_put_get_html_doc(rule, doc, base_url, ctx) {
        return Some(res);
    }

    let interpolated_rule = interpolate_common_templates(rule, &doc.html(), base_url, ctx);
    let had_templates = interpolated_rule != rule;
    let (pure_rule, regex_part) = split_legado_regex(&interpolated_rule);
    if let Some(value) = eval_field_rule_chain(&pure_rule, &doc.html(), base_url) {
        return Some(match regex_part {
            Some(reg) => apply_legado_regex(&value, reg),
            None => value,
        });
    }
    let (pure, js) = extract_js(&pure_rule);
    let mut text = if pure.is_empty() {
        doc.html()
    } else {
        html::select_text(doc, pure).unwrap_or_default()
    };
    if text.is_empty() && had_templates && !pure.is_empty() {
        text = pure.to_string();
    }

    if let Some(script) = js {
        if let Ok(res) = eval_js(script, &text, base_url) {
            text = res;
        }
    }

    if let Some(reg) = regex_part {
        text = apply_legado_regex(&text, reg);
    }

    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn eval_field_rule_chain(rule: &str, input_html: &str, base_url: &str) -> Option<String> {
    let segments = split_rule_segments(rule);
    if segments.is_empty() {
        return None;
    }
    let script_index = segments
        .iter()
        .position(|segment| matches!(segment, RuleSegment::Script(_)))?;
    let last_rule_index = segments.iter().rposition(
        |segment| matches!(segment, RuleSegment::Rule(text) if !text.trim().is_empty()),
    )?;
    if last_rule_index <= script_index {
        return None;
    }

    let mut current = input_html.to_string();
    for (index, segment) in segments.iter().enumerate() {
        match segment {
            RuleSegment::Script(script) => {
                if script.trim().is_empty() {
                    continue;
                }
                current = match eval_js(script, &current, base_url) {
                    Ok(value) => value,
                    Err(err) => {
                        push_js_log(format!("[字段 JS] {err}"));
                        return None;
                    }
                };
            }
            RuleSegment::Rule(selector) => {
                let selector = selector.trim();
                if selector.is_empty() {
                    continue;
                }
                let doc = html::parse_document(&current);
                if index == last_rule_index {
                    current = html::select_all_text(&doc, selector).unwrap_or_default();
                } else {
                    let elements = html::select_list(&doc, selector);
                    if elements.is_empty() {
                        continue;
                    }
                    current = elements
                        .iter()
                        .map(|el| el.html())
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
    }

    if current.trim().is_empty() {
        None
    } else {
        Some(current)
    }
}

fn eval_field_json(rule: &str, v: &Value, base_url: &str) -> Option<String> {
    eval_field_json_with_ctx(rule, v, base_url, &mut HashMap::new())
}

fn eval_field_xpath(
    rule: &str,
    node: sxd_xpath::nodeset::Node<'_>,
    base_url: &str,
) -> Option<String> {
    eval_field_xpath_with_ctx(rule, node, base_url, &mut HashMap::new())
}

fn eval_field_xpath_with_ctx(
    rule: &str,
    node: sxd_xpath::nodeset::Node<'_>,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if rule.trim().is_empty() {
        return None;
    }
    if let Some(res) = try_put_get_xpath(rule, node, base_url, ctx) {
        return Some(res);
    }

    let combo = split_top_level(rule, &["&&", "||", "%%"]);
    if let Some(operator) = combo.delimiter.as_deref() {
        let parts = combo.parts;
        match operator {
            "&&" => {
                let mut joined = String::new();
                let mut any = false;
                for part in parts {
                    if let Some(v) = eval_field_xpath_with_ctx(&part, node, base_url, ctx) {
                        if !v.is_empty() {
                            joined.push_str(&v);
                            any = true;
                        }
                    }
                }
                return if any { Some(joined) } else { None };
            }
            "||" => {
                for part in parts {
                    if let Some(v) = eval_field_xpath_with_ctx(&part, node, base_url, ctx) {
                        if !v.is_empty() {
                            return Some(v);
                        }
                    }
                }
                return None;
            }
            "%%" => {
                let mut zipped = String::new();
                let mut any = false;
                for part in parts {
                    if let Some(v) = eval_field_xpath_with_ctx(&part, node, base_url, ctx) {
                        if !v.is_empty() {
                            zipped.push_str(&v);
                            any = true;
                        }
                    }
                }
                return if any { Some(zipped) } else { None };
            }
            _ => {}
        }
    }

    eval_field_xpath_single_with_ctx(rule, node, base_url, ctx)
}

fn eval_field_xpath_single_with_ctx(
    rule: &str,
    node: sxd_xpath::nodeset::Node<'_>,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if rule.trim().is_empty() {
        return None;
    }

    let (stripped, puts) = split_inline_put_rules(rule);
    for (key, val_rule) in puts {
        let val = eval_field_xpath_with_ctx(&val_rule, node, base_url, ctx).unwrap_or_default();
        ctx.insert(key.clone(), val.clone());
        put_rule_variable(&key, &val, base_url);
    }
    let rule = stripped.as_str();
    if rule.trim().is_empty() {
        return None;
    }
    let interpolated_rule = interpolate_common_templates(rule, &node.string_value(), base_url, ctx);
    let had_templates = interpolated_rule != rule;
    let (pure_rule, regex_part) = split_legado_regex(&interpolated_rule);
    let (pure, js) = extract_js(&pure_rule);
    let (xpath_part, extractor) = html::split_xpath_axis(pure);
    let xpath_str = xpath_part.trim();
    let mut text = if xpath_str.is_empty() {
        node.string_value()
    } else if let Some(ext) = extractor {
        xpath_select_nodes(node, xpath_str)
            .into_iter()
            .find_map(|n| html::node_extract(&n, ext))
            .unwrap_or_default()
    } else {
        xpath_eval_strings(node, xpath_str)
            .into_iter()
            .map(|value| value.trim().to_string())
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    };
    if text.is_empty() && had_templates && !pure.is_empty() {
        text = pure.to_string();
    }

    if let Some(script) = js {
        if let Ok(res) = eval_js(script, &text, base_url) {
            text = res;
        }
    }
    if let Some(reg) = regex_part {
        text = apply_legado_regex(&text, reg);
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn select_xpath_scope<'a>(
    node: sxd_xpath::nodeset::Node<'a>,
    init_rule: Option<&str>,
) -> sxd_xpath::nodeset::Node<'a> {
    let Some(init_rule) = init_rule.map(str::trim).filter(|s| !s.is_empty()) else {
        return node;
    };
    xpath_select_nodes(node, init_rule)
        .into_iter()
        .next()
        .unwrap_or(node)
}

fn relativize_xpath<'a>(
    node: sxd_xpath::nodeset::Node<'_>,
    xpath: &'a str,
) -> std::borrow::Cow<'a, str> {
    use sxd_xpath::nodeset::Node;
    if matches!(node, Node::Root(_)) || !xpath.starts_with('/') {
        return std::borrow::Cow::Borrowed(xpath);
    }
    std::borrow::Cow::Owned(format!(".{xpath}"))
}

fn xpath_select_nodes<'a>(
    node: sxd_xpath::nodeset::Node<'a>,
    xpath: &str,
) -> Vec<sxd_xpath::nodeset::Node<'a>> {
    let (path, _extractor) = html::split_xpath_axis(xpath);
    let raw = path.trim();
    if raw.is_empty() {
        return vec![];
    }
    let xpath = relativize_xpath(node, raw);
    let context = XPathContext::new();
    match XPathFactory::new().build(xpath.as_ref()) {
        Ok(Some(expr)) => match expr.evaluate(&context, node) {
            Ok(XPathValue::Nodeset(ns)) => ns.document_order(),
            _ => vec![],
        },
        _ => vec![],
    }
}

fn xpath_eval_strings(node: sxd_xpath::nodeset::Node<'_>, xpath: &str) -> Vec<String> {
    let (path, _extractor) = html::split_xpath_axis(xpath);
    let raw = path.trim();
    if raw.is_empty() {
        return vec![];
    }
    let xpath = relativize_xpath(node, raw);
    let context = XPathContext::new();
    match XPathFactory::new().build(xpath.as_ref()) {
        Ok(Some(expr)) => match expr.evaluate(&context, node) {
            Ok(XPathValue::Nodeset(ns)) => ns
                .document_order()
                .into_iter()
                .map(|n| n.string_value())
                .collect(),
            Ok(XPathValue::String(s)) => vec![s],
            Ok(XPathValue::Number(n)) => vec![n.to_string()],
            Ok(XPathValue::Boolean(b)) => vec![b.to_string()],
            Err(_) => vec![],
        },
        _ => vec![],
    }
}

fn eval_json_item_js(script: &str, item: &Value, base_url: &str) -> anyhow::Result<String> {
    let input = item_raw_string(item);
    let pipe_row = item
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string));
    if !item.is_object() && (!item.is_array() || pipe_row) {
        return eval_js(script, &input, base_url);
    }
    let binding = if is_element_snapshot(item) {
        crate::parser::js::element_binding(item)
    } else {
        item.clone()
    };
    let bindings = HashMap::from([("result".to_string(), binding)]);
    let script = if is_element_snapshot(item) {
        let scope = serde_json::to_string(&element_snapshot_html(item).0)
            .unwrap_or_else(|_| "\"\"".to_string());
        format!("try{{java.setContent({scope});}}catch(e){{}}\n{script}")
    } else {
        format!(
            "Object.defineProperty(globalThis.result, Symbol.toPrimitive, {{value: function () {{ return JSON.stringify(this); }}}});\n{script}"
        )
    };
    eval_js_with_bindings(&script, &input, base_url, &bindings)
}

fn script_uses_element_api(script: &str) -> bool {
    [
        "select(",
        ".html(",
        ".ownText(",
        ".attr(",
        ".attr (",
        ".hasAttr(",
        ".children(",
        ".parent(",
    ]
    .iter()
    .any(|needle| script.contains(needle))
}

fn element_binding_from_ref(el: &scraper::ElementRef) -> serde_json::Value {
    crate::parser::js::element_binding(&element_snapshot(el))
}

fn rule_needs_css_from_snapshot(rule: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    if rule.starts_with("<js>") || rule.starts_with("@js:") || rule.starts_with("js:") {
        return false;
    }
    if rule.starts_with("{{") {
        return true;
    }
    let bare = rule
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && rule
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    !bare
}

fn is_element_snapshot(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    object.contains_key("outerHtml") || object.contains_key("innerHtml")
}

fn snapshot_wrapper(tag: &str) -> (&'static str, &'static str, &'static str) {
    match tag.trim().to_ascii_lowercase().as_str() {
        "tr" => (
            "<table><tbody>",
            "</tbody></table>",
            "body > table > tbody > tr",
        ),
        "td" => (
            "<table><tbody><tr>",
            "</tr></tbody></table>",
            "body > table > tbody > tr > td",
        ),
        "th" => (
            "<table><tbody><tr>",
            "</tr></tbody></table>",
            "body > table > tbody > tr > th",
        ),
        "tbody" => ("<table>", "</table>", "body > table > tbody"),
        "thead" => ("<table>", "</table>", "body > table > thead"),
        "tfoot" => ("<table>", "</table>", "body > table > tfoot"),
        "caption" => ("<table>", "</table>", "body > table > caption"),
        "colgroup" => ("<table>", "</table>", "body > table > colgroup"),
        "col" => (
            "<table><colgroup>",
            "</colgroup></table>",
            "body > table > colgroup > col",
        ),
        "li" => ("<ul>", "</ul>", "body > ul > li"),
        "dt" => ("<dl>", "</dl>", "body > dl > dt"),
        "dd" => ("<dl>", "</dl>", "body > dl > dd"),
        "option" => ("<select>", "</select>", "body > select > option"),
        "optgroup" => ("<select>", "</select>", "body > select > optgroup"),
        "legend" => ("<fieldset>", "</fieldset>", "body > fieldset > legend"),
        _ => ("", "", "body > *"),
    }
}

fn element_snapshot_html(item: &Value) -> (String, &'static str) {
    let tag = item
        .get("tag")
        .and_then(Value::as_str)
        .filter(|tag| !tag.trim().is_empty())
        .unwrap_or("div");
    let (prefix, suffix, root_selector) = snapshot_wrapper(tag);
    let body = if let Some(outer) = item.get("outerHtml").and_then(Value::as_str) {
        if !outer.trim().is_empty() {
            outer.to_string()
        } else {
            let inner = item
                .get("innerHtml")
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!("<{tag}>{inner}</{tag}>")
        }
    } else {
        let inner = item
            .get("innerHtml")
            .and_then(Value::as_str)
            .unwrap_or_default();
        format!("<{tag}>{inner}</{tag}>")
    };
    (format!("{prefix}{body}{suffix}"), root_selector)
}

fn eval_field_json_with_ctx(
    rule: &str,
    v: &Value,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if is_element_snapshot(v) && rule_needs_css_from_snapshot(rule) {
        let (doc_html, root_selector) = element_snapshot_html(v);
        let doc = html::parse_document(&doc_html);
        let root_sel = scraper::Selector::parse(root_selector).ok()?;
        let root: Vec<_> = doc.select(&root_sel).collect();
        return match root.first() {
            Some(el) => eval_field_html_with_ctx(rule, el, base_url, &mut HashMap::new()),
            None => None,
        };
    }
    if let Some(res) = try_put_get_json(rule, v, base_url, ctx) {
        return Some(res);
    }
    let trimmed = rule.trim();
    if trimmed.starts_with("<js>") || trimmed.starts_with("@js:") || trimmed.starts_with("js:") {
        return eval_field_json_single_with_ctx(trimmed, v, base_url, ctx);
    }

    let combo = split_top_level(rule, &["&&", "||", "%%"]);
    if let Some(operator) = combo.delimiter.as_deref() {
        let parts = combo.parts;
        match operator {
            "&&" => {
                let mut joined = String::new();
                let mut any = false;
                for part in parts {
                    if let Some(v) = eval_field_json_with_ctx(&part, v, base_url, ctx) {
                        if !v.is_empty() {
                            joined.push_str(&v);
                            any = true;
                        }
                    }
                }
                return if any { Some(joined) } else { None };
            }
            "||" => {
                for part in parts {
                    if let Some(v) = eval_field_json_with_ctx(&part, v, base_url, ctx) {
                        if !v.is_empty() {
                            return Some(v);
                        }
                    }
                }
                return None;
            }
            "%%" => {
                let mut zipped = String::new();
                let mut any = false;
                for part in parts {
                    if let Some(v) = eval_field_json_with_ctx(&part, v, base_url, ctx) {
                        if !v.is_empty() {
                            zipped.push_str(&v);
                            any = true;
                        }
                    }
                }
                return if any { Some(zipped) } else { None };
            }
            _ => {}
        }
    }

    eval_field_json_single_with_ctx(rule, v, base_url, ctx)
}

fn eval_field_json_single_with_ctx(
    rule: &str,
    v: &Value,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    let (stripped, puts) = split_inline_put_rules(rule);
    for (key, val_rule) in puts {
        let val = eval_field_json_with_ctx(&val_rule, v, base_url, ctx).unwrap_or_default();
        ctx.insert(key.clone(), val.clone());
        put_rule_variable(&key, &val, base_url);
    }
    let rule = stripped.as_str();
    let interpolated_rule = interpolate_json_templates(rule, v, base_url, ctx);
    let had_templates = interpolated_rule != rule;
    let (pure_rule, regex_part) = split_legado_regex(&interpolated_rule);
    let (pure, js) = extract_js(&pure_rule);

    let mut text = if pure.is_empty() {
        "".to_string()
    } else if (pure.contains("{{") && pure.contains("}}"))
        || pure.contains('/')
        || pure.contains('?')
        || pure.contains('&')
        || pure.contains('=')
        || pure.contains(',')
    {
        pure.to_string()
    } else {
        pick_json_field(v, Some(pure)).unwrap_or_default()
    };
    if text.is_empty() && had_templates && !pure.is_empty() {
        text = pure.to_string();
    }

    if let Some(script) = js {
        let result = if pure.is_empty() {
            eval_json_item_js(script, v, base_url)
        } else {
            eval_js(script, &text, base_url)
        };
        if let Ok(res) = result {
            text = res;
        }
    }

    if let Some(reg) = regex_part {
        text = apply_legado_regex(&text, reg);
    }

    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn inline_put_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)@put:(\{[^}]+?\})").unwrap())
}

fn split_inline_put_rules(rule: &str) -> (String, Vec<(String, String)>) {
    if !rule.contains("@put:") {
        return (rule.to_string(), Vec::new());
    }
    let re = inline_put_re();
    let mut rest = String::with_capacity(rule.len());
    let mut puts = Vec::new();
    let mut last = 0usize;
    for captures in re.captures_iter(rule) {
        let Some(matched) = captures.get(0) else {
            continue;
        };
        rest.push_str(&rule[last..matched.start()]);
        last = matched.end();
        let Some(inner) = captures
            .get(1)
            .and_then(|g| g.as_str().strip_prefix('{'))
            .and_then(|s| s.strip_suffix('}'))
        else {
            continue;
        };
        let parsed = serde_json::from_str::<HashMap<String, String>>(&format!("{{{inner}}}"));
        if let Ok(map) = parsed {
            puts.extend(map);
        } else {
            for part in inner.split(',') {
                if let Some(idx) = part.find(':') {
                    let key = part[..idx].trim().trim_matches('"').to_string();
                    let val_rule = part[idx + 1..].trim().trim_matches('"').to_string();
                    puts.push((key, val_rule));
                }
            }
        }
    }
    rest.push_str(&rule[last..]);
    (rest, puts)
}

fn put_rule_variable(key: &str, val: &str, base_url: &str) {
    let script = format!(
        "java.put({}, {})",
        serde_json::json!(key),
        serde_json::json!(val)
    );
    let _ = eval_js(&script, "", base_url);
}

fn try_put_get_html(
    rule: &str,
    el: &scraper::ElementRef,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(content) = rule.strip_prefix("@put:") {
        if content.starts_with('{') && content.ends_with('}') {
            let inner = &content[1..content.len() - 1];
            for part in inner.split(',') {
                if let Some(idx) = part.find(':') {
                    let key = part[..idx].trim().trim_matches('"').to_string();
                    let val_rule = part[idx + 1..].trim().trim_matches('"');
                    let val =
                        eval_field_html_with_ctx(val_rule, el, base_url, ctx).unwrap_or_default();
                    ctx.insert(key.clone(), val.clone());
                    put_rule_variable(&key, &val, base_url);
                }
            }
        }
        return Some("".to_string());
    }
    if let Some(content) = rule.strip_prefix("@get:") {
        if content.starts_with('{') && content.ends_with('}') {
            let key = &content[1..content.len() - 1].trim();
            return ctx.get(*key).cloned();
        }
    }
    None
}

fn try_put_get_html_doc(
    rule: &str,
    doc: &scraper::Html,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(content) = rule.strip_prefix("@put:") {
        if content.starts_with('{') && content.ends_with('}') {
            let inner = &content[1..content.len() - 1];
            for part in inner.split(',') {
                if let Some(idx) = part.find(':') {
                    let key = part[..idx].trim().trim_matches('"').to_string();
                    let val_rule = part[idx + 1..].trim().trim_matches('"');
                    let val = eval_field_html_doc_with_ctx(val_rule, doc, base_url, ctx)
                        .unwrap_or_default();
                    ctx.insert(key.clone(), val.clone());
                    put_rule_variable(&key, &val, base_url);
                }
            }
        }
        return Some("".to_string());
    }
    if let Some(content) = rule.strip_prefix("@get:") {
        if content.starts_with('{') && content.ends_with('}') {
            let key = &content[1..content.len() - 1].trim();
            return ctx.get(*key).cloned();
        }
    }
    None
}

fn try_put_get_json(
    rule: &str,
    v: &Value,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(content) = rule.strip_prefix("@put:") {
        if content.starts_with('{') && content.ends_with('}') {
            let inner = &content[1..content.len() - 1];
            for part in inner.split(',') {
                if let Some(idx) = part.find(':') {
                    let key = part[..idx].trim().trim_matches('"').to_string();
                    let val_rule = part[idx + 1..].trim().trim_matches('"');
                    let val =
                        eval_field_json_with_ctx(val_rule, v, base_url, ctx).unwrap_or_default();
                    ctx.insert(key.clone(), val.clone());
                    put_rule_variable(&key, &val, base_url);
                }
            }
        }
        return Some("".to_string());
    }
    if let Some(content) = rule.strip_prefix("@get:") {
        if content.starts_with('{') && content.ends_with('}') {
            let key = &content[1..content.len() - 1].trim();
            return ctx.get(*key).cloned();
        }
    }
    None
}

fn try_put_get_xpath(
    rule: &str,
    node: sxd_xpath::nodeset::Node<'_>,
    base_url: &str,
    ctx: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(content) = rule.strip_prefix("@put:") {
        if content.starts_with('{') && content.ends_with('}') {
            let inner = &content[1..content.len() - 1];
            for part in inner.split(',') {
                if let Some(idx) = part.find(':') {
                    let key = part[..idx].trim().trim_matches('"').to_string();
                    let val_rule = part[idx + 1..].trim().trim_matches('"');
                    let val = eval_field_xpath_with_ctx(val_rule, node, base_url, ctx)
                        .unwrap_or_default();
                    ctx.insert(key.clone(), val.clone());
                    put_rule_variable(&key, &val, base_url);
                }
            }
        }
        return Some(String::new());
    }
    if let Some(content) = rule.strip_prefix("@get:") {
        if content.starts_with('{') && content.ends_with('}') {
            let key = &content[1..content.len() - 1].trim();
            return ctx.get(*key).cloned();
        }
    }
    None
}

fn split_legado_regex(rule: &str) -> (String, Option<&str>) {
    if let Some(idx) = rule.find("##") {
        let (pure, reg) = rule.split_at(idx);
        return (pure.trim().to_string(), Some(reg));
    }
    (rule.to_string(), None)
}

fn apply_legado_regex(text: &str, regex_part: &str) -> String {
    if regex_part.trim().is_empty() {
        return text.to_string();
    }

    let (regex_part, first_only) = match regex_part.strip_suffix("###") {
        Some(rest) => (rest, true),
        None => (regex_part, false),
    };

    let after = regex_part.strip_prefix("##").unwrap_or(regex_part);
    let mut segments = after.splitn(3, "##");
    let pattern = segments.next().unwrap_or_default();
    let replacement = segments.next().unwrap_or("");
    let first_only = first_only || segments.next().is_some();

    if pattern.is_empty() {
        return text.to_string();
    }

    if first_only {
        apply_regex_replace_first(text, pattern, replacement)
    } else {
        apply_regex_replace(text, pattern, replacement)
    }
}

fn apply_regex_replace_first(text: &str, pattern: &str, replacement: &str) -> String {
    let re = match regex::Regex::new(pattern) {
        Ok(r) => r,
        Err(error) => {
            // `##` with a third segment means "replace the first match only";
            // the JavaScript fallback is global, so it cannot stand in here.
            // Say so instead of pretending the rule matched nothing.
            crate::warning::push(format!(
                "the rule regex `{pattern}` is not supported by the Rust engine ({error}); a first-match-only rule needs Rust regex support, the text was left unchanged"
            ));
            return text.to_string();
        }
    };
    re.replace(text, replacement).to_string()
}

fn normalize_list_rule(rule: &str) -> (&str, bool) {
    let rule = rule.trim();
    if let Some(rest) = rule.strip_prefix('-') {
        return (rest.trim(), true);
    }
    if let Some(rest) = rule.strip_prefix('+') {
        return (rest.trim(), false);
    }
    (rule, false)
}

/// Legado dedups the parsed list with a `LinkedHashSet` before reversing it.
fn dedup_search_books(books: Vec<SearchBook>) -> Vec<SearchBook> {
    let mut seen = HashSet::new();
    books
        .into_iter()
        .filter(|book| seen.insert(book.clone()))
        .collect()
}

fn strip_mode_prefix(rule: &str) -> &str {
    let rule = rule.trim();
    if let Some(rest) = rule
        .strip_prefix("<js>")
        .and_then(|s| s.strip_suffix("</js>"))
    {
        return rest;
    }
    for prefix in [
        "@css:", "@CSS:", "@xpath:", "@XPath:", "@XPATH:", "@json:", "@Json:", "@JSON:", "@regex:",
        "@Regex:", "@js:", "js:",
    ] {
        if let Some(rest) = rule.strip_prefix(prefix) {
            return rest;
        }
    }
    rule
}

fn eval_leading_js_rule<'a>(
    rule: &'a str,
    body: &str,
    base_url: &str,
) -> anyhow::Result<(String, &'a str)> {
    let (script, remaining_rule) = split_leading_js_rule(rule);
    Ok((eval_js(script, body, base_url)?, remaining_rule))
}

fn split_leading_js_rule(rule: &str) -> (&str, &str) {
    let rule = rule.trim();
    if let Some(rest) = rule.strip_prefix("<js>") {
        if let Some((script, tail)) = rest.split_once("</js>") {
            return (script, tail.trim());
        }
    }
    (strip_mode_prefix(rule), "")
}

fn strip_js_rule(rule: &str) -> &str {
    let rule = rule.trim();
    if let Some(rest) = rule
        .strip_prefix("<js>")
        .and_then(|s| s.strip_suffix("</js>"))
    {
        return rest;
    }
    if let Some(rest) = rule.strip_prefix("@js:") {
        return rest;
    }
    if let Some(rest) = rule.strip_prefix("js:") {
        return rest;
    }
    rule
}

fn prepare_toc_body(body: &str, base_url: &str, rule: &TocRule) -> String {
    let Some(script) = rule
        .pre_update_js
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return body.to_string();
    };
    match eval_js(strip_js_rule(script), body, base_url) {
        Ok(result) if !result.trim().is_empty() => result,
        _ => body.to_string(),
    }
}

fn apply_toc_format_js(chapters: &mut [BookChapter], format_js: Option<&str>, base_url: &str) {
    let Some(script) = format_js.filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let script = strip_js_rule(script);
    for (index, chapter) in chapters.iter_mut().enumerate() {
        let mut bindings = HashMap::new();
        bindings.insert("index".to_string(), json!(index + 1));
        bindings.insert("title".to_string(), json!(chapter.title.clone()));
        bindings.insert(
            "chapter".to_string(),
            serde_json::to_value(&*chapter).unwrap_or_else(|_| json!({})),
        );
        if let Ok(result) = eval_js_with_bindings(script, &chapter.title, base_url, &bindings) {
            if !result.trim().is_empty() {
                chapter.title = result;
            }
        }
    }
}

fn item_raw_string(v: &Value) -> String {
    if let Some(arr) = v.as_array() {
        if arr.iter().all(|e| e.is_string()) {
            let joined = arr
                .iter()
                .filter_map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join("|");
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    match v {
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

fn parse_js_output_items(output: &str) -> Option<Vec<Value>> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return match value {
            Value::Array(items) => Some(
                items
                    .into_iter()
                    .map(|item| {
                        if let Value::String(raw) = &item {
                            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                                if parsed.is_object() || parsed.is_array() {
                                    return parsed;
                                }
                            }
                        }
                        item
                    })
                    .collect(),
            ),
            Value::Object(_) => Some(vec![value]),
            _ => None,
        };
    }
    let mut json_items: Vec<Value> = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.is_object() || v.is_array() {
                json_items.push(v);
            }
        }
    }
    if !json_items.is_empty() {
        return Some(json_items);
    }
    let mut items = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts = line
            .split('|')
            .map(|s| Value::String(s.trim().to_string()))
            .collect::<Vec<_>>();
        if parts.len() >= 2 {
            items.push(Value::Array(parts));
        }
    }
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn expand_toc_item(item: Value) -> Vec<Value> {
    fn push_array(value: Value, out: &mut Vec<Value>) -> bool {
        match value {
            Value::Array(items) => {
                if items.is_empty() {
                    return false;
                }
                out.extend(items);
                true
            }
            _ => false,
        }
    }

    if let Value::Array(items) = &item {
        if items.iter().all(Value::is_object) {
            return items.clone();
        }
        return vec![item];
    }
    let Value::Object(map) = &item else {
        return vec![item];
    };

    let mut best: Vec<Value> = Vec::new();
    for value in map.values() {
        let mut found = Vec::new();
        if push_array(value.clone(), &mut found) {
            if found.iter().all(Value::is_object) && found.len() > best.len() {
                best = found;
            }
            continue;
        }
        if let Value::Object(inner) = value {
            for inner_value in inner.values() {
                let mut nested = Vec::new();
                if push_array(inner_value.clone(), &mut nested)
                    && nested.iter().all(Value::is_object)
                    && nested.len() > best.len()
                {
                    best = nested;
                }
            }
        }
    }
    if best.is_empty() {
        vec![item]
    } else {
        best
    }
}

fn search_book_from_book(book: Book) -> Option<SearchBook> {
    if book.name.trim().is_empty() {
        return None;
    }
    Some(SearchBook {
        name: book.name,
        author: book.author,
        book_url: book.book_url,
        origin: book.origin,
        cover_url: book.cover_url,
        intro: book.intro,
        kind: book.kind,
        last_chapter: book.latest_chapter_title,
        update_time: book.update_time,
        word_count: book.word_count,
        book_source_urls: None,
    })
}

fn build_search_book_from_json(
    source: &BookSource,
    item: &Value,
    base_url: &str,
    rule: &SearchRule,
) -> Option<SearchBook> {
    let mut ctx = HashMap::new();
    let name =
        eval_field_json_with_ctx(rule.name.as_deref().unwrap_or(""), item, base_url, &mut ctx)
            .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    let author = eval_field_json_with_ctx(
        rule.author.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    )
    .unwrap_or_default();
    let book_url = eval_field_json_with_ctx(
        rule.book_url.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    )
    .unwrap_or_default();
    let cover_url = eval_field_json_with_ctx(
        rule.cover_url.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    )
    .map(|u| resolve_asset_url(base_url, &u));
    let intro = eval_field_json_with_ctx(
        rule.intro.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    );
    let kind =
        eval_field_json_with_ctx(rule.kind.as_deref().unwrap_or(""), item, base_url, &mut ctx);
    let last_chapter = eval_field_json_with_ctx(
        rule.last_chapter.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    );
    let update_time = eval_field_json_with_ctx(
        rule.update_time.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    );
    let word_count = eval_field_json_with_ctx(
        rule.word_count.as_deref().unwrap_or(""),
        item,
        base_url,
        &mut ctx,
    );
    Some(SearchBook {
        name,
        author,
        book_url: resolve_url(base_url, &book_url),
        origin: source.book_source_url.clone(),
        cover_url,
        intro,
        kind,
        last_chapter,
        update_time,
        word_count,
        book_source_urls: None,
    })
}

fn build_chapter_from_json(
    item: &Value,
    base_url: &str,
    rule: &TocRule,
    ctx: &mut HashMap<String, String>,
    index: usize,
) -> Option<BookChapter> {
    let title = eval_field_json_with_ctx(
        rule.chapter_name.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    )
    .unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let raw_url = eval_field_json_with_ctx(
        rule.chapter_url.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    )
    .unwrap_or_default();
    let tag = eval_field_json_with_ctx(
        rule.update_time.as_deref().unwrap_or(""),
        item,
        base_url,
        ctx,
    );
    let is_volume =
        eval_field_json_with_ctx(rule.is_volume.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    let is_vip =
        eval_field_json_with_ctx(rule.is_vip.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    let is_pay =
        eval_field_json_with_ctx(rule.is_pay.as_deref().unwrap_or(""), item, base_url, ctx)
            .map(is_truthy)
            .unwrap_or(false);
    Some(BookChapter {
        title: title.clone(),
        url: finalize_chapter_url(base_url, &raw_url, &title, is_volume, index),
        index: index as i32,
        tag,
        is_vip,
        is_pay,
        is_volume,
    })
}

fn capture_rule_value(rule: Option<&str>, captures: &regex::Captures<'_>) -> Option<String> {
    let rule = rule?.trim();
    if rule.is_empty() {
        return None;
    }
    let placeholder = placeholder_re();
    let replaced = placeholder.replace_all(rule, |cap: &regex::Captures| {
        let index = cap
            .get(1)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        if index == 0 {
            return cap
                .get(0)
                .map(|m| m.as_str())
                .unwrap_or_default()
                .to_string();
        }
        captures
            .get(index)
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| {
                cap.get(0)
                    .map(|m| m.as_str())
                    .unwrap_or_default()
                    .to_string()
            })
    });
    let (pure, regex_part) = split_legado_regex(&replaced);
    let mut output = pure;
    if let Some(regex_part) = regex_part {
        output = apply_legado_regex(&output, regex_part);
    }
    if output.is_empty() {
        None
    } else {
        Some(output)
    }
}

fn finalize_chapter_url(
    base_url: &str,
    raw_url: &str,
    title: &str,
    is_volume: bool,
    index: usize,
) -> String {
    if !raw_url.trim().is_empty() {
        return resolve_url(base_url, raw_url);
    }
    if is_volume {
        return format!("{}{}", title, index);
    }
    base_url.to_string()
}

fn is_truthy(value: String) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "0" | "false" | "null" | "none" | "no" | "off"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::book_source::BookSource;
    use crate::model::rule::{BookInfoRule, ContentRule, SearchRule, TocRule};

    #[test]
    fn test_empty_field_rule_yields_none_not_element_html() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "Test".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_explore: Some(SearchRule {
                book_list: Some("class.list@tag.li".to_string()),
                name: Some("class.name@tag.a@text".to_string()),
                kind: Some(String::new()),
                update_time: Some(String::new()),
                intro: Some("class.intro@text".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<html><body><div class="list"><ul><li><div class="name"><a href="/b/1.html">书名</a></div><div class="intro">简介</div></li></ul></div></body></html>"#;
        let books = engine.explore_books(&source, body, "https://source.example/rank.html");
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].name, "书名");
        assert_eq!(books[0].intro.as_deref(), Some("简介"));
        assert_eq!(books[0].kind, None, "空规则不能返回元素 HTML");
        assert_eq!(books[0].update_time, None, "空规则不能返回元素 HTML");
    }

    #[test]
    fn test_detect_mode() {
        let engine = RuleEngine::new().unwrap();

        assert_eq!(engine.detect_mode("@css:.test", ""), ParseMode::Css);
        assert_eq!(engine.detect_mode("@xpath://div", ""), ParseMode::XPath);
        assert_eq!(engine.detect_mode("$.data.list", ""), ParseMode::JsonPath);
        assert_eq!(engine.detect_mode("/html/body/div", ""), ParseMode::XPath);
        assert_eq!(engine.detect_mode(".class", ""), ParseMode::Css);
        assert_eq!(engine.detect_mode("js:return 1", ""), ParseMode::Js);
        assert_eq!(engine.detect_mode("<js>return 1</js>", ""), ParseMode::Js);
    }

    #[test]
    fn test_apply_legado_regex() {
        let text = "Hello World 123 456";

        let result = apply_legado_regex(text, "##\\d+##NUM");
        assert_eq!(result, "Hello World NUM NUM");

        let result = apply_legado_regex(text, "##\\d+##NUM###");
        assert_eq!(result, "Hello World NUM 456");
    }

    #[test]
    fn test_search_detail_fallback_uses_book_info_rules() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "Test".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(String::new()),
                ..Default::default()
            }),
            rule_book_info: Some(BookInfoRule {
                name: Some(".name@text".to_string()),
                author: Some(".author@text".to_string()),
                intro: Some(".intro@text".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"
            <div class="name">Fallback Book</div>
            <div class="author">Fallback Author</div>
            <div class="intro">Fallback Intro</div>
        "#;

        let results = engine.search_books(&source, body, "https://books.example/detail/1");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Fallback Book");
        assert_eq!(results[0].author, "Fallback Author");
        assert_eq!(results[0].intro.as_deref(), Some("Fallback Intro"));
    }

    #[test]
    fn test_search_books_regex_list() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "Regex".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(r#":<a href="([^"]+)">([^<]+)</a>"#.to_string()),
                name: Some("$2".to_string()),
                book_url: Some("$1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<a href="/book/1">One</a><a href="/book/2">Two</a>"#;

        let results = engine.search_books(&source, body, "https://books.example");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "One");
        assert_eq!(results[0].book_url, "https://books.example/book/1");
        assert_eq!(results[1].name, "Two");
    }

    #[test]
    fn test_search_books_js_json_list() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:JSON.stringify([{name:'Alpha',author:'Tester',bookUrl:'/alpha'}])"
                        .to_string(),
                ),
                name: Some("name".to_string()),
                author: Some("author".to_string()),
                book_url: Some("bookUrl".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://books.example");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Alpha");
        assert_eq!(results[0].author, "Tester");
        assert_eq!(results[0].book_url, "https://books.example/alpha");
    }

    #[test]
    fn test_search_books_js_pipe_kv() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS Pipe".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:['Alpha|Tester|/alpha','Beta|Writer|/beta','Gamma|Author|/gamma'].join('\\n')"
                        .to_string(),
                ),
                name: Some("0".to_string()),
                author: Some("1".to_string()),
                book_url: Some("2".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://books.example");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].name, "Alpha");
        assert_eq!(results[0].author, "Tester");
        assert_eq!(results[0].book_url, "https://books.example/alpha");
        assert_eq!(results[2].name, "Gamma");
    }

    #[test]
    fn test_search_books_js_java_get_content() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS GetContent".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:JSON.stringify([{name: 'Alpha', author: 'Tester', bookUrl: '/a', intro: java.getContent().slice(0, 10)}])"
                        .to_string(),
                ),
                name: Some("name".to_string()),
                author: Some("author".to_string()),
                book_url: Some("bookUrl".to_string()),
                intro: Some("intro".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "0123456789", "https://books.example");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Alpha");
        assert_eq!(results[0].intro.as_deref(), Some("0123456789"));
    }

    #[test]
    fn test_search_books_js_newline_json_with_js_field_rules() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS LineJSON".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:['{\"bName\":\"Alpha\",\"bAuth\":\"Tester\",\"bid\":\"1001\",\"imgUrl\":\"/c1.jpg\"}','{\"bName\":\"Beta\",\"bAuth\":\"Writer\",\"bid\":\"1002\",\"imgUrl\":\"/c2.jpg\"}'].join('\\n')"
                        .to_string(),
                ),
                name: Some("@js:result=JSON.parse(result).bName".to_string()),
                author: Some("@js:result=JSON.parse(result).bAuth".to_string()),
                book_url: Some("@js:result=JSON.parse(result).bid;result='https://m.example.com/book/'+result+'/'".to_string()),
                cover_url: Some("@js:var o=JSON.parse(result);result=o.imgUrl||o.cover||''".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://source.example");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "Alpha");
        assert_eq!(results[0].author, "Tester");
        assert_eq!(results[0].book_url, "https://m.example.com/book/1001/");
        assert_eq!(
            results[0].cover_url.as_deref(),
            Some("https://source.example/c1.jpg")
        );
        assert_eq!(results[1].name, "Beta");
        assert_eq!(results[1].book_url, "https://m.example.com/book/1002/");
    }

    #[test]
    fn test_chapter_list_js_and_format_js() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS TOC".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_toc: Some(TocRule {
                chapter_list: Some("js:JSON.stringify([{chapterName:'One',chapterUrl:'/1',isVip:'1'},{chapterName:'Two',chapterUrl:'/2',isPay:'true'}])".to_string()),
                chapter_name: Some("chapterName".to_string()),
                chapter_url: Some("chapterUrl".to_string()),
                is_vip: Some("isVip".to_string()),
                is_pay: Some("isPay".to_string()),
                format_js: Some("`${index}.${title}`".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let (chapters, next_urls) =
            engine.chapter_list(&source, "<html></html>", "https://books.example", None);
        assert!(next_urls.is_empty());
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "1.One");
        assert_eq!(chapters[0].url, "https://books.example/1");
        assert!(chapters[0].is_vip);
        assert_eq!(chapters[1].title, "2.Two");
        assert!(chapters[1].is_pay);
    }

    #[test]
    fn test_chapter_list_js_pipe_with_js_field_rules() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS TOC Pipe".to_string(),
            book_source_url: "https://m.example.com/book/1001/".to_string(),
            rule_toc: Some(TocRule {
                chapter_list: Some(
                    "js:['101|V|第一章 测试|2026-08-01','102|F|第二章 继续|2026-08-02'].join('\\n')"
                        .to_string(),
                ),
                chapter_name: Some("@js:result=result.split('|')[2]".to_string()),
                chapter_url: Some("@js:var bid=source.getKey().match(/\\d+/)[0];result='https://m.example.com/chapter/'+bid+'/'+result.split('|')[0]+'/'".to_string()),
                is_vip: Some("@js:result=result.split('|')[1].replace(/V/,'true').replace(/F/,'false')".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let (chapters, _) = engine.chapter_list(
            &source,
            "<html></html>",
            "https://m.example.com/book/1001/",
            Some("https://m.example.com/book/1001/"),
        );
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "第一章 测试");
        assert!(chapters[0].is_vip);
        assert_eq!(chapters[0].url, "https://m.example.com/chapter/1001/101/");
        assert_eq!(chapters[1].title, "第二章 继续");
        assert!(!chapters[1].is_vip);
    }

    #[test]
    fn test_java_crypto_and_encoding_api() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS Crypto".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:JSON.stringify([{name:java.md5Encode16('abc'),author:java.digestHex('abc','MD5'),bookUrl:'/a',intro:java.htmlFormat('a&amp;b'),kind:java.toNumChapter('第12章'),lastChapter:java.hexEncodeToString('hi'),updateTime:java.HMacHex('abc','SHA-256','key')}])"
                        .to_string(),
                ),
                name: Some("name".to_string()),
                author: Some("author".to_string()),
                book_url: Some("bookUrl".to_string()),
                intro: Some("intro".to_string()),
                kind: Some("kind".to_string()),
                last_chapter: Some("lastChapter".to_string()),
                update_time: Some("updateTime".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://books.example");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "3cd24fb0d6963f7d");
        assert_eq!(results[0].author, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(results[0].intro.as_deref(), Some("a&b"));
        assert_eq!(results[0].kind.as_deref(), Some("12"));
        assert_eq!(results[0].last_chapter.as_deref(), Some("6869"));
        let hmac = results[0].update_time.as_deref().unwrap_or("");
        assert_eq!(hmac.len(), 64);
        assert!(hmac.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_field_level_chain_and_or() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS Chain".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_search: Some(SearchRule {
                book_list: Some(
                    "js:JSON.stringify([{name:'A',author:'X',bookUrl:'/a',b:'B1',c:'C1',x:'',y:'Y1'}])"
                        .to_string(),
                ),
                name: Some("name&&author".to_string()),
                intro: Some("c||b".to_string()),
                kind: Some("x||y".to_string()),
                book_url: Some("bookUrl".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://books.example");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "AX");
        assert_eq!(results[0].intro.as_deref(), Some("C1"));
        assert_eq!(results[0].kind.as_deref(), Some("Y1"));
    }

    #[test]
    fn test_chapter_list_keeps_real_chapterlist_container() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "HTML TOC".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_toc: Some(TocRule {
                chapter_list: Some("#chapterlist a".to_string()),
                chapter_name: Some("@text".to_string()),
                chapter_url: Some("@href".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"
            <div id="chapterlist">
                <a href="/1">第一章</a>
                <a href="/2">第二章</a>
            </div>
        "#;

        let (chapters, next_urls) =
            engine.chapter_list(&source, body, "https://books.example", None);
        assert!(next_urls.is_empty());
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].url, "https://books.example/1");
        assert_eq!(chapters[1].url, "https://books.example/2");
    }

    #[test]
    fn test_search_books_js_uses_js_lib() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "JS Lib".to_string(),
            book_source_url: "https://source.example".to_string(),
            js_lib: Some("function buildName(v){ return v + '-lib'; }".to_string()),
            rule_search: Some(SearchRule {
                book_list: Some("js:JSON.stringify([{name:buildName('Alpha'),author:'Tester',bookUrl:'/alpha'}])".to_string()),
                name: Some("name".to_string()),
                author: Some("author".to_string()),
                book_url: Some("bookUrl".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let results = engine.search_books(&source, "<html></html>", "https://books.example");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Alpha-lib");
    }

    #[test]
    fn test_book_info_html_interpolates_get_template() {
        let source = BookSource {
            book_source_name: "Info".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_book_info: Some(BookInfoRule {
                init: Some("@put:{alias:.name@text}".to_string()),
                name: Some("Book-@get:{alias}".to_string()),
                author: Some(".author@text".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="name">Alias</div><div class="author">Tester</div>"#;
        let mut ctx = HashMap::new();
        let book = parse_book_info_html(
            &source,
            body,
            "https://books.example/detail/1",
            &source.rule_book_info.clone().unwrap(),
            "https://books.example/detail/1",
            &mut ctx,
        );
        assert_eq!(book.name, "Book-Alias");
        assert_eq!(book.author, "Tester");
    }

    #[test]
    fn test_content_rule_html_then_js_receives_html_in_js_lib() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "段评".to_string(),
            book_source_url: "https://source.example".to_string(),
            js_lib: Some(
                "function addComment(html){ return html.replace(/<\\/p>/g, ',{\"click\":\"showCommentPanel(1)\"}</p>'); }"
                    .to_string(),
            ),
            rule_content: Some(ContentRule {
                content: Some("class.con@html@js:addComment(result)".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>第一段</p><p>第二段</p></div>"#;

        let content = engine.content(
            &source,
            body,
            "https://source.example/1/2",
            Some("https://source.example/book/1"),
        );
        assert_eq!(
            content,
            r#"<div class="con"><p>第一段,{"click":"showCommentPanel(1)"}</p><p>第二段,{"click":"showCommentPanel(1)"}</p></div>"#
        );
    }

    #[test]
    fn test_content_rule_html_then_js_keeps_html() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "段评".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some("class.con@html@js:addComment(result)".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>第一段</p><p>第二段</p></div>"#;

        let content = engine.content(
            &source,
            body,
            "https://source.example/1/2",
            Some("https://source.example/book/1"),
        );
        assert_eq!(
            content,
            r#"<div class="con"><p>第一段</p><p>第二段</p></div>"#
        );
    }

    #[test]
    fn test_content_rule_regex_extracts() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "正则".to_string(),
            book_source_url: "https://regex.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some("@regex:正文：([^<]+)".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div>正文：这是内容</div>"#;

        let content = engine.content(&source, body, "https://regex.example/1", None);
        assert_eq!(content, "这是内容");
    }

    #[test]
    fn test_content_rule_empty_js_keeps_selector_result() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "空JS".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some("class.con@html@js:".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>正文</p></div>"#;

        let content = engine.content(&source, body, "https://source.example/1/2", None);
        assert_eq!(content, r#"<div class="con"><p>正文</p></div>"#);
    }

    #[test]
    fn test_content_rule_pure_js_failure_yields_empty() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "纯JS".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some("@js:pluginFnThatNeedsJsLib(result)".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>正文</p></div>"#;

        let content = engine.content(&source, body, "https://source.example/1/2", None);
        assert!(
            content.trim().is_empty(),
            "纯 JS 规则失败时应得到空内容(而不是整页 HTML), 实际: {content:?}"
        );
    }

    #[test]
    fn test_content_rule_keeps_extract_when_js_missing() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "退化".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some("class.con@html@js:throw new Error('boom')".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>正文</p></div>"#;

        let content = engine.content(&source, body, "https://source.example/1/2", None);
        assert_eq!(content, r#"<div class="con"><p>正文</p></div>"#);
    }

    #[test]
    fn test_content_rule_html_then_js_can_transform() {
        let engine = RuleEngine::new().unwrap();
        let source = BookSource {
            book_source_name: "插图标".to_string(),
            book_source_url: "https://source.example".to_string(),
            rule_content: Some(ContentRule {
                content: Some(
                    "class.con@html@js:result.replace('</p>', ',{\"click\":\"showCommentPanel(1)\"}</p>')"
                        .to_string(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = r#"<div class="con"><p>第一段</p></div>"#;

        let content = engine.content(&source, body, "https://source.example/1/2", None);
        assert_eq!(
            content,
            r#"<div class="con"><p>第一段,{"click":"showCommentPanel(1)"}</p></div>"#
        );
    }
    #[test]
    fn json_toc_tolerates_utf8_bom() {
        let body = "\u{feff}{\"code\":1,\"data\":[{\"name\":\"第一章\",\"path\":\"1.html\"},{\"name\":\"第二章\",\"path\":\"2.html\"}]}";
        let rule = TocRule {
            chapter_list: Some("$.data".to_string()),
            chapter_name: Some("$.name".to_string()),
            chapter_url: Some("{{$.path}}".to_string()),
            ..Default::default()
        };
        let mut ctx = HashMap::new();
        let (chapters, _) = parse_chapter_list_json(
            body,
            "https://example.test/book/",
            &rule,
            "$.data",
            &mut ctx,
        );
        assert_eq!(chapters.len(), 2, "带 BOM 的 JSON 也必须解析出章节");
        assert_eq!(chapters[0].title, "第一章");
    }

    #[test]
    fn json_toc_without_bom_still_parses() {
        let body = "{\"data\":[{\"name\":\"第一章\",\"path\":\"1.html\"}]}";
        let rule = TocRule {
            chapter_list: Some("$.data".to_string()),
            chapter_name: Some("$.name".to_string()),
            chapter_url: Some("{{$.path}}".to_string()),
            ..Default::default()
        };
        let mut ctx = HashMap::new();
        let (chapters, _) = parse_chapter_list_json(
            body,
            "https://example.test/book/",
            &rule,
            "$.data",
            &mut ctx,
        );
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].title, "第一章");
    }
    #[test]
    #[ignore]
    fn parallel_toc_matches_serial_on_real_1826_chapters() {
        let Ok(src_raw) = std::fs::read_to_string(r"E:\Desktop\reader\.tmp-issue22\src.json")
        else {
            eprintln!("skip: fixture missing");
            return;
        };
        let Ok(body) = std::fs::read_to_string(r"E:\Desktop\reader\.tmp-issue22\body.json") else {
            eprintln!("skip: fixture missing");
            return;
        };
        let body = body.trim_start_matches('\u{feff}').to_string();
        let source: BookSource = serde_json::from_str(&src_raw).expect("source");
        let toc = source.rule_toc.clone().unwrap_or_default();
        let base = "https://catalog.example.test/qu/241/57/ae/229.html";

        let v: Value = serde_json::from_str(&body).expect("json");
        let items = jsonpath::jsonpath_query(&v, "$.data");
        assert!(items.len() > 1000, "样本应是大目录, got {}", items.len());

        let serial = crate::parser::js::with_source(&source, || {
            let mut ctx = HashMap::new();
            items
                .iter()
                .map(|item| eval_chapter_fields(&toc, item, base, &mut ctx))
                .collect::<Vec<_>>()
        });

        let parallel = crate::parser::js::with_source(&source, || {
            eval_chapter_fields_parallel(&toc, &items, base)
        });

        assert_eq!(serial.len(), parallel.len(), "并发后章节数必须一致");
        for (index, (a, b)) in serial.iter().zip(parallel.iter()).enumerate() {
            assert_eq!(a.title, b.title, "第 {index} 章标题必须一致");
            assert_eq!(a.url, b.url, "第 {index} 章地址必须一致");
        }
        eprintln!("verified {} chapters identical", serial.len());
    }

    #[test]
    fn parallel_toc_keeps_source_context() {
        let source = BookSource {
            book_source_name: "并发上下文".to_string(),
            book_source_url: "https://s.example.test".to_string(),
            ..Default::default()
        };
        let items: Vec<Value> = (0..TOC_PARALLEL_MIN_ITEMS + 10)
            .map(|i| serde_json::json!({ "name": format!("第{i}章"), "path": format!("{i}.html") }))
            .collect();
        let rule = TocRule {
            chapter_name: Some("$.name".to_string()),
            chapter_url: Some("{{source.getKey().replace('//s','//c')}}/{{$.path}}".to_string()),
            ..Default::default()
        };

        let out = crate::parser::js::with_source(&source, || {
            eval_chapter_fields_parallel(&rule, &items, "https://s.example.test/book/")
        });

        assert_eq!(out.len(), items.len(), "并发不能丢章");
        assert_eq!(
            out[0].url, "https://c.example.test/0.html",
            "并发线程必须拿到书源上下文"
        );
        assert_eq!(out[0].title, "第0章");
    }
}
