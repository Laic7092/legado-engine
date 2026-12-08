use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::error::ApiError;
use super::storage::atomic_write;
use crate::model::book_source::{book_source_from_value, BookSource};
use crate::model::replace_rule::ReplaceRule;
use crate::model::rss::{rss_source_from_value, RssSource};

const FILE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    BookSource,
    RssSource,
    ReplaceRule,
}

impl SourceKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "book" | "books" | "booksource" | "book_source" => Some(Self::BookSource),
            "rss" | "rsssource" | "rss_source" | "feed" => Some(Self::RssSource),
            "replace" | "replacerule" | "replace_rule" | "purify" => Some(Self::ReplaceRule),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BookSource => "bookSource",
            Self::RssSource => "rssSource",
            Self::ReplaceRule => "replaceRule",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::BookSource => "bs",
            Self::RssSource => "rs",
            Self::ReplaceRule => "rr",
        }
    }
}

/// The registry entry a client references by id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSource {
    pub id: String,
    pub kind: SourceKind,
    pub name: String,
    pub url: String,
    pub source: Value,
    pub added_at: String,
    pub updated_at: String,
}

/// Public identity of a source, safe to put in every response.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub kind: SourceKind,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummary {
    pub id: String,
    pub kind: SourceKind,
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_type: Option<i32>,
    pub enabled: bool,
    pub has_js: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectedSource {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SourceKind>,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationReport {
    pub added: Vec<SourceSummary>,
    pub updated: Vec<SourceSummary>,
    pub rejected: Vec<RejectedSource>,
    pub total: usize,
}

#[derive(Debug, Clone)]
pub struct NewSource {
    pub kind: SourceKind,
    pub source: Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceFile {
    version: u32,
    sources: Vec<StoredSource>,
}

/// `sources.json`: the source collection this server exposes.
pub struct SourceStore {
    path: PathBuf,
    inner: RwLock<Vec<StoredSource>>,
}

impl SourceStore {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("sources.json");
        let sources = match std::fs::read(&path) {
            Ok(bytes) => {
                let file: SourceFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
                anyhow::ensure!(
                    file.version <= FILE_VERSION,
                    "{} uses version {}, this build understands {}",
                    path.display(),
                    file.version,
                    FILE_VERSION
                );
                let mut seen = HashSet::new();
                for entry in &file.sources {
                    anyhow::ensure!(
                        seen.insert(entry.id.clone()),
                        "{} has duplicate source id {}",
                        path.display(),
                        entry.id
                    );
                    validate(&entry.kind, &entry.source)
                        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
                }
                file.sources
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        };
        Ok(Self {
            path,
            inner: RwLock::new(sources),
        })
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn list(&self, kind: Option<SourceKind>, query: Option<&str>) -> Vec<SourceSummary> {
        let query = query
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(|query| query.to_ascii_lowercase());
        let entries = self.read();
        entries
            .iter()
            .filter(|entry| kind.is_none_or(|kind| entry.kind == kind))
            .filter(|entry| match &query {
                Some(query) => {
                    entry.name.to_ascii_lowercase().contains(query)
                        || entry.url.to_ascii_lowercase().contains(query)
                }
                None => true,
            })
            .map(summary_of)
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<StoredSource> {
        self.read().iter().find(|entry| entry.id == id).cloned()
    }

    pub fn find(&self, kind: SourceKind, url: &str) -> Option<StoredSource> {
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        self.read()
            .iter()
            .find(|entry| entry.kind == kind && entry.url == url)
            .cloned()
    }

    pub fn insert_many(&self, items: Vec<NewSource>, update: bool) -> Result<MutationReport> {
        let mut report = MutationReport::default();
        if items.is_empty() {
            report.total = self.len();
            return Ok(report);
        }
        let snapshot = self.read().clone();
        let mut changed = false;
        {
            let mut entries = self.write();
            for (index, item) in items.into_iter().enumerate() {
                let fields = match fields(&item.kind, &item.source) {
                    Ok(fields) => fields,
                    Err(error) => {
                        report.rejected.push(RejectedSource {
                            index,
                            kind: Some(item.kind),
                            error,
                        });
                        continue;
                    }
                };
                let id = source_id(item.kind, &fields.identity);
                let now = now();
                let existing = entries.iter().position(|entry| entry.id == id).or_else(|| {
                    entries.iter().position(|entry| {
                        entry.kind == item.kind
                            && identity_of(&entry.kind, &entry.source)
                                .is_some_and(|value| value == fields.identity)
                    })
                });
                match existing {
                    Some(position) if !update => {
                        report.rejected.push(RejectedSource {
                            index,
                            kind: Some(item.kind),
                            error: format!(
                                "{} already exists as {}",
                                fields.name, entries[position].id
                            ),
                        });
                    }
                    Some(position) => {
                        let entry = &mut entries[position];
                        entry.kind = item.kind;
                        entry.source = item.source;
                        entry.name = fields.name;
                        entry.url = fields.url;
                        entry.updated_at = now;
                        report.updated.push(summary_of(entry));
                        changed = true;
                    }
                    None => {
                        let entry = StoredSource {
                            id,
                            kind: item.kind,
                            name: fields.name,
                            url: fields.url,
                            source: item.source,
                            added_at: now.clone(),
                            updated_at: now,
                        };
                        report.added.push(summary_of(&entry));
                        entries.push(entry);
                        changed = true;
                    }
                }
            }
            report.total = entries.len();
            if changed {
                if let Err(error) = persist(&self.path, &entries) {
                    *entries = snapshot;
                    return Err(error);
                }
            }
        }
        Ok(report)
    }

    pub fn remove(&self, id: &str) -> Result<Option<SourceSummary>> {
        let snapshot = self.read().clone();
        let mut removed = None;
        {
            let mut entries = self.write();
            if let Some(position) = entries.iter().position(|entry| entry.id == id) {
                removed = Some(summary_of(&entries.remove(position)));
                if let Err(error) = persist(&self.path, &entries) {
                    *entries = snapshot;
                    return Err(error);
                }
            }
        }
        Ok(removed)
    }

    pub fn replace_rules(&self, ids: Option<&[String]>) -> Result<Vec<ReplaceRule>, ApiError> {
        let wanted: Option<HashSet<&str>> = ids.map(|ids| ids.iter().map(String::as_str).collect());
        let entries = self.read();
        let stored: HashSet<&str> = entries
            .iter()
            .filter(|entry| entry.kind == SourceKind::ReplaceRule)
            .map(|entry| entry.id.as_str())
            .collect();
        if let Some(ids) = ids {
            let missing: Vec<&str> = ids
                .iter()
                .map(String::as_str)
                .filter(|id| !stored.contains(id))
                .collect();
            if !missing.is_empty() {
                return Err(ApiError::not_found(format!(
                    "replace rule(s) not found: {}",
                    missing.join(", ")
                )));
            }
        }
        let mut rules = Vec::new();
        for entry in entries
            .iter()
            .filter(|entry| entry.kind == SourceKind::ReplaceRule)
        {
            if let Some(wanted) = &wanted {
                if !wanted.contains(entry.id.as_str()) {
                    continue;
                }
            }
            let rule: ReplaceRule =
                serde_json::from_value(entry.source.clone()).map_err(|error| {
                    ApiError::internal(format!(
                        "stored replace rule {} is invalid: {error}",
                        entry.id
                    ))
                })?;
            rules.push(rule);
        }
        Ok(rules)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<StoredSource>> {
        self.inner.read().unwrap_or_else(|error| error.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<StoredSource>> {
        self.inner
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }
}

fn persist(path: &Path, entries: &[StoredSource]) -> Result<()> {
    let file = SourceFile {
        version: FILE_VERSION,
        sources: entries.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file).context("serialize sources.json")?;
    atomic_write(path, &bytes, 0o600).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn summary_of(entry: &StoredSource) -> SourceSummary {
    let (group, source_type, enabled, has_js, order) = match fields(&entry.kind, &entry.source) {
        Ok(fields) => (
            fields.group,
            fields.source_type,
            fields.enabled,
            fields.has_js,
            fields.order,
        ),
        Err(_) => (String::new(), None, true, false, None),
    };
    SourceSummary {
        id: entry.id.clone(),
        kind: entry.kind,
        name: entry.name.clone(),
        url: entry.url.clone(),
        group,
        source_type,
        enabled,
        has_js,
        order,
        updated_at: entry.updated_at.clone(),
    }
}

struct Fields {
    name: String,
    url: String,
    group: String,
    source_type: Option<i32>,
    enabled: bool,
    has_js: bool,
    order: Option<i32>,
    identity: String,
}

fn fields(kind: &SourceKind, value: &Value) -> Result<Fields, String> {
    match kind {
        SourceKind::BookSource => {
            let source = book_source_from_value(value.clone())
                .map_err(|error| format!("invalid book source: {error}"))?;
            let url = source.book_source_url.trim().to_string();
            if url.is_empty() {
                return Err("bookSourceUrl is empty".to_string());
            }
            let name = if source.book_source_name.trim().is_empty() {
                url.clone()
            } else {
                source.book_source_name.clone()
            };
            let has_js = source
                .js_lib
                .as_deref()
                .is_some_and(|script| !script.trim().is_empty())
                || serde_json::to_string(&source)
                    .map(|json| {
                        let json = json.to_ascii_lowercase();
                        json.contains("@js:") || json.contains("<js>")
                    })
                    .unwrap_or(false);
            Ok(Fields {
                name,
                url: url.clone(),
                group: source.book_source_group.clone().unwrap_or_default(),
                source_type: source.book_source_type,
                enabled: source.enabled != Some(false),
                has_js,
                order: source.custom_order,
                identity: url,
            })
        }
        SourceKind::RssSource => {
            let source = rss_source_from_value(value.clone())
                .map_err(|error| format!("invalid RSS source: {error}"))?;
            let url = source.source_url.trim().to_string();
            if url.is_empty() {
                return Err("sourceUrl is empty".to_string());
            }
            let name = if source.source_name.trim().is_empty() {
                url.clone()
            } else {
                source.source_name.clone()
            };
            Ok(Fields {
                name,
                url: url.clone(),
                group: source.source_group.clone().unwrap_or_default(),
                source_type: None,
                enabled: source.is_enabled(),
                has_js: source
                    .rule_articles
                    .as_deref()
                    .is_some_and(|rule| rule.contains("@js:")),
                order: source.custom_order,
                identity: url,
            })
        }
        SourceKind::ReplaceRule => {
            let rule: ReplaceRule = serde_json::from_value(value.clone())
                .map_err(|error| format!("invalid replace rule: {error}"))?;
            let name = if rule.name.trim().is_empty() {
                rule.pattern.clone()
            } else {
                rule.name.clone()
            };
            Ok(Fields {
                name,
                url: String::new(),
                group: rule.group.clone().unwrap_or_default(),
                source_type: None,
                enabled: rule.is_enabled,
                has_js: rule.replacement.contains("@js:"),
                order: Some(rule.order),
                identity: format!("{}\u{1}{}", rule.name, rule.pattern),
            })
        }
    }
}

fn identity_of(kind: &SourceKind, value: &Value) -> Option<String> {
    fields(kind, value).ok().map(|fields| fields.identity)
}

fn source_id(kind: SourceKind, identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(identity.as_bytes());
    let digest = hasher.finalize();
    format!("{}_{}", kind.prefix(), hex::encode(&digest[..8]))
}

fn validate(kind: &SourceKind, value: &Value) -> Result<(), String> {
    fields(kind, value).map(|_| ())
}

pub fn detect_kind(value: &Value) -> Option<SourceKind> {
    let object = value.as_object()?;
    if object.contains_key("bookSourceUrl") || object.contains_key("bookSourceName") {
        return Some(SourceKind::BookSource);
    }
    if object.contains_key("sourceUrl") || object.contains_key("sourceName") {
        return Some(SourceKind::RssSource);
    }
    if object.contains_key("pattern") && object.contains_key("replacement") {
        return Some(SourceKind::ReplaceRule);
    }
    None
}

pub fn parse_book(value: &Value) -> Result<BookSource, ApiError> {
    book_source_from_value(value.clone())
        .map_err(|error| ApiError::bad_request(format!("invalid book source: {error}")))
}

pub fn parse_rss(value: &Value) -> Result<RssSource, ApiError> {
    rss_source_from_value(value.clone())
        .map_err(|error| ApiError::bad_request(format!("invalid RSS source: {error}")))
}

pub fn meta_of(
    kind: SourceKind,
    value: &Value,
    id: Option<String>,
) -> Result<SourceMeta, ApiError> {
    let fields = fields(&kind, value)
        .map_err(|error| ApiError::bad_request(format!("invalid {}: {error}", kind.as_str())))?;
    Ok(SourceMeta {
        id,
        kind,
        name: fields.name,
        url: fields.url,
    })
}

pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
