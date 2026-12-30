use parakeet_rs::greedy_search;

const BLANK: usize = 99;

#[test]
fn a_word_moves_the_decoder_on_by_its_own_duration() {
    let spoken = |frame: usize, last: usize| match (frame, last) {
        (0, BLANK) => (1, 3),
        (3, 1) => (2, 2),
        (5, 2) => (3, 1),
        _ => (BLANK, 4),
    };
    let (words, frames, _) =
        greedy_search(8, BLANK, |frame, last| Ok(spoken(frame, last))).unwrap();
    assert_eq!(words, [1, 2, 3]);
    assert_eq!(frames, [0, 3, 5]);
}

#[test]
fn a_pause_moves_the_decoder_on_by_its_own_duration() {
    let mut visited = Vec::new();
    greedy_search(10, BLANK, |frame, _| {
        visited.push(frame);
        Ok((BLANK, if frame == 0 { 4 } else { 0 }))
    })
    .unwrap();
    assert_eq!(visited, [0, 4, 5, 6, 7, 8, 9]);
}
