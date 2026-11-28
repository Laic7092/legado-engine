const MARK_LEFT: char = '\u{E000}';
const MARK_RIGHT: char = '\u{E001}';

pub struct ProtectedContent {
    content: String,
    placeholders: Vec<(String, String)>,
}

impl ProtectedContent {
    pub fn restore(&self, value: &str) -> String {
        let mut restored = value.to_string();
        for (placeholder, original) in &self.placeholders {
            if restored.contains(placeholder.as_str()) {
                restored = restored.replacen(placeholder.as_str(), original, 1);
            }
        }
        restored
    }

    pub fn content(&self) -> &str {
        &self.content
    }
}

pub fn protect(content: &str) -> ProtectedContent {
    protect_kinds(content, &ContentKinds::all())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentKinds {
    pub img: bool,
    pub script: bool,
    pub style: bool,
    pub newpage: bool,
}

impl ContentKinds {
    pub fn all() -> Self {
        Self {
            img: true,
            script: true,
            style: true,
            newpage: true,
        }
    }
}

pub fn kinds_for_patterns<'a>(patterns: impl IntoIterator<Item = &'a str>) -> ContentKinds {
    let mut mentions_img = false;
    let mut mentions_script = false;
    let mut mentions_style = false;
    let mut mentions_newpage = false;
    for pattern in patterns {
        let lower = pattern.to_ascii_lowercase();
        if lower.contains("img") {
            mentions_img = true;
        }
        if lower.contains("script") {
            mentions_script = true;
        }
        if lower.contains("style") {
            mentions_style = true;
        }
        if lower.contains("newpage") {
            mentions_newpage = true;
        }
    }
    ContentKinds {
        img: !mentions_img,
        script: !mentions_script,
        style: !mentions_style,
        newpage: !mentions_newpage,
    }
}

pub fn protect_for_rules<'a>(
    content: &str,
    patterns: impl IntoIterator<Item = &'a str>,
) -> ProtectedContent {
    protect_kinds(content, &kinds_for_patterns(patterns))
}

fn protect_kinds(content: &str, kinds: &ContentKinds) -> ProtectedContent {
    let mut placeholders: Vec<(String, String)> = Vec::new();
    let mut protected = content.to_string();

    for (enabled, open, close) in [
        (kinds.img, "<img", ">"),
        (kinds.script, "<script", "</script>"),
        (kinds.style, "<style", "</style>"),
    ] {
        if enabled {
            protected = protect_tag_blocks(&protected, open, close, &mut placeholders);
        }
    }
    if kinds.newpage {
        protected = protect_newpage(&protected, &mut placeholders);
    }

    ProtectedContent {
        content: protected,
        placeholders,
    }
}

fn protect_tag_blocks(
    content: &str,
    open: &str,
    close: &str,
    placeholders: &mut Vec<(String, String)>,
) -> String {
    let lowercase = content.to_ascii_lowercase();
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = lowercase[cursor..].find(open) {
        let start = cursor + rel_start;
        let after = lowercase.as_bytes().get(start + open.len()).copied();
        let boundary_ok = match after {
            Some(byte) => !byte.is_ascii_alphanumeric() && byte != b'-' && byte != b'_',
            None => false,
        };
        if !boundary_ok {
            out.push_str(&content[cursor..start + open.len()]);
            cursor = start + open.len();
            continue;
        }

        let end = if open == "<img" {
            lowercase[start..].find('>').map(|idx| start + idx + 1)
        } else {
            lowercase[start..]
                .find(close)
                .map(|idx| start + idx + close.len())
        };
        let Some(end) = end else {
            break;
        };

        out.push_str(&content[cursor..start]);
        let placeholder = placeholder_for(placeholders.len());
        placeholders.push((placeholder.clone(), content[start..end].to_string()));
        out.push_str(&placeholder);
        cursor = end;
    }

    out.push_str(&content[cursor..]);
    out
}

