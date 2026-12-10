//! Pure rename rules ported from the Python app. They only build rename requests;
//! planning and execution happen in move_plan / move_ops.
use crate::{move_plan::RenameRequest, pattern_for, Pattern, Root, Track};
use std::{collections::HashSet, path::Path};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Strip accents from Latin letters (Beyoncé → Beyonce). Marks on other scripts
/// (for example Japanese dakuten) are kept, and the text is recomposed afterwards.
pub fn strip_diacritics(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut latin_base = false;
    for c in text.nfd() {
        if is_combining_mark(c) { if !latin_base { out.push(c); } continue; }
        latin_base = c.is_ascii_alphabetic();
        out.push(c);
    }
    out.nfc().collect()
}

pub fn collapse_spaces(text: &str) -> String { text.split_whitespace().collect::<Vec<_>>().join(" ") }

/// Python's normalize_filename_component: no accents, no filesystem-hostile characters.
pub fn normalize_component(text: &str) -> String {
    let cleaned: String = strip_diacritics(text.trim()).chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' | '\t') { ' ' } else { c }).collect();
    collapse_spaces(&cleaned)
}

/// Build a filename stem in the folder's layout. Empty parts are dropped; with no parts
/// at all, the old stem is kept.
pub fn build_stem(pattern: Pattern, disc: &str, artist: &str, title: &str, fallback: &str) -> String {
    let (d, a, t) = (normalize_component(disc), normalize_component(artist), normalize_component(title));
    let join = |parts: &[&str]| parts.iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join(" - ");
    let with_id = |body: String, open: &str, close: &str, dash: bool| {
        if d.is_empty() { body } else if body.is_empty() { format!("{open}{d}{close}") } else { format!("{body}{}{open}{d}{close}", if dash { " - " } else { " " }) }
    };
    let stem = match pattern {
        Pattern::DiscidArtistTitle | Pattern::FileMetadata => join(&[&d, &a, &t]),
        Pattern::DiscidTitleArtist => join(&[&d, &t, &a]),
        Pattern::ArtistTitle => join(&[&a, &t]),
        Pattern::TitleArtist => join(&[&t, &a]),
        Pattern::ArtistTitleDiscid => join(&[&a, &t, &d]),
        Pattern::TitleArtistDiscid => join(&[&t, &a, &d]),
        Pattern::ArtistTitleBracket => with_id(join(&[&a, &t]), "[", "]", false),
        Pattern::TitleArtistBracket => with_id(join(&[&t, &a]), "[", "]", false),
        Pattern::ArtistTitleParen => with_id(join(&[&a, &t]), "(", ")", false),
        Pattern::ArtistTitleDashParen => with_id(join(&[&a, &t]), "(", ")", true),
    };
    if stem.is_empty() { fallback.to_owned() } else { stem }
}

