//! The links in what the user pastes, drops or opens as a list file.

use super::*;
use crate::validation::{expand_batch_pattern, validate_url};

/// Largest list file that is read.
const MAX_LIST_BYTES: u64 = 8 * 1024 * 1024;

/// What can follow a link in a sentence without being part of it.
const PROSE_END: [char; 10] = ['.', ',', ';', ':', '!', '?', '\'', '’', '”', '»'];
/// What can follow a link that has a line to itself.
const LIST_END: [char; 2] = [',', ';'];

/// The http, https and ftp links in `text`, each once, in the order they appear. Brackets and
/// quotes inside a link stay in it, and so does a batch range (`file[001-010].zip`).
pub(super) fn extract_urls(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for line in text.lines() {
        for link in links_in_line(line.trim()) {
            if seen.insert(link) {
                links.push(link.to_string());
            }
        }
    }
    links
}

fn links_in_line(line: &str) -> Vec<&str> {
    let mut links = Vec::new();
    // An Internet Shortcut (.url) keeps its address on a `URL=` line.
    let whole = line.strip_prefix("URL=").unwrap_or(line);
    if link_start(whole) == Some(0) && !whole.contains(separates) {
        links.push(trim_end(whole, &LIST_END));
    } else {
        for word in line.split(separates) {
            links_in_word(word, &mut links);
        }
    }
    links.retain(|link| is_link(link));
    links
}

/// Whether `c` never stands in a link.
fn separates(c: char) -> bool {
    c.is_whitespace() || matches!(c, '<' | '>' | '"')
}

fn links_in_word<'a>(mut word: &'a str, links: &mut Vec<&'a str>) {
    while let Some(start) = link_start(word) {
        let link = &word[start..];
        // A link in brackets or quotes ends where they close.
        let end = match word[..start].chars().next_back() {
            Some('(') => unmatched(link, '(', ')'),
            Some('[') => unmatched(link, '[', ']'),
            Some('{') => unmatched(link, '{', '}'),
            Some('\'') => link.find('\''),
            _ => None,
        }
        .unwrap_or(link.len());
        links.push(trim_end(&link[..end], &PROSE_END));
        word = &link[end..];
    }
}

/// Where the first http, https or ftp address in `text` begins. A `blob:` address names data
/// inside the page that made it, which no download can reach.
fn link_start(text: &str) -> Option<usize> {
    text.match_indices("://").find_map(|(end, _)| {
        let before = &text[..end];
        let scheme = before
            .bytes()
            .rev()
            .take_while(u8::is_ascii_alphanumeric)
            .count();
        let start = end - scheme;
        let known = ["http", "https", "ftp"]
            .iter()
            .any(|known| before[start..].eq_ignore_ascii_case(known));
        (known && !before[..start].ends_with("blob:")).then_some(start)
    })
}

/// Where the first `close` in `text` stands that no `open` in it belongs to.
fn unmatched(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in text.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            if depth == 0 {
                return Some(at);
            }
            depth -= 1;
        }
    }
    None
}

/// `link` without the `trailing` characters and the closing brackets at its end that match no
/// opening one in it.
fn trim_end<'a>(mut link: &'a str, trailing: &[char]) -> &'a str {
    let mut unopened = [('(', ')'), ('[', ']'), ('{', '}')].map(|(open, close)| {
        let count = link.matches(close).count();
        (close, count.saturating_sub(link.matches(open).count()))
    });
    while let Some(last) = link.chars().next_back() {
        let bracket = unopened
            .iter_mut()
            .find(|(close, count)| *close == last && *count > 0);
        if let Some((_, count)) = bracket {
            *count -= 1;
        } else if !trailing.contains(&last) {
            break;
        }
        link = &link[..link.len() - last.len_utf8()];
    }
    link
}

/// Whether New download takes `link`: a valid address or one with a batch range, which can stand
/// in the host name too.
fn is_link(link: &str) -> bool {
    validate_url(link, false).is_ok() || !matches!(expand_batch_pattern(link), Ok(None))
}

/// The text of a list or shortcut file: UTF-8, or UTF-16 with a byte order mark. An ANSI file
/// keeps its links, which are ASCII, whatever its other characters turn into.
pub(super) fn read_list_file(path: &Path) -> Result<String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_LIST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LIST_BYTES {
        bail!(
            "{}",
            crate::i18n::ui(
                "Liste dosyası 8 MiB sınırını aşıyor.",
                "The list file exceeds the 8 MiB limit.",
            )
        );
    }
    Ok(match bytes.as_slice() {
        [0xff, 0xfe, text @ ..] => utf16(text, u16::from_le_bytes),
        [0xfe, 0xff, text @ ..] => utf16(text, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, text @ ..] => String::from_utf8_lossy(text).into_owned(),
        text => String::from_utf8_lossy(text).into_owned(),
    })
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}
