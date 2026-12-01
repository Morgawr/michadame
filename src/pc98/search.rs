use super::kanji_table::{KANJI_CHARS, KANJI_WORDS};
use super::library::Pc98GameEntry;

/// Precomputed multi-representation search index for a single PC-98 game entry.
/// Enables fast 60 FPS fuzzy matching across Japanese (Kanji, Hiragana, Katakana,
/// Halfwidth Katakana), Romaji (Hepburn, Kunrei/Wapuro, and vowel-collapsed),
/// and English loanwords.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pc98SearchIndex {
    /// Normalized lowercase title (fullwidth ASCII -> halfwidth, Katakana -> Hiragana, Kyujitai -> Shinjitai).
    pub norm_title: String,
    /// Spaceless version of `norm_title`.
    pub norm_title_compact: String,
    /// Title with all Kanji and Katakana converted into Hiragana.
    pub hira_title: String,
    /// Spaceless version of `hira_title`.
    pub hira_title_compact: String,
    /// Hepburn romaji of `hira_title` (spaceless).
    pub romaji_hepburn: String,
    /// Kunrei / Wapuro romaji of `hira_title` (spaceless).
    pub romaji_kunrei: String,
    /// Long-vowel-collapsed Hepburn romaji (e.g. `doukyuusei` -> `dokyuse`, `touhou` -> `toho`, `imaaju` -> `imaju`).
    pub romaji_short: String,
    /// Phonetic consonant+digit skeleton for matching English spellings against Katakana loanwords.
    pub skeleton_title: String,
    /// Space-separated words from normalized title and romaji title for word-level fuzzy / typo matching.
    pub words: Vec<String>,
    /// Additional searchable text (category + disk image file stems in normalized, hiragana, and romaji forms).
    pub extra_blob: String,
}

/// Owned query fragment newtype used for edit-distance and subsequence matching
/// so query needles and candidate haystacks cannot be accidentally swapped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryFragment(pub String);

impl QueryFragment {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Inputs used to construct a `Pc98SearchIndex`.
#[derive(Debug, Clone, Default)]
pub struct Pc98SearchIndexInput {
    pub title: String,
    pub category: Option<String>,
    pub media_paths: Vec<std::path::PathBuf>,
}

impl Pc98SearchIndexInput {
    pub fn from_media_groups(
        title: &str,
        category: Option<&str>,
        media_groups: &[&[std::path::PathBuf]],
    ) -> Self {
        let media_paths = media_groups
            .iter()
            .flat_map(|group| group.iter().cloned())
            .collect();
        Self {
            title: title.to_string(),
            category: category.map(str::to_string),
            media_paths,
        }
    }
}

fn collect_index_words(title_sources: &[&str]) -> Vec<String> {
    let mut words = Vec::new();
    for source in title_sources {
        for raw_word in source.split_whitespace() {
            let clean = strip_spaces_and_punct(raw_word);
            if clean.len() < 2 || words.contains(&clean) {
                continue;
            }
            let short = collapse_long_vowels(&clean);
            words.push(clean);
            if short.len() >= 2 && !words.contains(&short) {
                words.push(short);
            }
        }
    }
    words
}

fn build_extra_blob(category: Option<&str>, media_paths: &[std::path::PathBuf]) -> String {
    let mut extra_raw = String::new();
    if let Some(cat) = category {
        extra_raw.push_str(cat);
        extra_raw.push(' ');
    }
    for stem in media_paths
        .iter()
        .filter_map(|p| p.file_stem().and_then(|s| s.to_str()))
    {
        extra_raw.push_str(stem);
        extra_raw.push(' ');
    }
    let norm_extra = normalize_text(&extra_raw);
    let hira_extra = kanji_to_hiragana(&norm_extra);
    let roma_extra = hiragana_to_romaji(&hira_extra, false);
    let roma_extra_short = collapse_long_vowels(&strip_spaces_and_punct(&roma_extra));
    format!(
        "{} {} {} {}",
        strip_spaces_and_punct(&norm_extra),
        strip_spaces_and_punct(&hira_extra),
        strip_spaces_and_punct(&roma_extra),
        roma_extra_short
    )
}

impl Pc98SearchIndex {
    pub fn build(input: &Pc98SearchIndexInput) -> Self {
        let norm_title = normalize_text(&input.title);
        let norm_title_compact = strip_spaces_and_punct(&norm_title);
        let hira_title = kanji_to_hiragana(&norm_title);
        let hira_title_compact = strip_spaces_and_punct(&hira_title);

        let romaji_hepburn_spaced = hiragana_to_romaji(&hira_title, false);
        let romaji_kunrei_spaced = hiragana_to_romaji(&hira_title, true);

        let romaji_hepburn = strip_spaces_and_punct(&romaji_hepburn_spaced);
        let romaji_kunrei = strip_spaces_and_punct(&romaji_kunrei_spaced);
        let romaji_short = collapse_long_vowels(&romaji_hepburn);
        let skeleton_title = phonetic_skeleton(&romaji_hepburn_spaced);

        let words = collect_index_words(&[&norm_title, &romaji_hepburn_spaced]);
        let extra_blob = build_extra_blob(input.category.as_deref(), &input.media_paths);

        Self {
            norm_title,
            norm_title_compact,
            hira_title,
            hira_title_compact,
            romaji_hepburn,
            romaji_kunrei,
            romaji_short,
            skeleton_title,
            words,
            extra_blob,
        }
    }
}

/// Pre-normalized representation of a single whitespace-delimited search query token,
/// hoisted outside the per-game scoring loop so multi-script conversions run once per query.
#[derive(Debug, Clone)]
pub struct PreparedToken {
    compact: QueryFragment,
    hira: String,
    roma: String,
    roma_short: QueryFragment,
    roma_short_char_len: usize,
    roma_short_is_ascii: bool,
    skel: String,
}

impl PreparedToken {
    fn from_norm_token(raw_tok: &str) -> Self {
        let compact = QueryFragment(strip_spaces_and_punct(raw_tok));
        if compact.is_empty() {
            return Self {
                compact,
                hira: String::new(),
                roma: String::new(),
                roma_short: QueryFragment(String::new()),
                roma_short_char_len: 0,
                roma_short_is_ascii: true,
                skel: String::new(),
            };
        }

        let hira_raw = kanji_to_hiragana(raw_tok);
        let hira = strip_spaces_and_punct(&hira_raw);
        let roma_spaced = hiragana_to_romaji(&hira_raw, false);
        let en_expanded = expand_english_words_to_romaji(&roma_spaced);
        let roma = strip_spaces_and_punct(&en_expanded);
        let roma_short_str = collapse_long_vowels(&roma);
        let roma_short_char_len = roma_short_str.chars().count();
        let roma_short_is_ascii = roma_short_str.is_ascii();
        let skel = phonetic_skeleton(&en_expanded);

        Self {
            compact,
            hira,
            roma,
            roma_short: QueryFragment(roma_short_str),
            roma_short_char_len,
            roma_short_is_ascii,
            skel,
        }
    }
}

/// Precomputed query state (normalized tokens, Romaji/Hiragana/Katakana conversions,
/// vowel-collapsed forms, phonetic skeletons, and contiguous phrase forms) shared across
/// all candidate games during `filter_and_rank_games`.
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    tokens: Vec<PreparedToken>,
    joined_compact: String,
    joined_short: String,
}

