use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use harper_core::spell::{Dictionary, MutableDictionary};

const MAX_SOURCE_CHARS: usize = 16_000;

const MIN_LEN: usize = 3;

const MAX_LEN: usize = 40;

const STOPWORDS: &[&str] = &[
    "bash",
    "bin",
    "cargo",
    "com",
    "config",
    "debug",
    "dev",
    "env",
    "eof",
    "err",
    "etc",
    "false",
    "fish",
    "git",
    "github",
    "http",
    "https",
    "info",
    "lib",
    "localhost",
    "mnt",
    "nil",
    "null",
    "opt",
    "org",
    "proc",
    "src",
    "stderr",
    "stdin",
    "stdout",
    "sudo",
    "sys",
    "tmp",
    "todo",
    "true",
    "txt",
    "usr",
    "var",
    "warn",
    "wezterm",
    "www",
    "zsh",
];

const CREDENTIAL_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk_",
    "sk-",
    "pk_",
    "rk_",
    "npm_",
    "xoxa-",
    "xoxb-",
    "xoxe-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "whsec_",
];

const CLOUD_KEY_ID_PREFIXES: &[&str] = &["AKIA", "ASIA"];

const MIN_SHARED_PART: usize = 3;

const MIN_ENCODED_RUN: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextWord {
    pub text: String,
    pub spoken: String,
    pub rare: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ContextWords {
    words: Arc<Vec<ContextWord>>,
}

impl std::fmt::Debug for ContextWords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ContextWords({} words)", self.words.len())
    }
}

impl ContextWords {
    pub fn new(words: Vec<ContextWord>) -> Self {
        Self { words: Arc::new(words) }
    }

