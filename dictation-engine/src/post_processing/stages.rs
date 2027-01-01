use std::sync::Arc;

use tracing::{debug, warn};

use dictation_config::LlmCorrectionConfig;
use dictation_types::GuiControl;
use tokio::sync::broadcast;

use super::{
    AcronymProcessor, CredentialCache, FuzzyVocabularyProcessor, GrammarProcessor,
    LlmCorrectionProcessor, LlmFormatContext, LlmFormatProcessor, Pipeline, PunctuationProcessor,
    WordSubstitutionProcessor,
};
use crate::chat_server::ChatServer;
use crate::context::ContextBias;
use crate::user_dictionary::UserDictionary;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Acronyms,
    Punctuation,
    WordSubstitution,
    FuzzyVocab,
    Grammar,
    LlmCorrection,
    LlmFormat,
}

const ORDER: [Stage; 7] = [
    Stage::Acronyms,
    Stage::Punctuation,
    Stage::WordSubstitution,
    Stage::FuzzyVocab,
    Stage::Grammar,
    Stage::LlmCorrection,
    Stage::LlmFormat,
];

pub const LOCAL_MODEL_STAGES: &[Stage] = &[
    Stage::Acronyms,
    Stage::Punctuation,
    Stage::WordSubstitution,
    Stage::FuzzyVocab,
    Stage::Grammar,
];

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Acronyms => "acronyms",
            Stage::Punctuation => "punctuation",
            Stage::WordSubstitution => "word_substitution",
            Stage::FuzzyVocab => "fuzzy_vocab",
            Stage::Grammar => "grammar",
            Stage::LlmCorrection => "llm_correction",
            Stage::LlmFormat => "llm_format",
        }
    }

    pub fn parse(name: &str) -> Option<Stage> {
        ORDER.iter().copied().find(|s| s.name() == name)
    }

    pub fn runs_in_preview(self) -> bool {
        !matches!(self, Stage::Grammar | Stage::LlmCorrection | Stage::LlmFormat)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StageSwitches {
    pub acronyms: bool,
    pub punctuation: bool,
    pub word_substitution: bool,
    pub fuzzy_vocab: bool,
    pub grammar: bool,
    pub llm_format: bool,
}

impl Default for StageSwitches {
    fn default() -> Self {
        Self {
            acronyms: true,
            punctuation: true,
            word_substitution: true,
            fuzzy_vocab: true,
            grammar: true,
            llm_format: false,
        }
    }
}

impl StageSwitches {
    fn allows(&self, stage: Stage) -> bool {
        match stage {
            Stage::Acronyms => self.acronyms,
            Stage::Punctuation => self.punctuation,
            Stage::WordSubstitution => self.word_substitution,
            Stage::FuzzyVocab => self.fuzzy_vocab,
            Stage::Grammar => self.grammar,
            Stage::LlmCorrection => true,
            Stage::LlmFormat => self.llm_format,
        }
    }
}

pub fn parse_stage_list(value: Option<&str>) -> Option<Vec<Stage>> {
    let raw = value?.trim();
    if raw.eq_ignore_ascii_case("default") {
        return None;
    }
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        match Stage::parse(name) {
            Some(s) if !out.contains(&s) => out.push(s),
            Some(_) => {}
            None => warn!(
                "pipeline: unknown stage '{}' ignored (known: {})",
                name,
                ORDER.iter().map(|s| s.name()).collect::<Vec<_>>().join(", ")
            ),
        }
    }
    Some(out)
}

pub fn resolve_stages(
    declared: &[Stage],
    config_override: Option<&str>,
    switches: StageSwitches,
) -> Vec<Stage> {
    let listed = parse_stage_list(config_override);
    let runs_nothing = listed.as_ref().is_some_and(Vec::is_empty);
    let mut chosen = listed.unwrap_or_else(|| declared.to_vec());
    if !runs_nothing {
        chosen.push(Stage::LlmFormat);
    }
    ORDER.iter().copied().filter(|s| chosen.contains(s) && switches.allows(*s)).collect()
}