impl PreparedQuery {
    pub fn new(query: &str) -> Self {
        let norm_query = normalize_text(query);
        let raw_tokens: Vec<&str> = norm_query
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .collect();
        if raw_tokens.is_empty() {
            return Self {
                tokens: Vec::new(),
                joined_compact: String::new(),
                joined_short: String::new(),
            };
        }

        let tokens = raw_tokens
            .iter()
            .map(|&t| PreparedToken::from_norm_token(t))
            .collect();

        let (joined_compact, joined_short) = if raw_tokens.len() > 1 {
            let joined_en_roma = expand_english_words_to_romaji(&norm_query);
            let jc = strip_spaces_and_punct(&joined_en_roma);
            let js = collapse_long_vowels(&jc);
            (jc, js)
        } else {
            (String::new(), String::new())
        };

        Self {
            tokens,
            joined_compact,
            joined_short,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Scores `idx` against this pre-normalized query, reusing `dp_buf` for any
    /// Damerau-Levenshtein edit-distance calculations.
    pub fn score_index_with_buf(
        &self,
        idx: &Pc98SearchIndex,
        dp_buf: &mut Vec<usize>,
    ) -> Option<i32> {
        if self.tokens.is_empty() {
            return Some(0);
        }

        let mut total_score: i32 = 0;

        for tok in &self.tokens {
            let tok_score = score_prepared_token(idx, tok, dp_buf)?;
            total_score += tok_score;
        }

        // Bonus when a multi-token query matches contiguously as a phrase in romaji or normalized title
        if self.tokens.len() > 1
            && !self.joined_compact.is_empty()
            && (idx.norm_title_compact.contains(&self.joined_compact)
                || idx.romaji_hepburn.contains(&self.joined_compact)
                || idx.romaji_short.contains(&self.joined_short))
        {
            total_score += 450;
        }

        // Slight tie-breaker preference for shorter titles when match quality is otherwise equal
        let len_penalty = (idx.norm_title_compact.len() as i32).min(60);
        Some((total_score - len_penalty).max(1))
    }
}

/// Filters and ranks `games` against `query`, returning indices into `games`.
/// When `query` is empty or whitespace, returns all indices `0..games.len()` in library order.
/// When `query` is non-empty, returns matching indices sorted by descending relevance score.
pub fn filter_and_rank_games(games: &[Pc98GameEntry], query: &str) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..games.len()).collect();
    }

    let prepared = PreparedQuery::new(trimmed);
    if prepared.is_empty() {
        return (0..games.len()).collect();
    }

    let mut dp_buf = Vec::new();
    let mut scored: Vec<(usize, i32)> = games
        .iter()
        .enumerate()
        .filter_map(|(idx, game)| {
            prepared
                .score_index_with_buf(&game.search_index, &mut dp_buf)
                .map(|s| (idx, s))
        })
        .collect();

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(idx, _)| idx).collect()
}

/// Computes a fuzzy match score (`Some(score > 0)`) if `game` matches `query`, or `None` if it does not.
pub fn match_game_score(game: &Pc98GameEntry, query: &str) -> Option<i32> {
    match_search_index_score(&game.search_index, query)
}

/// Computes a fuzzy match score (`Some(score > 0)`) if `idx` matches `query`, or `None` if it does not.
pub fn match_search_index_score(idx: &Pc98SearchIndex, query: &str) -> Option<i32> {
    let prepared = PreparedQuery::new(query);
    let mut dp_buf = Vec::new();
    prepared.score_index_with_buf(idx, &mut dp_buf)
}

#[derive(Clone, Copy)]
struct SubstringScoreRule {
    base: i32,
    pos_penalty: i32,
    prefix_bonus: i32,
    exact_bonus: i32,
    floor: i32,
}

fn score_substring_in(targets: &[&str], needle: &str, rule: SubstringScoreRule) -> i32 {
    if needle.is_empty() {
        return 0;
    }
    let mut best = 0;
    for &target in targets {
        let Some(pos) = target.find(needle) else {
            continue;
        };
        let mut s = rule.base - (pos as i32) * rule.pos_penalty;
        if pos == 0 {
            s += rule.prefix_bonus;
            if target.len() == needle.len() {
                s += rule.exact_bonus;
            }
        }
        best = best.max(s.max(rule.floor));
    }
    best
}

const NORM_TITLE_SCORE_RULE: SubstringScoreRule = SubstringScoreRule {
    base: 1400,
    pos_penalty: 4,
    prefix_bonus: 300,
    exact_bonus: 300,
    floor: 900,
};

const HIRA_TITLE_SCORE_RULE: SubstringScoreRule = SubstringScoreRule {
    base: 1380,
    pos_penalty: 4,
    prefix_bonus: 280,
    exact_bonus: 0,
    floor: 880,
};

const ROMA_SCORE_RULE: SubstringScoreRule = SubstringScoreRule {
    base: 1300,
    pos_penalty: 4,
    prefix_bonus: 250,
    exact_bonus: 0,
    floor: 850,
};

const ROMA_SHORT_SCORE_RULE: SubstringScoreRule = SubstringScoreRule {
    base: 1220,
    pos_penalty: 4,
    prefix_bonus: 220,
    exact_bonus: 0,
    floor: 800,
};

fn score_direct_and_romaji_matches(idx: &Pc98SearchIndex, tok: &PreparedToken) -> i32 {
    let s_norm = score_substring_in(
        &[&idx.norm_title_compact],
        tok.compact.as_str(),
        NORM_TITLE_SCORE_RULE,
    );
    let s_hira = score_substring_in(&[&idx.hira_title_compact], &tok.hira, HIRA_TITLE_SCORE_RULE);
    let s_roma = score_substring_in(
        &[&idx.romaji_hepburn, &idx.romaji_kunrei],
        &tok.roma,
        ROMA_SCORE_RULE,
    );
    let s_short = score_substring_in(
        &[&idx.romaji_short, &idx.romaji_hepburn, &idx.romaji_kunrei],
        tok.roma_short.as_str(),
        ROMA_SHORT_SCORE_RULE,
    );
    s_norm.max(s_hira).max(s_roma).max(s_short)
}

fn score_extra_and_skeleton_matches(idx: &Pc98SearchIndex, tok: &PreparedToken) -> i32 {
    let mut best = 0;
    let candidates = [
        tok.compact.as_str(),
        tok.hira.as_str(),
        tok.roma.as_str(),
        tok.roma_short.as_str(),
    ];
    if candidates
        .iter()
        .any(|c| !c.is_empty() && idx.extra_blob.contains(c))
    {
        best = 750;
    }
    if tok.skel.len() >= 3 && !idx.skeleton_title.is_empty() {
        let skel_score = score_substring_in(
            &[&idx.skeleton_title],
            &tok.skel,
            SubstringScoreRule {
                base: 680,
                pos_penalty: 5,
                prefix_bonus: 120,
                exact_bonus: 0,
                floor: 520,
            },
        );
        best = best.max(skel_score);
    }
    best
}

fn score_word_edit_distance(
    tok: &PreparedToken,
    word: &str,
    max_dist: usize,
    dp_buf: &mut Vec<usize>,
) -> i32 {
    if !word.is_ascii() {
        return 0;
    }
    let q_len = tok.roma_short.len();
    if word.len().abs_diff(q_len) <= max_dist {
        let d = damerau_levenshtein_with_buf(&tok.roma_short, word, dp_buf);
        return if d <= max_dist {
            540 - (d as i32) * 80
        } else {
            0
        };
    }
    if word.len() > q_len {
        let d = damerau_levenshtein_with_buf(&tok.roma_short, &word[..q_len], dp_buf);
        return if d <= 1 { 500 } else { 0 };
    }
    0
}

fn score_typo_edit_distance(
    idx: &Pc98SearchIndex,
    tok: &PreparedToken,
    dp_buf: &mut Vec<usize>,
) -> i32 {
    if tok.roma_short_char_len < 4 || !tok.roma_short_is_ascii {
        return 0;
    }
    let max_dist = if tok.roma_short_char_len >= 7 { 2 } else { 1 };
    idx.words
        .iter()
        .map(|w| score_word_edit_distance(tok, w, max_dist, dp_buf))
        .max()
        .unwrap_or(0)
}

fn score_prepared_token(
    idx: &Pc98SearchIndex,
    tok: &PreparedToken,
    dp_buf: &mut Vec<usize>,
) -> Option<i32> {
    if tok.compact.is_empty() {
        return Some(1);
    }

    let direct_best =
        score_direct_and_romaji_matches(idx, tok).max(score_extra_and_skeleton_matches(idx, tok));
    if direct_best > 0 {
        return Some(direct_best);
    }

    let typo_best = score_typo_edit_distance(idx, tok, dp_buf);
    if typo_best > 0 {
        return Some(typo_best);
    }

    if tok.roma_short.len() >= 3 && tok.roma_short_is_ascii {
        return subsequence_fuzzy_score(&tok.roma_short, &idx.romaji_short)
            .or_else(|| subsequence_fuzzy_score(&tok.compact, &idx.norm_title_compact));
    }

    None
}

const SEPARATOR_CHARS: &[char] = &[
    '・', '～', '〜', '－', '―', '‐', '：', '／', '（', '）', '【', '】', '「', '」', '『', '』',
    '_', '-', '/', ':', '.', '(', ')', '[', ']', '~',
];

fn is_separator_char(c: char) -> bool {
    c.is_whitespace() || SEPARATOR_CHARS.contains(&c)
}

