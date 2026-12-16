//! Search and ranking (`catalog.search_terms`, `rank`, `_term_score` and `_did_you_mean`): a
//! listing returns the items that match the search's words, best first.
//!
//! A term scores most when it is a whole word of the name, then a prefix, a related word (`latency`
//! finds `duration`), a substring or a near spelling; matches in the other text (top values, a
//! metric's description, labels and services) count less. Covering more of the terms and naming
//! the item exactly rank higher; ties go to the item with more rows. Without terms, items keep the
//! most-rows-first order.
//!
//! One word of the hosted related-word groups is left out: the group of `user`, `customer` and
//! `account` names a fourth word there, which this repository's text never names. A search for that
//! word matches by name and spelling only, and a name that holds it is not related to the other
//! three.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

/// `_STOP`: filler words a search drops (unless it holds nothing else).
const STOP: &[&str] = &[
    "a",
    "an",
    "the",
    "of",
    "for",
    "per",
    "by",
    "in",
    "on",
    "to",
    "and",
    "or",
    "with",
    "from",
    "is",
    "are",
    "be",
    "that",
    "which",
    "when",
    "how",
    "many",
    "much",
    "my",
    "our",
    "their",
    "its",
    "this",
    "these",
    "those",
    "all",
    "any",
    "each",
    "every",
    "value",
    "values",
    "field",
    "fields",
    "metric",
    "metrics",
    "attribute",
    "attributes",
    "label",
    "labels",
    "number",
];

/// `_RELATED`: words that name the same thing in observability data. Searching any of them also
/// matches the others, at a lower score than the word itself.
const RELATED: &[&str] = &[
    "latency duration elapsed slow took",
    "error errors fail failed failure exception fault 5xx",
    "request http call hit traffic throughput",
    "memory mem heap rss ram",
    "cpu processor utilization",
    "queue backlog lag pending depth",
    "disk volume storage filesystem fs space full",
    "token usage",
    "model llm genai gen_ai",
    "user customer account",
    "route path endpoint url",
    "size byte length",
    "count total",
    "job task workflow worker",
    "pod container k8s kubernetes node host instance",
    "database db sql query",
    "cost price spend usd",
];

/// `_stem`: a word without a plural `s`.
pub(super) fn stem(word: &str) -> String {
    if word.chars().count() > 3
        && word.ends_with('s')
        && !(word.ends_with("ss") || word.ends_with("us") || word.ends_with("is"))
    {
        word[..word.len() - 1].to_string()
    } else {
        word.to_string()
    }
}

/// `_words`: the text lowercased, its runs of ASCII letters and digits, each stemmed.
pub(super) fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            current.push(c);
        } else if !current.is_empty() {
            out.push(stem(&current));
            current.clear();
        }
    }
    if !current.is_empty() {
        out.push(stem(&current));
    }
    out
}

/// The words in their first order, each once (`list(dict.fromkeys(words))`).
fn once(words: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    words
        .into_iter()
        .filter(|word| seen.insert(word.clone()))
        .collect()
}

/// `search_terms`: the words of a search, lowercased and singular, without filler words (unless
/// the search holds nothing else).
pub(super) fn search_terms(search: Option<&str>) -> Vec<String> {
    let Some(search) = search.filter(|search| !search.is_empty()) else {
        return Vec::new();
    };
    let all = words(search);
    let kept = once(
        all.iter()
            .filter(|word| !STOP.contains(&word.as_str()))
            .cloned()
            .collect(),
    );
    if kept.is_empty() {
        once(all)
    } else {
        kept
    }
}

/// `_RELATED_BY_WORD`: each stemmed word's group, stemmed.
fn related_by_word() -> &'static HashMap<String, BTreeSet<String>> {
    static RELATED_BY_WORD: OnceLock<HashMap<String, BTreeSet<String>>> = OnceLock::new();
    RELATED_BY_WORD.get_or_init(|| {
        let mut map: HashMap<String, BTreeSet<String>> = HashMap::new();
        for group in RELATED {
            let stems: BTreeSet<String> = group.split_whitespace().map(stem).collect();
            for word in group.split_whitespace() {
                map.entry(stem(word))
                    .or_default()
                    .extend(stems.iter().cloned());
            }
        }
        map
    })
}

