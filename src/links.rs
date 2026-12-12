//! Finding web links in message text and shortening them for display.
//!
//! A long link such as `https://example.com/a/very/long/path?with=params`
//! is shown as its first [`MAX_SHOWN`] characters followed by `…`; the whole
//! address is still what opens when it is clicked.

use std::ops::Range;

/// Characters of a link that are shown before the `…`.
pub const MAX_SHOWN: usize = 40;
const ELLIPSIS: &str = "…";

/// A link in the displayed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Where the (possibly shortened) link is in [`Linked::text`].
    pub range: Range<usize>,
    /// The address to open (always `http://` or `https://`).
    pub url: String,
}

/// One stretch of the original text and where it ended up in the display text.
#[derive(Debug, Clone)]
struct Span {
    orig: Range<usize>,
    disp: Range<usize>,
    /// Bytes of the original that are shown before the `…` (the whole span
    /// when it is not shortened).
    shown: usize,
    shortened: bool,
}

/// Message text with its links shortened.
#[derive(Debug, Clone)]
pub struct Linked {
    pub text: String,
    pub links: Vec<Link>,
    spans: Vec<Span>,
}

impl Linked {
    /// Position in the display text of byte `pos` of the original, for the
    /// start of a range (`end == false`) or its end.
    fn map(&self, pos: usize, end: bool) -> usize {
        let Some(span) = self
            .spans
            .iter()
            .find(|s| pos >= s.orig.start && (pos < s.orig.end || (end && pos == s.orig.end)))
        else {
            return self.text.len();
        };
        let offset = pos - span.orig.start;
        if !span.shortened {
            span.disp.start + offset
        } else if end {
            // Up to the cut it is the same text; past it, the range ends after the "…".
            if offset <= span.shown { span.disp.start + offset } else { span.disp.end }
        } else if offset < span.shown {
            span.disp.start + offset
        } else {
            // Starts in the hidden part: start at the "…".
            span.disp.start + span.shown
        }
    }

    /// Moves a range of the original text (e.g. a search match) onto the
    /// display text. A match inside a hidden part covers the `…`.
    pub fn map_range(&self, range: Range<usize>) -> Range<usize> {
        let start = self.map(range.start, false);
        let end = self.map(range.end, true).max(start);
        start..end
    }
}

/// Links in `text`, as byte ranges.
fn find(text: &str) -> Vec<Range<usize>> {
    let lower = text.to_ascii_lowercase();
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut from = 0;

    while from < text.len() {
        // Earliest of the three starts.
        let next = ["https://", "http://", "www."]
            .iter()
            .filter_map(|p| lower[from..].find(p).map(|i| (from + i, p.len())))
            .min_by_key(|&(i, _)| i);
        let Some((start, prefix_len)) = next else { break };

        // A link starts a word: not in the middle of "xwww.foo" or "ahttp://".
        let boundary = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let mut end = start
            + text[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '“' | '”'))
                .unwrap_or(text.len() - start);

        // Trailing punctuation belongs to the sentence, not the link.
        loop {
            let link = &text[start..end];
            let Some(last) = link.chars().next_back() else { break };
            let unbalanced = |open: char, close: char| {
                last == close && link.matches(close).count() > link.matches(open).count()
            };
            let trim = matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '»')
                || unbalanced('(', ')')
                || unbalanced('[', ']')
                || unbalanced('{', '}');
            if !trim {
                break;
            }
            end -= last.len_utf8();
        }

        let rest = &text[(start + prefix_len).min(end)..end];
        let valid = boundary
            && end > start + prefix_len
            && if prefix_len == 4 { rest.contains('.') } else { true };
        if valid {
            found.push(start..end);
            from = end;
        } else {
            from = start + prefix_len;
        }
    }
    found
}