fn push_normalized_single_char(c: char, out: &mut String) {
    if ('\u{FF01}'..='\u{FF5E}').contains(&c) {
        let ascii = char::from_u32((c as u32) - 0xFEE0).unwrap_or(c);
        out.push(ascii.to_ascii_lowercase());
    } else if ('\u{30A1}'..='\u{30F6}').contains(&c) {
        out.push(char::from_u32((c as u32) - 0x60).unwrap_or(c));
    } else if let Some(num_str) = roman_numeral_to_digits(c) {
        out.push_str(num_str);
    } else if ('\u{2460}'..='\u{2473}').contains(&c) {
        let n = (c as u32) - 0x2460 + 1;
        out.push_str(&n.to_string());
    } else {
        let norm_kanji = normalize_kanji_variant(c);
        if norm_kanji != c {
            out.push(norm_kanji);
        } else if is_separator_char(c) {
            out.push(' ');
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
}

/// Converts fullwidth ASCII/digits, Roman numerals, circled digits, halfwidth Katakana
/// (with dakuten/handakuten composition), and fullwidth Katakana into normalized lowercase
/// text with Hiragana and Shinjitai Kanji.
pub fn normalize_text(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 8);
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if ('\u{FF66}'..='\u{FF9D}').contains(&c) {
            let (hira, consumed_next) =
                halfwidth_katakana_to_hiragana(c, chars.get(i + 1).copied());
            out.push(hira);
            i += if consumed_next { 2 } else { 1 };
        } else if matches!(c, '\u{FF61}'..='\u{FF65}' | '\u{FF9E}' | '\u{FF9F}') {
            out.push(' ');
            i += 1;
        } else {
            push_normalized_single_char(c, &mut out);
            i += 1;
        }
    }

    out
}

const KANJI_VARIANT_MAP: &[(char, char)] = &[
    ('國', '国'),
    ('靈', '霊'),
    ('傳', '伝'),
    ('戰', '戦'),
    ('學', '学'),
    ('劍', '剣'),
    ('剱', '剣'),
    ('戀', '恋'),
    ('櫻', '桜'),
    ('眞', '真'),
    ('神', '神'),
    ('獸', '獣'),
    ('鬪', '闘'),
    ('雙', '双'),
    ('錄', '録'),
    ('龍', '竜'),
    ('嶋', '島'),
    ('嶌', '島'),
    ('齋', '斉'),
    ('齊', '斉'),
    ('邊', '辺'),
    ('邉', '辺'),
    ('澤', '沢'),
    ('舊', '旧'),
    ('畫', '画'),
    ('號', '号'),
    ('變', '変'),
    ('體', '体'),
    ('藝', '芸'),
    ('團', '団'),
    ('圓', '円'),
    ('壓', '圧'),
    ('廣', '広'),
    ('應', '応'),
    ('戲', '戯'),
    ('擊', '撃'),
    ('斷', '断'),
    ('會', '会'),
    ('榮', '栄'),
    ('樂', '楽'),
    ('氣', '気'),
    ('淨', '浄'),
    ('滿', '満'),
    ('潛', '潜'),
    ('燈', '灯'),
    ('爭', '争'),
    ('獨', '独'),
    ('獵', '猟'),
    ('獻', '献'),
    ('發', '発'),
    ('盜', '盗'),
    ('盡', '尽'),
    ('禮', '礼'),
    ('祕', '秘'),
    ('絲', '糸'),
    ('繪', '絵'),
    ('續', '続'),
    ('聲', '声'),
    ('腦', '脳'),
    ('萬', '万'),
    ('處', '処'),
    ('蟲', '虫'),
    ('覺', '覚'),
    ('觀', '観'),
    ('譯', '訳'),
    ('讀', '読'),
    ('豐', '豊'),
    ('賣', '売'),
    ('轉', '転'),
    ('輕', '軽'),
    ('遙', '遥'),
    ('醉', '酔'),
    ('釋', '釈'),
    ('鐵', '鉄'),
    ('關', '関'),
    ('險', '険'),
    ('隱', '隠'),
    ('雜', '雑'),
    ('靜', '静'),
    ('顯', '顕'),
    ('飜', '翻'),
    ('餘', '余'),
    ('驅', '駆'),
    ('髓', '髄'),
    ('默', '黙'),
];

fn normalize_kanji_variant(c: char) -> char {
    KANJI_VARIANT_MAP
        .iter()
        .find(|&&(src, _)| src == c)
        .map_or(c, |&(_, dst)| dst)
}

fn roman_numeral_to_digits(c: char) -> Option<&'static str> {
    match c {
        'Ⅰ' | 'ⅰ' => Some("1"),
        'Ⅱ' | 'ⅱ' => Some("2"),
        'Ⅲ' | 'ⅲ' => Some("3"),
        'Ⅳ' | 'ⅳ' => Some("4"),
        'Ⅴ' | 'ⅴ' => Some("5"),
        'Ⅵ' | 'ⅵ' => Some("6"),
        'Ⅶ' | 'ⅶ' => Some("7"),
        'Ⅷ' | 'ⅷ' => Some("8"),
        'Ⅸ' | 'ⅸ' => Some("9"),
        'Ⅹ' | 'ⅹ' => Some("10"),
        'Ⅺ' | 'ⅺ' => Some("11"),
        'Ⅻ' | 'ⅻ' => Some("12"),
        _ => None,
    }
}

const HW_KATA_BASE: &[(char, char)] = &[
    ('\u{FF66}', 'を'),
    ('\u{FF67}', 'ぁ'),
    ('\u{FF68}', 'ぃ'),
    ('\u{FF69}', 'ぅ'),
    ('\u{FF6A}', 'ぇ'),
    ('\u{FF6B}', 'ぉ'),
    ('\u{FF6C}', 'ゃ'),
    ('\u{FF6D}', 'ゅ'),
    ('\u{FF6E}', 'ょ'),
    ('\u{FF6F}', 'っ'),
    ('\u{FF71}', 'あ'),
    ('\u{FF72}', 'い'),
    ('\u{FF73}', 'う'),
    ('\u{FF74}', 'え'),
    ('\u{FF75}', 'お'),
    ('\u{FF76}', 'か'),
    ('\u{FF77}', 'き'),
    ('\u{FF78}', 'く'),
    ('\u{FF79}', 'け'),
    ('\u{FF7A}', 'こ'),
    ('\u{FF7B}', 'さ'),
    ('\u{FF7C}', 'し'),
    ('\u{FF7D}', 'す'),
    ('\u{FF7E}', 'せ'),
    ('\u{FF7F}', 'そ'),
    ('\u{FF80}', 'た'),
    ('\u{FF81}', 'ち'),
    ('\u{FF82}', 'つ'),
    ('\u{FF83}', 'て'),
    ('\u{FF84}', 'と'),
    ('\u{FF85}', 'な'),
    ('\u{FF86}', 'に'),
    ('\u{FF87}', 'ぬ'),
    ('\u{FF88}', 'ね'),
    ('\u{FF89}', 'の'),
    ('\u{FF8A}', 'は'),
    ('\u{FF8B}', 'ひ'),
    ('\u{FF8C}', 'ふ'),
    ('\u{FF8D}', 'へ'),
    ('\u{FF8E}', 'ほ'),
    ('\u{FF8F}', 'ま'),
    ('\u{FF90}', 'み'),
    ('\u{FF91}', 'む'),
    ('\u{FF92}', 'め'),
    ('\u{FF93}', 'も'),
    ('\u{FF94}', 'ゃ'),
    ('\u{FF95}', 'ゅ'),
    ('\u{FF96}', 'ょ'),
    ('\u{FF97}', 'ら'),
    ('\u{FF98}', 'り'),
    ('\u{FF99}', 'る'),
    ('\u{FF9A}', 'れ'),
    ('\u{FF9B}', 'ろ'),
    ('\u{FF9C}', 'わ'),
    ('\u{FF9D}', 'ん'),
];

const HW_KATA_DAKUTEN: &[(char, char)] = &[
    ('\u{FF73}', 'ゔ'),
    ('\u{FF76}', 'が'),
    ('\u{FF77}', 'ぎ'),
    ('\u{FF78}', 'ぐ'),
    ('\u{FF79}', 'げ'),
    ('\u{FF7A}', 'ご'),
    ('\u{FF7B}', 'ざ'),
    ('\u{FF7C}', 'じ'),
    ('\u{FF7D}', 'ず'),
    ('\u{FF7E}', 'ぜ'),
    ('\u{FF7F}', 'ぞ'),
    ('\u{FF80}', 'だ'),
    ('\u{FF81}', 'ぢ'),
    ('\u{FF82}', 'づ'),
    ('\u{FF83}', 'で'),
    ('\u{FF84}', 'ど'),
    ('\u{FF8A}', 'ば'),
    ('\u{FF8B}', 'び'),
    ('\u{FF8C}', 'ぶ'),
    ('\u{FF8D}', 'べ'),
    ('\u{FF8E}', 'ぼ'),
];

