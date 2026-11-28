use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use encoding_rs::Encoding;

use crate::cancel::{self, Canceller};
use crate::crawler::fetcher::{fetch_bytes_with_client, FetchResponse, RequestSpec};
use crate::crawler::http_client::HttpClient;
use crate::crawler::url_analyzer::analyze_url;
use crate::model::book::Book;
use crate::model::book_chapter::BookChapter;
use crate::model::book_source::BookSource;
use crate::model::rss::{RssArticle, RssSource};
use crate::model::search::SearchBook;
use crate::parser::js::with_source;
use crate::parser::rule_engine::RuleEngine;

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub storage_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub timeout_secs: Option<u64>,
    pub user_ns: Option<String>,
    pub direct: bool,
}

pub struct Engine {
    http: HttpClient,
    rt: tokio::runtime::Runtime,
    rules: RuleEngine,
    user_ns: String,
    direct: bool,
    cancel: Canceller,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RssPage {
    pub articles: Vec<RssArticle>,
    pub next_url: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Download {
    pub path: String,
    pub size: u64,
    pub content_type: Option<String>,
    pub charset: String,
    pub url: String,
}

impl Engine {
    pub fn new(config: Config) -> Result<Self> {
        let timeout = config
            .timeout_secs
            .unwrap_or(crate::crawler::http_client::DEFAULT_TIMEOUT_SECS)
            .max(1);
        let http = HttpClient::new(timeout, config.proxy.clone())?;
        let user_ns = config
            .user_ns
            .clone()
            .unwrap_or_else(|| "legado-engine".to_string());
        http.set_user_ns(&user_ns);
        if let Some(dir) = config.storage_dir.as_ref() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create storage dir {}", dir.display()))?;
            http.set_source_storage_dir(dir.clone());
            crate::parser::js::set_js_storage_dir(dir.clone());
        }
        crate::parser::js::set_js_http_client(http.clone());

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context("build the engine runtime")?;

        Ok(Self {
            http,
            rt,
            rules: RuleEngine::new()?,
            user_ns,
            direct: config.direct,
            cancel: Canceller::new(),
        })
    }

    pub fn canceller(&self) -> Canceller {
        self.cancel.clone()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    fn attach(&self) -> cancel::Scope {
        cancel::scope(self.cancel.token())
    }

    fn fetch(&self, source: &BookSource, spec: RequestSpec) -> Result<FetchResponse> {
        if spec.web_view {
            return Err(anyhow!(
                "this URL needs the platform's browser (webView): {}",
                spec.url
            ));
        }
        cancel::check()?;
        let context = self.context(source, spec.proxy.as_deref())?;
        let response = self
            .rt
            .block_on(context.session.request(
                &context.client,
                spec,
                source.concurrent_rate.as_deref(),
            ))
            .context("request the source")?;
        if response.status >= 400 {
            return Err(anyhow!(
                "the source answered {} for {}",
                response.status,
                response.url
            ));
        }
        Ok(response)
    }

    fn spec(&self, source: &BookSource, url: &str, key: &str, page: i32) -> Result<RequestSpec> {
        analyze_url(url, key, page, &source.book_source_url, source)
            .map_err(|error| anyhow!("{error}"))
    }

    pub fn search(&self, source: &BookSource, key: &str, page: i32) -> Result<Vec<SearchBook>> {
        let _cancel = self.attach();
        let url = source
            .search_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow!("this source has no searchUrl"))?;
        let spec = self.spec(source, url, key, page)?;
        let response = self.fetch(source, spec)?;
        Ok(self
            .rules
            .search_books(source, &response.body, &response.url))
    }

    pub fn explore_page(
        &self,
        source: &BookSource,
        url: &str,
        key: &str,
        page: i32,
    ) -> Result<Vec<SearchBook>> {
        let _cancel = self.attach();
        let spec = self.spec(source, url, key, page.max(1))?;
        let response = self.fetch(source, spec)?;
        Ok(self
            .rules
            .explore_books(source, &response.body, &response.url))
    }

    pub fn explore(&self, source: &BookSource, url: &str) -> Result<Vec<SearchBook>> {
        self.explore_page(source, url, "", 1)
    }

    pub fn info(&self, source: &BookSource, book_url: &str) -> Result<Book> {
        let _cancel = self.attach();
        let spec = self.spec(source, book_url, "", 1)?;
        let response = self.fetch(source, spec)?;
        let mut book = self
            .rules
            .book_info(source, &response.body, &response.url, book_url);
        if book.book_url.trim().is_empty() {
            book.book_url = book_url.to_string();
        }
        if book.origin.trim().is_empty() {
            book.origin = source.book_source_url.clone();
        }
        if book.origin_name.is_none() {
            book.origin_name = Some(source.book_source_name.clone());
        }
        Ok(book)
    }

    pub fn toc(&self, source: &BookSource, book: &Book) -> Result<Vec<BookChapter>> {
        let _cancel = self.attach();
        let mut next = book
            .toc_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(book.book_url.trim())
            .to_string();
        if next.is_empty() {
            return Err(anyhow!("the book has no tocUrl or bookUrl"));
        }
        let mut chapters: Vec<BookChapter> = Vec::new();
        let mut seen_pages: HashSet<String> = HashSet::new();
        let mut seen_urls: HashSet<String> = HashSet::new();
        while !next.is_empty() && seen_pages.len() < 40 {
            if !seen_pages.insert(next.clone()) {
                break;
            }
            let spec = self.spec(source, &next, "", 1)?;
            let response = self.fetch(source, spec)?;
            let (mut page, next_urls) = self.rules.chapter_list(
                source,
                &response.body,
                &response.url,
                Some(&book.book_url),
            );
            for chapter in page.drain(..) {
                if chapter.url.trim().is_empty() || !seen_urls.insert(chapter.url.clone()) {
                    continue;
                }
                chapters.push(chapter);
            }
            next = next_urls
                .into_iter()
                .map(|url| url.trim().to_string())
                .find(|url| !url.is_empty())
                .unwrap_or_default();
        }
        for (index, chapter) in chapters.iter_mut().enumerate() {
            chapter.index = index as i32;
        }
        if chapters.is_empty() {
            return Err(anyhow!("the toc rule found no chapters"));
        }
        Ok(chapters)
    }

    pub fn content(
        &self,
        source: &BookSource,
        book: &Book,
        chapter: &BookChapter,
    ) -> Result<String> {
        let _cancel = self.attach();
        let mut next = chapter.url.trim().to_string();
        if next.is_empty() {
            return Err(anyhow!("the chapter has no url"));
        }
        let mut parts: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        while !next.is_empty() && seen.len() < 10 {
            if !seen.insert(next.clone()) {
                break;
            }
            let spec = self.spec(source, &next, "", 1)?;
            let response = self.fetch(source, spec)?;
            let text =
                self.rules
                    .content(source, &response.body, &response.url, Some(&book.book_url));
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
            next = self
                .rules
                .next_content_url(source, &response.body, &response.url)
                .unwrap_or_default();
        }
        if parts.is_empty() {
            return Err(anyhow!("the content rule found no text"));
        }
        Ok(parts.join("\n"))
    }

    pub fn rss_articles(&self, source: &RssSource, sort_url: &str) -> Result<RssPage> {
        let _cancel = self.attach();
        let page_url = {
            let sort_url = sort_url.trim();
            if sort_url.is_empty() {
                source.home_url()
            } else {
                sort_url
            }
        };
        if page_url.is_empty() {
            return Err(anyhow!("this RSS source has no sourceUrl"));
        }
        let book_source = rss_book_source(source);
        let spec = self.spec(&book_source, page_url, "", 1)?;
        let response = self.fetch(&book_source, spec)?;
        let base = response.url.clone();
        let list_rule = source.rule_articles.as_deref().unwrap_or_default().trim();
        let single = source.single_url == Some(true) || list_rule.is_empty();

        let (articles, next_url) = with_source(&book_source, || {
            let articles: Vec<RssArticle> = if single {
                vec![rss_article(source, &response.body, &base, sort_url, 0)]
            } else {
                RuleEngine::eval_rule_elements(list_rule, &response.body)
                    .iter()
                    .enumerate()
                    .map(|(index, element)| {
                        rss_article(source, &element_body(element), &base, sort_url, index)
                    })
                    .collect()
            };
            let next = first_value(
                source.rule_next_page.as_deref().unwrap_or_default(),
                &response.body,
                &base,
            );
            let next_url = if next.is_empty() {
                String::new()
            } else {
                let next_url = crate::parser::rule_engine::resolve_url(&base, &next);
                if next_url == base {
                    String::new()
                } else {
                    next_url
                }
            };
            (articles, next_url)
        });

        if articles.is_empty() {
            return Err(anyhow!("the ruleArticles rule found no articles in {base}"));
        }
        Ok(RssPage { articles, next_url })
    }

    pub fn rss_content(&self, source: &RssSource, article: &RssArticle) -> Result<String> {
        let _cancel = self.attach();
        let rule = source.rule_content.as_deref().unwrap_or_default().trim();
        if rule.is_empty() {
            return Err(anyhow!("this RSS source has no ruleContent"));
        }
        let mut next = if article.link.trim().is_empty() {
            source.home_url().to_string()
        } else {
            article.link.trim().to_string()
        };
        if next.is_empty() {
            return Err(anyhow!("the article has no link"));
        }
        let book_source = rss_book_source(source);
        let next_rule = source.rule_next_page.as_deref().unwrap_or_default().trim();
        let mut parts: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        while !next.is_empty() && seen.len() < 10 {
            if !seen.insert(next.clone()) {
                break;
            }
            let spec = self.spec(&book_source, &next, "", 1)?;
            let response = self.fetch(&book_source, spec)?;
            let base = response.url.clone();
            let text = with_source(&book_source, || {
                RuleEngine::eval_rule_on(rule, &response.body, &base, false)
                    .into_iter()
                    .find(|value| !value.trim().is_empty())
                    .unwrap_or_default()
            });
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
            let next_page = with_source(&book_source, || {
                first_value(next_rule, &response.body, &base)
            });
            next = if next_page.is_empty() {
                String::new()
            } else {
                crate::parser::rule_engine::resolve_url(&base, &next_page)
            };
        }
        if parts.is_empty() {
            return Err(anyhow!("the ruleContent rule found no text"));
        }
        Ok(parts.join("\n"))
    }

    pub fn eval(
        &self,
        source: &BookSource,
        script: &str,
        input: &str,
        base_url: &str,
    ) -> Result<String> {
        let _cancel = self.attach();
        crate::parser::js::with_source(source, || {
            crate::parser::js::eval_js_with_bindings(
                script,
                input,
                base_url,
                &std::collections::HashMap::new(),
            )
        })
    }

    pub fn eval_rule(
        &self,
        source: &BookSource,
        rule: &str,
        body: &str,
        base_url: &str,
    ) -> Result<String> {
        let _cancel = self.attach();
        crate::parser::js::with_source(source, || {
            Ok(
                crate::parser::rule_engine::RuleEngine::eval_rule_on(rule, body, base_url, false)
                    .into_iter()
                    .find(|value| !value.trim().is_empty())
                    .unwrap_or_default(),
            )
        })
    }

    pub fn fetch_any(&self, url: &str) -> Result<(Vec<u8>, String, Option<String>)> {
        let _cancel = self.attach();
        let source = BookSource {
            book_source_url: "import".to_string(),
            ..Default::default()
        };
        let spec = RequestSpec {
            url: url.to_string(),
            ..Default::default()
        };
        let context = self.context(&source, None)?;
        let response = self
            .rt
            .block_on(fetch_bytes_with_client(&context.client, spec))
            .with_context(|| format!("download {url}"))?;
        if response.status >= 400 {
            return Err(anyhow!(
                "the server answered {} for {}",
                response.status,
                response.url
            ));
        }
        if response.raw_body.is_empty() {
            return Err(anyhow!("{} answered with an empty body", response.url));
        }
        Ok((response.raw_body, response.url, response.content_type))
    }

    pub fn import(&self, text: &str) -> Result<crate::import::Imported> {
        let text = text.trim();
        if text.is_empty() {
            return Err(anyhow!("the import text is empty"));
        }
        let Some(link) = crate::import::parse_share_text(text) else {
            return crate::import::import_text(text);
        };
        if !crate::import::is_remote(&link.src) {
            return crate::import::import_text(text);
        }
        let (bytes, url, content_type) = self.fetch_any(&link.src)?;
        let body = crate::import::decode_bytes(&bytes, content_type.as_deref())?;
        let mut imported = crate::import::split_sources(&body)?;
        imported.declared_kind = link.kind;
        imported.origin = crate::import::Origin::Url;
        imported.url = Some(url);
        Ok(imported)
    }

    pub fn fetch_bytes(&self, source: &BookSource, url: &str) -> Result<(Vec<u8>, String)> {
        let _cancel = self.attach();
        let spec = self.spec(source, url, "", 1)?;
        let response = self.fetch(source, spec)?;
        let body = if response.raw_body.is_empty() {
            response.body.into_bytes()
        } else {
            response.raw_body
        };
        Ok((body, response.url))
    }

    pub fn download(&self, source: &BookSource, url: &str, dest: &Path) -> Result<Download> {
        let _cancel = self.attach();
        let mut spec = self.spec(source, url, "", 1)?;
        spec.timeout = Some(std::time::Duration::from_secs(
            crate::crawler::http_client::DOWNLOAD_TIMEOUT_SECS,
        ));
        let context = self.context(source, spec.proxy.as_deref())?;
        let response = self
            .rt
            .block_on(context.session.request_raw(
                &context.client,
                spec,
                source.concurrent_rate.as_deref(),
            ))
            .context("download the source file")?;
        if response.status >= 400 {
            return Err(anyhow!(
                "the source answered {} for {}",
                response.status,
                response.url
            ));
        }
        let bytes = response.raw_body;
        if bytes.is_empty() {
            return Err(anyhow!(
                "the source sent an empty file for {}",
                response.url
            ));
        }
        cancel::check()?;
        let charset = detect_charset(&bytes, response.content_type.as_deref());
        if let Some(parent) = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        write_atomically(dest, &bytes)?;
        Ok(Download {
            path: dest.to_string_lossy().into_owned(),
            size: bytes.len() as u64,
            content_type: response.content_type,
            charset,
            url: response.url,
        })
    }

    pub fn cookie_header(&self, source: &BookSource, url: &str) -> Result<String> {
        let url = url::Url::parse(url).context("parse the cookie url")?;
        let context = self.context(source, None)?;
        Ok(context.session.cookies.get(&url))
    }

    pub fn set_cookie(&self, source: &BookSource, url: &str, cookie: &str) -> Result<()> {
        let url = url::Url::parse(url).context("parse the cookie url")?;
        let context = self.context(source, None)?;
        context.session.cookies.set(&url, cookie)
    }

    fn context(
        &self,
        source: &BookSource,
        proxy: Option<&str>,
    ) -> Result<crate::crawler::source_session::SourceHttpContext> {
        if self.direct {
            self.http
                .source_context_direct(&self.user_ns, &source.book_source_url)
        } else {
            self.http
                .source_context(&self.user_ns, &source.book_source_url, proxy)
        }
    }
}

fn rss_book_source(source: &RssSource) -> BookSource {
    BookSource {
        book_source_name: source.source_name.clone(),
        book_source_group: source.source_group.clone(),
        book_source_url: source.source_url.clone(),
        book_source_comment: source.source_comment.clone(),
        enabled: source.enabled,
        enabled_cookie_jar: source.enabled_cookie_jar,
        concurrent_rate: source.concurrent_rate.clone(),
        header: source.header.clone(),
        login_url: source.login_url.clone(),
        login_check_js: source.login_check_js.clone(),
        last_update_time: source.last_update_time,
        custom_order: source.custom_order,
        load_with_base_url: source.load_with_base_url,
        single_url: source.single_url,
        ..Default::default()
    }
}

fn element_body(value: &serde_json::Value) -> String {
    if let Some(html) = value.get("outerHtml").and_then(serde_json::Value::as_str) {
        return html.to_string();
    }
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn first_value(rule: &str, body: &str, base_url: &str) -> String {
    if rule.trim().is_empty() {
        return String::new();
    }
    RuleEngine::eval_rule_on(rule, body, base_url, false)
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn rss_article(
    source: &RssSource,
    body: &str,
    base_url: &str,
    sort: &str,
    order: usize,
) -> RssArticle {
    let field = |rule: Option<&str>| first_value(rule.unwrap_or_default(), body, base_url);
    let title = field(source.rule_title.as_deref());
    let link = {
        let raw = field(source.rule_link.as_deref());
        if raw.is_empty() {
            base_url.to_string()
        } else {
            crate::parser::rule_engine::resolve_url(base_url, &raw)
        }
    };
    let image = {
        let raw = field(source.rule_image.as_deref());
        if raw.is_empty() {
            None
        } else {
            Some(crate::parser::rule_engine::resolve_url(base_url, &raw))
        }
    };
    let text_or_none = |value: String| if value.is_empty() { None } else { Some(value) };
    RssArticle {
        origin: source.source_url.clone(),
        sort: sort.trim().to_string(),
        title,
        order: order as i64,
        link,
        pub_date: text_or_none(field(source.rule_pub_date.as_deref())),
        description: text_or_none(field(source.rule_description.as_deref())),
        content: None,
        image,
        read: None,
        variable: None,
    }
}

pub(crate) fn detect_charset(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some(label) = content_type.and_then(declared_charset) {
        if let Some(encoding) = Encoding::for_label(label.trim().as_bytes()) {
            return encoding.name().to_ascii_lowercase();
        }
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return "utf-8".to_string();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return "utf-16le".to_string();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return "utf-16be".to_string();
    }
    if std::str::from_utf8(bytes).is_ok() {
        return "utf-8".to_string();
    }
    "gb18030".to_string()
}

fn declared_charset(content_type: &str) -> Option<&str> {
    content_type.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim())
    })
}

fn write_atomically(dest: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = dest.as_os_str().to_os_string();
    temp.push(".part");
    let temp = PathBuf::from(temp);
    if let Err(error) = std::fs::write(&temp, bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(error).with_context(|| format!("write {}", temp.display()));
    }
    std::fs::rename(&temp, dest).with_context(|| {
        let _ = std::fs::remove_file(&temp);
        format!("move {} to {}", temp.display(), dest.display())
    })
}
