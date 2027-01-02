use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

use super::placement::is_line_number;

const LINE_HEIGHTS: RangeInclusive<usize> = 14..=90;
const MAX_CARET_WIDTH: usize = 6;
const SAME_COLOUR: u32 = 12;
const OTHER_COLOUR: u32 = 90;
const FAINTEST_INK: u32 = 20;
const FAINTEST_FULL_INK: u32 = 40;
const LEAST_REACH_BELOW_THE_NUMBER_IN_PERCENT: usize = 5;
const EDGE_REACH_IN_LINE_HEIGHTS: usize = 2;

pub struct Screen {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Caret {
    x: usize,
    top: usize,
    height: usize,
}

impl Caret {
    fn is_in_a_row_with(&self, other: &Caret) -> bool {
        let apart = self.x.abs_diff(other.x);
        let overlaps = self.top < other.top + other.height && other.top < self.top + self.height;
        let is_as_tall = other.height * 10 >= self.height * 7;
        (MAX_CARET_WIDTH + 1..self.height * 3).contains(&apart) && overlaps && is_as_tall
    }
}

pub struct LineBeforeCaret {
    pub image: Vec<u8>,
    edges: Vec<usize>,
    top: usize,
    bottom: usize,
}

#[derive(Clone, Copy)]
struct Word<'a> {
    left: usize,
    bottom: usize,
    text: &'a str,
}

impl LineBeforeCaret {
    pub fn text_after_line_number(&self, tsv: &str) -> Option<String> {
        let words = words_with_position(tsv);
        let mut sections: Vec<Vec<Word>> = vec![Vec::new(); self.edges.len() + 1];
        for word in words {
            sections[self.edges.partition_point(|edge| *edge <= word.left)].push(word);
        }
        let last = sections.len() - 1;
        let pane = sections[..last]
            .iter()
            .rposition(|section| ends_a_pane(section))
            .map_or(0, |before| before + 1);
        let words = sections[pane..].concat();
        let number = words.iter().position(|word| is_line_number(word.text))?;
        self.reaches_below(&words[number]).then(|| joined(&words[number + 1..]))
    }

    fn reaches_below(&self, number: &Word) -> bool {
        let reach = self.bottom.saturating_sub(number.bottom);
        reach * 100 >= (self.bottom - self.top) * LEAST_REACH_BELOW_THE_NUMBER_IN_PERCENT
    }
}

fn words_with_position(tsv: &str) -> Vec<Word<'_>> {
    tsv.lines()
        .filter_map(|row| {
            let columns: Vec<&str> = row.splitn(12, '\t').collect();
            let text = columns.get(11)?.trim();
            (columns[0] == "5" && !text.is_empty()).then_some(())?;
            let number = |at: usize| columns[at].parse::<usize>().ok();
            Some(Word { left: number(6)?, bottom: number(7)? + number(9)?, text })
        })
        .collect()
}

fn ends_a_pane(section: &[Word]) -> bool {
    let has_letters = |word: &Word| word.text.chars().filter(|c| c.is_alphabetic()).count() >= 2;
    match section {
        [] => false,
        [first, rest @ ..] if is_line_number(first.text) => rest.iter().any(has_letters),
        _ => true,
    }
}