pub fn describe(stages: &[Stage]) -> String {
    if stages.is_empty() {
        "(none)".to_string()
    } else {
        stages.iter().map(|s| s.name()).collect::<Vec<_>>().join(" > ")
    }
}

#[derive(Clone, Default)]
pub struct StageContext {
    pub user_dict: Option<Arc<UserDictionary>>,
    pub word_sub: Option<WordSubstitutionProcessor>,
    pub llm: Option<LlmCorrectionConfig>,
    pub context: ContextBias,
    pub llm_credentials: CredentialCache,
    pub llm_format: Option<LlmFormatContext>,
}

impl StageContext {
    pub fn showing_formatting_on(mut self, overlay: &broadcast::Sender<GuiControl>) -> Self {
        if let Some(format) = &mut self.llm_format {
            format.overlay = Some(overlay.clone());
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelinePass {
    Preview,
    Final,
}

impl Pipeline {
    pub fn from_stages(stages: &[Stage], ctx: &StageContext, pass: PipelinePass) -> Self {
        let mut pipeline = Pipeline::new();
        for &stage in stages {
            if pass == PipelinePass::Preview && !stage.runs_in_preview() {
                continue;
            }
            match stage {
                Stage::Acronyms => pipeline.add_processor(Box::new(AcronymProcessor::new())),
                Stage::Punctuation => {
                    pipeline.add_processor(Box::new(PunctuationProcessor::new()))
                }
                Stage::WordSubstitution => match &ctx.word_sub {
                    Some(ws) => pipeline.add_processor(Box::new(ws.clone())),
                    None => debug!("pipeline: word_substitution listed but no rules loaded"),
                },
                Stage::FuzzyVocab => match &ctx.user_dict {
                    Some(d) => pipeline.add_processor(Box::new(
                        FuzzyVocabularyProcessor::with_context(Arc::clone(d), ctx.context.clone()),
                    )),
                    None => debug!("pipeline: fuzzy_vocab listed but no user dictionary"),
                },
                Stage::Grammar => pipeline.add_processor(Box::new(GrammarProcessor::new())),
                Stage::LlmCorrection => match &ctx.llm {
                    Some(cfg) if cfg.is_configured() => pipeline.add_processor(Box::new(
                        LlmCorrectionProcessor::new(
                            cfg.clone(),
                            ctx.user_dict.clone(),
                            ctx.llm_credentials.clone(),
                        ),
                    )),
                    _ => warn!(
                        "pipeline: llm_correction listed but [llm_correction] model is not set; skipping"
                    ),
                },
                Stage::LlmFormat => {
                    let Some(format) = &ctx.llm_format else {
                        debug!("pipeline: llm_format has no settings in this context");
                        continue;
                    };
                    match ChatServer::resolve(&format.server) {
                        Ok(server) => pipeline.add_processor(Box::new(LlmFormatProcessor::new(
                            server,
                            format.config.clone(),
                            format.category,
                            ctx.user_dict.clone(),
                            format.overlay.clone(),
                        ))),
                        Err(missing) => warn!("pipeline: llm_format needs {missing}; skipping"),
                    }
                }
            }
        }
        pipeline
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::post_processing::chat_mock;
    use crate::window_detect::AppCategory;
    use dictation_config::{CommandModeConfig, LlmFormatConfig};

    #[test]
    fn default_keyword_uses_engine_declaration() {
        let got = resolve_stages(LOCAL_MODEL_STAGES, Some("default"), StageSwitches::default());
        assert_eq!(got, LOCAL_MODEL_STAGES);
        let got = resolve_stages(LOCAL_MODEL_STAGES, None, StageSwitches::default());
        assert_eq!(got, LOCAL_MODEL_STAGES);
    }

    #[test]
    fn hosted_engine_declares_nothing() {
        assert!(resolve_stages(&[], None, StageSwitches::default()).is_empty());
    }

    #[test]
    fn override_replaces_declaration_and_is_reordered() {
        let got = resolve_stages(
            LOCAL_MODEL_STAGES,
            Some("llm_correction, acronyms"),
            StageSwitches::default(),
        );
        assert_eq!(got, vec![Stage::Acronyms, Stage::LlmCorrection]);
    }

    #[test]
    fn none_and_empty_mean_no_stages() {
        for v in ["none", "", "  "] {
            assert!(
                resolve_stages(LOCAL_MODEL_STAGES, Some(v), StageSwitches::default()).is_empty()
            );
        }
    }

    #[test]
    fn legacy_switch_removes_stage_everywhere() {
        let switches = StageSwitches { grammar: false, ..StageSwitches::default() };
        let got = resolve_stages(LOCAL_MODEL_STAGES, None, switches);
        assert!(!got.contains(&Stage::Grammar));
        assert_eq!(got.len(), LOCAL_MODEL_STAGES.len() - 1);
    }

    #[test]
    fn unknown_names_are_skipped() {
        let got = resolve_stages(&[], Some("grammar,bogus"), StageSwitches::default());
        assert_eq!(got, vec![Stage::Grammar]);
    }

    #[test]
    fn context_words_survive_the_local_final_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user_words.txt");
        let dict = Arc::new(UserDictionary::with_paths(path.clone(), None).unwrap());
        let context = ContextBias::default();
        let words = crate::context::ContextWords::spelled(&[
            ("hotword_trie", "hotword trie"),
            ("hyprctl", "hyprctl"),
        ]);
        assert!(context.begin_session().publish(words));
        let ctx = StageContext {
            user_dict: Some(Arc::clone(&dict)),
            context: context.clone(),
            ..StageContext::default()
        };
        let stages = resolve_stages(LOCAL_MODEL_STAGES, None, StageSwitches::default());
        let p = Pipeline::from_stages(&stages, &ctx, PipelinePass::Final);
        let out = p.process("open the hotword trie and run hyprctl").unwrap();
        assert!(out.contains("hotword_trie"), "{out}");
        assert!(out.contains("hyprctl"), "{out}");
        assert!(dict.app_words().is_empty());
        assert!(!path.exists());

        context.clear();
        let out = p.process("open the hotword trie").unwrap();
        assert!(!out.contains("hotword_trie"), "{out}");
    }

    #[test]
    fn unknown_acronyms_pass_the_rule_stages_unchanged() {
        let ctx = StageContext {
            user_dict: Some(Arc::new(UserDictionary::empty())),
            word_sub: Some(WordSubstitutionProcessor::empty()),
            ..StageContext::default()
        };
        let p = Pipeline::from_stages(LOCAL_MODEL_STAGES, &ctx, PipelinePass::Final);
        for input in ["Use NOMA for that.", "Use JWKIA S for that."] {
            assert_eq!(p.process(input).unwrap(), input);
        }
        assert_eq!(p.process("the a p i is down").unwrap(), "The API is down");
    }

    #[test]
    fn llm_format_follows_its_switch_only() {
        let on = StageSwitches { llm_format: true, ..StageSwitches::default() };
        assert!(!resolve_stages(LOCAL_MODEL_STAGES, None, StageSwitches::default())
            .contains(&Stage::LlmFormat));
        assert!(resolve_stages(&[], Some("llm_format"), StageSwitches::default()).is_empty());
        let local = resolve_stages(LOCAL_MODEL_STAGES, None, on);
        assert_eq!(local.last(), Some(&Stage::LlmFormat));
        assert_eq!(local.len(), LOCAL_MODEL_STAGES.len() + 1);
        assert_eq!(resolve_stages(&[], None, on), vec![Stage::LlmFormat]);
        assert!(resolve_stages(LOCAL_MODEL_STAGES, Some("none"), on).is_empty());
        assert!(resolve_stages(&[], Some(""), on).is_empty());
        assert_eq!(resolve_stages(&[], Some("default"), on), vec![Stage::LlmFormat]);
        assert_eq!(
            resolve_stages(&[], Some("llm_format, llm_correction"), on),
            vec![Stage::LlmCorrection, Stage::LlmFormat]
        );
    }

    fn format_ctx(endpoint: &str) -> StageContext {
        StageContext {
            llm_format: Some(LlmFormatContext {
                config: LlmFormatConfig { enabled: true, ..LlmFormatConfig::default() },
                server: CommandModeConfig {
                    endpoint: endpoint.into(),
                    model: "m".into(),
                    ..CommandModeConfig::default()
                },
                category: AppCategory::General,
                overlay: None,
            }),
            ..StageContext::default()
        }
    }

    #[test]
    fn only_a_context_with_an_overlay_shows_that_llm_format_runs() {
        let server = chat_mock::serve_reply("Hello there.");
        let (overlay, mut shown) = broadcast::channel(8);
        let run = |ctx: &StageContext| {
            Pipeline::from_stages(&[Stage::Punctuation, Stage::LlmFormat], ctx, PipelinePass::Final)
                .process("hello there")
                .unwrap()
        };
        run(&format_ctx(&server.url));
        assert!(shown.try_recv().is_err());
        run(&format_ctx(&server.url).showing_formatting_on(&overlay));
        assert!(matches!(shown.try_recv(), Ok(GuiControl::SetFormatting)));
        assert!(matches!(shown.try_recv(), Ok(GuiControl::SetTranscribing)));
        assert!(shown.try_recv().is_err());
    }

    #[test]
    fn llm_format_needs_a_backend_and_never_runs_in_preview() {
        let stages = [Stage::LlmFormat];
        assert!(Pipeline::from_stages(&stages, &StageContext::default(), PipelinePass::Final)
            .is_empty());
        assert!(Pipeline::from_stages(&stages, &format_ctx(""), PipelinePass::Final).is_empty());
        let ctx = format_ctx("http://127.0.0.1:1");
        assert_eq!(Pipeline::from_stages(&stages, &ctx, PipelinePass::Final).len(), 1);
        assert!(Pipeline::from_stages(&stages, &ctx, PipelinePass::Preview).is_empty());
    }

    #[test]
    fn disabled_llm_format_sends_nothing_even_when_listed() {
        let server = chat_mock::serve_reply("Changed.");
        let stages = resolve_stages(
            LOCAL_MODEL_STAGES,
            Some("acronyms, llm_format"),
            StageSwitches::default(),
        );
        assert_eq!(stages, vec![Stage::Acronyms]);
        let pipeline =
            Pipeline::from_stages(&stages, &format_ctx(&server.url), PipelinePass::Final);
        assert_eq!(pipeline.process("hello there").unwrap(), "hello there");
        assert_eq!(server.request_count(), 0);
    }

    #[test]
    fn none_sends_nothing_even_when_llm_format_is_on() {
        let server = chat_mock::serve_reply("Changed.");
        let on = StageSwitches { llm_format: true, ..StageSwitches::default() };
        let stages = resolve_stages(LOCAL_MODEL_STAGES, Some("none"), on);
        let pipeline =
            Pipeline::from_stages(&stages, &format_ctx(&server.url), PipelinePass::Final);
        assert_eq!(pipeline.process("um hello there").unwrap(), "um hello there");
        assert_eq!(server.request_count(), 0);
    }

    #[test]
    fn failed_llm_format_leaves_the_rule_output_unchanged() {
        let switches = StageSwitches { grammar: false, ..StageSwitches::default() };
        let input = "um the a p i is down";
        let rules = Pipeline::from_stages(
            &resolve_stages(LOCAL_MODEL_STAGES, None, switches),
            &StageContext::default(),
            PipelinePass::Final,
        )
        .process(input)
        .unwrap();

        let on = StageSwitches { llm_format: true, ..switches };
        let stages = resolve_stages(LOCAL_MODEL_STAGES, None, on);
        let server = chat_mock::serve(500, "{}".into(), std::time::Duration::ZERO);
        let out = Pipeline::from_stages(&stages, &format_ctx(&server.url), PipelinePass::Final)
            .process(input)
            .unwrap();
        assert_eq!(out, rules);
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn preview_pass_drops_final_only_stages() {
        let ctx = StageContext::default();
        let p =
            Pipeline::from_stages(&[Stage::Acronyms, Stage::Grammar], &ctx, PipelinePass::Preview);
        assert_eq!(p.len(), 1);
        let p =
            Pipeline::from_stages(&[Stage::Acronyms, Stage::Grammar], &ctx, PipelinePass::Final);
        assert_eq!(p.len(), 2);
    }
}
