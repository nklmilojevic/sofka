use std::cell::RefCell;

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_segmentation::UnicodeSegmentation;

pub struct Fuzzy {
    inner: RefCell<Inner>,
}

struct Inner {
    matcher: Matcher,
    needle: String,
    atom: Atom,
    haystack: Vec<char>,
    indices: Vec<u32>,
}

impl Inner {
    fn sync(&mut self, needle: &str) {
        if self.needle != needle {
            self.needle.clear();
            self.needle.push_str(needle);
            self.atom = atom(needle);
        }
    }
}

fn atom(needle: &str) -> Atom {
    Atom::new(
        needle,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    )
}

// The haystack in the form the matcher compares against.
//
// Deliberately not `Utf32Str::new`. An atom's needle is always built from
// grapheme clusters, one `char` per cluster, so `pre\u{0301}prod` becomes the
// seven chars `preprod`. `Utf32Str::new` collapses the haystack the same way,
// but when the result is pure ASCII it then returns the *original* bytes
// instead of the collapsed chars — leaving the two continuation bytes of the
// combining accent in the haystack as if they were characters. The needle no
// longer has them, so a name like that stops matching even itself. Collapsing
// here keeps both sides on one sequence; the ASCII fast path is unaffected,
// because a string with no accent to collapse takes the branch above.
fn utf32<'a>(text: &'a str, buf: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() {
        return Utf32Str::Ascii(text.as_bytes());
    }
    buf.clear();
    buf.extend(nucleo_matcher::chars::graphemes(text));
    Utf32Str::Unicode(&*buf)
}

impl Fuzzy {
    pub fn new() -> Self {
        Fuzzy {
            inner: RefCell::new(Inner {
                matcher: Matcher::new(Config::DEFAULT),
                needle: String::new(),
                atom: atom(""),
                haystack: Vec::new(),
                indices: Vec::new(),
            }),
        }
    }

    pub fn score(&self, haystack: &str, needle: &str) -> Option<i64> {
        let mut inner = self.inner.borrow_mut();
        inner.sync(needle);
        let Inner {
            matcher,
            atom,
            haystack: buf,
            ..
        } = &mut *inner;
        atom.score(utf32(haystack, buf), matcher).map(i64::from)
    }

    pub fn indices(&self, haystack: &str, needle: &str) -> Option<Vec<usize>> {
        let mut inner = self.inner.borrow_mut();
        inner.sync(needle);
        let Inner {
            matcher,
            atom,
            haystack: buf,
            indices,
            ..
        } = &mut *inner;
        indices.clear();
        atom.indices(utf32(haystack, buf), matcher, indices)?;
        indices.sort_unstable();
        indices.dedup();
        if haystack.is_ascii() {
            return Some(indices.iter().map(|&i| i as usize).collect());
        }

        // The matcher counts graphemes; the renderer counts chars. Include
        // every char in each matched grapheme so its style stays consistent.
        let mut matched = indices.iter().peekable();
        let mut positions = Vec::with_capacity(indices.len());
        let mut char_offset = 0;
        for (i, grapheme) in haystack.graphemes(true).enumerate() {
            if matched.peek().is_none() {
                break;
            }
            let end = char_offset + grapheme.chars().count();
            if matched.peek().is_some_and(|&&pos| pos as usize == i) {
                positions.extend(char_offset..end);
                matched.next();
            }
            char_offset = end;
        }
        Some(positions)
    }
}

impl Default for Fuzzy {
    fn default() -> Self {
        Fuzzy::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_subsequences_and_reports_their_positions() {
        let f = Fuzzy::new();
        assert!(f.score("kube-httpcache-0", "khc").is_some());
        assert!(f.score("kube-httpcache-0", "zzz").is_none());

        let idx = f.indices("kube-httpcache-0", "khc").unwrap();
        assert_eq!(idx.len(), 3);
        assert!(idx.is_sorted());
        let chars: Vec<char> = "kube-httpcache-0".chars().collect();
        for (pos, want) in idx.iter().zip("khc".chars()) {
            assert_eq!(chars[*pos].to_ascii_lowercase(), want);
        }
    }

    #[test]
    fn case_is_smart() {
        let f = Fuzzy::new();
        assert!(f.score("Kube-System", "kube").is_some());
        assert!(f.score("Kube-System", "Kube").is_some());
        assert!(f.score("kube-system", "Kube").is_none());
    }

    #[test]
    fn an_empty_needle_matches_everything() {
        let f = Fuzzy::new();
        assert!(f.score("anything", "").is_some());
        assert_eq!(f.indices("anything", "").unwrap(), Vec::<usize>::new());
    }

    #[test]
    fn positions_are_char_indices() {
        let f = Fuzzy::new();
        let idx = f.indices("héllo-world", "hw").unwrap();
        let chars: Vec<char> = "héllo-world".chars().collect();
        assert_eq!(chars[idx[0]], 'h');
        assert_eq!(chars[idx[1]], 'w');
    }

    #[test]
    fn non_ascii_multi_char_positions_are_strictly_ascending_and_complete() {
        let f = Fuzzy::new();
        let haystack = "pre\u{0301}prod-ca\u{0301}nary-日本語";
        let idx = f.indices(haystack, "pecn日").unwrap();
        assert!(idx.windows(2).all(|w| w[0] < w[1]), "{idx:?}");
        let chars: Vec<char> = haystack.chars().collect();
        let matched: String = idx.iter().map(|&i| chars[i]).collect();
        assert_eq!(matched, "pe\u{0301}cn日");
    }

    #[test]
    fn a_new_needle_replaces_the_cached_atom() {
        let f = Fuzzy::new();
        assert!(f.score("alpha", "alp").is_some());
        assert!(f.score("alpha", "zzz").is_none());
        assert!(f.score("alpha", "pha").is_some());
    }

    #[test]
    fn pattern_syntax_is_not_interpreted() {
        let f = Fuzzy::new();
        assert!(f.score("web-1", "^web").is_none());
        assert!(f.score("^web-1", "^web").is_some());
        assert!(f.score("web-1", "!web").is_none());
        assert!(f.score("default web-1", "t w").is_some());
        assert!(f.score("web-1", "web 1").is_none());
    }
}
