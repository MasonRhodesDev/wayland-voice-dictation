use super::file_kind::FileKind;
use crate::post_processing::strip_single_sentence_period;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    SentenceStart,
    MidSentence,
}

const COMMENT_MARKERS: &[&str] =
    &["//", "///", "//!", "/*", "/**", "#", "##", "#!", "--", "---", "<!--", "\"\"\"", "'''"];

const WHOLE_LINE_MARKERS: &[&str] = &["*", ";", ";;", "%", "\""];

const COMMENT_TAGS: &[&str] = &["TODO", "FIXME", "NOTE", "HACK", "XXX", "BUG", "SAFETY"];

impl Placement {
    pub fn after(text_before_cursor: &str) -> Self {
        let line = text_before_cursor.rsplit(['\n', '\r']).next().unwrap_or_default().trim();
        let last_word = line.rsplit(char::is_whitespace).next().unwrap_or_default();
        let starts = line.is_empty()
            || WHOLE_LINE_MARKERS.contains(&line)
            || COMMENT_MARKERS.contains(&last_word)
            || is_comment_tag(last_word)
            || last_word.ends_with(['.', '!', '?']);
        if starts {
            Placement::SentenceStart
        } else {
            Placement::MidSentence
        }
    }
}

const DIFF_SIGNS: &[char] = &['+', '-', '\u{2013}', '\u{2014}'];

pub fn is_line_number(word: &str) -> bool {
    word.trim_end_matches(DIFF_SIGNS).parse::<u32>().is_ok()
}

const LOOKS_LIKE_A_MARKER: &str = "/\\|17lI!-<*~#,;:'`";

impl Placement {
    pub fn after_picture_text(text_before_cursor: &str) -> Option<Self> {
        let placement = Self::after(text_before_cursor);
        if placement == Placement::SentenceStart {
            return Some(placement);
        }
        let has_a_clear_word = text_before_cursor
            .split(|c: char| !c.is_alphabetic())
            .any(|word| word.chars().count() >= 3);
        let last_word = text_before_cursor.split_whitespace().last().unwrap_or_default();
        let may_be_a_marker = last_word.chars().all(|c| LOOKS_LIKE_A_MARKER.contains(c));
        (has_a_clear_word && !may_be_a_marker && !is_line_number(last_word)).then_some(placement)
    }
}

fn is_comment_tag(word: &str) -> bool {
    word.strip_suffix(':').is_some_and(|tag| {
        let tag = tag.trim_start_matches(['/', '#', '*', '-']);
        COMMENT_TAGS.contains(&tag.split('(').next().unwrap_or_default())
    })
}

pub fn format(text: &str, file: Option<FileKind>, placement: Option<Placement>) -> String {
    match (file, placement) {
        (None | Some(FileKind::Prose), _) => text.to_string(),
        (Some(FileKind::Code), Some(Placement::MidSentence)) => {
            lowercase_first_word(&strip_single_sentence_period(text))
        }
        (Some(FileKind::Code), Some(Placement::SentenceStart) | None) => {
            strip_single_sentence_period(text)
        }
    }
}

fn lowercase_first_word(text: &str) -> String {
    let word = text.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default();
    let mut chars = word.chars();
    let Some(first) = chars.next() else { return text.to_string() };
    let is_plain_capitalised =
        word != "I" && first.is_uppercase() && chars.all(|c| c.is_lowercase());
    if !is_plain_capitalised {
        return text.to_string();
    }
    first.to_lowercase().chain(text.chars().skip(1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPOKEN: &str = "Rename the parser function.";

    fn typed(text: &str, file: FileKind, before: &str) -> String {
        format(text, Some(file), Some(Placement::after(before)))
    }

    #[test]
    fn the_decided_examples() {
        assert_eq!(typed(SPOKEN, FileKind::Prose, "# Plan\n"), "Rename the parser function.");
        assert_eq!(typed(SPOKEN, FileKind::Code, "}\n    // "), "Rename the parser function");
        assert_eq!(
            typed(SPOKEN, FileKind::Code, "}\n    // TODO: first "),
            "rename the parser function"
        );
    }

    #[test]
    fn a_code_file_with_an_unknown_cursor_loses_only_the_period() {
        assert_eq!(format(SPOKEN, Some(FileKind::Code), None), "Rename the parser function");
    }

    #[test]
    fn without_a_file_the_text_stays() {
        for placement in [None, Some(Placement::SentenceStart), Some(Placement::MidSentence)] {
            assert_eq!(format(SPOKEN, None, placement), SPOKEN);
        }
    }

    #[test]
    fn sentences_start_on_new_lines_after_markers_and_after_sentence_ends() {
        for before in [
            "",
            "let x = 1;\n",
            "let x = 1;\n    ",
            "let x = 1; // ",
            "/// ",
            "# ",
            "-- ",
            " * ",
            "// TODO: ",
            "// TODO(sam): ",
            "//TODO: ",
            "// Done already. ",
        ] {
            assert_eq!(Placement::after(before), Placement::SentenceStart, "{before:?}");
        }
    }

    #[test]
    fn other_text_on_the_line_means_mid_sentence() {
        for before in ["// first ", "let name = ", "// see a * ", "total * ", "// Note that "] {
            assert_eq!(Placement::after(before), Placement::MidSentence, "{before:?}");
        }
    }

    #[test]
    fn only_a_plain_capitalised_word_becomes_lowercase() {
        for (text, want) in [
            ("The parser.", "the parser"),
            ("A parser.", "a parser"),
            ("Don't rename it.", "don't rename it"),
            ("I think so.", "I think so"),
            ("I'm done.", "I'm done"),
            ("API calls.", "API calls"),
            ("HashMap keys.", "HashMap keys"),
            ("\u{c9}t\u{e9} works.", "\u{e9}t\u{e9} works"),
            ("42 items.", "42 items"),
            ("", ""),
        ] {
            assert_eq!(typed(text, FileKind::Code, "// first "), want);
        }
    }

    #[test]
    fn several_sentences_keep_their_periods() {
        assert_eq!(
            typed("Rename it. Then test it.", FileKind::Code, "// first "),
            "rename it. Then test it."
        );
    }

    #[test]
    fn an_empty_line_beside_other_text_never_counts_as_the_middle_of_a_line() {
        for beside in [
            "fn main() { 40",
            "let total = count; 40",
            "days ago 40",
            "hours ago 40",
            "keep this 2+",
        ] {
            assert_eq!(Placement::after_picture_text(beside), None, "{beside}");
        }
    }

    #[test]
    fn a_misread_comment_marker_never_counts_as_the_middle_of_a_line() {
        for misread in
            ["/7", "77", "11/", "~ *", "<!l--", "let position = 0; /7", "let limit = 42; /,", "- -"]
        {
            assert_eq!(Placement::after_picture_text(misread), None, "{misread}");
        }
        for start in ["", "//", "// It works.", "// TODO:"] {
            assert_eq!(Placement::after_picture_text(start), Some(Placement::SentenceStart));
        }
        for middle in ["// TODO: first", "let total =", "parse(first,", "// The parser"] {
            assert_eq!(Placement::after_picture_text(middle), Some(Placement::MidSentence));
        }
    }
}