const HW_KATA_HANDAKUTEN: &[(char, char)] = &[
    ('\u{FF8A}', 'ぱ'),
    ('\u{FF8B}', 'ぴ'),
    ('\u{FF8C}', 'ぷ'),
    ('\u{FF8D}', 'ぺ'),
    ('\u{FF8E}', 'ぽ'),
];

fn lookup_char_pair(table: &[(char, char)], key: char) -> Option<char> {
    table
        .iter()
        .find(|&&(src, _)| src == key)
        .map(|&(_, dst)| dst)
}

fn halfwidth_katakana_to_hiragana(c: char, next: Option<char>) -> (char, bool) {
    if next == Some('\u{FF9E}') {
        if let Some(voiced) = lookup_char_pair(HW_KATA_DAKUTEN, c) {
            return (voiced, true);
        }
    } else if next == Some('\u{FF9F}') {
        if let Some(semi_voiced) = lookup_char_pair(HW_KATA_HANDAKUTEN, c) {
            return (semi_voiced, true);
        }
    }
    (lookup_char_pair(HW_KATA_BASE, c).unwrap_or(c), false)
}

fn is_kanji_char(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c) || c == '々'
}

fn lookup_kanji_word(word: &str) -> Option<&'static str> {
    KANJI_WORDS
        .binary_search_by_key(&word, |&(k, _)| k)
        .ok()
        .map(|i| KANJI_WORDS[i].1)
}

fn lookup_kanji_char(c: char) -> Option<&'static str> {
    KANJI_CHARS
        .binary_search_by_key(&c, |&(k, _)| k)
        .ok()
        .map(|i| KANJI_CHARS[i].1)
}

fn match_longest_kanji_word(chars: &[char], start: usize) -> Option<(usize, &'static str)> {
    let max_len = (chars.len() - start).min(8);
    for len in (2..=max_len).rev() {
        let cand: String = chars[start..start + len].iter().collect();
        if let Some(reading) = lookup_kanji_word(&cand) {
            return Some((len, reading));
        }
    }
    None
}

/// Converts Kanji sequences inside `text` into Hiragana using `KANJI_WORDS` (longest-prefix match)
/// and `KANJI_CHARS` fallback. Also converts Katakana to Hiragana.
pub fn kanji_to_hiragana(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() * 2);
    let mut i = 0;
    let mut last_kanji_reading: &str = "";

    while i < chars.len() {
        let c = chars[i];
        if ('\u{30A1}'..='\u{30F6}').contains(&c) {
            out.push(char::from_u32((c as u32) - 0x60).unwrap_or(c));
            i += 1;
        } else if !is_kanji_char(c) {
            out.push(c);
            i += 1;
        } else if let Some((matched_len, reading)) = match_longest_kanji_word(&chars, i) {
            out.push_str(reading);
            last_kanji_reading = reading;
            i += matched_len;
        } else if c == '々' && !last_kanji_reading.is_empty() {
            out.push_str(last_kanji_reading);
            i += 1;
        } else {
            if let Some(reading) = lookup_kanji_char(c) {
                out.push_str(reading);
                last_kanji_reading = reading;
            } else {
                out.push(c);
            }
            i += 1;
        }
    }

    out
}

fn sokuon_doubled_consonant(chars: &[char], idx: usize, kunrei: bool) -> Option<char> {
    let nc = chars.get(idx + 1).copied()?;
    let (next_roma, _) = kana_pair_to_romaji(nc, chars.get(idx + 2).copied(), kunrei);
    next_roma
        .chars()
        .next()
        .filter(|&ch| ch.is_ascii_alphabetic() && !matches!(ch, 'a' | 'i' | 'u' | 'e' | 'o'))
}

fn last_romaji_vowel(out: &str) -> Option<char> {
    out.chars()
        .rev()
        .take(2)
        .find(|&ch| matches!(ch, 'a' | 'i' | 'u' | 'e' | 'o'))
}

/// Converts Hiragana text to Romaji (either Hepburn or Kunrei/Wapuro).
pub fn hiragana_to_romaji(text: &str, kunrei: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() * 2);
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if c == 'っ' {
            if let Some(ch) = sokuon_doubled_consonant(&chars, i, kunrei) {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if c == 'ー' {
            if let Some(last_v) = last_romaji_vowel(&out) {
                out.push(last_v);
            }
            i += 1;
            continue;
        }

        let (roma, consumed) = kana_pair_to_romaji(c, chars.get(i + 1).copied(), kunrei);
        if consumed > 0 {
            out.push_str(roma);
            i += consumed;
        } else {
            out.push(c);
            i += 1;
        }
    }

    out
}

const KANA_DIGRAPH_TABLE: &[(char, char, &str, &str)] = &[
    ('き', 'ゃ', "kya", "kya"),
    ('き', 'ゅ', "kyu", "kyu"),
    ('き', 'ょ', "kyo", "kyo"),
    ('ぎ', 'ゃ', "gya", "gya"),
    ('ぎ', 'ゅ', "gyu", "gyu"),
    ('ぎ', 'ょ', "gyo", "gyo"),
    ('し', 'ゃ', "sha", "sya"),
    ('し', 'ゅ', "shu", "syu"),
    ('し', 'ょ', "sho", "syo"),
    ('し', 'ぇ', "she", "she"),
    ('じ', 'ゃ', "ja", "zya"),
    ('ぢ', 'ゃ', "ja", "zya"),
    ('じ', 'ゅ', "ju", "zyu"),
    ('ぢ', 'ゅ', "ju", "zyu"),
    ('じ', 'ょ', "jo", "zyo"),
    ('ぢ', 'ょ', "jo", "zyo"),
    ('じ', 'ぇ', "je", "je"),
    ('ち', 'ゃ', "cha", "tya"),
    ('ち', 'ゅ', "chu", "tyu"),
    ('ち', 'ょ', "cho", "tyo"),
    ('ち', 'ぇ', "che", "che"),
    ('て', 'ぃ', "ti", "ti"),
    ('で', 'ぃ', "di", "di"),
    ('て', 'ゅ', "tyu", "tyu"),
    ('で', 'ゅ', "dyu", "dyu"),
    ('と', 'ぅ', "tu", "tu"),
    ('ど', 'ぅ', "du", "du"),
    ('に', 'ゃ', "nya", "nya"),
    ('に', 'ゅ', "nyu", "nyu"),
    ('に', 'ょ', "nyo", "nyo"),
    ('ひ', 'ゃ', "hya", "hya"),
    ('ひ', 'ゅ', "hyu", "hyu"),
    ('ひ', 'ょ', "hyo", "hyo"),
    ('び', 'ゃ', "bya", "bya"),
    ('び', 'ゅ', "byu", "byu"),
    ('び', 'ょ', "byo", "byo"),
    ('ぴ', 'ゃ', "pya", "pya"),
    ('ぴ', 'ゅ', "pyu", "pyu"),
    ('ぴ', 'ょ', "pyo", "pyo"),
    ('ふ', 'ぁ', "fa", "fa"),
    ('ふ', 'ぃ', "fi", "fi"),
    ('ふ', 'ぇ', "fe", "fe"),
    ('ふ', 'ぉ', "fo", "fo"),
    ('ふ', 'ゅ', "fyu", "fyu"),
    ('み', 'ゃ', "mya", "mya"),
    ('み', 'ゅ', "myu", "myu"),
    ('み', 'ょ', "myo", "myo"),
    ('り', 'ゃ', "rya", "rya"),
    ('り', 'ゅ', "ryu", "ryu"),
    ('り', 'ょ', "ryo", "ryo"),
    ('う', 'ぃ', "wi", "wi"),
    ('う', 'ぇ', "we", "we"),
    ('う', 'ぉ', "wo", "wo"),
    ('ゔ', 'ぁ', "va", "va"),
    ('ゔ', 'ぃ', "vi", "vi"),
    ('ゔ', 'ぇ', "ve", "ve"),
    ('ゔ', 'ぉ', "vo", "vo"),
    ('ゔ', 'ゅ', "vyu", "vyu"),
    ('く', 'ぁ', "kwa", "kwa"),
    ('く', 'ゎ', "kwa", "kwa"),
    ('く', 'ぃ', "kwi", "kwi"),
    ('く', 'ぇ', "kwe", "kwe"),
    ('く', 'ぉ', "kwo", "kwo"),
    ('ぐ', 'ぁ', "gwa", "gwa"),
    ('ぐ', 'ゎ', "gwa", "gwa"),
    ('つ', 'ぁ', "tsa", "tsa"),
    ('つ', 'ぃ', "tsi", "tsi"),
    ('つ', 'ぇ', "tse", "tse"),
    ('つ', 'ぉ', "tso", "tso"),
];