fn joined(words: &[Word]) -> String {
    words.iter().map(|word| word.text).collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
pub struct CaretSearch {
    pictures: usize,
    seen: HashMap<Caret, usize>,
}

impl CaretSearch {
    pub fn line_before_caret(&mut self, screen: &Screen) -> Option<LineBeforeCaret> {
        self.add(&screen.carets());
        self.blinking().map(|caret| screen.line_before(&caret))
    }

    fn add(&mut self, carets: &[Caret]) {
        self.pictures += 1;
        for caret in carets {
            *self.seen.entry(*caret).or_default() += 1;
        }
    }

    fn blinking(&self) -> Option<Caret> {
        self.seen
            .iter()
            .filter(|(_, times)| (2..self.pictures).contains(*times))
            .map(|(caret, _)| *caret)
            .max_by_key(|caret| (caret.height, caret.top, caret.x))
    }
}

type Colour = [u8; 3];

fn difference(a: Colour, b: Colour) -> u32 {
    a.iter().zip(b).map(|(a, b)| u32::from(a.abs_diff(b))).sum()
}

impl Screen {
    pub fn from_ppm(image: &[u8]) -> Option<Self> {
        let mut fields = image.splitn(4, |byte| byte.is_ascii_whitespace());
        let (format, width, height) = (fields.next()?, fields.next()?, fields.next()?);
        let (depth, pixels) = fields.next()?.split_at_checked(4)?;
        if format != b"P6" || depth != b"255\n" {
            return None;
        }
        let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse::<usize>().ok();
        let (width, height) = (number(width)?, number(height)?);
        let size = width.checked_mul(height)?.checked_mul(3)?;
        (pixels.len() == size).then(|| Self { width, height, rgb: pixels.to_vec() })
    }

    fn carets(&self) -> Vec<Caret> {
        let mut carets = Vec::new();
        for x in 1..self.width.saturating_sub(MAX_CARET_WIDTH) {
            let mut y = 0;
            while y < self.height {
                let top = y;
                let colour = self.colour(x, top);
                y += 1;
                while y < self.height && difference(self.colour(x, y), colour) <= SAME_COLOUR {
                    y += 1;
                }
                let caret = Caret { x, top, height: y - top };
                if LINE_HEIGHTS.contains(&caret.height) && self.is_thin_bar(&caret) {
                    carets.push(caret);
                }
            }
        }
        let stands_alone =
            |caret: &Caret| !carets.iter().any(|other| caret.is_in_a_row_with(other));
        carets.iter().filter(|caret| stands_alone(caret)).copied().collect()
    }

    fn is_thin_bar(&self, caret: &Caret) -> bool {
        let Caret { x, height, .. } = *caret;
        let has_left_edge =
            self.stands_out(caret, x - 1) || (x > 1 && self.stands_out(caret, x - 2));
        has_left_edge
            && (1..=MAX_CARET_WIDTH)
                .find(|width| self.stands_out(caret, x + width))
                .is_some_and(|width| (width * 6..=width * 16).contains(&height))
    }

    fn stands_out(&self, caret: &Caret, beside: usize) -> bool {
        let rows = caret.top..caret.top + caret.height;
        let different = rows
            .filter(|&y| {
                difference(self.colour(caret.x, y), self.colour(beside, y)) >= OTHER_COLOUR
            })
            .count();
        different * 10 >= caret.height * 9
    }

    fn colour(&self, x: usize, y: usize) -> Colour {
        let at = (y * self.width + x) * 3;
        [self.rgb[at], self.rgb[at + 1], self.rgb[at + 2]]
    }

    fn brightness(&self, x: usize, y: usize) -> i32 {
        let [red, green, blue] = self.colour(x, y).map(i32::from);
        (red * 3 + green * 6 + blue) / 10
    }

    fn line_before(&self, caret: &Caret) -> LineBeforeCaret {
        let (width, height) = (caret.x.saturating_sub(1).max(1), caret.height);
        let ink = self.ink_before(caret, width);
        let full_ink = full_ink(&ink) as f32;
        let at = |x: usize, y: usize| ink[y.min(height - 1) * width + x.min(width - 1)] as f32;

        let enlarged = match height {
            0..30 => 4,
            30..60 => 2,
            _ => 1,
        };
        let margin = height * enlarged / 2;
        let out_width = width * enlarged + 2 * margin;
        let out_height = height * enlarged + 2 * margin;
        let mut grey = vec![u8::MAX; out_width * out_height];
        for out_y in 0..height * enlarged {
            let (y, down) = (out_y / enlarged, (out_y % enlarged) as f32 / enlarged as f32);
            for out_x in 0..width * enlarged {
                let (x, right) = (out_x / enlarged, (out_x % enlarged) as f32 / enlarged as f32);
                let upper = at(x, y) * (1.0 - right) + at(x + 1, y) * right;
                let lower = at(x, y + 1) * (1.0 - right) + at(x + 1, y + 1) * right;
                let ink = (upper * (1.0 - down) + lower * down) / full_ink;
                grey[(out_y + margin) * out_width + out_x + margin] =
                    u8::MAX - (ink.min(1.0) * 255.0) as u8;
            }
        }
        let mut image = format!("P5\n{out_width} {out_height}\n255\n").into_bytes();
        image.extend(grey);
        let edges = self.edges_before(caret, width).iter().map(|x| margin + x * enlarged).collect();
        LineBeforeCaret { image, edges, top: margin, bottom: margin + height * enlarged }
    }

    fn edges_before(&self, caret: &Caret, width: usize) -> Vec<usize> {
        let reach = caret.height * EDGE_REACH_IN_LINE_HEIGHTS;
        let bottom = caret.top + caret.height;
        let with_lines_above = caret.top.saturating_sub(reach)..bottom;
        let with_lines_below = caret.top..(bottom + reach).min(self.height);
        (1..width)
            .filter(|&x| {
                self.is_edge(x, with_lines_above.clone())
                    || self.is_edge(x, with_lines_below.clone())
            })
            .collect()
    }

    fn is_edge(&self, x: usize, rows: Range<usize>) -> bool {
        let colour = self.colour(x, rows.start);
        let is_even = rows.clone().all(|y| difference(self.colour(x, y), colour) <= SAME_COLOUR);
        let different_on_the_left = || {
            rows.clone()
                .filter(|&y| difference(self.colour(x - 1, y), colour) > SAME_COLOUR)
                .count()
        };
        is_even && different_on_the_left() * 10 >= rows.len() * 9
    }

    fn ink_before(&self, caret: &Caret, width: usize) -> Vec<u32> {
        let rows = caret.top..caret.top + caret.height;
        let is_guide_line: Vec<bool> = (0..width)
            .map(|x| {
                let top = self.colour(x, caret.top);
                rows.clone().all(|y| difference(self.colour(x, y), top) <= SAME_COLOUR)
            })
            .collect();
        rows.flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| {
                if is_guide_line[x] {
                    0
                } else {
                    self.brightness(x, y).abs_diff(self.brightness(x, caret.top))
                }
            })
            .collect()
    }
}

