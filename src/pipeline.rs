use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
use crate::parser::js::{self, with_source};
use crate::parser::rule_engine::RuleEngine;
use crate::service::source_browser::{self, BrowserPage, WebViewResult};
use crate::service::webview_cookies::CookieRecord;
use crate::warning;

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
    js: js::JsEngine,
    /// Pages captured by the host WebView, keyed by the request URL. A retry
    /// after `browser_required` consumes the response instead of hitting the
    /// site again without the browser's cookies.
    rendered: Mutex<HashMap<String, FetchResponse>>,
}

/// Guards that keep a call bound to its engine; dropping it releases both.
pub struct Attached {
    _cancel: cancel::Scope,
    /// A host-bound token (`legado_cancel_scope_new`) for this thread, if any.
    _bound: Option<cancel::Scope>,
    _js: js::EngineScope,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RssPage {
    pub articles: Vec<RssArticle>,
    pub next_url: String,
}

/// One `toc` call, with the reason it may look short.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TocOutcome {
    pub chapters: Vec<BookChapter>,
    /// The page cap stopped us while the source still offered another page.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One `content` call: the text plus what the caller could not know.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentOutcome {
    pub text: String,
    /// `ruleContent.title` when the source declares one: the page's own name for
    /// the chapter, which is usually better than the toc label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Comic sources (`bookSourceType: 2`) deliver pages, not prose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// The next page the source pointed at, empty when the chapter ended.
    pub next_url: String,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Hard caps that keep a broken `nextUrl` rule from looping forever. Hitting
/// one is reported as `truncated` instead of silently dropping pages.
/// `(text, title, images, next_url, truncated)`.
type ContentPages = (String, Option<String>, Vec<String>, String, bool);

const MAX_TOC_PAGES: usize = 40;
const MAX_CONTENT_PAGES: usize = 10;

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
        }
        let js = js::JsEngine::new(http.clone(), config.storage_dir.clone(), config.direct);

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
            js,
            rendered: Mutex::new(HashMap::new()),
        })
    }

    pub fn canceller(&self) -> Canceller {
        self.cancel.clone()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Binds the call to this engine: its cancellation token and its JS state
    /// (HttpClient, storage dir, variables). Both guards live until the call
    /// returns, so concurrent calls on one engine cannot pick up another's.
    fn attach(&self) -> Attached {
        Attached {
            _cancel: cancel::scope(self.cancel.token()),
            _bound: cancel::bound_scope(),
            _js: js::scope(self.js.clone()),
        }
    }

    fn take_rendered(&self, url: &str) -> Option<FetchResponse> {
        self.rendered
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(url)
    }

    fn fetch(&self, source: &BookSource, spec: RequestSpec) -> Result<FetchResponse> {
        if let Some(cached) = self.take_rendered(&spec.url) {
            let response = self.login_check(source, cached);
            if source_browser::looks_like_challenge(&response) {
                source_browser::queue_for_spec(source, &spec, "challenge");
                return Err(source_browser::browser_required(
                    "the captured browser page is still a challenge",
                ));
            }
            if response.status >= 400 {
                return Err(http_status_error(&response));
            }
            return Ok(response);
        }
        if spec.web_view {
            source_browser::queue_for_spec(source, &spec, "webView");
            return Err(source_browser::browser_required(format!(
                "this URL needs the platform's browser (webView): {}",
                spec.url
            )));
        }
        cancel::check()?;
        let context = self.context(source, spec.proxy.as_deref())?;
        let response = self
            .rt
            .block_on(context.session.request(
                &context.client,
                spec.clone(),
                source.concurrent_rate.as_deref(),
            ))
            .context("request the source")?;
        // `loginCheckJs` must see 401/403 bodies too: sources rewrite a login
        // page or JSON envelope before status codes are judged.
        let response = self.login_check(source, response);
        if source_browser::looks_like_challenge(&response) {
            source_browser::queue_for_spec(source, &spec, "challenge");
            return Err(source_browser::browser_required(format!(
                "the site answered with an interactive challenge for {}",
                response.url
            )));
        }
        if response.status >= 400 {
            if source_browser::looks_like_login_page(&response) && source.login_url.is_some() {
                let login_url = source_browser::login_browser_url(source, &response.url);
                let mut login_spec = spec.clone();
                login_spec.url = login_url;
                login_spec.method = crate::crawler::fetcher::HttpMethod::GET;
                login_spec.body = None;
                source_browser::queue_for_spec(source, &login_spec, "login");
                return Err(source_browser::browser_required(format!(
                    "the source needs a login for {}",
                    response.url
                )));
            }
            if response.status == 401 {
                return Err(anyhow!(
                    "login required: the source answered 401 for {}",
                    response.url
                ));
            }
            return Err(http_status_error(&response));
        }
        Ok(response)
    }

    /// Legado runs `loginCheckJs` after every fetch: the script sees the
    /// response as `result` and may replace it (a 401 login page, a JSON
    /// envelope, a redirect target). Skipping it leaves sources that gate
    /// content behind a login silently empty.
    ///
    /// A script that throws is reported as a warning and the original response
    /// is kept: a half-written login script must not cost the caller content it
    /// could have had.
    fn login_check(&self, source: &BookSource, mut response: FetchResponse) -> FetchResponse {
        let Some(script) = source
            .login_check_js
            .as_deref()
            .map(str::trim)
            .filter(|script| !script.is_empty())
        else {
            return response;
        };
        let checked = match with_source(source, || js::login_check_response(script, &response)) {
            Ok(checked) => checked,
            Err(error) => {
                warning::push(format!(
                    "loginCheckJs failed, the response was kept: {error:#}"
                ));
                return response;
            }
        };
        let Some(checked) = checked else {
            return response;
        };
        if let Some(url) = checked.url.filter(|url| !url.trim().is_empty()) {
            response.url = url;
        }
        if let Some(status) = checked.status.filter(|status| *status >= 200) {
            response.status = status;
        }
        if checked.body != response.body {
            warning::push("loginCheckJs replaced the response body");
            response.body = checked.body;
            response.raw_body.clear();
        }
        response
    }

    fn spec(&self, source: &BookSource, url: &str, key: &str, page: i32) -> Result<RequestSpec> {
        // Keep the typed error: stringifying it here turned a cancellation and
        // every other classified failure into an opaque "internal error".
        analyze_url(url, key, page, &source.book_source_url, source).map_err(anyhow::Error::new)
    }

    pub fn search(&self, source: &BookSource, key: &str, page: i32) -> Result<Vec<SearchBook>> {
        let result = {
            let _attached = self.attach();
            ensure_supported(source)?;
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
        };
        browser_wrap(result)
    }

    pub fn explore_page(
        &self,
        source: &BookSource,
        url: &str,
        key: &str,
        page: i32,
    ) -> Result<Vec<SearchBook>> {
        let result = {
            let _attached = self.attach();
            ensure_supported(source)?;
            let spec = self.spec(source, url, key, page.max(1))?;
            let response = self.fetch(source, spec)?;
            Ok(self
                .rules
                .explore_books(source, &response.body, &response.url))
        };
        browser_wrap(result)
    }

    pub fn explore(&self, source: &BookSource, url: &str) -> Result<Vec<SearchBook>> {
        self.explore_page(source, url, "", 1)
    }

    pub fn info(&self, source: &BookSource, book_url: &str) -> Result<Book> {
        let result = {
            let _attached = self.attach();
            ensure_supported(source)?;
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
            book.source_type = Some(source.book_source_type.unwrap_or(0));
            Ok(book)
        };
        browser_wrap(result)
    }

    pub fn toc(&self, source: &BookSource, book: &Book) -> Result<Vec<BookChapter>> {
        Ok(self.toc_outcome(source, book)?.chapters)
    }

    /// Same as [`Engine::toc`], plus how many warnings and whether the page cap
    /// stopped us: a 40-page toc that really has 60 pages used to look complete.
    pub fn toc_outcome(&self, source: &BookSource, book: &Book) -> Result<TocOutcome> {
        let _attached = self.attach();
        let collected = warning::collect(|| self.toc_pages(source, book));
        for message in &collected.warnings {
            warning::push(message.clone());
        }
        let outcome = match collected.value {
            Ok((chapters, truncated)) => Ok(TocOutcome {
                chapters,
                truncated,
                warnings: collected.warnings,
            }),
            Err(error) => Err(error),
        };
        browser_wrap(outcome)
    }

    fn toc_pages(&self, source: &BookSource, book: &Book) -> Result<(Vec<BookChapter>, bool)> {
        ensure_supported(source)?;
        if source.book_source_type.unwrap_or(0) == 3 {
            return Err(anyhow!(
                "this is a file book source (bookSourceType 3): it has no toc, download its downloadUrls instead"
            ));
        }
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
        let mut truncated = false;
        while !next.is_empty() {
            if seen_pages.len() >= MAX_TOC_PAGES {
                truncated = true;
                warning::push(format!(
                    "the toc stopped after {MAX_TOC_PAGES} pages while the source still had another one"
                ));
                break;
            }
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
        Ok((chapters, truncated))
    }

    pub fn content(
        &self,
        source: &BookSource,
        book: &Book,
        chapter: &BookChapter,
    ) -> Result<String> {
        let outcome = self.content_outcome(source, book, chapter)?;
        if outcome.text.trim().is_empty() && !outcome.images.is_empty() {
            // Old hosts only understand text; hand them the pages they can load.
            return Ok(outcome.images.join("\n"));
        }
        Ok(outcome.text)
    }

    /// Same as [`Engine::content`], plus `nextUrl` and the warnings the caller
    /// could not see before: a 10-page content that stopped early, or a rule
    /// regex that had to run in JavaScript.
    pub fn content_outcome(
        &self,
        source: &BookSource,
        book: &Book,
        chapter: &BookChapter,
    ) -> Result<ContentOutcome> {
        let _attached = self.attach();
        let collected = warning::collect(|| self.content_pages(source, book, chapter));
        for message in &collected.warnings {
            warning::push(message.clone());
        }
        let outcome = match collected.value {
            Ok((text, title, images, next_url, truncated)) => Ok(ContentOutcome {
                text,
                title,
                images,
                next_url,
                truncated,
                warnings: collected.warnings,
            }),
            Err(error) => Err(error),
        };
        browser_wrap(outcome)
    }

    fn content_pages(
        &self,
        source: &BookSource,
        book: &Book,
        chapter: &BookChapter,
    ) -> Result<ContentPages> {
        ensure_supported(source)?;
        let comic = source.book_source_type.unwrap_or(0) == 2;
        let mut next = chapter.url.trim().to_string();
        if next.is_empty() {
            return Err(anyhow!("the chapter has no url"));
        }
        let mut parts: Vec<String> = Vec::new();
        let mut images: Vec<String> = Vec::new();
        let mut title: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        let mut truncated = false;
        let mut pending = String::new();
        while !next.is_empty() {
            if seen.len() >= MAX_CONTENT_PAGES {
                truncated = true;
                pending = next.clone();
                warning::push(format!(
                    "the content stopped after {MAX_CONTENT_PAGES} pages while the source still had another one"
                ));
                break;
            }
            if !seen.insert(next.clone()) {
                break;
            }
            let spec = self.spec(source, &next, "", 1)?;
            let response = self.fetch(source, spec)?;
            if title.is_none() {
                title = self
                    .rules
                    .content_title(source, &response.body, &response.url)
                    .filter(|title| !title.trim().is_empty());
            }
            if comic {
                for image in self
                    .rules
                    .content_images(source, &response.body, &response.url)
                {
                    if !images.iter().any(|existing| existing == &image) {
                        images.push(image);
                    }
                }
            } else {
                let text =
                    self.rules
                        .content(source, &response.body, &response.url, Some(&book.book_url));
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
            next = self
                .rules
                .next_content_url(source, &response.body, &response.url)
                .unwrap_or_default();
        }
        if parts.is_empty() && images.is_empty() {
            return Err(anyhow!("the content rule found neither text nor images"));
        }
        Ok((parts.join("\n"), title, images, pending, truncated))
    }

    pub fn rss_articles(&self, source: &RssSource, sort_url: &str) -> Result<RssPage> {
        let _attached = self.attach();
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
        // `singleUrl` means "this source has no category list", not "the page is
        // one article"; the article list is always parsed with `ruleArticles`.
        let single = list_rule.is_empty();

        let (articles, next_url) = with_source(&book_source, || {
            let mut fell_back = false;
            let articles: Vec<RssArticle> = if single {
                let article = rss_article(source, &response.body, &base, sort_url, 0);
                if article.title.trim().is_empty() {
                    fell_back = true;
                    vec![page_article(source, &response.body, &base, sort_url)]
                } else {
                    vec![article]
                }
            } else {
                let elements = RuleEngine::eval_rule_elements(list_rule, &response.body);
                if elements.is_empty() {
                    fell_back = true;
                    crate::warning::push(format!(
                        "the ruleArticles rule matched nothing in {base}; the page is returned as one article"
                    ));
                    vec![page_article(source, &response.body, &base, sort_url)]
                } else {
                    elements
                        .iter()
                        .enumerate()
                        .map(|(index, element)| {
                            rss_article(source, &element_body(element), &base, sort_url, index)
                        })
                        .collect()
                }
            };
            let next = if fell_back {
                String::new()
            } else {
                first_value(
                    source.rule_next_page.as_deref().unwrap_or_default(),
                    &response.body,
                    &base,
                )
            };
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
        let _attached = self.attach();
        let rule = source.rule_content.as_deref().unwrap_or_default().trim();
        // A page article already carries the text it was built from.
        if let Some(text) = article
            .content
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Ok(text.to_string());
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
        while !next.is_empty() {
            if seen.len() >= MAX_CONTENT_PAGES {
                crate::warning::push(format!(
                    "the article stopped after {MAX_CONTENT_PAGES} pages while the source still had another one"
                ));
                break;
            }
            if !seen.insert(next.clone()) {
                break;
            }
            let spec = self.spec(&book_source, &next, "", 1)?;
            let response = self.fetch(&book_source, spec)?;
            let base = response.url.clone();
            let text = if rule.is_empty() {
                String::new()
            } else {
                with_source(&book_source, || {
                    RuleEngine::eval_rule_on(rule, &response.body, &base, false)
                        .into_iter()
                        .find(|value| !value.trim().is_empty())
                        .unwrap_or_default()
                })
            };
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            } else {
                // The rule missed or the source has none: a browser would still
                // show the page, so return its visible text and stop here.
                let page = crate::parser::html::page_text(&response.body);
                let page = page.trim();
                if !page.is_empty() {
                    crate::warning::push(format!(
                        "the ruleContent rule found no text in {base}; the page itself is returned"
                    ));
                    parts.push(page.to_string());
                    break;
                }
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
        let result = {
            let _attached = self.attach();
            crate::parser::js::with_source(source, || {
                crate::parser::js::eval_js_with_bindings(
                    script,
                    input,
                    base_url,
                    &std::collections::HashMap::new(),
                )
            })
        };
        browser_wrap(result)
    }

    pub fn eval_rule(
        &self,
        source: &BookSource,
        rule: &str,
        body: &str,
        base_url: &str,
    ) -> Result<String> {
        let _attached = self.attach();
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
        let _attached = self.attach();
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
        let _attached = self.attach();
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
        let _attached = self.attach();
        let mut spec = self.spec(source, url, "", 1)?;
        spec.timeout = Some(std::time::Duration::from_secs(
            crate::crawler::http_client::DOWNLOAD_TIMEOUT_SECS,
        ));
        let context = self.context(source, spec.proxy.as_deref())?;
        if let Some(parent) = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let downloaded = self
            .rt
            .block_on(crate::crawler::fetcher::download(
                &context.client,
                spec,
                dest,
            ))
            .map_err(|error| anyhow!("download the source file: {error:#}"))?;
        cancel::check()?;
        let charset = detect_charset(&downloaded.head, downloaded.content_type.as_deref());
        Ok(Download {
            path: dest.to_string_lossy().into_owned(),
            size: downloaded.size,
            content_type: downloaded.content_type,
            charset,
            url: downloaded.url,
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

    pub fn cookies(&self, source: &BookSource) -> Result<Vec<CookieRecord>> {
        let context = self.context(source, None)?;
        Ok(context.session.cookies.snapshot())
    }

    pub fn clear_cookies(&self, source: &BookSource) -> Result<()> {
        let context = self.context(source, None)?;
        context.session.cookies.clear()
    }

    fn import_cookie_records(
        &self,
        source: &BookSource,
        request_url: &str,
        cookies: &[CookieRecord],
    ) -> Result<()> {
        if cookies.is_empty() {
            return Ok(());
        }
        let fallback_url = url::Url::parse(request_url)
            .with_context(|| format!("parse the cookie url {request_url}"))?;
        let context = self.context(source, None)?;
        for cookie in cookies {
            let name = cookie.name.trim();
            if name.is_empty() {
                continue;
            }
            let path = if cookie.path.trim().is_empty() {
                "/"
            } else {
                cookie.path.trim()
            };
            context.session.cookies.set_detailed(
                name,
                &cookie.value,
                cookie.domain.trim(),
                path,
                cookie.secure,
                cookie.http_only,
                &fallback_url,
            )?;
        }
        Ok(())
    }

    /// Consumes a page captured by the host WebView plus its cookies. The
    /// captured page is cached for the next retry of the same request URL.
    pub fn provide_webview(&self, source: &BookSource, result: WebViewResult) -> Result<()> {
        let _attached = self.attach();
        let request_url = result.request_url.trim();
        if request_url.is_empty() {
            return Err(anyhow!("webView result has no requestUrl"));
        }
        let final_url = result
            .final_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(request_url);
        self.import_cookie_records(source, final_url, &result.cookies)?;
        source_browser::mark_completed(
            &source.book_source_url,
            request_url,
            BrowserPage {
                url: final_url.to_string(),
                body: result.body.clone(),
            },
        );
        if !result.body.trim().is_empty() {
            let status = result.status.unwrap_or(200);
            let mut headers: Vec<(String, String)> = result
                .headers
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let has_content_type = headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
            if !has_content_type {
                headers.push((
                    "Content-Type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                ));
            }
            let response = FetchResponse {
                url: final_url.to_string(),
                status,
                body: result.body.clone(),
                raw_body: Vec::new(),
                content_type: Some("text/html; charset=utf-8".to_string()),
                headers,
                is_successful: (200..400).contains(&status),
            };
            let mut rendered = self
                .rendered
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            rendered.insert(request_url.to_string(), response.clone());
            if final_url != request_url {
                rendered.insert(final_url.to_string(), response);
            }
        }
        Ok(())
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

/// One image, fetched with the source's own headers, cookies and proxy.
#[derive(Debug, Clone)]
pub struct Image {
    pub url: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl Engine {
    /// Downloads an image the way the source expects: same headers, same cookie
    /// jar, same proxy, and a `Referer` the host can pass from the page it came
    /// from. Hosts cannot reproduce that on their own, so hotlink-protected
    /// covers and content images were simply broken.
    pub fn image(&self, source: &BookSource, url: &str, referer: Option<&str>) -> Result<Image> {
        let _attached = self.attach();
        let url = url.trim();
        if url.is_empty() {
            return Err(anyhow!("the image url is empty"));
        }
        let mut spec = self.spec(source, url, "", 1)?;
        if spec.web_view {
            return Err(anyhow!(
                "this image needs the platform's browser (webView): {url}"
            ));
        }
        spec.method = crate::crawler::fetcher::HttpMethod::GET;
        spec.body = None;
        spec.charset = None;
        if let Some(referer) = referer.map(str::trim).filter(|value| !value.is_empty()) {
            let has_referer = spec
                .headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("referer"));
            if !has_referer {
                spec.headers
                    .push(("Referer".to_string(), referer.to_string()));
            }
        }
        cancel::check()?;
        let context = self.context(source, spec.proxy.as_deref())?;
        let response = self
            .rt
            .block_on(context.session.request_raw(
                &context.client,
                spec,
                source.concurrent_rate.as_deref(),
            ))
            .map_err(|error| anyhow!("fetch the image: {error:#}"))?;
        if response.status >= 400 {
            return Err(anyhow!(
                "the source answered {} for {}",
                response.status,
                response.url
            ));
        }
        let bytes = if response.raw_body.is_empty() {
            response.body.into_bytes()
        } else {
            response.raw_body
        };
        if bytes.is_empty() {
            return Err(anyhow!("the image is empty: {}", response.url));
        }
        Ok(Image {
            url: response.url,
            content_type: response.content_type.unwrap_or_default(),
            bytes,
        })
    }

    /// `coverDecodeJs`: the script sees the cover URL as its input and returns
    /// the real one (decrypted, signed, or rewritten to a CDN). A broken script
    /// keeps the original URL instead of costing the host its cover.
    pub fn cover(&self, source: &BookSource, cover_url: &str) -> Result<String> {
        let _attached = self.attach();
        let cover_url = cover_url.trim();
        if cover_url.is_empty() {
            return Err(anyhow!("the cover url is empty"));
        }
        let Some(script) = source
            .cover_decode_js
            .as_deref()
            .map(str::trim)
            .filter(|script| !script.is_empty())
        else {
            return Ok(cover_url.to_string());
        };
        match self.eval(source, script, cover_url, &source.book_source_url) {
            Ok(decoded) if !decoded.trim().is_empty() => Ok(decoded.trim().to_string()),
            Ok(_) => Ok(cover_url.to_string()),
            Err(error) => {
                warning::push(format!(
                    "coverDecodeJs failed, keeping the raw url: {error:#}"
                ));
                Ok(cover_url.to_string())
            }
        }
    }
}

/// One HTTP request an HTTP TTS engine needs in order to speak a piece of text.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TtsRequest {
    pub url: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
}

impl Engine {
    /// Turns an `HttpTts` engine (`url` template or `@js:`) plus a chunk of text
    /// into the HTTP request that produces the audio. Playing it stays with the
    /// host, so the engine needs no audio stack.
    pub fn tts_request(
        &self,
        tts: &crate::model::http_tts::HttpTts,
        text: &str,
        speed: i64,
    ) -> Result<TtsRequest> {
        let _attached = self.attach();
        let rendered = crate::parser::http_tts_template::render_http_tts_request(tts, text, speed)
            .map_err(anyhow::Error::new)?;
        Ok(TtsRequest {
            url: rendered.url,
            method: rendered.method,
            headers: rendered.headers.into_iter().collect(),
            body: rendered.body,
            charset: rendered.charset,
        })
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
        fallback: false,
    }
}

/// One article that stands for the page itself, used when the source's rules
/// match nothing. The page text is carried in `content` so a host does not
/// have to fetch it again; a host with a WebView may open `link` instead.
fn page_article(source: &RssSource, body: &str, base_url: &str, sort: &str) -> RssArticle {
    let title = crate::parser::html::page_title(body)
        .filter(|title| !title.trim().is_empty())
        .or_else(|| {
            let name = source.source_name.trim();
            (!name.is_empty()).then(|| name.to_string())
        })
        .unwrap_or_else(|| base_url.to_string());
    let text = crate::parser::html::page_text(body);
    RssArticle {
        origin: source.source_url.clone(),
        sort: sort.trim().to_string(),
        title,
        order: 0,
        link: base_url.to_string(),
        pub_date: None,
        description: crate::parser::html::page_description(body),
        content: (!text.trim().is_empty()).then_some(text),
        image: None,
        read: None,
        variable: None,
        fallback: true,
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

/// Refuses audio/image sources instead of returning their (empty) text rules.
fn ensure_supported(source: &BookSource) -> Result<()> {
    match crate::model::book_source::source_support(source) {
        Ok(()) => Ok(()),
        Err(message) => Err(anyhow!(message)),
    }
}

fn browser_wrap<T>(result: Result<T>) -> Result<T> {
    if !crate::service::book_service::has_show_browser_request() {
        return result;
    }
    match result {
        Ok(_) => Err(source_browser::browser_required(
            "the source requested the host browser",
        )),
        Err(error) => {
            if error
                .downcast_ref::<source_browser::BrowserRequired>()
                .is_some()
            {
                Err(error)
            } else {
                Err(source_browser::browser_required(format!("{error:#}")))
            }
        }
    }
}

fn http_status_error(response: &FetchResponse) -> anyhow::Error {
    let snippet = response.body.trim();
    if snippet.is_empty() {
        anyhow!(
            "the source answered {} for {}",
            response.status,
            response.url
        )
    } else {
        anyhow!(
            "the source answered {} for {}: {}",
            response.status,
            response.url,
            snippet.chars().take(240).collect::<String>()
        )
    }
}