fn protect_newpage(content: &str, placeholders: &mut Vec<(String, String)>) -> String {
    let mut out = String::with_capacity(content.len());
    for (index, line) in content.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("[newpage]") {
            let placeholder = placeholder_for(placeholders.len());
            placeholders.push((placeholder.clone(), line.to_string()));
            out.push_str(&placeholder);
        } else {
            out.push_str(line);
        }
    }
    out
}

fn placeholder_for(index: usize) -> String {
    format!("{MARK_LEFT}READER_SPECIAL_{index}{MARK_RIGHT}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_tags_survive_a_greedy_rule() {
        let source = "开头<img src=\"a.png\">中间<img src=\"b.png\">结尾";
        let protected = protect(source);
        assert!(!protected.content().contains("<img"));
        let after_rule = protected.content().to_string();
        assert_eq!(protected.restore(&after_rule), source);
    }

    #[test]
    fn newpage_marker_is_preserved() {
        let source = "第一段\n  [newpage]  \n第二段";
        let protected = protect(source);
        assert!(!protected.content().contains("[newpage]"));
        assert_eq!(protected.restore(protected.content()), source);
    }

    #[test]
    fn inline_newpage_is_not_protected() {
        let source = "这里有 [newpage] 但不在独立行";
        let protected = protect(source);
        assert_eq!(protected.content(), source);
    }

    #[test]
    fn script_and_style_blocks_are_protected() {
        let source = "正文<style>p{color:red}</style>更多<script>var a=1;</script>结束";
        let protected = protect(source);
        assert!(!protected.content().contains("<style"));
        assert!(!protected.content().contains("<script"));
        assert_eq!(protected.restore(protected.content()), source);
    }

    #[test]
    fn unclosed_tag_does_not_swallow_the_rest() {
        let source = "正文<img src=\"x.png\" 后面还有字";
        let protected = protect(source);
        assert_eq!(protected.content(), source);
    }

    #[test]
    fn similar_tag_names_are_not_treated_as_img() {
        let source = "<images>不是图片标签</images>";
        let protected = protect(source);
        assert!(protected.content().contains("<images>"));
    }

    #[test]
    fn multiple_kinds_of_fragments_keep_their_order() {
        let source = "<img src=\"1.png\">\n[newpage]\n<style>x{}</style>\n尾巴";
        let protected = protect(source);
        assert_eq!(protected.restore(protected.content()), source);
    }

    #[test]
    fn plain_text_is_untouched() {
        let source = "这是一段没有任何特殊标记的正文。";
        let protected = protect(source);
        assert_eq!(protected.content(), source);
        assert_eq!(protected.restore(source), source);
    }

    #[test]
    fn rule_that_mentions_img_keeps_images_exposed() {
        let kinds = kinds_for_patterns(["<img\\b[^>]*>"]);
        assert!(!kinds.img);
        assert!(kinds.newpage);

        let source = "正文<img src=\"a.png\">尾巴";
        let protected = protect_kinds(source, &kinds);
        assert!(protected.content().contains("<img"));
    }

    #[test]
    fn greedy_rule_without_img_mention_still_protects_images() {
        let kinds = kinds_for_patterns([".*"]);
        assert!(kinds.img);
        let source = "广告<img src=\"a.png\">尾巴";
        let protected = protect_kinds(source, &kinds);
        assert!(!protected.content().contains("<img"));
        assert_eq!(protected.restore(protected.content()), source);
    }

    #[test]
    fn kinds_detection_is_case_insensitive_and_covers_all_classes() {
        let kinds = kinds_for_patterns(["<IMG", "<SCRIPT", "<<Style>>", "\\[NEWPAGE\\]"]);
        assert_eq!(
            kinds,
            ContentKinds {
                img: false,
                script: false,
                style: false,
                newpage: false,
            }
        );
    }

    #[test]
    fn empty_rule_set_protects_everything() {
        assert_eq!(kinds_for_patterns(std::iter::empty()), ContentKinds::all());
    }
}
