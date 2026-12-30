use super::Stage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritingStyle {
    Formal,
    Casual,
    Literal,
}

impl WritingStyle {
    pub const ALL: [WritingStyle; 3] =
        [WritingStyle::Formal, WritingStyle::Casual, WritingStyle::Literal];

    pub fn name(self) -> &'static str {
        match self {
            WritingStyle::Formal => "formal",
            WritingStyle::Casual => "casual",
            WritingStyle::Literal => "literal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let wanted = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|style| style.name() == wanted)
    }

    pub fn allows(self, stage: Stage) -> bool {
        match self {
            WritingStyle::Literal => {
                !matches!(stage, Stage::Punctuation | Stage::Grammar | Stage::LlmFormat)
            }
            WritingStyle::Formal | WritingStyle::Casual => true,
        }
    }

    pub fn restrict(self, stages: &[Stage]) -> Vec<Stage> {
        stages.iter().copied().filter(|stage| self.allows(*stage)).collect()
    }

    pub fn finish(self, text: &str) -> String {
        match self {
            WritingStyle::Casual => strip_single_sentence_period(text),
            WritingStyle::Formal | WritingStyle::Literal => text.to_string(),
        }
    }
}

pub(crate) fn strip_single_sentence_period(text: &str) -> String {
    let trimmed = text.trim_end();
    let Some(body) = trimmed.strip_suffix('.') else {
        return text.to_string();
    };
    let last_word = body.rsplit(char::is_whitespace).next().unwrap_or("");
    let is_ellipsis_or_abbreviation = body.ends_with('.') || last_word.contains('.');
    if last_word.is_empty() || is_ellipsis_or_abbreviation || has_inner_sentence_break(body) {
        return text.to_string();
    }
    format!("{}{}", body, &text[trimmed.len()..])
}

fn has_inner_sentence_break(body: &str) -> bool {
    body.chars()
        .zip(body.chars().skip(1))
        .any(|(c, next)| matches!(c, '.' | '!' | '?') && next.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::post_processing::LOCAL_MODEL_STAGES;

    fn casual(s: &str) -> String {
        WritingStyle::Casual.finish(s)
    }

    #[test]
    fn casual_strips_the_period_from_one_sentence() {
        assert_eq!(casual("Sounds good."), "Sounds good");
        assert_eq!(casual("I'll be there at 5."), "I'll be there at 5");
        assert_eq!(casual("ok. "), "ok ");
        assert_eq!(casual("Version 1.5 is out."), "Version 1.5 is out");
    }

    #[test]
    fn casual_keeps_other_endings_and_multiple_sentences() {
        for text in [
            "Are you coming?",
            "Nice!",
            "Wait...",
            "Sure. See you then.",
            "Great! See you then.",
            "no period",
            "",
            ".",
            "Bring snacks, e.g.",
            "Moved to the U.S.",
        ] {
            assert_eq!(casual(text), text);
        }
    }

    #[test]
    fn formal_and_literal_leave_text_alone() {
        for style in [WritingStyle::Formal, WritingStyle::Literal] {
            assert_eq!(style.finish("Sounds good."), "Sounds good.");
        }
    }

    #[test]
    fn names_round_trip() {
        for style in WritingStyle::ALL {
            assert_eq!(WritingStyle::parse(style.name()), Some(style));
        }
        assert_eq!(WritingStyle::parse(" Casual "), Some(WritingStyle::Casual));
        assert_eq!(WritingStyle::parse("shouty"), None);
    }

    #[test]
    fn literal_drops_casing_and_grammar_only() {
        let kept = WritingStyle::Literal.restrict(LOCAL_MODEL_STAGES);
        assert_eq!(kept, vec![Stage::Acronyms, Stage::WordSubstitution, Stage::FuzzyVocab]);
        assert!(WritingStyle::Literal.allows(Stage::LlmCorrection));
        assert!(!WritingStyle::Literal.allows(Stage::LlmFormat));
    }

    #[test]
    fn formal_and_casual_keep_every_stage() {
        for style in [WritingStyle::Formal, WritingStyle::Casual] {
            assert_eq!(style.restrict(LOCAL_MODEL_STAGES), LOCAL_MODEL_STAGES);
        }
    }
}
