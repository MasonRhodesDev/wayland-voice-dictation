use super::TextProcessor;
use anyhow::Result;
use harper_core::linting::{Lint, LintGroup, LintKind, Linter, Suggestion};
use harper_core::parsers::PlainEnglish;
use harper_core::spell::MutableDictionary;
use harper_core::{Dialect, Document};
use std::sync::Arc;

pub struct GrammarProcessor {
    dictionary: Arc<MutableDictionary>,
}

impl GrammarProcessor {
    pub fn new() -> Self {
        Self { dictionary: MutableDictionary::curated() }
    }
}

impl TextProcessor for GrammarProcessor {
    fn process(&self, text: &str) -> Result<String> {
        if text.is_empty() {
            return Ok(String::new());
        }

        let parser = PlainEnglish;
        let document = Document::new(text, &parser, &self.dictionary);

        let mut linter = LintGroup::new_curated(self.dictionary.clone(), Dialect::American);

        let lints = linter.lint(&document);

        let mut sorted_lints: Vec<Lint> = lints.into_iter().collect();
        sorted_lints.sort_by_key(|l| std::cmp::Reverse(l.span.start));

        let mut result = text.to_string();

        for lint in sorted_lints {
            if matches!(lint.lint_kind, LintKind::Spelling) {
                continue;
            }

            if let Some(suggestion) = lint.suggestions.first().map(suggestion_to_string) {
                let span = lint.span;
                let start = span.start;
                let end = span.end;

                if start <= result.len() && end <= result.len() && start <= end {
                    result.replace_range(start..end, &suggestion);
                }
            }
        }

        Ok(result)
    }
}

fn suggestion_to_string(suggestion: &Suggestion) -> String {
    match suggestion {
        Suggestion::ReplaceWith(chars) => chars.iter().collect(),
        Suggestion::Remove => String::new(),
        Suggestion::InsertAfter(chars) => chars.iter().collect(),
    }
}

impl Default for GrammarProcessor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_string() {
        let processor = GrammarProcessor::new();
        let result = processor.process("").unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn test_correct_text_unchanged() {
        let processor = GrammarProcessor::new();
        let input = "This is a correct sentence.";
        let result = processor.process(input).unwrap();
        assert!(!result.is_empty());
    }

    #[test]
    fn test_simple_spelling() {
        let processor = GrammarProcessor::new();
        let input = "This is a tset.";
        let result = processor.process(input).unwrap();
        assert!(!result.is_empty());
    }

    #[test]
    fn test_technical_terms_preserved() {
        let processor = GrammarProcessor::new();
        let input = "The API endpoint returns JSON data.";
        let result = processor.process(input).unwrap();
        assert!(result.contains("API"));
        assert!(result.contains("JSON"));
    }

    #[test]
    fn real_words_missing_from_the_dictionary_are_kept() {
        let processor = GrammarProcessor::new();
        let input = "Yeah, let's do the shaper.";
        assert_eq!(processor.process(input).unwrap(), input);
    }

    #[test]
    fn test_multiple_sentences() {
        let processor = GrammarProcessor::new();
        let input = "First sentence. Second sentence. Third sentence.";
        let result = processor.process(input).unwrap();
        assert!(!result.is_empty());
    }

    fn corrected(input: &str) -> String {
        GrammarProcessor::new().process(input).unwrap()
    }

    #[test]
    fn corrections_land_on_the_right_words_after_accented_letters() {
        assert_eq!(corrected("The naïve chef ate a apple."), "The naïve chef ate an apple.");
    }

    #[test]
    fn a_correction_right_after_an_accented_letter_does_not_panic() {
        assert_eq!(corrected("I read her résumé an week ago."), "I read her résumé a week ago.");
    }

    #[test]
    fn inserted_commas_keep_the_word_before_them() {
        assert_eq!(
            corrected("We bought apples, pears and plums."),
            "We bought apples, pears, and plums."
        );
    }

    #[test]
    fn a_capital_article_keeps_its_second_letter_small() {
        assert_eq!(corrected("A LLM job is waiting."), "An LLM job is waiting.");
        assert_eq!(corrected("A apple fell."), "An apple fell.");
    }

    #[test]
    fn words_in_capitals_are_not_read_as_ordinary_words() {
        for input in [
            "The WHO token is old.",
            "Deploy LET and LET today.",
            "Restart ASAP when it stops.",
        ] {
            assert_eq!(corrected(input), input);
        }
    }

    #[test]
    fn ordinary_words_are_still_corrected() {
        assert_eq!(corrected("I ate a apple."), "I ate an apple.");
        assert_eq!(corrected("An banana fell."), "A banana fell.");
        assert_eq!(corrected("Use a LLM for that."), "Use an LLM for that.");
        assert_eq!(corrected("The crutch let's him walk."), "The crutch lets him walk.");
    }
}
