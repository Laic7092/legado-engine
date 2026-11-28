use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReplaceRule {
    pub id: i64,
    pub name: String,
    pub group: Option<String>,
    pub pattern: String,
    pub replacement: String,
    pub scope: Option<String>,
    pub exclude_scope: Option<String>,
    #[serde(rename = "scopeTitle")]
    pub scope_title: bool,
    #[serde(rename = "scopeContent")]
    pub scope_content: bool,
    #[serde(rename = "isEnabled")]
    pub is_enabled: bool,
    #[serde(rename = "isRegex")]
    pub is_regex: bool,
    pub timeout_millisecond: i64,
    pub order: i32,
}

pub const DEFAULT_RULE_TIMEOUT_MS: i64 = 3000;

impl Default for ReplaceRule {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            group: None,
            pattern: String::new(),
            replacement: String::new(),
            scope: None,
            exclude_scope: None,
            scope_title: false,
            scope_content: true,
            is_enabled: true,
            is_regex: false,
            timeout_millisecond: DEFAULT_RULE_TIMEOUT_MS,
            order: 0,
        }
    }
}

impl ReplaceRule {
    pub fn valid_timeout_ms(&self) -> i64 {
        if self.timeout_millisecond <= 0 {
            DEFAULT_RULE_TIMEOUT_MS
        } else {
            self.timeout_millisecond
        }
    }
}
