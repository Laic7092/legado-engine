use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::model::replace_rule::ReplaceRule;
use crate::parser::replace_rule_js::{
    apply_rules_with_timeout, ReplaceRuleStep, DEFAULT_SCRIPT_TIMEOUT,
};
use crate::parser::special_content_protector::protect_for_rules;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Title,
    Content,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReplaceContext {
    pub book_name: String,
    pub book_url: String,
    pub source_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleRef {
    pub id: i64,
    pub name: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedRule {
    pub id: i64,
    pub name: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedRule {
    pub id: i64,
    pub name: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceOutcome {
    pub text: String,
    pub applied: Vec<RuleRef>,
    pub skipped: Vec<SkippedRule>,
    pub errors: Vec<FailedRule>,
}

pub fn apply(
    text: &str,
    rules: &[ReplaceRule],
    context: &ReplaceContext,
    target: Target,
) -> ReplaceOutcome {
    let mut outcome = ReplaceOutcome {
        text: text.to_string(),
        ..Default::default()
    };
    if text.is_empty() || rules.is_empty() {
        return outcome;
    }

    let mut ordered: Vec<&ReplaceRule> = rules.iter().collect();
    ordered.sort_by_key(|rule| rule.order);

    let mut selected: Vec<&ReplaceRule> = Vec::new();
    for rule in ordered {
        match skip_reason(rule, context, target) {
            Some(reason) => outcome.skipped.push(SkippedRule {
                id: rule.id,
                name: rule.name.clone(),
                reason,
            }),
            None => selected.push(rule),
        }
    }
    if selected.is_empty() {
        return outcome;
    }

    let protected = protect_for_rules(text, selected.iter().map(|rule| rule.pattern.as_str()));
    let mut current = protected.content().to_string();

    for rule in selected {
        match run_rule(&current, rule) {
            Ok(next) => {
                let changed = next != current;
                current = next;
                outcome.applied.push(RuleRef {
                    id: rule.id,
                    name: rule.name.clone(),
                    changed,
                });
            }
            Err(error) => outcome.errors.push(FailedRule {
                id: rule.id,
                name: rule.name.clone(),
                error,
            }),
        }
    }

    outcome.text = protected.restore(&current);
    outcome
}

fn skip_reason(
    rule: &ReplaceRule,
    context: &ReplaceContext,
    target: Target,
) -> Option<&'static str> {
    if !rule.is_enabled {
        return Some("disabled");
    }
    if rule.pattern.trim().is_empty() {
        return Some("emptyPattern");
    }
    match target {
        Target::Title if !rule.scope_title => return Some("title"),
        Target::Content if !rule.scope_content => return Some("content"),
        _ => {}
    }
    if let Some(scope) = rule
        .scope
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        if !scope_matches(scope, context) {
            return Some("scope");
        }
    }
    if let Some(scope) = rule
        .exclude_scope
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        if scope_matches(scope, context) {
            return Some("excludeScope");
        }
    }
    None
}

fn scope_matches(scope: &str, context: &ReplaceContext) -> bool {
    let scope = scope.trim().to_ascii_lowercase();
    if scope.is_empty() || scope == "*" {
        return true;
    }
    let book_name = context.book_name.to_ascii_lowercase();
    let book_url = context.book_url.to_ascii_lowercase();
    let source_url = context.source_url.to_ascii_lowercase();
    if let Some(rest) = scope.strip_prefix("book:") {
        let rest = rest.trim();
        return !rest.is_empty() && (book_url.contains(rest) || book_name.contains(rest));
    }
    if let Some(rest) = scope.strip_prefix("source:") {
        let rest = rest.trim();
        return !rest.is_empty() && source_url.contains(rest);
    }
    let hit = |value: &str| !value.is_empty() && value.contains(scope.as_str());
    hit(&book_name) || hit(&book_url) || hit(&source_url)
}

fn run_rule(text: &str, rule: &ReplaceRule) -> Result<String, String> {
    if let Some(code) = script_body(&rule.replacement) {
        let (pattern, flags) = js_pattern(&rule.pattern)?;
        let step = ReplaceRuleStep {
            pattern,
            flags,
            replacement: code.to_string(),
            is_script: true,
        };
        return apply_rules_with_timeout(text, &[step], rule_timeout(rule));
    }

    if !rule.is_regex {
        return Ok(text.replace(rule.pattern.as_str(), rule.replacement.as_str()));
    }

    match Regex::new(&rust_pattern(&rule.pattern)) {
        Ok(regex) => Ok(regex
            .replace_all(text, rule.replacement.as_str())
            .into_owned()),
        Err(rust_error) => {
            let (pattern, flags) = js_pattern(&rule.pattern).map_err(|why| {
                format!("unsupported pattern ({rust_error}); the JavaScript fallback also failed: {why}")
            })?;
            let step = ReplaceRuleStep {
                pattern,
                flags,
                replacement: rule.replacement.clone(),
                is_script: false,
            };
            apply_rules_with_timeout(text, &[step], rule_timeout(rule))
        }
    }
}

/// Runs one Java-style replace through the JavaScript processor. Used when the
/// Rust regex engine rejects a rule pattern, so `##` rules keep working
/// instead of silently returning the input unchanged.
pub fn replace_all_with_js(text: &str, pattern: &str, replacement: &str) -> Result<String, String> {
    let (pattern, flags) = js_pattern(pattern)?;
    let step = ReplaceRuleStep {
        pattern,
        flags,
        replacement: replacement.to_string(),
        is_script: false,
    };
    apply_rules_with_timeout(text, &[step], DEFAULT_SCRIPT_TIMEOUT)
}

fn rule_timeout(rule: &ReplaceRule) -> Duration {
    Duration::from_millis(rule.valid_timeout_ms().max(1) as u64)
}

fn script_body(replacement: &str) -> Option<&str> {
    let trimmed = replacement.trim();
    if let Some(code) = trimmed.strip_prefix("@js:") {
        return Some(code);
    }
    let trimmed = trimmed.strip_prefix("<js>")?;
    Some(trimmed.strip_suffix("</js>").unwrap_or(trimmed))
}

fn rust_pattern(pattern: &str) -> String {
    pattern.replace("\\p{Is", "\\p{")
}

fn js_pattern(pattern: &str) -> Result<(String, String), String> {
    for token in ["\\A", "\\z", "\\Z", "\\G", "\\Q", "\\E"] {
        if pattern.contains(token) {
            return Err(format!(
                "`{token}` has no JavaScript equivalent; rewrite the pattern with `^` / `$`"
            ));
        }
    }
    let (flags, rest) = split_inline_flags(pattern)?;
    let mut body = String::new();
    let mut rest = rest.as_str();
    let mut unicode = false;
    while let Some(index) = rest.find("\\p{Is") {
        let start = index + "\\p{Is".len();
        let Some(end) = rest[start..].find('}') else {
            return Err("unterminated \\p{…} in the pattern".to_string());
        };
        body.push_str(&rest[..index]);
        body.push_str("\\p{Script=");
        body.push_str(&rest[start..start + end]);
        body.push('}');
        rest = &rest[start + end + 1..];
        unicode = true;
    }
    body.push_str(rest);
    let mut all = String::from("g");
    all.push_str(&flags);
    if unicode {
        all.push('u');
    }
    Ok((body, all))
}

fn split_inline_flags(pattern: &str) -> Result<(String, String), String> {
    let mut flags = String::new();
    let mut rest = pattern;
    while let Some(after) = rest.strip_prefix("(?") {
        let Some(end) = after.find(')') else { break };
        let body = &after[..end];
        if body.is_empty()
            || !body
                .chars()
                .all(|ch| matches!(ch, 'i' | 'm' | 's' | 'x' | 'U'))
        {
            break;
        }
        for ch in body.chars() {
            match ch {
                'i' | 'm' | 's' => {
                    if !flags.contains(ch) {
                        flags.push(ch);
                    }
                }
                other => {
                    return Err(format!(
                        "the inline flag `(?{other})` has no JavaScript equivalent"
                    ))
                }
            }
        }
        rest = &after[end + 1..];
    }
    Ok((flags, rest.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, replacement: &str) -> ReplaceRule {
        ReplaceRule {
            id: 1,
            name: "r".to_string(),
            pattern: pattern.to_string(),
            replacement: replacement.to_string(),
            ..Default::default()
        }
    }

    fn run(text: &str, rules: &[ReplaceRule]) -> String {
        apply(text, rules, &ReplaceContext::default(), Target::Content).text
    }

    #[test]
    fn a_rule_that_matches_nothing_says_so() {
        let outcome = apply(
            "正文",
            &[rule("广告", "")],
            &ReplaceContext::default(),
            Target::Content,
        );
        assert_eq!(outcome.text, "正文");
        assert_eq!(outcome.applied.len(), 1);
        assert!(!outcome.applied[0].changed);
    }

    #[test]
    fn ads_are_removed_by_a_plain_rule() {
        assert_eq!(run("正文（本章完）", &[rule("（本章完）", "")]), "正文");
    }

    #[test]
    fn a_regex_rule_can_keep_groups() {
        let mut r = rule(r"第(\d+)章", "Chapter $1");
        r.is_regex = true;
        assert_eq!(run("第12章", &[r]), "Chapter 12");
    }

    #[test]
    fn rules_run_in_order() {
        let mut first = rule("aaa", "b");
        first.order = 1;
        let mut second = rule("b+", "c");
        second.order = 2;
        second.is_regex = true;
        assert_eq!(run("aaa aaa", &[second, first]), "c c");
    }

    #[test]
    fn a_disabled_rule_is_reported_not_applied() {
        let mut r = rule("广告", "");
        r.is_enabled = false;
        let outcome = apply(
            "广告正文",
            &[r],
            &ReplaceContext::default(),
            Target::Content,
        );
        assert_eq!(outcome.text, "广告正文");
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].reason, "disabled");
    }

    #[test]
    fn a_scope_that_does_not_match_is_skipped() {
        let mut r = rule("广告", "");
        r.scope = Some("某本书".to_string());
        let context = ReplaceContext {
            book_name: "另一本书".to_string(),
            ..Default::default()
        };
        let outcome = apply("广告", &[r], &context, Target::Content);
        assert_eq!(outcome.text, "广告");
        assert_eq!(outcome.skipped[0].reason, "scope");
    }

    #[test]
    fn a_scope_match_applies() {
        let mut r = rule("广告", "");
        r.scope = Some("某本书".to_string());
        let context = ReplaceContext {
            book_name: "某本书".to_string(),
            ..Default::default()
        };
        assert_eq!(apply("广告", &[r], &context, Target::Content).text, "");
    }

    #[test]
    fn titles_are_only_touched_when_the_rule_says_so() {
        let r = rule("第", "Chapter ");
        let outcome = apply(
            "第1章",
            std::slice::from_ref(&r),
            &ReplaceContext::default(),
            Target::Title,
        );
        assert_eq!(outcome.text, "第1章");
        assert_eq!(outcome.skipped[0].reason, "title");

        let mut titled = r;
        titled.scope_title = true;
        assert_eq!(
            apply(
                "第1章",
                &[titled],
                &ReplaceContext::default(),
                Target::Title
            )
            .text,
            "Chapter 1章"
        );
    }

    #[test]
    fn images_survive_a_rule_that_scrubs_urls() {
        let mut r = rule(r"[a-z]+\.com", "");
        r.is_regex = true;
        let text = r#"<img src="http://ad.com/x.png">看广告 ad.com"#;
        assert_eq!(run(text, &[r]), r#"<img src="http://ad.com/x.png">看广告 "#);
    }

    #[test]
    fn an_image_is_kept_when_the_rule_targets_the_ad_text() {
        let mut r = rule(r"（本章完）", "");
        r.is_regex = true;
        let text = r#"<img src="a.png">正文（本章完）"#;
        assert_eq!(run(text, &[r]), r#"<img src="a.png">正文"#);
    }

    #[test]
    fn a_script_rule_sees_the_matched_text_as_result() {
        let mut r = rule(
            "[０-９]",
            r"@js:R = result; String.fromCharCode(R.charCodeAt(0) - 0xFEE0)",
        );
        r.is_regex = true;
        assert_eq!(run("１２", &[r]), "12");
    }

    #[test]
    fn a_lookbehind_falls_back_to_javascript() {
        let mut r = rule("(?<=【)[^】]+", "广告");
        r.is_regex = true;
        assert_eq!(run("【正文】", &[r]), "【广告】");
    }

    #[test]
    fn a_java_unicode_class_is_promoted() {
        let mut r = rule(r"\p{IsHan}+", "X");
        r.is_regex = true;
        assert_eq!(run("abc 汉字", &[r]), "abc X");
    }

    #[test]
    fn an_impossible_pattern_is_an_error_not_a_silent_no_op() {
        let mut r = rule(r"\Qa\E", "x");
        r.is_regex = true;
        let outcome = apply("aaa", &[r], &ReplaceContext::default(), Target::Content);
        assert_eq!(outcome.text, "aaa");
        assert_eq!(outcome.errors.len(), 1);
    }
}
