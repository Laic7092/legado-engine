use serde_json::Value;

fn normalize_rule(rule: &str) -> String {
    if rule.starts_with('$') || rule.starts_with('[') {
        return rule.to_string();
    }
    if let Some(rest) = rule.strip_prefix('.') {
        if rest.starts_with('[') {
            return format!("$..{rest}");
        }
        return format!("$.{rest}");
    }
    format!("$.{rule}")
}

pub fn jsonpath_query(value: &Value, rule: &str) -> Vec<Value> {
    if let Some(rendered) = render_embedded_paths(value, rule) {
        return vec![Value::String(rendered)];
    }
    let owned = normalize_rule(rule);
    let rule = owned.as_str();
    if let Some(result) = eval_function(value, rule) {
        return result;
    }
    if let Some(result) = eval_regex_filter(value, rule) {
        return result;
    }
    match jsonpath_lib::select(value, rule) {
        Ok(res) => {
            let mut out = Vec::new();
            for item in res {
                match item {
                    Value::Array(items) => out.extend(items.iter().cloned()),
                    other => out.push(other.clone()),
                }
            }
            out
        }
        Err(error) => {
            // A rule this engine cannot read used to look like "the source has
            // no data". Say so instead.
            crate::warning::push(format!(
                "JSONPath {rule:?} is not understood by this engine: {error}"
            ));
            Vec::new()
        }
    }
}

/// Jayway-style aggregate suffixes (`$.list.length()`, `.min()`, …). The Rust
/// JSONPath library has no functions, but sources use these to ask "is there
/// any data" and "the biggest id".
fn eval_function(value: &Value, rule: &str) -> Option<Vec<Value>> {
    let index = rule.rfind('.')?;
    let (prefix, function) = (&rule[..index], &rule[index + 1..]);
    let function = function.strip_suffix("()")?;
    let numbers = || -> Option<Vec<f64>> {
        let items = jsonpath_query(value, prefix);
        let numbers: Vec<f64> = items.iter().filter_map(value_to_number).collect();
        if numbers.is_empty() || numbers.len() != items.len() {
            None
        } else {
            Some(numbers)
        }
    };
    match function {
        "length" | "size" | "count" => {
            let items = jsonpath_query(value, prefix);
            // Jayway answers "how long is this string" for a string path and
            // "how many items" for an array path.
            if function == "length"
                && !items.is_empty()
                && items.iter().all(|item| item.is_string())
            {
                return Some(
                    items
                        .iter()
                        .map(|item| Value::from(item.as_str().unwrap_or_default().chars().count()))
                        .collect(),
                );
            }
            Some(vec![Value::from(items.len())])
        }
        "min" | "max" | "sum" | "avg" => {
            let Some(numbers) = numbers() else {
                return Some(Vec::new());
            };
            let total: f64 = numbers.iter().sum();
            let result = match function {
                "min" => numbers.iter().copied().fold(f64::INFINITY, f64::min),
                "max" => numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                "sum" => total,
                _ => total / numbers.len() as f64,
            };
            Some(vec![number_value(result)])
        }
        "first" => jsonpath_query(value, prefix)
            .into_iter()
            .next()
            .map(|v| vec![v]),
        "last" => jsonpath_query(value, prefix)
            .into_iter()
            .last()
            .map(|v| vec![v]),
        _ => None,
    }
}

fn value_to_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn number_value(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// `$.list[?(@.name =~ /pattern/flags)]` and its `!~` negation. `jsonpath_lib`
/// has no regex support, and Legado's Jayway JsonPath does, so Chinese sources
/// use it to match titles.
fn eval_regex_filter(value: &Value, rule: &str) -> Option<Vec<Value>> {
    let filter = regex_filter_re().captures(rule)?;
    let prefix = filter
        .name("prefix")
        .map(|m| m.as_str())
        .unwrap_or_default();
    let key = filter.name("key")?.as_str();
    let negate = filter.name("op")?.as_str() == "!~";
    let pattern = filter.name("pattern")?.as_str();
    let flags = filter.name("flags").map(|m| m.as_str()).unwrap_or_default();
    let rest = filter.name("rest").map(|m| m.as_str()).unwrap_or_default();

    let pattern = if flags.contains('i') {
        format!("(?i){pattern}")
    } else {
        pattern.to_string()
    };
    let Ok(regex) = regex::Regex::new(&pattern) else {
        crate::warning::push(format!(
            "JSONPath {rule:?} has a regex this engine cannot compile: {pattern}"
        ));
        return Some(Vec::new());
    };

    let base = if prefix.trim().is_empty() {
        vec![value.clone()]
    } else {
        jsonpath_query(value, prefix)
    };
    let mut out = Vec::new();
    for item in base {
        let candidate = item
            .get(key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if regex.is_match(&candidate) != negate {
            if rest.is_empty() {
                out.push(item);
            } else {
                out.extend(jsonpath_query(&item, &format!("${rest}")));
            }
        }
    }
    Some(out)
}

fn regex_filter_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?P<prefix>.*?)\[\?\(\s*@\.(?P<key>[A-Za-z0-9_.]+)\s*(?P<op>=~|!~)\s*/(?P<pattern>(?:[^/\\]|\\.)*)/(?P<flags>[a-z]*)\s*\)\](?P<rest>.*)$",
        )
        .unwrap()
    })
}

