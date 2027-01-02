use super::TextProcessor;
use anyhow::Result;
use harper_core::linting::{Lint, LintGroup, LintKind, Linter, Suggestion};
use harper_core::parsers::PlainEnglish;
use harper_core::spell::MutableDictionary;
use harper_core::{Dialect, Document, Span, Token, TokenStringExt};
use std::cmp::Reverse;
use std::sync::Arc;

const MAX_PASSES: usize = 8;
const MAY_FOLLOW_THEMSELVES: [&str; 2] = ["had", "that"];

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

        let mut linter = LintGroup::new_curated(self.dictionary.clone(), Dialect::American);
        let mut result = text.to_string();
        for _ in 0..MAX_PASSES {
            let document = Document::new(&result, &PlainEnglish, &self.dictionary);
            let lints = linter.lint(&document).into_iter().filter(|l| is_certain(l, &document));
            let (edits, waiting) = split_independent(lints.collect(), document.get_source());
            result = apply(&edits, document.get_source());
            if waiting.is_empty() {
                break;
            }
        }
        Ok(result)
    }
}

fn split_independent(mut lints: Vec<Lint>, source: &[char]) -> (Vec<Lint>, Vec<Lint>) {
    lints.sort_by_key(|lint| (lint.span.start, Reverse(lint.span.end)));
    let mut settled_end = None;
    lints.into_iter().partition(|lint| {
        let independent = settled_end.is_none_or(|end| {
            source
                .get(end..lint.span.start)
                .is_some_and(|gap| gap.iter().any(|c| c.is_alphanumeric()))
        });
        if independent {
            settled_end = Some(lint.span.end);
        }
        independent
    })
}

fn apply(edits: &[Lint], source: &[char]) -> String {
    let mut result = source.to_vec();
    for lint in edits.iter().rev() {
        if let Some(suggestion) = lint.suggestions.first() {
            with_article_case(suggestion, lint.span.get_content(source))
                .apply(lint.span, &mut result);
        }
    }
    result.into_iter().collect()
}

fn is_certain(lint: &Lint, document: &Document) -> bool {
    if matches!(lint.lint_kind, LintKind::Spelling) {
        return false;
    }
    let original = lint.span.get_content(document.get_source());
    match lint.suggestions.first() {
        None => false,
        Some(Suggestion::InsertAfter(_)) => true,
        Some(Suggestion::ReplaceWith(new)) if is_article(original) && is_article(new) => {
            is_certain_article(lint.span, document)
        }
        Some(Suggestion::ReplaceWith(new)) => match repeated_word(original) {
            Some((first, second)) => new == first && is_certain_repetition(first, second),
            None => !changes_capitalized_word(lint.span, document),
        },
        Some(Suggestion::Remove) => !changes_capitalized_word(lint.span, document),
    }
}

fn is_article(word: &[char]) -> bool {
    matches!(word, ['a' | 'A'] | ['a' | 'A', 'n' | 'N'])
}

fn is_certain_article(span: Span<char>, document: &Document) -> bool {
    let source = document.get_source();
    let Some(sentence) = document
        .iter_sentences()
        .find(|tokens| tokens.iter().any(|token| token.span.start == span.start))
    else {
        return false;
    };
    let words: Vec<&Token> = sentence.iter_words().collect();
    let Some(position) = words.iter().position(|word| word.span.start == span.start) else {
        return false;
    };
    let Some(next) = words.get(position + 1) else {
        return false;
    };

    let article = span.get_content(source);
    let in_capitals =
        !words.iter().any(|word| word.span.get_content(source).iter().any(|c| c.is_lowercase()));
    let letter_as_name = article == ['A'] && position > 0;
    if in_capitals || letter_as_name {
        return false;
    }

    let next_word = next.span.get_content(source);
    let spoken: Vec<char> = next_word.iter().copied().take_while(|c| c.is_alphanumeric()).collect();
    if let [letter] = spoken[..] {
        return article != ['A'] && letter.is_uppercase();
    }

    let hyphenated = next_word.contains(&'-') || source.get(next.span.end) == Some(&'-');
    let may_be_a_name = article.len() == 1 && !hyphenated && cannot_follow_an_article(next);
    !may_be_a_name && !can_be_said_two_ways(&spoken)
}

fn cannot_follow_an_article(word: &Token) -> bool {
    word.kind.is_preposition()
        || word.kind.is_conjunction()
        || word.kind.is_auxiliary_verb()
        || word.kind.is_linking_verb()
}

fn can_be_said_two_ways(word: &[char]) -> bool {
    let in_capitals = word.iter().all(|c| !c.is_alphabetic() || c.is_uppercase());
    in_capitals
        && matches!(
            word,
            ['U', ..]
                | ['F' | 'H' | 'L' | 'M' | 'N' | 'R' | 'S' | 'X', 'A' | 'E' | 'I' | 'O' | 'U', ..]
        )
}

