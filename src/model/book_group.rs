use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookGroup {
    #[serde(default)]
    pub group_id: i64,
    pub group_name: String,
    #[serde(default)]
    pub order_no: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub book_sort: Option<i32>,
}