const KANA_SINGLE_TABLE: &[(char, &str, &str)] = &[
    ('あ', "a", "a"),
    ('ぁ', "a", "a"),
    ('い', "i", "i"),
    ('ぃ', "i", "i"),
    ('う', "u", "u"),
    ('ぅ', "u", "u"),
    ('え', "e", "e"),
    ('ぇ', "e", "e"),
    ('お', "o", "o"),
    ('ぉ', "o", "o"),
    ('か', "ka", "ka"),
    ('ゕ', "ka", "ka"),
    ('き', "ki", "ki"),
    ('く', "ku", "ku"),
    ('け', "ke", "ke"),
    ('ゖ', "ke", "ke"),
    ('こ', "ko", "ko"),
    ('が', "ga", "ga"),
    ('ぎ', "gi", "gi"),
    ('ぐ', "gu", "gu"),
    ('げ', "ge", "ge"),
    ('ご', "go", "go"),
    ('さ', "sa", "sa"),
    ('し', "shi", "si"),
    ('す', "su", "su"),
    ('せ', "se", "se"),
    ('そ', "so", "so"),
    ('ざ', "za", "za"),
    ('じ', "ji", "zi"),
    ('ず', "zu", "zu"),
    ('ぜ', "ze", "ze"),
    ('ぞ', "zo", "zo"),
    ('た', "ta", "ta"),
    ('ち', "chi", "ti"),
    ('つ', "tsu", "tu"),
    ('て', "te", "te"),
    ('と', "to", "to"),
    ('だ', "da", "da"),
    ('ぢ', "ji", "di"),
    ('づ', "zu", "du"),
    ('で', "de", "de"),
    ('ど', "do", "do"),
    ('な', "na", "na"),
    ('に', "ni", "ni"),
    ('ぬ', "nu", "nu"),
    ('ね', "ne", "ne"),
    ('の', "no", "no"),
    ('は', "ha", "ha"),
    ('ひ', "hi", "hi"),
    ('ふ', "fu", "hu"),
    ('へ', "he", "he"),
    ('ほ', "ho", "ho"),
    ('ば', "ba", "ba"),
    ('び', "bi", "bi"),
    ('ぶ', "bu", "bu"),
    ('べ', "be", "be"),
    ('ぼ', "bo", "bo"),
    ('ぱ', "pa", "pa"),
    ('ぴ', "pi", "pi"),
    ('ぷ', "pu", "pu"),
    ('ぺ', "pe", "pe"),
    ('ぽ', "po", "po"),
    ('ま', "ma", "ma"),
    ('み', "mi", "mi"),
    ('む', "mu", "mu"),
    ('め', "me", "me"),
    ('も', "mo", "mo"),
    ('や', "ya", "ya"),
    ('ゃ', "ya", "ya"),
    ('ゆ', "yu", "yu"),
    ('ゅ', "yu", "yu"),
    ('よ', "yo", "yo"),
    ('ょ', "yo", "yo"),
    ('ら', "ra", "ra"),
    ('り', "ri", "ri"),
    ('る', "ru", "ru"),
    ('れ', "re", "re"),
    ('ろ', "ro", "ro"),
    ('わ', "wa", "wa"),
    ('ゎ', "wa", "wa"),
    ('ゐ', "wi", "wi"),
    ('ゑ', "we", "we"),
    ('を', "o", "o"),
    ('ん', "n", "n"),
    ('ゔ', "vu", "vu"),
];

fn lookup_kana_digraph(c: char, next: char, kunrei: bool) -> Option<&'static str> {
    KANA_DIGRAPH_TABLE
        .iter()
        .find(|&&(c1, c2, _, _)| c1 == c && c2 == next)
        .map(|&(_, _, hep, kun)| if kunrei { kun } else { hep })
}

fn lookup_kana_single(c: char, kunrei: bool) -> Option<&'static str> {
    KANA_SINGLE_TABLE
        .iter()
        .find(|&&(ch, _, _)| ch == c)
        .map(|&(_, hep, kun)| if kunrei { kun } else { hep })
}

fn kana_pair_to_romaji(c: char, next: Option<char>, kunrei: bool) -> (&'static str, usize) {
    if let Some(d) = next.and_then(|n| lookup_kana_digraph(c, n, kunrei)) {
        return (d, 2);
    }
    lookup_kana_single(c, kunrei).map_or(("", 0), |s| (s, 1))
}

/// Collapses Japanese long vowels in Romaji (`ou` -> `o`, `uu` -> `u`, `aa` -> `a`,
/// `ii` -> `i`, `ee` -> `e`, `oo` -> `o`) so e.g. `doukyuusei` and `dokyusei`,
/// `touhou` and `toho`, `imaaju` and `imaju` normalize to the same string.
pub fn collapse_long_vowels(roma: &str) -> String {
    let bytes = roma.as_bytes();
    let mut out = String::with_capacity(roma.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if i + 1 < bytes.len() {
            let n = bytes[i + 1];
            if (b == b'o' && (n == b'u' || n == b'o'))
                || (b == b'u' && n == b'u')
                || (b == b'a' && n == b'a')
                || (b == b'i' && n == b'i')
                || (b == b'e' && n == b'e')
            {
                out.push(b as char);
                i += 2;
                continue;
            }
        }
        out.push(b as char);
        i += 1;
    }
    out
}

fn strip_spaces_and_punct(s: &str) -> String {
    s.chars()
        .filter(|&c| c.is_alphanumeric() || ('\u{3040}'..='\u{9FFF}').contains(&c))
        .collect()
}

