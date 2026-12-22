use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher};

/// Case- and accent-insensitive substring search. Every word of the
/// query must appear; titles run to 200 characters, where a fuzzy
/// subsequence would match nearly all of them.
pub struct Searcher {
    matcher: Matcher,
    // Compiled pattern + the query it was compiled from. The TUI calls
    // `score()` once per candidate per keystroke with the same query, so
    // the pattern is rebuilt only when the query changes.
    cached: Option<(String, Pattern)>,
    // Reusable Utf32 conversion buffer to avoid allocating a Vec<char>
    // on every score() call.
    buf: Vec<char>,
}

impl Default for Searcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Searcher {
    pub fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            cached: None,
            buf: Vec::new(),
        }
    }

    pub fn score(&mut self, query: &str, haystack: &str) -> Option<u32> {
        if query.is_empty() {
            return Some(0);
        }
        let pattern = match &self.cached {
            Some((q, p)) if q == query => p,
            _ => {
                let p = Pattern::new(
                    query,
                    CaseMatching::Ignore,
                    Normalization::Smart,
                    AtomKind::Substring,
                );
                self.cached = Some((query.to_string(), p));
                // Safe: we just inserted Some.
                &self.cached.as_ref()?.1
            }
        };
        self.buf.clear();
        pattern.score(
            nucleo_matcher::Utf32Str::new(haystack, &mut self.buf),
            &mut self.matcher,
        )
    }

    pub fn matches(&mut self, query: &str, haystack: &str) -> bool {
        self.score(query, haystack).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::Searcher;

    #[test]
    fn every_word_must_appear_whole() {
        let title = "Look at the Authentication flow and fix the refresh logic";
        let mut s = Searcher::new();
        assert!(s.matches("auth", title));
        assert!(s.matches("refresh AUTH", title));
        assert!(!s.matches("redis", title), "letters in order aren't a hit");
        assert!(!s.matches("auth redis", title));
    }
}
