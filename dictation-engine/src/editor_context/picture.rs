use std::collections::BTreeMap;

use super::file_kind::{self, FileKind};
use super::placement::Placement;

const TITLE_AND_TABS_PERCENT: u32 = 15;
const STATUS_BAR_PERCENT: u32 = 8;

pub struct WindowPicture {
    height: u32,
    lines: Vec<Line>,
}

struct Line {
    top: u32,
    bottom: u32,
    words: Vec<String>,
}

impl WindowPicture {
    pub fn from_tesseract_tsv(tsv: &str) -> Self {
        let mut height = 0;
        let mut lines: BTreeMap<[u32; 4], Line> = BTreeMap::new();
        for row in tsv.lines() {
            let columns: Vec<&str> = row.splitn(12, '\t').collect();
            let number = |i: usize| columns.get(i).and_then(|c| c.parse::<u32>().ok());
            let (Some(level), Some(top), Some(tall)) = (number(0), number(7), number(9)) else {
                continue;
            };
            let bottom = top.saturating_add(tall);
            height = height.max(bottom);
            let word = columns.get(11).map_or("", |w| w.trim());
            if level != 5 || word.is_empty() {
                continue;
            }
            let key = [1, 2, 3, 4].map(|i| number(i).unwrap_or_default());
            let line = lines.entry(key).or_insert(Line { top, bottom, words: Vec::new() });
            line.top = line.top.min(top);
            line.bottom = line.bottom.max(bottom);
            line.words.push(word.to_string());
        }
        Self { height, lines: lines.into_values().collect() }
    }

    pub fn file(&self) -> Option<FileKind> {
        let mut seen: BTreeMap<String, (usize, FileKind)> = BTreeMap::new();
        let words = self.lines.iter().filter(|line| self.is_frame(line)).flat_map(|l| &l.words);
        for (name, kind) in words.filter_map(|word| file_kind::file_name(word)) {
            seen.entry(name).or_insert((0, kind)).0 += 1;
        }
        let kinds: Vec<(usize, FileKind)> = seen.into_values().collect();
        let (most, kind) = *kinds.iter().max_by_key(|(count, _)| *count)?;
        let undisputed = kinds.iter().all(|(count, other)| *other == kind || *count < most);
        undisputed.then_some(kind)
    }

    pub fn placement(&self) -> Option<Placement> {
        let (line_number, column) = self
            .lines
            .iter()
            .filter(|line| self.is_status_bar(line))
            .find_map(|line| cursor_position(&line.words))?;
        if column == 1 {
            return Some(Placement::SentenceStart);
        }
        let mut numbered = self
            .lines
            .iter()
            .filter(|line| !self.is_frame(line))
            .filter(|line| line.words.first().is_some_and(|w| w.parse() == Ok(line_number)));
        let line = numbered.next()?;
        if numbered.next().is_some() {
            return None;
        }
        let text = line.words[1..].join(" ");
        let cursor_is_at_the_end = column > text.chars().count();
        cursor_is_at_the_end.then(|| Placement::after(&text))
    }

    fn is_frame(&self, line: &Line) -> bool {
        line.bottom.saturating_mul(100) <= self.height.saturating_mul(TITLE_AND_TABS_PERCENT)
            || self.is_status_bar(line)
    }

    fn is_status_bar(&self, line: &Line) -> bool {
        line.top.saturating_mul(100) >= self.height.saturating_mul(100 - STATUS_BAR_PERCENT)
    }
}

fn cursor_position(words: &[String]) -> Option<(usize, usize)> {
    labelled_position(words).or_else(|| words.iter().find_map(|word| colon_position(word)))
}

fn colon_position(word: &str) -> Option<(usize, usize)> {
    let (line, column) = word.split_once(':')?;
    Some((line.parse().ok()?, column.parse().ok()?))
}

fn labelled_position(words: &[String]) -> Option<(usize, usize)> {
    words.windows(4).find_map(|part| {
        let line = matches!(part[0].as_str(), "Ln" | "Line");
        let column = matches!(part[2].as_str(), "Col" | "Column");
        if !line || !column {
            return None;
        }
        let number = |word: &str| word.trim_matches(|c: char| !c.is_ascii_digit()).parse().ok();
        Some((number(&part[1])?, number(&part[3])?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAB: u32 = 20;
    const BODY: u32 = 500;
    const STATUS: u32 = 980;

    fn picture(lines: &[(u32, &str)]) -> WindowPicture {
        let mut tsv = String::from(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
             1\t1\t0\t0\t0\t0\t0\t0\t1600\t1000\t-1\t\n",
        );
        for (line, (top, text)) in lines.iter().enumerate() {
            for (word, text) in text.split(' ').enumerate() {
                let left = word * 50;
                tsv +=
                    &format!("5\t1\t1\t1\t{line}\t{word}\t{left}\t{top}\t40\t15\t91.5\t{text}\n");
            }
        }
        WindowPicture::from_tesseract_tsv(&tsv)
    }

    #[test]
    fn the_file_comes_from_the_tab_and_not_from_the_text() {
        let window = picture(&[(TAB, "main.rs x"), (BODY, "see notes.md and plan.md")]);
        assert_eq!(window.file(), Some(FileKind::Code));
        assert_eq!(picture(&[(BODY, "see main.rs")]).file(), None);
        assert_eq!(picture(&[]).file(), None);
    }

    #[test]
    fn among_several_tabs_the_most_named_file_wins() {
        let open = picture(&[(TAB, "main.rs notes.md"), (TAB + 30, "src > main.rs")]);
        assert_eq!(open.file(), Some(FileKind::Code));
        assert_eq!(picture(&[(TAB, "main.rs notes.md")]).file(), None);
        assert_eq!(picture(&[(TAB, "main.rs lib.rs")]).file(), Some(FileKind::Code));
    }

    #[test]
    fn the_status_bar_and_line_numbers_place_the_cursor() {
        for (text, status, want) in [
            ("12 // TODO: first", "Ln 12, Col 20", Some(Placement::MidSentence)),
            ("12 // TODO: first", "12:20 Rust", Some(Placement::MidSentence)),
            ("12 //", "Ln 12, Col 8", Some(Placement::SentenceStart)),
            ("12 // TODO: first", "Ln 12, Col 1", Some(Placement::SentenceStart)),
            ("12 // TODO: first", "Ln 12, Col 5", None),
            ("13 // TODO: first", "Ln 12, Col 20", None),
            ("12 // TODO: first", "UTF-8 Rust", None),
        ] {
            let window = picture(&[(BODY, text), (STATUS, status)]);
            assert_eq!(window.placement(), want, "{text} | {status}");
        }
    }

    #[test]
    fn two_lines_with_the_same_number_place_nothing() {
        let window = picture(&[(BODY, "12 // a"), (BODY + 40, "12 b"), (STATUS, "Ln 12, Col 20")]);
        assert_eq!(window.placement(), None);
    }

    #[test]
    fn broken_output_names_nothing() {
        for tsv in
            ["", "Error opening data file", "5\t1\t1", "5\t1\t1\t1\t1\t1\t0\tx\t1\t1\t9\tmain.rs"]
        {
            let window = WindowPicture::from_tesseract_tsv(tsv);
            assert_eq!(window.file(), None);
            assert_eq!(window.placement(), None);
        }
    }
}