fn the_prefix(name: &str) -> Option<usize> {
    let starts = name.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("the"));
    starts.then(|| name[3..].chars().next()).flatten().filter(|c| c.is_whitespace()).map(|_| 3)
}
pub fn add_the(artist: &str) -> String {
    let name = artist.trim();
    if name.is_empty() || the_prefix(name).is_some() { name.into() } else { format!("The {name}") }
}
pub fn remove_the(artist: &str) -> String {
    let name = artist.trim();
    match the_prefix(name) { Some(n) => name[n..].trim().into(), None => name.into() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Scope { #[default] ArtistTitle, Artist, Title, Disc, All }
impl Scope {
    pub const ALL: [Scope; 5] = [Scope::ArtistTitle, Scope::Artist, Scope::Title, Scope::Disc, Scope::All];
    pub fn label(self) -> &'static str {
        match self { Self::ArtistTitle => "Artist + Title", Self::Artist => "Artist only", Self::Title => "Title only", Self::Disc => "Disc ID only", Self::All => "All fields (Disc + Artist + Title)" }
    }
    /// (disc, artist, title)
    pub fn fields(self) -> (bool, bool, bool) {
        match self { Self::ArtistTitle => (false, true, true), Self::Artist => (false, true, false), Self::Title => (false, false, true), Self::Disc => (true, false, false), Self::All => (true, true, true) }
    }
}

/// The Bulk Rename rule: find/replace (plain or regex) plus optional space normalizing.
#[derive(Clone, Debug, Default)]
pub struct BulkRule { pub find: String, pub replace: String, pub case_insensitive: bool, pub regex: bool, pub normalize_spaces: bool }

/// Python-style group references (\1) become Rust's ${1}; a literal $ stays literal.
fn python_replacement(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek().is_some_and(|d| d.is_ascii_digit()) => {
                let mut digits = String::new();
                while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) { digits.push(*d); chars.next(); }
                out.push_str(&format!("${{{digits}}}"));
            },
            '\\' if chars.peek() == Some(&'\\') => { chars.next(); out.push('\\'); },
            '$' => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out
}

impl BulkRule {
    pub fn compile(&self) -> Result<impl Fn(&str) -> String + use<>, String> {
        if self.find.is_empty() && !self.normalize_spaces { return Err("Nothing to do: Find is empty and Normalize spaces is off.".into()); }
        let pattern = if self.regex { self.find.clone() } else { regex::escape(&self.find) };
        let regex = if self.find.is_empty() { None } else {
            Some(regex::RegexBuilder::new(&pattern).case_insensitive(self.case_insensitive).build().map_err(|e| format!("Regex error: {e}"))?)
        };
        let replacement = if self.regex { python_replacement(&self.replace) } else { self.replace.replace('$', "$$") };
        let normalize = self.normalize_spaces;
        Ok(move |text: &str| {
            let out = match &regex { Some(regex) => regex.replace_all(text, replacement.as_str()).into_owned(), None => text.to_owned() };
            if normalize { collapse_spaces(&out) } else { out }
        })
    }
}

fn unique<'a>(tracks: &'a [Track]) -> impl Iterator<Item = &'a Track> {
    let mut seen = HashSet::new();
    tracks.iter().filter(move |t| seen.insert(t.path.clone()))
}
fn extension(path: &Path) -> String { path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default() }

/// Apply a field edit to each track and build renames in each folder's layout.
/// Returns the requests and how many tracks were unchanged.
pub fn field_requests(tracks: &[Track], roots: &[Root], edit: impl Fn(&Track) -> (String, String, String)) -> (Vec<RenameRequest>, usize) {
    let mut requests = Vec::new();
    let mut unchanged = 0;
    for track in unique(tracks) {
        let (d, a, t) = edit(track);
        let (d, a, t) = (d.trim().to_owned(), a.trim().to_owned(), t.trim().to_owned());
        if d == track.disc_id && a == track.artist && t == track.title { unchanged += 1; continue; }
        let pattern = pattern_for(roots, &track.path);
        let old_stem = track.path.file_stem().unwrap_or_default().to_string_lossy();
        let stem = build_stem(pattern, &d, &a, &t, &old_stem);
        requests.push(RenameRequest {
            path: track.path.clone(), new_name: format!("{stem}{}", extension(&track.path)), pair: true,
            expected: Some((normalize_component(&d), normalize_component(&a), normalize_component(&t))), pattern,
        });
    }
    (requests, unchanged)
}