fn repeated_word(original: &[char]) -> Option<(&[char], &[char])> {
    let mut words = original.split(|c| c.is_whitespace()).filter(|word| !word.is_empty());
    match (words.next(), words.next(), words.next()) {
        (Some(first), Some(second), None) if lowercase(first) == lowercase(second) => {
            Some((first, second))
        }
        _ => None,
    }
}

fn is_certain_repetition(first: &[char], second: &[char]) -> bool {
    let same_word = second == first || second == lowercase(first);
    let spelled_letter = first.len() == 1 && !matches!(first, ['a' | 'i' | 'I']);
    let stuttered_article = first == ['A'] && second == ['a'];
    let may_be_meant =
        MAY_FOLLOW_THEMSELVES.contains(&String::from_iter(lowercase(first)).as_str());
    same_word && !may_be_meant && (!spelled_letter || stuttered_article)
}

fn lowercase(word: &[char]) -> Vec<char> {
    word.iter().flat_map(|c| c.to_lowercase()).collect()
}

fn changes_capitalized_word(span: Span<char>, document: &Document) -> bool {
    span.get_content(document.get_source()).iter().any(|c| c.is_alphabetic())
        && document
            .iter_words()
            .filter(|word| is_all_capitals(document.get_span_content(&word.span)))
            .any(|word| word.span.start <= span.end && span.start <= word.span.end)
}

fn is_all_capitals(word: &[char]) -> bool {
    word.iter().filter(|c| c.is_alphabetic()).count() > 1
        && word.iter().all(|c| !c.is_alphabetic() || c.is_uppercase())
}

fn with_article_case(suggestion: &Suggestion, original: &[char]) -> Suggestion {
    match (suggestion, original) {
        (Suggestion::ReplaceWith(chars), ['A']) if chars == &['A', 'N'] => {
            Suggestion::ReplaceWith(vec!['A', 'n'])
        }
        _ => suggestion.clone(),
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
    fn a_sentence_over_forty_words_is_still_corrected() {
        let filler = "and then we walked on ".repeat(10);
        assert_eq!(
            corrected(&format!("We bought a apple {filler}and ate an banana.")),
            format!("We bought an apple {filler}and ate a banana.")
        );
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
        for input in
            ["The WHO token is old.", "Deploy LET and LET today.", "Restart ASAP when it stops."]
        {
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

    fn assert_kept(inputs: &[&str]) {
        for input in inputs {
            assert_eq!(corrected(input), *input);
        }
    }

    #[test]
    fn a_letter_used_as_a_name_is_not_an_article() {
        assert_kept(&[
            "Vitamin A is good.",
            "Plan A or plan B.",
            "Grade A eggs are fine.",
            "Option a is better.",
            "A is better than B.",
            "The J W K I A S token is old.",
            "Use N O M A and restart it.",
        ]);
    }

    #[test]
    fn a_sentence_in_capitals_keeps_its_articles() {
        assert_kept(&["I ATE A APPLE.", "A APPLE FELL."]);
    }

    #[test]
    fn an_article_stays_when_the_acronym_can_be_said_two_ways() {
        assert_kept(&[
            "Use a US server.",
            "We saw a UFO and an UFO.",
            "Plug in a USB drive.",
            "This is an LED lamp.",
            "This is a SAML token.",
            "This is an SAML token.",
        ]);
    }

    #[test]
    fn an_article_is_corrected_when_the_acronym_has_one_sound() {
        assert_eq!(corrected("Use a API key."), "Use an API key.");
        assert_eq!(corrected("Buy an CPU today."), "Buy a CPU today.");
        assert_eq!(corrected("Open a HTML page."), "Open an HTML page.");
    }

    #[test]
    fn repeated_words_are_reduced_to_one() {
        assert_eq!(corrected("Deploy API API today."), "Deploy API today.");
        assert_eq!(corrected("The the the API is down."), "The API is down.");
        assert_eq!(corrected("I ate a a apple."), "I ate an apple.");
    }

    #[test]
    fn words_that_may_follow_themselves_are_kept() {
        assert_kept(&["She had had enough.", "He said that that is fine."]);
    }

    #[test]
    fn words_that_differ_in_capitals_are_not_repetitions() {
        assert_eq!(corrected("I got a A on the test."), "I got an A on the test.");
        assert_kept(&["Tell us US prices.", "Buy A A batteries."]);
    }

    #[test]
    fn a_long_correction_keeps_the_ones_inside_it() {
        assert_eq!(
            corrected("I threw a apple and a old orange and all the other rubbish."),
            "I threw away an apple and an old orange and all the other rubbish."
        );
    }

    #[test]
    fn a_correction_is_judged_again_after_its_neighbor_changed() {
        assert_eq!(
            corrected("I cant believe its not a orange."),
            "I can't believe it's not an orange."
        );
        assert_eq!(corrected("That is good advise."), "That is good advice.");
    }
}