/// Shortens the links of `text` for display.
pub fn linkify(text: &str) -> Linked {
    let mut out = String::with_capacity(text.len());
    let mut links = Vec::new();
    let mut spans = Vec::new();
    let mut last = 0;

    let plain = |from: usize, to: usize, out: &mut String, spans: &mut Vec<Span>| {
        if from < to {
            spans.push(Span {
                orig: from..to,
                disp: out.len()..out.len() + (to - from),
                shown: to - from,
                shortened: false,
            });
            out.push_str(&text[from..to]);
        }
    };

    for range in find(text) {
        plain(last, range.start, &mut out, &mut spans);
        let url = &text[range.clone()];

        let (shown, shortened) = match url.char_indices().nth(MAX_SHOWN) {
            Some((cut, _)) => (cut, true),
            None => (url.len(), false),
        };
        let start = out.len();
        out.push_str(&url[..shown]);
        if shortened {
            out.push_str(ELLIPSIS);
        }
        spans.push(Span { orig: range.clone(), disp: start..out.len(), shown, shortened });

        let address = if url[..url.len().min(4)].eq_ignore_ascii_case("www.") {
            format!("https://{url}")
        } else {
            url.to_string()
        };
        links.push(Link { range: start..out.len(), url: address });
        last = range.end;
    }
    plain(last, text.len(), &mut out, &mut spans);

    Linked { text: out, links, spans }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(text: &str) -> Vec<String> {
        linkify(text).links.into_iter().map(|l| l.url).collect()
    }

    #[test]
    fn finds_links() {
        assert_eq!(urls("see https://example.com/a?b=1 now"), vec!["https://example.com/a?b=1"]);
        assert_eq!(urls("http://a.org"), vec!["http://a.org"]);
        assert_eq!(urls("HTTPS://EXAMPLE.COM"), vec!["HTTPS://EXAMPLE.COM"]);
        assert_eq!(urls("go to www.example.com/x"), vec!["https://www.example.com/x"]);
        assert_eq!(urls("a https://x.io b http://y.io"), vec!["https://x.io", "http://y.io"]);
        assert_eq!(urls("line one\nhttps://x.io/path\nline three"), vec!["https://x.io/path"]);
    }

    #[test]
    fn leaves_other_text_alone() {
        assert!(urls("no links here").is_empty());
        assert!(urls("https:// alone").is_empty());
        assert!(urls("www. spaced").is_empty());
        assert!(urls("awww.example.com or xhttp://a.b").is_empty());
        assert!(urls("www.nodot").is_empty());
        assert_eq!(linkify("plain").text, "plain");
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_link() {
        assert_eq!(urls("Look: https://x.io/a."), vec!["https://x.io/a"]);
        assert_eq!(urls("(https://x.io/a)"), vec!["https://x.io/a"]);
        assert_eq!(urls("https://x.io/a, and https://y.io!"), vec!["https://x.io/a", "https://y.io"]);
        assert_eq!(urls("https://en.wikipedia.org/wiki/Rust_(language)"), vec!["https://en.wikipedia.org/wiki/Rust_(language)"]);
        assert_eq!(urls("\"https://x.io/a\""), vec!["https://x.io/a"]);
    }

    #[test]
    fn long_links_are_cut_but_keep_their_address() {
        let long = format!("https://example.com/{}", "a".repeat(100));
        let l = linkify(&format!("open {long} please"));
        assert_eq!(l.links.len(), 1);
        assert_eq!(l.links[0].url, long);
        let shown = &l.text[l.links[0].range.clone()];
        assert_eq!(shown.chars().count(), MAX_SHOWN + 1);
        assert!(shown.ends_with('…'));
        assert!(shown.starts_with("https://example.com/aaaa"));
        assert_eq!(l.text, format!("open {} please", shown));

        // Exactly at the limit: shown whole.
        let exact = format!("https://x.io/{}", "b".repeat(MAX_SHOWN - "https://x.io/".len()));
        let l = linkify(&exact);
        assert_eq!(l.text, exact);
    }

    #[test]
    fn multibyte_text_around_and_inside_links() {
        let url = format!("https://example.com/{}", "ž".repeat(60));
        let l = linkify(&format!("čšć {url} ž"));
        assert!(l.text.starts_with("čšć https://example.com/žž"));
        assert!(l.text.ends_with("… ž"));
        assert_eq!(l.links[0].url, url);
        assert!(l.text.is_char_boundary(l.links[0].range.start));
        assert!(l.text.is_char_boundary(l.links[0].range.end));
    }

    #[test]
    fn ranges_move_onto_the_display_text() {
        let long = format!("https://example.com/{}", "a".repeat(100));
        let text = format!("hello {long} world");
        let l = linkify(&text);

        // A match before the link is unchanged.
        let hello = 0..5;
        assert_eq!(l.map_range(hello.clone()), hello);

        // A match after the link moves left by the number of hidden bytes.
        let at = text.find("world").unwrap();
        let moved = l.map_range(at..at + 5);
        assert_eq!(&l.text[moved], "world");

        // A match inside the visible part of the link is found in place.
        let at = text.find("example").unwrap();
        let moved = l.map_range(at..at + 7);
        assert_eq!(&l.text[moved], "example");

        // A match inside the hidden part covers the "…".
        let at = text.rfind("aaaa").unwrap();
        let moved = l.map_range(at..at + 4);
        assert_eq!(&l.text[moved], "…");

        // A match spanning the cut ends after the "…".
        let at = text.find("com/").unwrap();
        let moved = l.map_range(at..at + 80);
        assert!(l.text[moved].ends_with('…'));
    }

    #[test]
    fn short_links_map_one_to_one() {
        let text = "x https://a.io/b y";
        let l = linkify(text);
        assert_eq!(l.text, text);
        let at = text.find("a.io").unwrap();
        assert_eq!(l.map_range(at..at + 4), at..at + 4);
        assert_eq!(l.links[0].range, 2..16);
    }
}
