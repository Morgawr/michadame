//! Sentence boundary extraction for mined words.
//!
//! An OCR box may contain several sentences. When a word is mined, only the sentence that
//! contains the word is stored. Sentences are split on Japanese/ASCII sentence terminators;
//! closing brackets immediately following a terminator (e.g. `。」`) belong to the sentence
//! they close. Unbalanced brackets left at the edges of the extracted sentence are trimmed.

/// Half-open character index range `[start, end)` inside a `char` slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CharSpan {
    start: usize,
    end: usize,
}

/// Matching opening and closing delimiter characters.
#[derive(Clone, Copy, Debug)]
struct BracketPair {
    open: char,
    close: char,
}

/// Characters that end a sentence.
///
/// Ellipses (`…`, `‥`) are intentionally *not* terminators: in game/anime dialogue they are
/// far more often used as mid-sentence pauses ("あの…私は") than as sentence ends.
fn is_terminator(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '!' | '?' | '．' | '｡' | '\n')
}

/// Bracket pairs that may wrap dialogue or asides.
const BRACKET_PAIRS: &[BracketPair] = &[
    BracketPair {
        open: '「',
        close: '」',
    },
    BracketPair {
        open: '『',
        close: '』',
    },
    BracketPair {
        open: '（',
        close: '）',
    },
    BracketPair {
        open: '(',
        close: ')',
    },
    BracketPair {
        open: '【',
        close: '】',
    },
    BracketPair {
        open: '“',
        close: '”',
    },
    BracketPair {
        open: '〈',
        close: '〉',
    },
    BracketPair {
        open: '《',
        close: '》',
    },
    BracketPair {
        open: '［',
        close: '］',
    },
    BracketPair {
        open: '〔',
        close: '〕',
    },
    BracketPair {
        open: '｢',
        close: '｣',
    },
];

fn is_closing_bracket(c: char) -> bool {
    BRACKET_PAIRS.iter().any(|p| p.close == c) || c == '"'
}

fn closer_for(open: char) -> Option<char> {
    BRACKET_PAIRS
        .iter()
        .find(|p| p.open == open)
        .map(|p| p.close)
}

fn opener_for(close: char) -> Option<char> {
    BRACKET_PAIRS
        .iter()
        .find(|p| p.close == close)
        .map(|p| p.open)
}

fn is_open_bracket_matched(slice: &[char], pair: BracketPair) -> bool {
    let mut depth = 0i32;
    for &c in slice {
        if c == pair.open {
            depth += 1;
        } else if c == pair.close {
            depth -= 1;
            if depth == 0 {
                return true;
            }
        }
    }
    false
}

fn is_close_bracket_matched(slice: &[char], pair: BracketPair) -> bool {
    let mut depth = 0i32;
    for &c in slice.iter().rev() {
        if c == pair.close {
            depth += 1;
        } else if c == pair.open {
            depth -= 1;
            if depth == 0 {
                return true;
            }
        }
    }
    false
}

/// Splits `chars` into sentence spans `[start, end)` covering the whole input.
fn sentence_spans(chars: &[char]) -> Vec<CharSpan> {
    let mut spans = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        if is_terminator(chars[i]) {
            // Absorb runs of terminators ("！？", "。。") and closing brackets ("。」").
            let mut end = i + 1;
            while end < chars.len() && (is_terminator(chars[end]) || is_closing_bracket(chars[end]))
            {
                end += 1;
            }
            spans.push(CharSpan { start, end });
            start = end;
            i = end;
        } else {
            i += 1;
        }
    }
    if start < chars.len() {
        spans.push(CharSpan {
            start,
            end: chars.len(),
        });
    }
    spans
}

fn containing_sentence_span(chars: &[char], word: CharSpan) -> CharSpan {
    let spans = sentence_spans(chars);
    let last_idx = chars.len() - 1;
    let last_word_char = word.end.saturating_sub(1).max(word.start).min(last_idx);
    let span_for = |idx: usize| {
        spans
            .iter()
            .position(|s| idx >= s.start && idx < s.end)
            .unwrap_or(spans.len() - 1)
    };
    let first_span = span_for(word.start.min(last_idx));
    let last_span = span_for(last_word_char);
    CharSpan {
        start: spans[first_span].start,
        end: spans[last_span.max(first_span)].end,
    }
}

fn trim_edge_whitespace(chars: &[char], mut span: CharSpan, word: CharSpan) -> CharSpan {
    while span.start < word.start && chars[span.start].is_whitespace() {
        span.start += 1;
    }
    while span.end > word.end && chars[span.end - 1].is_whitespace() {
        span.end -= 1;
    }
    span
}

fn is_unmatched_leading_bracket(slice: &[char]) -> bool {
    let Some(&first) = slice.first() else {
        return false;
    };
    match closer_for(first) {
        Some(close) => !is_open_bracket_matched(slice, BracketPair { open: first, close }),
        None => first == '"' && slice[1..].iter().filter(|&&c| c == '"').count() % 2 == 0,
    }
}