/// Add text to the start of each filename; fields are re-read from the new name afterwards.
pub fn prefix_requests(tracks: &[Track], prefix: &str) -> (Vec<RenameRequest>, usize) {
    let mut requests = Vec::new();
    let mut unchanged = 0;
    for track in unique(tracks) {
        let stem = track.path.file_stem().unwrap_or_default().to_string_lossy();
        if prefix.is_empty() || stem.starts_with(prefix) { unchanged += 1; continue; }
        requests.push(RenameRequest { path: track.path.clone(), new_name: format!("{prefix}{stem}{}", extension(&track.path)), pair: true, expected: None, pattern: Pattern::default() });
    }
    (requests, unchanged)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn components_match_python_and_keep_non_latin_marks() {
        assert_eq!(normalize_component("  Beyoncé /  Blue Öyster: Cult "), "Beyonce Blue Oyster Cult");
        assert_eq!(normalize_component("가수"), "가수");
        assert_eq!(normalize_component("ガッチャ"), "ガッチャ");
    }
    #[test]
    fn stems_follow_each_layout() {
        assert_eq!(build_stem(Pattern::DiscidArtistTitle, "SC1", "Queen", "SOS", "x"), "SC1 - Queen - SOS");
        assert_eq!(build_stem(Pattern::DiscidArtistTitle, "", "Queen", "SOS", "x"), "Queen - SOS");
        assert_eq!(build_stem(Pattern::TitleArtistBracket, "SC1", "Queen", "SOS", "x"), "SOS - Queen [SC1]");
        assert_eq!(build_stem(Pattern::ArtistTitleDashParen, "SC1", "Queen", "SOS", "x"), "Queen - SOS - (SC1)");
        assert_eq!(build_stem(Pattern::ArtistTitle, "SC1", "Queen", "SOS", "x"), "Queen - SOS");
        assert_eq!(build_stem(Pattern::ArtistTitle, "", "", "", "old"), "old");
        for pattern in Pattern::ALL.into_iter().filter(|p| !matches!(p, Pattern::ArtistTitle | Pattern::TitleArtist | Pattern::FileMetadata)) {
            assert_eq!(crate::parse_filename(&build_stem(pattern, "D1", "Artist", "Title", ""), pattern), ("D1".into(), "Artist".into(), "Title".into()), "{}", pattern.label());
        }
    }
    #[test]
    fn the_rules() {
        assert_eq!(add_the("Beatles"), "The Beatles");
        assert_eq!(add_the("the Who"), "the Who");
        assert_eq!(add_the("Theory of a Deadman"), "The Theory of a Deadman");
        assert_eq!(remove_the("THE  Killers"), "Killers");
        assert_eq!(remove_the("Theory"), "Theory");
    }
    #[test]
    fn bulk_rules_plain_and_regex() {
        let rule = BulkRule { find: "feat.".into(), replace: "ft.".into(), case_insensitive: true, regex: false, normalize_spaces: true }.compile().unwrap();
        assert_eq!(rule("Song  (FEAT. Someone)"), "Song (ft. Someone)");
        let rule = BulkRule { find: r"^(\w+) (\w+)$".into(), replace: r"\2 \1".into(), case_insensitive: false, regex: true, normalize_spaces: false }.compile().unwrap();
        assert_eq!(rule("Hello World"), "World Hello");
        let rule = BulkRule { find: "a".into(), replace: "$1".into(), ..Default::default() }.compile().unwrap();
        assert_eq!(rule("cat"), "c$1t");
        assert!(BulkRule { find: "(".into(), regex: true, ..Default::default() }.compile().is_err());
    }
    #[test]
    fn requests_skip_unchanged_and_keep_extension() {
        let tracks = vec![Track::from_path("/s/D1 - Queen - SOS.CDG".into()), Track::from_path("/s/D2 - ABBA - Waterloo.zip".into())];
        let (requests, unchanged) = field_requests(&tracks, &[], |t| (t.disc_id.clone(), if t.artist == "Queen" { "Queen ".into() } else { add_the(&t.artist) }, t.title.clone()));
        assert_eq!(unchanged, 1);
        assert_eq!(requests[0].new_name, "D2 - The ABBA - Waterloo.zip");
        let (requests, unchanged) = prefix_requests(&tracks, "D1");
        assert_eq!((requests.len(), unchanged), (1, 1));
        assert_eq!(requests[0].new_name, "D1D2 - ABBA - Waterloo.zip");
    }
}