fn full_ink(ink: &[u32]) -> u32 {
    let mut visible: Vec<u32> = ink.iter().copied().filter(|ink| *ink > FAINTEST_INK).collect();
    visible.sort_unstable();
    visible.get(visible.len() * 8 / 10).copied().unwrap_or(u32::MAX).max(FAINTEST_FULL_INK)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DARK: Colour = [30, 30, 30];
    const LIGHT: Colour = [230, 230, 230];

    fn screen(width: usize, height: usize, bars: &[(usize, usize, usize, usize)]) -> Screen {
        let mut image = format!("P6\n{width} {height}\n255\n").into_bytes();
        for y in 0..height {
            for x in 0..width {
                let lit = bars.iter().any(|&(left, top, wide, tall)| {
                    (left..left + wide).contains(&x) && (top..top + tall).contains(&y)
                });
                image.extend(if lit { LIGHT } else { DARK });
            }
        }
        Screen::from_ppm(&image).unwrap()
    }

    fn found(bar: (usize, usize, usize, usize)) -> Option<Caret> {
        screen(120, 120, &[bar]).carets().first().copied()
    }

    #[test]
    fn a_thin_bar_of_one_line_is_the_caret() {
        assert_eq!(found((60, 40, 2, 19)), Some(Caret { x: 60, top: 40, height: 19 }));
        assert_eq!(found((60, 40, 2, 24)), Some(Caret { x: 60, top: 40, height: 24 }));
        assert_eq!(found((60, 40, 4, 38)), Some(Caret { x: 60, top: 40, height: 38 }));
    }

    #[test]
    fn letters_boxes_and_guide_lines_are_no_caret() {
        for bar in [(60, 40, 2, 11), (60, 40, 10, 19), (60, 10, 1, 100), (60, 40, 1, 24)] {
            assert_eq!(found(bar), None, "{bar:?}");
        }
    }

    #[test]
    fn bars_that_stand_in_a_row_are_no_caret() {
        let bars = [(40, 40, 2, 20), (55, 42, 2, 18), (70, 38, 2, 22)];
        assert!(screen(120, 120, &bars).carets().is_empty());
        let short_letter_beside = [(40, 44, 2, 14), (60, 30, 4, 40)];
        let carets = screen(120, 120, &short_letter_beside).carets();
        assert!(carets.contains(&Caret { x: 60, top: 30, height: 40 }));
    }

    #[test]
    fn the_bar_that_blinks_is_the_caret() {
        let bar = Caret { x: 90, top: 10, height: 30 };
        let caret = Caret { x: 60, top: 40, height: 19 };
        let mut search = CaretSearch::default();
        search.add(&[bar, caret]);
        search.add(&[bar, caret]);
        assert_eq!(search.blinking(), None);
        search.add(&[bar]);
        assert_eq!(search.blinking(), Some(caret));
    }

    #[test]
    fn a_bar_seen_once_is_no_blinking_caret() {
        let mut search = CaretSearch::default();
        search.add(&[Caret { x: 60, top: 40, height: 19 }]);
        search.add(&[]);
        assert_eq!(search.blinking(), None);
    }

    const LETTER_B: [&str; 20] = [
        "##........",
        "##........",
        "##........",
        "##........",
        "##........",
        "##........",
        "##.#####..",
        "##.######.",
        "###...###.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##.....##.",
        "##....###.",
        "########..",
        "##.#####..",
    ];

    fn letters(places: &[(usize, usize)]) -> Vec<(usize, usize, usize, usize)> {
        let pixels = LETTER_B.iter().enumerate().flat_map(|(y, row)| {
            row.char_indices().filter(|(_, ink)| *ink == '#').map(move |(x, _)| (x, y))
        });
        let pixels: Vec<_> = pixels.collect();
        let at = |(left, top): &(usize, usize)| {
            let (left, top) = (*left, *top);
            pixels.iter().map(move |(x, y)| (left + x, top + y, 1, 1)).collect::<Vec<_>>()
        };
        places.iter().flat_map(at).collect()
    }

    #[test]
    fn letters_that_stay_are_no_caret_without_a_bar_that_blinks() {
        let text = letters(&[(20, 10), (110, 60)]);
        let block = (60, 100, 16, 36);
        let steady_bar = (60, 100, 2, 30);
        for extra in [None, Some(block), Some(steady_bar)] {
            let bars: Vec<_> = text.iter().copied().chain(extra).collect();
            let screen = screen(220, 150, &bars);
            assert!(screen.carets().len() >= 2, "the stems look like bars");
            let mut search = CaretSearch::default();
            for _ in 0..12 {
                assert!(search.line_before_caret(&screen).is_none(), "{extra:?}");
            }
        }
    }

    #[test]
    fn the_bar_that_blinks_is_found_among_letters() {
        let text = letters(&[(20, 10), (110, 60)]);
        let with_bar: Vec<_> = text.iter().copied().chain([(60, 100, 2, 30)]).collect();
        let (on, off) = (screen(220, 150, &with_bar), screen(220, 150, &text));
        let mut search = CaretSearch::default();
        assert!(search.line_before_caret(&on).is_none());
        assert!(search.line_before_caret(&on).is_none());
        let line = search.line_before_caret(&off).unwrap();
        assert_eq!(line.bottom - line.top, 30 * 2);
    }

    #[test]
    fn a_bar_that_ends_with_its_line_number_is_a_letter() {
        for (number_bottom, want) in [(100, Some("let a")), (112, Some("let a")), (118, None)] {
            let tsv = format!(
                "5\t1\t1\t1\t1\t1\t10\t50\t45\t{}\t91.5\t12\n\
                 5\t1\t1\t1\t1\t2\t90\t50\t45\t50\t91.5\tlet\n\
                 5\t1\t1\t1\t1\t3\t150\t50\t45\t50\t91.5\ta\n",
                number_bottom - 50
            );
            let read = line_with_edges(Vec::new()).text_after_line_number(&tsv);
            assert_eq!(read.as_deref(), want, "{number_bottom}");
        }
    }

    fn line_with_edges(edges: Vec<usize>) -> LineBeforeCaret {
        LineBeforeCaret { image: Vec::new(), edges, top: 40, bottom: 120 }
    }

    #[test]
    fn the_line_before_the_caret_is_dark_ink_without_guide_lines() {
        let screen = screen(120, 120, &[(10, 0, 1, 120), (30, 45, 8, 8), (60, 40, 2, 20)]);
        let caret = screen.carets()[0];
        let image = screen.line_before(&caret).image;
        let header = b"P5\n316 160\n255\n";
        assert!(image.starts_with(header));
        let grey = |x: usize, y: usize| image[header.len() + y * 316 + x];
        let margin = 40;
        assert_eq!(grey(margin + 33 * 4, margin + 8 * 4), 0, "ink");
        assert_eq!(grey(margin + 10 * 4, margin + 8 * 4), 255, "guide line");
        assert_eq!(grey(margin + 50 * 4, margin + 8 * 4), 255, "empty");
    }

    #[test]
    fn a_caret_at_the_left_edge_gives_an_image() {
        let screen = screen(40, 60, &[(1, 20, 2, 20)]);
        for caret in screen.carets() {
            assert!(screen.line_before(&caret).image.starts_with(b"P5\n"));
        }
    }

    #[test]
    fn broken_images_are_refused() {
        for image in [&b""[..], b"P6", b"P5\n1 1\n255\n\0\0\0", b"P6\n2 2\n255\n\0", b"P6\n1 1\n25"]
        {
            assert!(Screen::from_ppm(image).is_none());
        }
        assert!(screen(3, 3, &[]).carets().is_empty());
    }

    #[test]
    fn only_a_numbered_line_is_a_line_of_the_file() {
        for (sections, want) in [
            (&["12 // TODO: first"][..], Some("// TODO: first")),
            (&["parser.rs 12 let a = 3"], Some("let a = 3")),
            (&["24"], Some("")),
            (&["Plan, search, build"], None),
            (&[""], None),
        ] {
            assert_eq!(read(sections).as_deref(), want, "{sections:?}");
        }
    }

    #[test]
    fn only_the_pane_of_the_caret_is_read() {
        for (sections, want) in [
            (&["17 fn main() {", "40"][..], Some("")),
            (&["17 let total = count;", "40"], Some("")),
            (&["17 let total = count;", "40 // TODO: first"], Some("// TODO: first")),
            (&["parser.rs", "17 let total = count;", "40 //"], Some("//")),
            (&["17 let total = count;", ""], None),
            (&["17 let total = count;", "Plan, search"], None),
            (&["17", "40 let sum ="], Some("40 let sum =")),
            (&["2- // keep this value", "2+"], Some("")),
            (&["2\u{2014} // keep this value", "2+ let sum ="], Some("let sum =")),
        ] {
            assert_eq!(read(sections).as_deref(), want, "{sections:?}");
        }
    }

    #[test]
    fn a_guide_line_in_the_indent_does_not_end_the_pane() {
        for (sections, want) in [
            (&["12", "", "// TODO: first"][..], "// TODO: first"),
            (&["parser.rs", "12 +", "", "let sum ="], "+ let sum ="),
            (&["12", "", ""], ""),
        ] {
            assert_eq!(read(sections).as_deref(), Some(want), "{sections:?}");
        }
    }

    #[test]
    fn a_pane_border_is_an_edge_and_a_letter_is_not() {
        let screen = screen(200, 120, &[(40, 0, 1, 120), (70, 44, 2, 12), (100, 40, 2, 20)]);
        let caret = screen.carets()[0];
        let margin = 40;
        assert_eq!(screen.line_before(&caret).edges, [margin + 40 * 4, margin + 41 * 4]);
    }

    #[test]
    fn a_pane_border_counts_on_the_first_and_the_last_line_of_a_pane() {
        for (top, tall) in [(40, 80), (0, 60)] {
            let screen = screen(200, 120, &[(40, top, 1, tall), (100, 40, 2, 20)]);
            let caret = *screen.carets().last().unwrap();
            assert_eq!(caret.x, 100);
            assert_eq!(screen.line_before(&caret).edges.len(), 2, "{top}");
        }
    }

    fn read(sections: &[&str]) -> Option<String> {
        let mut tsv = String::from("level\tpage_num\n");
        for (section, text) in sections.iter().enumerate() {
            for (at, word) in text.split_whitespace().enumerate() {
                let left = section * 1000 + at * 50 + 10;
                tsv += &format!("5\t1\t1\t1\t1\t{at}\t{left}\t40\t45\t60\t91.5\t{word}\n");
            }
        }
        let edges = (1..sections.len()).map(|section| section * 1000).collect();
        line_with_edges(edges).text_after_line_number(&tsv)
    }
}