/// `_term_score`: how well one term matches an item.
fn term_score(
    term: &str,
    name: &str,
    name_words: &[String],
    other_words: &[String],
    fuzzy: bool,
) -> f64 {
    let mut best: f64 = 0.0;
    let related = related_by_word().get(term);
    let term_length = term.chars().count();
    for word in name_words {
        if word == term {
            return 3.0;
        }
        if word.chars().count().min(term_length) >= 3
            && (word.starts_with(term) || term.starts_with(word.as_str()))
        {
            best = best.max(2.0);
        } else if related.is_some_and(|group| group.contains(word)) {
            best = best.max(1.5);
        }
    }
    if best != 0.0 {
        return best;
    }
    if term_length >= 4 && name.to_lowercase().contains(term) {
        return 1.0;
    }
    if fuzzy
        && term_length >= 4
        && name_words
            .iter()
            .any(|word| word.chars().count() >= 4 && Matcher::new(term, word).ratio() >= 0.85)
    {
        return 0.75;
    }
    if other_words.iter().any(|word| word == term) {
        return 0.75;
    }
    if let Some(group) = related {
        if !group.is_empty() && other_words.iter().any(|word| group.contains(word)) {
            return 0.5;
        }
    }
    0.0
}

/// `rank`: the items that match the terms, best first; without terms, every item, the most rows
/// first and then by name. `fuzzy` is false for an item that skips the near-spelling test.
pub(super) fn rank<T: Clone>(
    items: &[T],
    terms: &[String],
    name: impl Fn(&T) -> String,
    other: impl Fn(&T) -> String,
    volume: impl Fn(&T) -> i64,
    fuzzy: impl Fn(&T) -> bool,
) -> Vec<T> {
    if terms.is_empty() {
        let mut keyed: Vec<(i64, String, &T)> = items
            .iter()
            .map(|item| (volume(item), name(item), item))
            .collect();
        keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        return keyed.into_iter().map(|(_, _, item)| item.clone()).collect();
    }
    let phrase = terms.join(" ");
    let mut scored: Vec<(f64, f64, String, &T)> = Vec::new();
    for item in items {
        let item_name = name(item);
        let name_words = words(&item_name);
        let other_words = words(&other(item));
        let near = fuzzy(item);
        let per_term: Vec<f64> = terms
            .iter()
            .map(|term| term_score(term, &item_name, &name_words, &other_words, near))
            .collect();
        let matched = per_term.iter().filter(|score| **score > 0.0).count();
        if matched == 0 {
            continue;
        }
        let mut score = per_term.iter().fold(0.0, |sum, part| sum + part)
            + 2.0 * matched as f64 / terms.len() as f64;
        if name_words.join(" ") == phrase || item_name.to_lowercase() == phrase {
            score += 5.0;
        }
        let weight = ((volume(item) + 1) as f64).log10();
        scored.push((score, weight, item_name, item));
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored
        .into_iter()
        .map(|(_, _, _, item)| item.clone())
        .collect()
}

/// `_did_you_mean`: up to five names close to the search, lowercased.
pub(super) fn did_you_mean(search: &str, names: &[String]) -> Vec<String> {
    close_matches(&search.to_lowercase(), names, 5, 0.6)
}

/// `difflib.SequenceMatcher(None, a, b)` as far as `ratio`, `quick_ratio` and `real_quick_ratio`
/// need it: no junk, and `autojunk` drops the popular elements of a `b` of 200 or more.
pub(super) struct Matcher {
    a: Vec<char>,
    b: Vec<char>,
    b2j: HashMap<char, Vec<usize>>,
}

impl Matcher {
    pub(super) fn new(a: &str, b: &str) -> Matcher {
        let b: Vec<char> = b.chars().collect();
        let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
        for (i, c) in b.iter().enumerate() {
            b2j.entry(*c).or_default().push(i);
        }
        if b.len() >= 200 {
            let ntest = b.len() / 100 + 1;
            b2j.retain(|_, indexes| indexes.len() <= ntest);
        }
        Matcher {
            a: a.chars().collect(),
            b,
            b2j,
        }
    }

    fn find_longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            if let Some(js) = self.a.get(i).and_then(|c| self.b2j.get(c)) {
                for &j in js {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let k = if j == 0 {
                        1
                    } else {
                        j2len.get(&(j - 1)).copied().unwrap_or(0) + 1
                    };
                    newj2len.insert(j, k);
                    if k > bestsize {
                        besti = i + 1 - k;
                        bestj = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            j2len = newj2len;
        }
        let equal = |i: usize, j: usize| self.a.get(i).is_some() && self.a.get(i) == self.b.get(j);
        while besti > alo && bestj > blo && equal(besti - 1, bestj - 1) {
            besti -= 1;
            bestj -= 1;
            bestsize += 1;
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && equal(besti + bestsize, bestj + bestsize)
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    fn matches(&self) -> usize {
        let mut queue = vec![(0, self.a.len(), 0, self.b.len())];
        let mut total = 0;
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                total += k;
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        total
    }

    fn ratio_of(&self, matches: usize) -> f64 {
        let length = self.a.len() + self.b.len();
        if length == 0 {
            1.0
        } else {
            2.0 * matches as f64 / length as f64
        }
    }

    fn real_quick_ratio(&self) -> f64 {
        self.ratio_of(self.a.len().min(self.b.len()))
    }

    fn quick_ratio(&self) -> f64 {
        let mut full: HashMap<char, i64> = HashMap::new();
        for c in &self.b {
            *full.entry(*c).or_default() += 1;
        }
        let mut avail: HashMap<char, i64> = HashMap::new();
        let mut matches = 0;
        for c in &self.a {
            let numb = match avail.get(c) {
                Some(n) => *n,
                None => full.get(c).copied().unwrap_or(0),
            };
            avail.insert(*c, numb - 1);
            if numb > 0 {
                matches += 1;
            }
        }
        self.ratio_of(matches)
    }

    pub(super) fn ratio(&self) -> f64 {
        self.ratio_of(self.matches())
    }
}

/// `difflib.get_close_matches(word, possibilities, n, cutoff)`: the best `n`, the highest ratio
/// first and a tie by the larger text first (`heapq.nlargest` of `(ratio, text)`).
pub(super) fn close_matches(
    word: &str,
    possibilities: &[String],
    n: usize,
    cutoff: f64,
) -> Vec<String> {
    let mut scored: Vec<(f64, &String)> = Vec::new();
    for x in possibilities {
        let matcher = Matcher::new(x, word);
        if matcher.real_quick_ratio() >= cutoff
            && matcher.quick_ratio() >= cutoff
            && matcher.ratio() >= cutoff
        {
            scored.push((matcher.ratio(), x));
        }
    }
    scored.sort_by(|p, q| {
        q.0.partial_cmp(&p.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| q.1.cmp(p.1))
    });
    scored.into_iter().take(n).map(|(_, x)| x.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_search_keeps_its_words_without_filler_or_plurals() {
        assert_eq!(
            search_terms(Some("Latency of the HTTP routes")),
            names(&["latency", "http", "route"])
        );
        // Nothing but filler: the filler is the search.
        assert_eq!(search_terms(Some("the values")), names(&["the", "value"]));
        assert_eq!(
            search_terms(Some("status class")),
            names(&["status", "class"])
        );
        assert!(search_terms(Some("")).is_empty());
        assert!(search_terms(Some("!!")).is_empty());
        assert_eq!(stem("this"), "this");
        assert_eq!(stem("its"), "its");
        assert_eq!(stem("kubernetes"), "kubernete");
    }

    #[test]
    fn related_words_and_near_spellings_score_below_the_word_itself() {
        let score = |term: &str, name: &str| term_score(term, name, &words(name), &[], true);
        assert_eq!(score("duration", "duration"), 3.0);
        assert_eq!(score("dur", "duration"), 2.0);
        assert_eq!(score("latency", "duration"), 1.5);
        assert_eq!(score("ration", "duration"), 1.0);
        assert_eq!(score("duraton", "duration"), 0.75);
        assert_eq!(score("queue", "http.route"), 0.0);
        assert_eq!(
            term_score("checkout", "service.name", &[], &words("checkout"), true),
            0.75
        );
    }

    #[test]
    fn ranking_puts_the_exact_name_first_and_ties_by_rows() {
        let items = vec![
            ("http.route".to_string(), 5i64),
            ("http.request.method".to_string(), 50),
            ("route".to_string(), 1),
        ];
        let ranked = rank(
            &items,
            &search_terms(Some("route")),
            |item| item.0.clone(),
            |_| String::new(),
            |item| item.1,
            |_| true,
        );
        // http.request.method matches no term: a search leaves it out.
        let order: Vec<&str> = ranked.iter().map(|item| item.0.as_str()).collect();
        assert_eq!(order, ["route", "http.route"]);
        let unranked = rank(
            &items,
            &[],
            |i| i.0.clone(),
            |_| String::new(),
            |i| i.1,
            |_| true,
        );
        assert_eq!(unranked[0].0, "http.request.method");
    }

    #[test]
    fn close_matches_follow_difflib() {
        // difflib.get_close_matches("duraton", [...], n=5, cutoff=0.6)
        let close = close_matches(
            "duraton",
            &names(&["duration", "span.name", "kind", "durations", "ration"]),
            5,
            0.6,
        );
        assert_eq!(close, names(&["duration", "durations", "ration"]));
        assert!((Matcher::new("abcd", "bcde").ratio() - 0.75).abs() < 1e-12);
    }
}
