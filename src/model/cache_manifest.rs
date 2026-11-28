use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct CacheManifest {
    pub version: i32,
    pub book_url: String,
    pub name: String,
    pub author: String,
    pub origin: String,
    pub origin_name: Option<String>,
    pub total_chapter_num: i32,
    pub updated_at: i64,
    pub chapters: Vec<CacheChapterEntry>,
    pub failed: Vec<CacheFailedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct CacheChapterEntry {
    pub index: i32,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub is_volume: bool,
    #[serde(default)]
    pub cached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct CacheFailedEntry {
    pub index: i32,
    pub title: String,
    pub url: String,
    pub reason: String,
    pub attempts: i32,
    pub last_attempt_at: i64,
    #[serde(default)]
    pub overwrite_failed: bool,
}

impl CacheManifest {
    pub fn cached_count(&self) -> usize {
        self.chapters
            .iter()
            .filter(|chapter| !chapter.is_volume && chapter.cached)
            .count()
    }

    pub fn real_chapter_count(&self) -> usize {
        self.chapters
            .iter()
            .filter(|chapter| !chapter.is_volume)
            .count()
    }
}
