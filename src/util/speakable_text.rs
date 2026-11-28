use std::sync::OnceLock;

use regex::Regex;

static SPEAKABLE_CHAR: OnceLock<Regex> = OnceLock::new();

pub fn has_speakable_content(text: &str) -> bool {
    let pattern = SPEAKABLE_CHAR
        .get_or_init(|| Regex::new(r"[\p{L}\p{N}]").expect("可朗读字符正则是常量，必须合法"));
    pattern.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::has_speakable_content;

    #[test]
    fn punctuation_only_text_is_not_speakable() {
        for text in [
            "……",
            "“”",
            "“",
            "，。",
            "——",
            "\u{3000}\u{3000}",
            "",
            "   ",
            "?!.,;:",
            "😀😀",
            "（）【】",
        ] {
            assert!(!has_speakable_content(text), "text = {text:?}");
        }
    }

    #[test]
    fn text_with_letters_or_digits_is_speakable() {
        for text in [
            "嗯",
            "123",
            "abc",
            "他说：“你好。”",
            "Ａ１",
            "3.14",
            "한글",
            "άλφα",
            "ＡＢＣ",
        ] {
            assert!(has_speakable_content(text), "text = {text:?}");
        }
    }
}