pub fn jsonpath_first_string(value: &Value, rule: &str) -> Option<String> {
    if let Some(rendered) = render_embedded_paths(value, rule) {
        return Some(rendered);
    }
    let res = jsonpath_query(value, rule);
    res.first().and_then(value_to_string)
}

pub fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(value_to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Value::Object(_) => Some(v.to_string()),
    }
}

fn render_embedded_paths(value: &Value, rule: &str) -> Option<String> {
    if !rule.contains("{$") {
        return None;
    }
    let re = regex::Regex::new(r"\{\s*(\$[^}]+)\}").unwrap();
    let mut replaced_any = false;
    let rendered = re
        .replace_all(rule, |captures: &regex::Captures| {
            replaced_any = true;
            let path = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
            resolve_inner_path(value, path)
        })
        .into_owned();
    if replaced_any {
        Some(rendered)
    } else {
        Some(String::new())
    }
}

fn resolve_inner_path(value: &Value, path: &str) -> String {
    if path.contains("||") {
        for part in path.split("||") {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some(found) = jsonpath_first_string(value, part) {
                if !found.is_empty() {
                    return found;
                }
            }
        }
        return String::new();
    }
    if path.contains("&&") {
        let joined = path
            .split("&&")
            .filter_map(|part| {
                let part = part.trim();
                if part.is_empty() {
                    None
                } else {
                    jsonpath_first_string(value, part).filter(|s| !s.is_empty())
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        return joined;
    }
    jsonpath_first_string(value, path).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strings(values: Vec<Value>) -> Vec<String> {
        values.iter().filter_map(value_to_string).collect()
    }

    #[test]
    fn length_counts_items_and_chars() {
        let value = json!({ "list": [1, 2, 3], "name": "书名" });
        assert_eq!(jsonpath_query(&value, "$.list.length()"), vec![json!(3)]);
        assert_eq!(jsonpath_query(&value, "$.name.length()"), vec![json!(2)]);
        assert_eq!(jsonpath_query(&value, "$.list.size()"), vec![json!(3)]);
        assert_eq!(jsonpath_query(&value, "$.missing.length()"), vec![json!(0)]);
    }

    #[test]
    fn aggregates_answer_over_numbers() {
        let value = json!({ "list": [{ "id": 3 }, { "id": 1 }, { "id": 2 }] });
        assert_eq!(jsonpath_query(&value, "$.list[*].id.max()"), vec![json!(3)]);
        assert_eq!(jsonpath_query(&value, "$.list[*].id.min()"), vec![json!(1)]);
        assert_eq!(jsonpath_query(&value, "$.list[*].id.sum()"), vec![json!(6)]);
        assert_eq!(jsonpath_query(&value, "$.list[*].id.avg()"), vec![json!(2)]);
        assert_eq!(
            strings(jsonpath_query(&value, "$.list[*].id.first()")),
            vec!["3"]
        );
        assert_eq!(
            strings(jsonpath_query(&value, "$.list[*].id.last()")),
            vec!["2"]
        );
    }

    #[test]
    fn a_regex_filter_matches_the_way_legado_sources_expect() {
        let value = json!({
            "data": [
                { "name": "Abc One", "id": 1 },
                { "name": "xyz", "id": 2 },
                { "name": "abc two", "id": 3 }
            ]
        });
        assert_eq!(
            strings(jsonpath_query(&value, "$.data[?(@.name =~ /abc/i)].id")),
            vec!["1", "3"],
            "the i flag must make the match case insensitive"
        );
        assert_eq!(
            strings(jsonpath_query(&value, "$.data[?(@.name =~ /^Abc/)].id")),
            vec!["1"]
        );
        assert_eq!(
            strings(jsonpath_query(&value, "$.data[?(@.name !~ /abc/i)].id")),
            vec!["2"]
        );
    }

    #[test]
    fn an_unreadable_rule_warns_instead_of_looking_empty() {
        let value = json!({ "a": 1 });
        assert!(jsonpath_query(&value, "$.a[?(").is_empty());
        let warnings = crate::warning::take();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("not understood")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_broken_regex_warns() {
        let value = json!({ "data": [{ "name": "a" }] });
        assert!(jsonpath_query(&value, "$.data[?(@.name =~ /(/)].id").is_empty());
        let warnings = crate::warning::take();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("cannot compile")),
            "{warnings:?}"
        );
    }
}