/// Maps common English words used in PC-98 titles to their Japanese Katakana Romaji equivalents.
/// Splits adjacent ASCII alphabetic and numeric runs (e.g. `wizardry6` -> `wizardry` + `6`) so
/// attached version numbers never prevent loanword lookup.
pub fn expand_english_words_to_romaji(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for (idx, token) in s.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let mut pos = 0;
        let bytes = token.as_bytes();
        while pos < bytes.len() {
            if bytes[pos].is_ascii_alphabetic() {
                let start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
                    pos += 1;
                }
                let word = &token[start..pos];
                if let Some(mapped) = lookup_english_loanword(word) {
                    out.push_str(mapped);
                } else {
                    out.push_str(word);
                }
            } else {
                let ch = token[pos..].chars().next().unwrap();
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    out
}

const ENGLISH_LOANWORD_TABLE: &[(&str, &str)] = &[
    ("island", "airando"),
    ("islands", "airando"),
    ("air", "ea"),
    ("management", "manejimento"),
    ("image", "imaju"),
    ("images", "imaju"),
    ("wizardry", "uizadori"),
    ("wizard", "uizado"),
    ("wizards", "uizado"),
    ("winning", "uiningu"),
    ("wedding", "uedingu"),
    ("warrior", "uoria"),
    ("warriors", "uoriazu"),
    ("world", "warudo"),
    ("worlds", "warudo"),
    ("wars", "uozu"),
    ("war", "uo"),
    ("water", "uota"),
    ("white", "howaito"),
    ("wheel", "hoiru"),
    ("whisper", "uisupa"),
    ("witch", "uicchi"),
    ("wing", "uingu"),
    ("wings", "uingusu"),
    ("wind", "uindo"),
    ("winter", "uinta"),
    ("wild", "wairudo"),
    ("woman", "uman"),
    ("wolf", "urufu"),
    ("wood", "uddo"),
    ("wonder", "wanda"),
    ("walk", "uoku"),
    ("wall", "uoru"),
    ("watch", "uocchi"),
    ("knight", "naito"),
    ("knights", "naitsu"),
    ("night", "naito"),
    ("nights", "naitsu"),
    ("light", "raito"),
    ("right", "raito"),
    ("fight", "faito"),
    ("fighter", "faita"),
    ("fighters", "faitazu"),
    ("sight", "saito"),
    ("might", "maito"),
    ("mighty", "maiti"),
    ("flight", "furaito"),
    ("bright", "buraito"),
    ("high", "hai"),
    ("heart", "hato"),
    ("hearts", "hatsu"),
    ("earth", "asu"),
    ("guardian", "gadian"),
    ("guard", "gado"),
    ("sword", "sodo"),
    ("chaos", "kaosu"),
    ("angel", "enjeru"),
    ("angels", "enjeruzu"),
    ("energy", "enerugi"),
    ("legend", "rejendo"),
    ("magic", "majikku"),
    ("magical", "majikaru"),
    ("dungeon", "danjon"),
    ("soldier", "soruja"),
    ("major", "meja"),
    ("virgin", "bajin"),
    ("engine", "enjin"),
    ("page", "peji"),
    ("stage", "suteji"),
    ("cage", "keji"),
    ("rage", "reji"),
    ("age", "eji"),
    ("message", "messeji"),
    ("village", "birejji"),
    ("mirage", "miraju"),
    ("college", "karejji"),
    ("courage", "karejji"),
    ("marriage", "marijji"),
    ("voyage", "boiji"),
    ("quest", "kuesuto"),
    ("queen", "kuin"),
    ("quiz", "kuizu"),
    ("quick", "kuikku"),
    ("square", "sukuea"),
    ("quarter", "kuota"),
    ("quartz", "kuotsu"),
    ("quality", "kuoriti"),
    ("princess", "purinsesu"),
    ("maker", "meka"),
    ("custom", "kasutamu"),
    ("mate", "meito"),
    ("brandish", "burandisshu"),
    ("rance", "ransu"),
    ("lance", "ransu"),
    ("alice", "arisu"),
    ("policenauts", "porisunotsu"),
    ("recall", "rikoru"),
    ("post", "posuto"),
    ("horse", "hosu"),
    ("card", "kado"),
    ("buster", "basuta"),
    ("busters", "basutazu"),
    ("emerald", "emerarudo"),
    ("dragon", "doragon"),
    ("story", "sutori"),
    ("stories", "sutorizu"),
    ("fantasy", "fantaji"),
    ("adventure", "adobencha"),
    ("monster", "monsuta"),
    ("monsters", "monsutazu"),
    ("master", "masuta"),
    ("masters", "masutazu"),
    ("crystal", "kurisutaru"),
    ("hero", "hiro"),
    ("heroes", "hirozu"),
    ("devil", "debiru"),
    ("star", "suta"),
    ("space", "supesu"),
    ("battle", "batoru"),
    ("castle", "kyassuru"),
    ("castles", "kyassuruzu"),
    ("little", "ritoru"),
    ("puzzle", "pazuru"),
    ("double", "daburu"),
    ("trouble", "toraburu"),
    ("chronicle", "kuronikuru"),
    ("miracle", "mirakuru"),
    ("bible", "baiburu"),
    ("power", "pawa"),
    ("super", "supa"),
    ("hyper", "haipa"),
    ("ultra", "urutora"),
    ("cyber", "saiba"),
    ("viper", "baipa"),
    ("sister", "shisuta"),
    ("sisters", "shisutazu"),
    ("hunter", "hanta"),
    ("shooter", "shuta"),
    ("player", "pureiya"),
    ("royal", "roiyaru"),
    ("final", "fainaru"),
    ("metal", "metaru"),
    ("mahjong", "majan"),
    ("rusty", "rasuti"),
    ("xanadu", "zanadu"),
    ("sorcerian", "sosarian"),
    ("ys", "isu"),
    ("farland", "farando"),
    ("lodoss", "rodosu"),
    ("illusion", "irujon"),
    ("graduation", "sotsugyo"),
    ("eve", "ibu"),
    ("ivu", "ibu"),
    ("ibu", "ibu"),
];

fn lookup_english_loanword(word: &str) -> Option<&'static str> {
    ENGLISH_LOANWORD_TABLE
        .iter()
        .find(|&&(key, _)| key == word)
        .map(|&(_, value)| value)
}

struct PhoneticInputBuffer {
    stack: [u8; 256],
    heap: Vec<u8>,
    len: usize,
    hint_cap: usize,
}

impl PhoneticInputBuffer {
    fn new(input_len: usize) -> Self {
        Self {
            stack: [0u8; 256],
            heap: Vec::new(),
            len: 0,
            hint_cap: input_len.saturating_add(16).max(320),
        }
    }

