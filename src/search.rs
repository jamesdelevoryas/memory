//! Finding notes by their words.
//!
//! There are few enough notes to read them all for each search. Only the ones
//! the caller may see are ranked, so the order of the results gives nothing
//! away about the others.

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::notes::{Note, Saved};

/// Words shown from a note that was found, and how many of them come before
/// the first match.
const SNIPPET: usize = 24;
const LEAD: usize = 8;

pub struct Hit<'a> {
    pub note: &'a Note,
    pub snippet: String,
}

/// Notes with any of the words, best match first.
pub fn search<'a>(notes: &'a [Saved], query: &str) -> Vec<Hit<'a>> {
    let query: Vec<String> = words(query).collect();
    let mut hits: Vec<(f64, &Note)> = notes.iter().map(|saved| (0.0, &saved.note)).collect();
    for word in &query {
        let counts: Vec<f64> = hits.iter().map(|(_, note)| count(note, word)).collect();
        let found = counts.iter().filter(|count| **count > 0.0).count();
        // A word says more when fewer notes have it, and less each time it's
        // repeated.
        let rarity = ((notes.len() + 1) as f64 / found.max(1) as f64).ln();
        for ((score, _), count) in hits.iter_mut().zip(counts) {
            *score += rarity * count / (count + 2.0);
        }
    }
    hits.retain(|(score, _)| *score > 0.0);
    hits.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    hits.into_iter()
        .map(|(_, note)| Hit {
            note,
            snippet: snippet(&note.body, &query),
        })
        .collect()
}

/// How much a note has of a word. The name counts most, then the description
/// and the user's own words.
fn count(note: &Note, word: &str) -> f64 {
    let quote = note.quote.as_deref().unwrap_or_default();
    let parts = [
        (8.0, note.name.as_str()),
        (4.0, &note.description),
        (2.0, quote),
        (1.0, &note.body),
    ];
    parts
        .iter()
        .map(|(weight, text)| {
            let found: f64 = words(text).map(|found| fit(&found, word)).sum();
            weight * found
        })
        .sum()
}

/// The stretch of a note with the most of the words. Empty when only the
/// lines above the note itself have them.
fn snippet(body: &str, query: &[String]) -> String {
    let text: Vec<&str> = body.split_whitespace().collect();
    let has = |stretch: &[&str]| {
        let found: Vec<String> = stretch.iter().flat_map(|piece| words(piece)).collect();
        query
            .iter()
            .filter(|word| found.iter().any(|found| fit(found, word) > 0.0))
            .count()
    };
    let stretch = |at: usize| {
        let start = at.saturating_sub(LEAD);
        start..text.len().min(start + SNIPPET)
    };
    let best = (0..text.len())
        .rev()
        .filter(|&at| has(&text[at..=at]) > 0)
        .map(stretch)
        .max_by_key(|range| has(&text[range.clone()]));
    let Some(range) = best else {
        return String::new();
    };
    let before = if range.start > 0 { "… " } else { "" };
    let after = if range.end < text.len() { " …" } else { "" };
    format!("{before}{}{after}", text[range].join(" "))
}

/// A text's words, without capitals and accents.
fn words(text: &str) -> impl Iterator<Item = String> {
    text.split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|word| !word.is_empty())
        .map(|word| {
            let plain = word.nfd().filter(|c| !is_combining_mark(*c));
            plain.collect::<String>().to_lowercase()
        })
}

/// How well a word fits one that's searched for. From three letters on the
/// start of a word is enough, but the whole word counts double.
fn fit(found: &str, word: &str) -> f64 {
    if found == word {
        2.0
    } else if word.chars().count() >= 3 && found.starts_with(word) {
        1.0
    } else {
        0.0
    }
}