    #[cfg(test)]
    pub fn spelled(words: &[(&str, &str)]) -> Self {
        Self::new(
            words
                .iter()
                .map(|(text, spoken)| ContextWord {
                    text: text.to_string(),
                    spoken: spoken.to_string(),
                    rare: true,
                })
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ContextWord> {
        self.words.iter()
    }

    pub fn hotwords(&self) -> Vec<String> {
        self.words.iter().filter(|w| w.rare).map(|w| w.spoken.clone()).collect()
    }

    pub fn glossary(&self) -> Vec<String> {
        self.words.iter().map(|w| w.text.clone()).collect()
    }

    pub fn shareable_glossary(&self) -> Vec<String> {
        self.words.iter().filter(|w| w.shareable()).map(|w| w.text.clone()).collect()
    }
}

impl ContextWord {
    pub fn shareable(&self) -> bool {
        let parts = split_identifier(&self.text);
        !parts.is_empty()
            && !looks_like_credential(&self.text)
            && parts
                .iter()
                .all(|p| p.chars().count() >= MIN_SHARED_PART && p.chars().all(char::is_alphabetic))
    }
}

pub fn extract(sources: &[&str], cap: usize) -> Vec<ContextWord> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut rejected: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for source in sources {
        if out.len() >= cap {
            break;
        }
        let source = without_encoded_runs(bounded(source));

        let mut found: HashMap<String, (ContextWord, usize, usize)> = HashMap::new();
        for (pos, token) in tokens(&source).enumerate() {
            let key = normalize(token);
            if seen.contains(&key) || rejected.contains(&key) {
                continue;
            }
            if let Some((_, count, last)) = found.get_mut(&key) {
                *count += 1;
                *last = pos;
                continue;
            }
            match classify(token) {
                Some(word) => {
                    found.insert(key, (word, 1, pos));
                }
                None => {
                    rejected.insert(key);
                }
            }
        }

        let mut ranked: Vec<_> = found.into_iter().collect();
        ranked.sort_by(|(_, (_, ca, la)), (_, (_, cb, lb))| cb.cmp(ca).then(lb.cmp(la)));
        for (key, (word, _, _)) in ranked {
            if out.len() >= cap {
                break;
            }
            seen.insert(key);
            out.push(word);
        }
    }
    out
}

fn bounded(s: &str) -> &str {
    if s.len() <= MAX_SOURCE_CHARS {
        return s;
    }
    let mut start = s.len() - MAX_SOURCE_CHARS;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn without_encoded_runs(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut copied = 0;
    for group in encoding_runs(text).chunk_by(|a, b| continues_run(&text[a.end..b.start])) {
        if group.iter().any(|run| looks_encoded(&text[run.clone()], &text[run.end..])) {
            kept.push_str(&text[copied..group[0].start]);
            copied = group[group.len() - 1].end;
        }
    }
    kept.push_str(&text[copied..]);
    kept
}

fn encoding_runs(text: &str) -> Vec<Range<usize>> {
    let in_run = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-');
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (at, c) in text.char_indices().filter(|(_, c)| in_run(*c)) {
        match runs.last_mut() {
            Some(run) if run.end == at => run.end += c.len_utf8(),
            _ => runs.push(at..at + c.len_utf8()),
        }
    }
    runs
}

fn continues_run(gap: &str) -> bool {
    gap.contains(['\n', '\\'])
        && gap.chars().all(|c| c.is_whitespace() || matches!(c, '=' | '"' | '\'' | '\\' | ','))
}

fn looks_encoded(run: &str, following: &str) -> bool {
    let is_padded = following.starts_with("==") && run.len() % 4 == 2;
    let chars_per_change = if run.contains(['+', '/']) { 5 } else { 3 };
    run.len() >= MIN_ENCODED_RUN && (is_padded || shape_churns(run, chars_per_change))
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .map(|t| t.trim_matches(|c| c == '_' || c == '-'))
        .filter(|t| !t.is_empty())
}

fn classify(token: &str) -> Option<ContextWord> {
    let len = token.chars().count();
    if !(MIN_LEN..=MAX_LEN).contains(&len) {
        return None;
    }
    let letters = token.chars().filter(|c| c.is_alphabetic()).count();
    let digits = token.chars().filter(|c| c.is_ascii_digit()).count();
    if letters < 2 || digits > letters {
        return None;
    }
    if looks_like_hash(token) || looks_like_credential(token) {
        return None;
    }
    let lower = token.to_lowercase();
    if STOPWORDS.contains(&lower.as_str()) {
        return None;
    }

    let parts = split_identifier(token);
    if parts.is_empty() || mostly_fragments(&parts) {
        return None;
    }
    let rare = parts.iter().any(|p| is_rare(p));
    let identifier = is_identifier(token);
    let keep = rare || (identifier && parts.len() >= 3);
    if !keep {
        return None;
    }
    Some(ContextWord { text: token.to_string(), spoken: parts.join(" "), rare })
}

fn is_identifier(token: &str) -> bool {
    if token.contains('_') {
        return true;
    }
    let chars: Vec<char> = token.chars().collect();
    let camel = chars.windows(2).any(|w| w[0].is_lowercase() && w[1].is_uppercase());
    let mixed_digits = chars.iter().any(|c| c.is_ascii_digit());
    camel || mixed_digits
}

fn looks_like_hash(token: &str) -> bool {
    token.len() >= 7
        && token.chars().all(|c| c.is_ascii_hexdigit())
        && (token.len() >= 8 || token.chars().any(|c| c.is_ascii_digit()))
}

fn looks_like_credential(token: &str) -> bool {
    CREDENTIAL_PREFIXES.iter().any(|p| token.starts_with(p))
        || looks_like_cloud_key_id(token)
        || churns_like_random(token)
        || looks_like_recovery_code(token)
}

fn looks_like_cloud_key_id(token: &str) -> bool {
    token.len() >= 16
        && CLOUD_KEY_ID_PREFIXES.iter().any(|p| token.starts_with(p))
        && token.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharShape {
    Lower,
    Upper,
    Digit,
    Other,
}

fn shape(c: char) -> CharShape {
    if c.is_ascii_digit() {
        CharShape::Digit
    } else if c.is_uppercase() {
        CharShape::Upper
    } else if c.is_lowercase() {
        CharShape::Lower
    } else {
        CharShape::Other
    }
}

fn churns_like_random(token: &str) -> bool {
    shape_churns(token, 3)
}

fn shape_churns(text: &str, chars_per_change: usize) -> bool {
    let mut changes = 0;
    let mut length = 0;
    for chunk in text.split(|c: char| !c.is_alphanumeric()) {
        let shapes: Vec<CharShape> = chunk.chars().map(shape).collect();
        length += shapes.len();
        changes += shapes.windows(2).filter(|w| w[0] != w[1]).count();
    }
    changes >= 4 && changes * chars_per_change >= length
}

fn looks_like_recovery_code(token: &str) -> bool {
    let chunks: Vec<&str> = token.split(['_', '-']).collect();
    let Some(first) = chunks.first() else { return false };
    chunks.len() >= 3
        && chunks.iter().all(|c| c.len() == first.len())
        && chunks.iter().any(|c| c.chars().any(|ch| ch.is_ascii_digit()))
}

fn mostly_fragments(parts: &[String]) -> bool {
    let short = parts.iter().filter(|p| p.chars().count() <= 2).count();
    parts.len() >= 4 && short * 2 >= parts.len()
}

fn split_identifier(token: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for chunk in token.split(['_', '-']).filter(|c| !c.is_empty()) {
        let chars: Vec<char> = chunk.chars().collect();
        let mut current = String::new();
        for (i, &c) in chars.iter().enumerate() {
            let prev = i.checked_sub(1).map(|j| chars[j]);
            let next = chars.get(i + 1).copied();
            let boundary = match prev {
                None => false,
                Some(p) => {
                    (p.is_lowercase() && c.is_uppercase())
                        || (p.is_uppercase()
                            && c.is_uppercase()
                            && next.is_some_and(|n| n.is_lowercase()))
                        || (p.is_alphabetic() != c.is_alphabetic())
                }
            };
            if boundary && !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            current.extend(c.to_lowercase());
        }
        if !current.is_empty() {
            parts.push(current);
        }
    }
    parts
}

fn is_rare(part: &str) -> bool {
    if part.chars().count() < MIN_LEN || !part.chars().all(char::is_alphabetic) {
        return false;
    }
    if STOPWORDS.contains(&part) {
        return false;
    }
    !english().contains_word_str(part) && !near_english_word(part)
}

fn near_english_word(word: &str) -> bool {
    const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyz";
    let chars: Vec<char> = word.chars().collect();
    let dict = english();
    let hit = |cand: &[char]| {
        let cand: String = cand.iter().collect();
        cand.chars().count() >= MIN_LEN && dict.contains_word_str(&cand)
    };
    for i in 0..chars.len() {
        let mut del = chars.clone();
        del.remove(i);
        if hit(&del) {
            return true;
        }
        if i + 1 < chars.len() {
            let mut swap = chars.clone();
            swap.swap(i, i + 1);
            if swap != chars && hit(&swap) {
                return true;
            }
        }
        for c in ALPHABET.chars() {
            if c != chars[i] {
                let mut sub = chars.clone();
                sub[i] = c;
                if hit(&sub) {
                    return true;
                }
            }
        }
    }
    for i in 0..=chars.len() {
        for c in ALPHABET.chars() {
            let mut ins = chars.clone();
            ins.insert(i, c);
            if hit(&ins) {
                return true;
            }
        }
    }
    false
}

pub fn warm() {
    english();
}

fn english() -> &'static Arc<MutableDictionary> {
    static DICT: OnceLock<Arc<MutableDictionary>> = OnceLock::new();
    DICT.get_or_init(MutableDictionary::curated)
}

fn normalize(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(words: &[ContextWord]) -> Vec<&str> {
        words.iter().map(|w| w.text.as_str()).collect()
    }

    #[test]
    fn common_english_and_stopwords_are_dropped() {
        let got = extract(&["the window is open and the user said hello", "sudo git usr"], 10);
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn rare_words_and_identifiers_are_kept() {
        let got = extract(&["run kubectl apply then open hotword_trie in WindowTarget"], 10);
        let t = texts(&got);
        assert!(t.contains(&"kubectl"), "{t:?}");
        assert!(t.contains(&"hotword_trie"), "{t:?}");
        assert!(!t.contains(&"apply"), "{t:?}");
        assert!(!t.contains(&"open"), "{t:?}");
    }

    #[test]
    fn common_word_identifiers_need_three_parts() {
        let got = extract(&["isEmpty WindowTarget get_user_id"], 10);
        assert_eq!(texts(&got), vec!["get_user_id"]);
        assert!(!got[0].rare);
    }

    #[test]
    fn short_numeric_and_hash_tokens_are_dropped() {
        let got = extract(&["ls -la v2 x86_64 2024-10-14 1f343c1 deadbeefcafe 42"], 10);
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn identifier_spoken_forms() {
        assert_eq!(split_identifier("WindowTarget"), vec!["window", "target"]);
        assert_eq!(split_identifier("hotword_trie"), vec!["hotword", "trie"]);
        assert_eq!(split_identifier("HTTPServer"), vec!["http", "server"]);
        assert_eq!(split_identifier("node-red"), vec!["node", "red"]);
        assert_eq!(split_identifier("hyprctl"), vec!["hyprctl"]);
        assert_eq!(split_identifier("utf8Decode"), vec!["utf", "8", "decode"]);
    }

    #[test]
    fn rare_flag_marks_acoustic_candidates() {
        let got = extract(&["hyprctl fetch_user_data"], 10);
        let hypr = got.iter().find(|w| w.text == "hyprctl").unwrap();
        assert!(hypr.rare);
        assert_eq!(hypr.spoken, "hyprctl");
        let ident = got.iter().find(|w| w.text == "fetch_user_data").unwrap();
        assert!(!ident.rare);
        assert_eq!(ident.spoken, "fetch user data");
        let words = ContextWords::new(got);
        assert_eq!(words.hotwords(), vec!["hyprctl"]);
        assert_eq!(words.glossary().len(), 2);
    }

    #[test]
    fn duplicates_are_merged_case_insensitively() {
        let got = extract(&["Hyprland hyprland HYPRLAND", "hyprland"], 10);
        assert_eq!(texts(&got), vec!["Hyprland"]);
    }

    #[test]
    fn earlier_sources_outrank_later_ones() {
        let got = extract(&["chezmoi", "kubectl kubectl kubectl"], 10);
        assert_eq!(texts(&got), vec!["chezmoi", "kubectl"]);
    }

    #[test]
    fn frequency_then_recency_ranks_within_a_source() {
        let got = extract(&["chezmoi kubectl hyprctl kubectl"], 10);
        assert_eq!(texts(&got), vec!["kubectl", "hyprctl", "chezmoi"]);
    }

    #[test]
    fn cap_is_respected() {
        let got = extract(&["chezmoi kubectl hyprctl pipewire wezterm nixos"], 3);
        assert_eq!(got.len(), 3);
        let got = extract(&["chezmoi kubectl", "hyprctl pipewire"], 3);
        assert_eq!(texts(&got), vec!["kubectl", "chezmoi", "pipewire"]);
    }

    #[test]
    fn empty_sources() {
        assert!(extract(&[], 10).is_empty());
        assert!(extract(&["", "   \n"], 10).is_empty());
    }

    #[test]
    fn paths_split_into_components() {
        let got = extract(&["nvim ./project/src/hotword_trie.rs"], 10);
        let t = texts(&got);
        assert!(t.contains(&"hotword_trie"), "{t:?}");
        assert!(!t.iter().any(|w| w.contains('/')), "{t:?}");
    }

    #[test]
    fn bounded_keeps_the_tail_on_a_char_boundary() {
        let s = format!("{}é{}", "a".repeat(MAX_SOURCE_CHARS), "kubectl");
        let b = bounded(&s);
        assert!(b.len() <= MAX_SOURCE_CHARS);
        assert!(b.ends_with("kubectl"));
    }

    const FAKE_SECRETS: &[&str] = &[
        "ghp_FAKEaB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0",
        "github_pat_FAKE0EXAMPLE1TOKEN",
        "sk_live_FAKE4aB7cD0eF3gH6iJ9",
        "sk-proj-FAKEexampleKEY",
        "glpat-FAKEnotAtoken",
        "npm_FAKEexample0token",
        "whsec_FAKEexample",
        "xoxb-0000-FAKE-EXAMPLE",
        "AKIAIOSFODNN7EXAMPLE",
        "ASIAFAKEFAKEEXAMPLE0",
        "Tr0ub4dor3x",
        "F4k3P4ssw0rd",
        "fake-7exa-mple-code",
        "bPxRfiCYEXAMPLEKEY",
        "wJalrXUtnFEMI",
    ];

    #[test]
    fn credential_shaped_tokens_are_dropped() {
        for fake in FAKE_SECRETS {
            assert!(classify(fake).is_none(), "{fake} was kept");
        }
        let screen = format!("export TOKEN={} && kubectl apply", FAKE_SECRETS.join(" "));
        assert_eq!(texts(&extract(&[&screen], 40)), vec!["kubectl"]);
        let aws_doc_example = "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let kept = texts(&extract(&[aws_doc_example], 40)).join(" ");
        assert!(!kept.contains("wJalr") && !kept.contains("bPxRfi"), "{kept}");
    }

    #[test]
    fn only_alphabetic_words_with_long_parts_are_shareable() {
        let screen = format!(
            "{} hunter2Secret K7MDENG utf8Decode get_user_id hotword_trie hyprctl Hyprland \
             fetch_user_data",
            FAKE_SECRETS.join(" ")
        );
        let words = ContextWords::new(extract(&[&screen], 100));
        let all = words.glossary();
        assert!(all.contains(&"hunter2Secret".to_string()), "{all:?}");
        let mut shared = words.shareable_glossary();
        shared.sort();
        assert_eq!(shared, vec!["Hyprland", "fetch_user_data", "hotword_trie", "hyprctl"]);
        for word in &all {
            if FAKE_SECRETS.iter().chain(&["hunter2Secret", "K7MDENG"]).any(|f| f == word) {
                assert!(!shared.contains(word), "{word} would be sent");
            }
        }
    }

    #[test]
    fn hand_built_secret_words_are_not_shareable() {
        let words = ContextWords::spelled(&[
            ("hunter2Secret", "hunter 2 secret"),
            ("ghp_FAKEFAKEFAKEFAKE", "ghp fakefakefakefake"),
            ("xkcd-plmq-7trw-zzvb", "xkcd plmq 7 trw zzvb"),
            ("hyprctl", "hyprctl"),
        ]);
        assert_eq!(words.shareable_glossary(), vec!["hyprctl"]);
    }

    #[test]
    fn typos_and_variants_of_english_words_are_dropped() {
        let got = extract(&["recieve the seperate definately teh hyprctl"], 10);
        assert_eq!(texts(&got), vec!["hyprctl"]);
        let got = extract(&["recieve_data"], 10);
        assert!(got.is_empty(), "{got:?}");
    }

    struct FakeRandom(u64);

    impl FakeRandom {
        fn next(&mut self) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize
        }

        fn base64(&mut self, len: usize) -> String {
            const ALPHABET: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            (0..len).map(|_| char::from(ALPHABET[self.next() % ALPHABET.len()])).collect()
        }

        fn base64_lines(&mut self, lines: usize, width: usize, last: usize) -> String {
            let mut rows: Vec<String> = (0..lines).map(|_| self.base64(width)).collect();
            rows.push(format!("{}==", self.base64(last)));
            rows.join("\n")
        }
    }

    fn screens_that_share(samples: usize, screen: impl Fn(&mut FakeRandom) -> String) -> usize {
        let mut random = FakeRandom(7);
        (0..samples)
            .filter(|_| {
                let words = ContextWords::new(extract(&[&screen(&mut random)], 100));
                !words.shareable_glossary().is_empty()
            })
            .count()
    }

    #[test]
    fn pieces_of_encoded_secrets_are_never_shared() {
        type Screen = fn(&mut FakeRandom) -> String;
        let screens: &[(&str, usize, Screen)] = &[
            ("bare 40", 1000, |r| r.base64(40)),
            ("bare 44", 1000, |r| format!("{}=", r.base64(43))),
            ("bare 24", 1000, |r| format!("{}==", r.base64(22))),
            ("bare 24 without padding", 1000, |r| r.base64(24)),
            ("bare 32", 1000, |r| r.base64(32)),
            ("assignment", 1000, |r| format!("SECRET_KEY={}", r.base64(40))),
            ("double quotes", 1000, |r| format!("SECRET_KEY=\"{}\"", r.base64(40))),
            ("json", 1000, |r| format!("{{\"secret\": \"{}\"}}", r.base64(40))),
            ("wrapped by the terminal", 1000, |r| {
                format!("SECRET_KEY={}\n{}", r.base64(6), r.base64(34))
            }),
            ("json key file", 100, |r| r.base64_lines(25, 64, 18).replace('\n', "\\n")),
            ("quoted lines", 100, |r| r.base64_lines(25, 64, 18).replace('\n', "\"\n\"")),
            ("key file", 100, |r| r.base64_lines(25, 64, 18)),
            ("indented key file", 100, |r| r.base64_lines(25, 64, 18).replace('\n', "\n    ")),
            ("key file cut by the text window", 100, |r| {
                format!("{}\n{}", r.base64(9), r.base64_lines(10, 64, 18))
            }),
        ];
        let leaks: Vec<(&str, usize)> = screens
            .iter()
            .map(|(name, samples, screen)| (*name, screens_that_share(*samples, screen)))
            .filter(|(_, leaked)| *leaked > 0)
            .collect();
        assert!(leaks.is_empty(), "{leaks:?}");
    }

    #[test]
    fn long_paths_and_names_next_to_plain_text_are_kept() {
        let screen = "./project/crates/dictation/src/context/hotword_trie\n\
                      wayland-voice-dictation-hyprctl-helper\nkubectl\nrun chezmoi";
        let t = extract(&[screen], 10);
        let t = texts(&t);
        for word in ["hotword_trie", "wayland-voice-dictation-hyprctl-helper", "kubectl", "chezmoi"]
        {
            assert!(t.contains(&word), "{word} is missing from {t:?}");
        }
    }

    #[test]
    fn words_around_an_encoded_secret_are_kept() {
        let secret = FakeRandom(3).base64(40);
        let screen = format!("run kubectl apply\nexport SECRET_KEY=\"{secret}\" && hyprctl reload");
        let got = extract(&[&screen], 10);
        assert!(texts(&got).contains(&"kubectl"), "{got:?}");
        assert!(texts(&got).contains(&"hyprctl"), "{got:?}");
    }
}