fn is_unmatched_trailing_bracket(slice: &[char]) -> bool {
    let Some(&last) = slice.last() else {
        return false;
    };
    match opener_for(last) {
        Some(open) => !is_close_bracket_matched(slice, BracketPair { open, close: last }),
        None => {
            last == '"'
                && slice[..slice.len() - 1]
                    .iter()
                    .filter(|&&c| c == '"')
                    .count()
                    % 2
                    == 0
        }
    }
}

/// Trims whitespace and unbalanced brackets at the edges, e.g. the leading `「` of the
/// first sentence of a quote, or the trailing `」` of its last sentence.
fn trim_unbalanced_edges(chars: &[char], mut span: CharSpan, word: CharSpan) -> CharSpan {
    span = trim_edge_whitespace(chars, span, word);
    loop {
        let prev = span;
        if span.start < word.start && is_unmatched_leading_bracket(&chars[span.start..span.end]) {
            span.start += 1;
        }
        if span.end > word.end && is_unmatched_trailing_bracket(&chars[span.start..span.end]) {
            span.end -= 1;
        }
        span = trim_edge_whitespace(chars, span, word);
        if span == prev {
            return span;
        }
    }
}

/// Extracts the sentence containing the character range `char_range` (in Unicode scalar
/// indices) from `text`.
///
/// Returns the sentence and the position of the word within it (char indices, `[start, end)`).
/// If the word straddles a sentence boundary, all touched sentences are included.
pub fn extract_sentence(text: &str, char_range: (usize, usize)) -> (String, (usize, usize)) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (String::new(), (0, 0));
    }
    let word_start = char_range.0.min(chars.len());
    let word_end = char_range.1.clamp(word_start, chars.len());
    let word = CharSpan {
        start: word_start,
        end: word_end,
    };

    let span = trim_unbalanced_edges(&chars, containing_sentence_span(&chars, word), word);
    let sentence: String = chars[span.start..span.end].iter().collect();
    (sentence, (word.start - span.start, word.end - span.start))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range_of(text: &str, word: &str) -> (usize, usize) {
        let byte = text.find(word).expect("word in text");
        let start = text[..byte].chars().count();
        (start, start + word.chars().count())
    }

    fn sentence_for(text: &str, word: &str) -> String {
        extract_sentence(text, range_of(text, word)).0
    }

    #[test]
    fn picks_only_the_sentence_containing_the_word() {
        let text = "今日は暑い。明日は雨が降るらしい。";
        assert_eq!(sentence_for(text, "暑い"), "今日は暑い。");
        assert_eq!(sentence_for(text, "雨"), "明日は雨が降るらしい。");
    }

    #[test]
    fn last_sentence_without_terminator() {
        let text = "準備はできた？じゃあ行こう";
        assert_eq!(sentence_for(text, "行こう"), "じゃあ行こう");
        assert_eq!(sentence_for(text, "準備"), "準備はできた？");
    }

    #[test]
    fn quoted_dialogue_brackets_are_balanced() {
        let text = "「おはよう。今日は暑いね。」";
        assert_eq!(sentence_for(text, "おはよう"), "おはよう。");
        assert_eq!(sentence_for(text, "暑い"), "今日は暑いね。");

        let single = "「本当に行くの？」";
        assert_eq!(sentence_for(single, "行く"), "「本当に行くの？」");
    }

    #[test]
    fn nested_quotes_and_ascii_quotes_trim_unmatched_outer_brackets() {
        let nested = "「彼は「はい」と言った。それから帰った。」";
        assert_eq!(sentence_for(nested, "言った"), "彼は「はい」と言った。");
        assert_eq!(sentence_for(nested, "帰った"), "それから帰った。");

        let ascii = "\"Hello! General Kenobi?\"";
        assert_eq!(sentence_for(ascii, "Hello"), "Hello!");
        assert_eq!(sentence_for(ascii, "Kenobi"), "General Kenobi?");
    }

    #[test]
    fn closing_bracket_after_terminator_belongs_to_previous_sentence() {
        let text = "「待って！」「何だよ。」";
        assert_eq!(sentence_for(text, "何"), "「何だよ。」");
        assert_eq!(sentence_for(text, "待って"), "「待って！」");
    }

    #[test]
    fn terminator_runs_stay_together() {
        let text = "嘘だろ！？信じられない。";
        assert_eq!(sentence_for(text, "嘘"), "嘘だろ！？");
        assert_eq!(sentence_for(text, "信じ"), "信じられない。");
    }

    #[test]
    fn ellipsis_does_not_split() {
        let text = "あの…私は学生です。";
        assert_eq!(sentence_for(text, "学生"), "あの…私は学生です。");
    }

    #[test]
    fn word_position_is_relative_to_sentence() {
        let text = "「おはよう。今日は暑いね。」";
        let (sentence, (s, e)) = extract_sentence(text, range_of(text, "暑い"));
        let chars: Vec<char> = sentence.chars().collect();
        assert_eq!(chars[s..e].iter().collect::<String>(), "暑い");
    }

    #[test]
    fn handles_out_of_range_and_empty_input() {
        assert_eq!(extract_sentence("", (0, 3)).0, "");
        let (s, _) = extract_sentence("短い文。", (2, 99));
        assert_eq!(s, "短い文。");
    }
}
