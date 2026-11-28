use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HttpTts {
    #[serde(deserialize_with = "deserialize_id")]
    pub id: i64,
    pub name: String,
    pub url: String,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub header: Option<String>,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub concurrent_rate: Option<String>,
    #[serde(deserialize_with = "deserialize_i64_option")]
    pub synthesis_thread_count: Option<i64>,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub content_type: Option<String>,
    #[serde(deserialize_with = "deserialize_bool_option")]
    pub enabled_cookie_jar: Option<bool>,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub login_url: Option<String>,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub login_ui: Option<String>,
    #[serde(deserialize_with = "deserialize_string_option")]
    pub login_check_js: Option<String>,
    #[serde(deserialize_with = "deserialize_i64_option")]
    pub last_update_time: Option<i64>,
}

fn deserialize_id<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(value_to_i64(&Value::deserialize(deserializer)?).unwrap_or(0))
}

fn deserialize_i64_option<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => None,
        Some(value) => value_to_i64(&value),
    })
}

fn value_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|n| n as i64)),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() || text.eq_ignore_ascii_case("null") {
                None
            } else {
                text.parse::<i64>()
                    .ok()
                    .or_else(|| text.parse::<f64>().ok().map(|n| n as i64))
            }
        }
        _ => None,
    }
}

fn deserialize_string_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(value) => Some(value.to_string()),
    })
}

fn deserialize_bool_option<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(value),
        Some(Value::Number(number)) => Some(number.as_f64().is_some_and(|n| n != 0.0)),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "" | "null" => None,
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deserializes_real_legado_entry() {
        let raw = json!({
            "concurrentRate": "0",
            "contentType": "",
            "enabledCookieJar": false,
            "header": "",
            "id": 1652146476375i64,
            "lastUpdateTime": 1695006617414i64,
            "loginCheckJs": "",
            "loginUi": "",
            "loginUrl": "",
            "name": "示例引擎",
            "url": "https://example.test/tts?text={{speakText}}"
        });
        let tts: HttpTts = serde_json::from_value(raw).unwrap();
        assert_eq!(tts.id, 1652146476375);
        assert_eq!(tts.name, "示例引擎");
        assert_eq!(tts.url, "https://example.test/tts?text={{speakText}}");
        assert_eq!(tts.concurrent_rate.as_deref(), Some("0"));
        assert_eq!(tts.enabled_cookie_jar, Some(false));
        assert_eq!(tts.last_update_time, Some(1695006617414));
    }

    #[test]
    fn tolerates_missing_and_mis_typed_fields() {
        let tts: HttpTts = serde_json::from_value(json!({
            "id": "1660388912246",
            "name": "A 引擎",
            "url": "https://example.test/a",
            "header": { "User-Agent": "demo" },
            "enabledCookieJar": "false",
            "loginUi": ["input", "x"],
            "lastUpdateTime": "1695006617416",
            "unknownField": 1
        }))
        .unwrap();
        assert_eq!(tts.id, 1660388912246);
        assert_eq!(tts.enabled_cookie_jar, Some(false));
        assert_eq!(tts.last_update_time, Some(1695006617416));
        assert_eq!(tts.header.as_deref(), Some(r#"{"User-Agent":"demo"}"#));
        assert_eq!(tts.login_ui.as_deref(), Some(r#"["input","x"]"#));
        assert_eq!(tts.login_check_js, None);

        let minimal: HttpTts = serde_json::from_value(json!({"name": "x", "url": "y"})).unwrap();
        assert_eq!(minimal.id, 0);
        assert_eq!(minimal.header, None);
    }

    #[test]
    fn serializes_camel_case_fields() {
        let tts = HttpTts {
            id: 7,
            name: "n".to_string(),
            url: "u".to_string(),
            concurrent_rate: Some("0".to_string()),
            enabled_cookie_jar: Some(true),
            last_update_time: Some(1),
            ..HttpTts::default()
        };
        let value = serde_json::to_value(&tts).unwrap();
        for key in [
            "id",
            "name",
            "url",
            "concurrentRate",
            "synthesisThreadCount",
            "contentType",
            "enabledCookieJar",
            "header",
            "loginUrl",
            "loginUi",
            "loginCheckJs",
            "lastUpdateTime",
        ] {
            assert!(value.get(key).is_some(), "missing key {key}: {value}");
        }
    }
}