    fn push(&mut self, b: u8) {
        if !self.heap.is_empty() {
            self.heap.push(b);
            self.len += 1;
            return;
        }
        if self.len < self.stack.len() {
            self.stack[self.len] = b;
            self.len += 1;
        } else {
            self.heap.reserve(self.hint_cap);
            self.heap.extend_from_slice(&self.stack[..self.len]);
            self.heap.push(b);
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[u8] {
        if self.heap.is_empty() {
            &self.stack[..self.len]
        } else {
            &self.heap[..self.len]
        }
    }
}

fn collect_phonetic_input(input: &str) -> PhoneticInputBuffer {
    let in_bytes = input.as_bytes();
    let mut out = PhoneticInputBuffer::new(in_bytes.len());
    let mut pos = 0;

    while pos < in_bytes.len() {
        let b = in_bytes[pos];
        if b.is_ascii_alphabetic() {
            let start = pos;
            while pos < in_bytes.len() && in_bytes[pos].is_ascii_alphabetic() {
                pos += 1;
            }
            let word = &input[start..pos];
            if let Some(mapped) = lookup_english_loanword(word) {
                for &mb in mapped.as_bytes() {
                    out.push(mb);
                }
            } else {
                for &wb in word.as_bytes() {
                    out.push(wb.to_ascii_lowercase());
                }
            }
        } else if b.is_ascii_digit() {
            out.push(b);
            pos += 1;
        } else {
            pos += 1;
        }
    }
    out
}

struct SkeletonEmitter {
    skel: String,
    prev_dedup: u8,
    last_skel: u8,
}

impl SkeletonEmitter {
    fn new(capacity: usize) -> Self {
        Self {
            skel: String::with_capacity(capacity),
            prev_dedup: 0,
            last_skel: 0,
        }
    }

    fn emit(&mut self, raw_b: u8) {
        let b = match raw_b {
            b'c' | b'q' => b'k',
            b'l' => b'r',
            b'v' => b'b',
            b'z' => b's',
            other => other,
        };
        if b == self.prev_dedup {
            return;
        }
        let is_first = self.prev_dedup == 0;
        self.prev_dedup = b;
        let is_vowel = matches!(b, b'a' | b'i' | b'u' | b'e' | b'o' | b'y');
        if (is_first || !is_vowel) && self.last_skel != b {
            self.skel.push(b as char);
            self.last_skel = b;
        }
    }

    fn emit_soft_or_hard_c(&mut self, next_byte: Option<&u8>) {
        if matches!(next_byte, Some(b'e' | b'i' | b'y')) {
            self.emit(b's');
        } else {
            self.emit(b'k');
        }
    }

    fn consume_prefix(&mut self, buf: &[u8], i: usize) -> usize {
        let rem = &buf[i..];
        if rem.starts_with(b"dge") {
            self.emit(b'j');
            return i + 3;
        }
        if rem.starts_with(b"tch") {
            let mut next = i + 3;
            if buf.get(next) == Some(&b'h') {
                next += 1;
            }
            self.emit_soft_or_hard_c(buf.get(next));
            return next;
        }
        if rem.starts_with(b"ch") {
            self.emit_soft_or_hard_c(buf.get(i + 2));
            return i + 2;
        }
        if rem.starts_with(b"tsh") || rem.starts_with(b"tth") {
            self.emit(b't');
            return i + 3;
        }
        self.consume_short_rule(buf, i)
    }

    fn consume_short_rule(&mut self, buf: &[u8], i: usize) -> usize {
        let rem = &buf[i..];
        const TWO_BYTE_RULES: &[(&[u8], u8)] = &[
            (b"ph", b'f'),
            (b"sh", b's'),
            (b"th", b's'),
            (b"ts", b't'),
            (b"ck", b'k'),
            (b"qu", b'k'),
        ];
        if let Some(&(_, out_b)) = TWO_BYTE_RULES
            .iter()
            .find(|&&(pat, _)| rem.starts_with(pat))
        {
            self.emit(out_b);
            return i + 2;
        }
        if rem[0] == b'x' {
            self.emit(b'k');
            self.emit(b's');
        } else if rem[0] == b'c' {
            self.emit_soft_or_hard_c(buf.get(i + 1));
        } else if rem[0] == b'w' && matches!(rem.get(1), Some(b'i' | b'e' | b'o')) {
            self.emit(b'u');
        } else {
            self.emit(rem[0]);
        }
        i + 1
    }
}

/// Builds a phonetic consonant+digit skeleton so English loanwords and Japanese Romaji
/// match even when epenthetic vowels (`a, i, u, e, o`) or `l/r`, `b/v`, `c/k/s` differ.
/// Runs single-pass over a stack byte buffer into a single `String::with_capacity(...)`.
pub fn phonetic_skeleton(input: &str) -> String {
    let collected = collect_phonetic_input(input);
    let buf = collected.as_slice();
    if buf.is_empty() {
        return String::new();
    }
    let mut emitter = SkeletonEmitter::new(buf.len());
    let mut i = 0;
    while i < buf.len() {
        i = emitter.consume_prefix(buf, i);
    }
    emitter.skel
}

/// Computes optimal Damerau-Levenshtein distance (insertions, deletions, substitutions,
/// and adjacent transpositions) between two ASCII strings.
pub fn damerau_levenshtein(query: &QueryFragment, candidate: &str) -> usize {
    let mut scratch = Vec::new();
    damerau_levenshtein_with_buf(query, candidate, &mut scratch)
}

fn fill_damerau_row(
    a_bytes: &[u8],
    b_bytes: &[u8],
    i: usize,
    rows: (&[usize], &[usize], &mut [usize]),
) {
    let (prev2, prev1, curr) = rows;
    curr[0] = i;
    for j in 1..=b_bytes.len() {
        let cost = usize::from(a_bytes[i - 1] != b_bytes[j - 1]);
        let mut val = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
        if i > 1 && j > 1 && a_bytes[i - 1] == b_bytes[j - 2] && a_bytes[i - 2] == b_bytes[j - 1] {
            val = val.min(prev2[j - 2] + 1);
        }
        curr[j] = val;
    }
}

/// Computes optimal string-alignment Damerau-Levenshtein distance reusing `scratch`
/// (3 rotating rows of length `candidate.len() + 1`) so repeated candidate comparisons do zero allocations.
pub fn damerau_levenshtein_with_buf(
    query: &QueryFragment,
    candidate: &str,
    scratch: &mut Vec<usize>,
) -> usize {
    let a_bytes = query.as_str().as_bytes();
    let b_bytes = candidate.as_bytes();
    if a_bytes.is_empty() {
        return b_bytes.len();
    }
    if b_bytes.is_empty() {
        return a_bytes.len();
    }

    let width = b_bytes.len() + 1;
    let needed = 3 * width;
    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }

    let (mut prev2, rest) = scratch[..needed].split_at_mut(width);
    let (mut prev1, mut curr) = rest.split_at_mut(width);
    for (j, slot) in prev1.iter_mut().enumerate() {
        *slot = j;
    }

    for i in 1..=a_bytes.len() {
        fill_damerau_row(a_bytes, b_bytes, i, (prev2, prev1, curr));
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }

    prev1[b_bytes.len()]
}

fn match_subsequence_window(n_bytes: &[u8], h_bytes: &[u8], start: usize) -> Option<(usize, i32)> {
    let mut h_idx = start;
    let mut prev_match = start;
    let mut consecutive = 0i32;

    for &nb in &n_bytes[1..] {
        h_idx += 1;
        while h_idx < h_bytes.len() && h_bytes[h_idx] != nb {
            h_idx += 1;
        }
        if h_idx >= h_bytes.len() {
            return None;
        }
        if h_idx == prev_match + 1 {
            consecutive += 1;
        }
        prev_match = h_idx;
    }
    Some(((prev_match - start) + 1, consecutive))
}

/// Computes an `fzf`-style subsequence match score if all characters of `needle` appear in order
/// inside `haystack` within a compact span (`span <= needle.len() * 2 + 3`).
pub fn subsequence_fuzzy_score(needle: &QueryFragment, haystack: &str) -> Option<i32> {
    let n_bytes = needle.as_str().as_bytes();
    let h_bytes = haystack.as_bytes();
    if n_bytes.len() < 3 || n_bytes.len() > h_bytes.len() {
        return None;
    }

    let max_span = n_bytes.len() * 2 + 3;
    let mut best_score: Option<i32> = None;

    for start in 0..h_bytes.len() {
        if h_bytes[start] != n_bytes[0] {
            continue;
        }
        let Some((span, consecutive)) = match_subsequence_window(n_bytes, h_bytes, start) else {
            break;
        };
        if span <= max_span {
            let gaps = (span - n_bytes.len()) as i32;
            let start_bonus = if start == 0 { 60 } else { 0 };
            let score = 360 + consecutive * 25 + start_bonus - gaps * 12 - (start as i32) * 2;
            if score >= 280 {
                best_score = Some(best_score.map_or(score, |b| b.max(score)));
            }
        }
    }

    best_score
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc98::library::Pc98BootMode;
    use std::path::PathBuf;

    fn dummy_game(title: &str, category: Option<&str>, disk: &str) -> Pc98GameEntry {
        let floppies = vec![PathBuf::from(disk)];
        let input = Pc98SearchIndexInput::from_media_groups(title, category, &[&floppies]);
        let search_index = Pc98SearchIndex::build(&input);
        Pc98GameEntry {
            id: title.to_string(),
            title: title.to_string(),
            category: category.map(|s| s.to_string()),
            root_path: PathBuf::from(title),
            boot_mode: Pc98BootMode::SelfBootFloppy,
            floppies,
            hdds: Vec::new(),
            cdroms: Vec::new(),
            search_index,
        }
    }

    #[test]
    fn test_romaji_kanji_katakana_and_english_loanword_matching() {
        let games = vec![
            dummy_game("うきうきアイランド", Some("う"), "Ukiukiia.FDI"),
            dummy_game(
                "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ",
                Some("う"),
                "WIZBCF_A.D88",
            ),
            dummy_game(
                "エアーマネジメントⅡ",
                Some("え"),
                "エアーマネジメントⅡ_A.fdi",
            ),
            dummy_game("イマージュ", Some("い"), "イマージュ_1.fdi"),
            dummy_game("同級生２", Some("と"), "DOKYU2.HDI"),
            dummy_game("三國志4PK", Some("さ"), "三國志4PK.hdi"),
            dummy_game("1_靈異伝", Some("同人/東方Project"), "1_靈異伝.hdi"),
            dummy_game("Ｕｌｔｉｍａ　ＵｎｄｅｒＷｏｒｌｄ", Some("う"), "UW_A.FDI"),
        ];

        // 1. Romaji + English loanword -> うきうきアイランド
        let r = filter_and_rank_games(&games, "ukiuki");
        assert_eq!(games[r[0]].title, "うきうきアイランド");
        let r = filter_and_rank_games(&games, "ukiuki island");
        assert_eq!(games[r[0]].title, "うきうきアイランド");
        let r = filter_and_rank_games(&games, "ウキウキ");
        assert_eq!(games[r[0]].title, "うきうきアイランド");

        // 2. Fullwidth Latin + fuzzy abbreviation -> Wizardry 6
        let r = filter_and_rank_games(&games, "wizardry 6");
        assert_eq!(
            games[r[0]].title,
            "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ"
        );
        let r = filter_and_rank_games(&games, "wiz6");
        assert_eq!(
            games[r[0]].title,
            "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ"
        );
        // Typo tolerance ("wizadry")
        let r = filter_and_rank_games(&games, "wizadry");
        assert_eq!(
            games[r[0]].title,
            "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ"
        );

        // 3. English loanwords + Roman numeral Ⅱ -> エアーマネジメントⅡ
        let r = filter_and_rank_games(&games, "air management 2");
        assert_eq!(games[r[0]].title, "エアーマネジメントⅡ");
        let r = filter_and_rank_games(&games, "eamanejimento");
        assert_eq!(games[r[0]].title, "エアーマネジメントⅡ");

        // 4. Collapsed long vowel romaji + English "image" -> イマージュ
        let r = filter_and_rank_games(&games, "imaju");
        assert_eq!(games[r[0]].title, "イマージュ");
        let r = filter_and_rank_games(&games, "image");
        assert_eq!(games[r[0]].title, "イマージュ");

        // 5. Kanji title matched by both "dokyusei" and "doukyuusei" and "どうきゅうせい" -> 同級生２
        let r = filter_and_rank_games(&games, "dokyusei");
        assert_eq!(games[r[0]].title, "同級生２");
        let r = filter_and_rank_games(&games, "doukyuusei 2");
        assert_eq!(games[r[0]].title, "同級生２");
        let r = filter_and_rank_games(&games, "どうきゅうせい");
        assert_eq!(games[r[0]].title, "同級生２");

        // 6. Kyujitai Kanji 三國志 matched by Shinjitai 三国志 and romaji "sangokushi" / "sangokusi"
        let r = filter_and_rank_games(&games, "三国志");
        assert_eq!(games[r[0]].title, "三國志4PK");
        let r = filter_and_rank_games(&games, "sangokushi");
        assert_eq!(games[r[0]].title, "三國志4PK");
        let r = filter_and_rank_games(&games, "sangokusi 4");
        assert_eq!(games[r[0]].title, "三國志4PK");

        // 7. Category & Kanji reading ("touhou" / "toho" / "reiiden") -> 1_靈異伝
        let r = filter_and_rank_games(&games, "touhou");
        assert_eq!(games[r[0]].title, "1_靈異伝");
        let r = filter_and_rank_games(&games, "reiiden");
        assert_eq!(games[r[0]].title, "1_靈異伝");

        // 8. Searching English-titled games using Japanese Katakana / Hiragana
        let r = filter_and_rank_games(&games, "ウルティマ");
        assert_eq!(games[r[0]].title, "Ｕｌｔｉｍａ　ＵｎｄｅｒＷｏｒｌｄ");
        let r = filter_and_rank_games(&games, "うるてぃま");
        assert_eq!(games[r[0]].title, "Ｕｌｔｉｍａ　ＵｎｄｅｒＷｏｒｌｄ");
        let r = filter_and_rank_games(&games, "ウィザードリィ");
        assert_eq!(
            games[r[0]].title,
            "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ"
        );
    }

    fn reference_multipass_phonetic_skeleton(input: &str) -> String {
        let expanded = expand_english_words_to_romaji(input);
        let mut s = String::with_capacity(expanded.len());
        for ch in expanded.chars() {
            if ch.is_ascii_alphanumeric() {
                s.push(ch.to_ascii_lowercase());
            }
        }
        if s.is_empty() {
            return s;
        }
        for (pat, rep) in [
            ("ph", "f"),
            ("dge", "j"),
            ("tch", "c"),
            ("sh", "s"),
            ("ch", "c"),
            ("th", "s"),
            ("ts", "t"),
            ("ck", "k"),
            ("qu", "k"),
            ("x", "ks"),
            ("ce", "se"),
            ("ci", "si"),
            ("cy", "sy"),
            ("wi", "ui"),
            ("we", "ue"),
            ("wo", "uo"),
        ] {
            s = s.replace(pat, rep);
        }
        let mapped: Vec<u8> = s
            .bytes()
            .map(|b| match b {
                b'c' | b'q' => b'k',
                b'l' => b'r',
                b'v' => b'b',
                b'z' => b's',
                other => other,
            })
            .collect();
        let mut dedup = Vec::with_capacity(mapped.len());
        for &b in &mapped {
            if dedup.last().copied() != Some(b) {
                dedup.push(b);
            }
        }
        let mut skel = String::with_capacity(dedup.len());
        for (idx, &b) in dedup.iter().enumerate() {
            let is_vowel = matches!(b, b'a' | b'i' | b'u' | b'e' | b'o' | b'y');
            if idx == 0 || !is_vowel {
                let ch = b as char;
                if !skel.ends_with(ch) {
                    skel.push(ch);
                }
            }
        }
        skel
    }

    fn reference_2d_damerau_levenshtein(a: &str, b: &str) -> usize {
        let a_bytes = a.as_bytes();
        let b_bytes = b.as_bytes();
        let m = a_bytes.len();
        let n = b_bytes.len();
        if m == 0 {
            return n;
        }
        if n == 0 {
            return m;
        }
        let width = n + 1;
        let mut dp = vec![0usize; (m + 1) * width];
        for i in 0..=m {
            dp[i * width] = i;
        }
        for (j, slot) in dp.iter_mut().take(width).enumerate() {
            *slot = j;
        }
        for i in 1..=m {
            for j in 1..=n {
                let cost = usize::from(a_bytes[i - 1] != b_bytes[j - 1]);
                let mut val = (dp[(i - 1) * width + j] + 1)
                    .min(dp[i * width + (j - 1)] + 1)
                    .min(dp[(i - 1) * width + (j - 1)] + cost);
                if i > 1
                    && j > 1
                    && a_bytes[i - 1] == b_bytes[j - 2]
                    && a_bytes[i - 2] == b_bytes[j - 1]
                {
                    val = val.min(dp[(i - 2) * width + (j - 2)] + 1);
                }
                dp[i * width + j] = val;
            }
        }
        dp[m * width + n]
    }

    #[test]
    fn test_single_pass_phonetic_skeleton_matches_multipass_reference() {
        let long_input = "wizardry6 phantasmagoria bridge witch xanadu queen ".repeat(8);
        let samples = [
            "",
            "   ---   ",
            "wizardry6",
            "Wizardry 6: Bane of the Cosmic Forge",
            "kitchen",
            "kicchin",
            "witch",
            "uicchi",
            "bridge",
            "phantasy star",
            "chronicle",
            "queen quest",
            "xanadu",
            "cyber",
            "centurion",
            "cinder",
            "window",
            "wedding",
            "world",
            "wisp",
            "tsukihime",
            "tsh",
            "tth",
            "uuto",
            "aiueo",
            "koko",
            "uccello",
            long_input.as_str(),
        ];

        for sample in samples {
            assert_eq!(
                phonetic_skeleton(sample),
                reference_multipass_phonetic_skeleton(sample),
                "phonetic_skeleton mismatch for input {sample:?}"
            );
        }

        for &(_, reading) in KANJI_WORDS.iter().take(200) {
            let roma = hiragana_to_romaji(reading, false);
            assert_eq!(
                phonetic_skeleton(&roma),
                reference_multipass_phonetic_skeleton(&roma),
                "phonetic_skeleton mismatch for romaji {roma:?}"
            );
        }
    }

    #[test]
    fn test_reused_dp_buffer_matches_2d_damerau_levenshtein_and_prepared_query() {
        let pairs = [
            ("", ""),
            ("", "wizardry"),
            ("wizardry", ""),
            ("a", "b"),
            ("ab", "ba"),
            ("wizadry", "wizardry"),
            ("brandish", "bradnish"),
            ("sangokushi", "sangokusi"),
            ("policenauts", "policenuats"),
            ("dokyusei", "doukyuusei"),
            ("rusty", "rasty"),
            ("sorcerian", "socerian"),
            ("xanadu", "xandau"),
        ];

        let mut shared_buf = Vec::new();
        for (a, b) in pairs {
            let expected = reference_2d_damerau_levenshtein(a, b);
            assert_eq!(
                damerau_levenshtein_with_buf(&QueryFragment(a.to_string()), b, &mut shared_buf),
                expected,
                "forward mismatch for ({a:?}, {b:?})"
            );
            assert_eq!(
                damerau_levenshtein_with_buf(&QueryFragment(b.to_string()), a, &mut shared_buf),
                reference_2d_damerau_levenshtein(b, a),
                "reverse mismatch for ({b:?}, {a:?})"
            );
        }

        let games = vec![
            dummy_game("うきうきアイランド", Some("う"), "Ukiukiia.FDI"),
            dummy_game(
                "Ｗｉｚａｒｄｒｙ６　Ｂａｎｅ　Ｏｆ　Ｔｈｅ　Ｃｏｓｍｉｃ　Ｆｏｒｇｅ",
                Some("う"),
                "WIZBCF_A.D88",
            ),
            dummy_game("ブランディッシュ２", Some("ふ"), "BR2_A.HDI"),
            dummy_game("同級生２", Some("と"), "DOKYU2.HDI"),
            dummy_game("ポリスノーツ", Some("ほ"), "PN_CD.CUE"),
        ];

        for query in [
            "wizadry 6",
            "bradnish 2",
            "policenuats",
            "ukiuki island",
            "doukyuusei 2",
            "   ",
        ] {
            let ranked = filter_and_rank_games(&games, query);
            let trimmed = query.trim();
            if trimmed.is_empty() {
                assert_eq!(ranked, (0..games.len()).collect::<Vec<_>>());
            } else {
                let prepared = PreparedQuery::new(trimmed);
                let mut buf = Vec::new();
                for (i, g) in games.iter().enumerate() {
                    assert_eq!(
                        prepared.score_index_with_buf(&g.search_index, &mut buf),
                        match_game_score(g, trimmed),
                        "PreparedQuery score mismatch on game {i} for query {query:?}"
                    );
                }
            }
        }
    }
}
