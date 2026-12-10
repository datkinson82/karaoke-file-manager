//! Possible-duplicate grouping ported from the Python app's Find Duplicates. Read-only.
use crate::Track;
use regex::Regex;
use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, LazyLock}};

const ARTIST_SIMILARITY: f64 = 0.88;
const TITLE_SIMILARITY: f64 = 0.88;

static PARENTHETICAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*[\(\[\{][^\)\]\}]*[\)\]\}]\s*").unwrap());
/// A version tag on a title: "(Live)", "[Acoustic Version]", "(Thin Red Men Remix)",
/// " - Live". Only these words count; other brackets ("(A Star Is Born)",
/// "(with Chris Stapleton)") are left alone.
static VERSION_TAG: LazyLock<Regex> = LazyLock::new(|| {
    let words = r"live|acoustic|unplugged|remix(?:ed)?|mix|club|dance|dub|extended|radio|edit|single|album|demo|instrumental|piano|orchestral|strings|duet|solo|remaster(?:ed)?|version|reprise|explicit|clean|mono|stereo|session|sessions|cover|tribute";
    Regex::new(&format!(r"(?i)\s*(?:[\(\[\{{][^\)\]\}}]*\b(?:{words})\b[^\)\]\}}]*[\)\]\}}]|\s-\s(?:[^-]*\b(?:{words})\b[^-]*)$)\s*")).unwrap()
});
static FEAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(feat\.?|ft\.?|featuring)\b").unwrap());

/// Lowercase, keep only ASCII letters/digits/spaces, collapse spaces (Python norm_text).
pub fn norm_text(text: &str) -> String {
    let kept: String = text.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == ' ').collect();
    crate::edits::collapse_spaces(&kept)
}
/// Remove (..), [..] and {..} qualifiers.
pub fn strip_parenthetical(text: &str) -> String { crate::edits::collapse_spaces(&PARENTHETICAL.replace_all(text, " ")) }
fn strip_feat(text: &str) -> String { crate::edits::collapse_spaces(&FEAT.replace_all(text, " ")) }
/// The artist and title exactly as written, minus version tags: two versions of
/// one song spelled the same way aren't something to fix.
fn without_versions(artist: &str, title: &str) -> String {
    format!("{}\u{0}{}", crate::edits::collapse_spaces(artist), crate::edits::collapse_spaces(&VERSION_TAG.replace_all(title, " ")))
}
fn display_norm(text: &str) -> String { crate::edits::collapse_spaces(&strip_parenthetical(text).to_lowercase()) }
fn has_punct(text: &str) -> bool { text.chars().any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == ' ')) }

/// difflib.SequenceMatcher(None, a, b).ratio() without junk heuristics (strings are short).
pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let total = a.len() + b.len();
    if total == 0 { return 1.0; }
    let mut matched = 0;
    let mut queue = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest_match(&a, &b, alo, ahi, blo, bhi);
        if k == 0 { continue; }
        matched += k;
        if alo < i && blo < j { queue.push((alo, i, blo, j)); }
        if i + k < ahi && j + k < bhi { queue.push((i + k, ahi, j + k, bhi)); }
    }
    2.0 * matched as f64 / total as f64
}
fn longest_match(a: &[char], b: &[char], alo: usize, ahi: usize, blo: usize, bhi: usize) -> (usize, usize, usize) {
    let mut best = (alo, blo, 0);
    let mut lengths = vec![0usize; bhi - blo + 1];
    for i in alo..ahi {
        let mut next = vec![0usize; bhi - blo + 1];
        for j in blo..bhi {
            if a[i] == b[j] {
                let k = lengths[j - blo] + 1;
                next[j - blo + 1] = k;
                if k > best.2 { best = (i + 1 - k, j + 1 - k, k); }
            }
        }
        lengths = next;
    }
    best
}
/// Cheap upper bounds (difflib's real_quick_ratio / quick_ratio) before the full ratio.
fn similar(a: &str, b: &str, threshold: f64) -> bool {
    let (la, lb) = (a.chars().count(), b.chars().count());
    if la + lb == 0 || 2.0 * la.min(lb) as f64 / ((la + lb) as f64) < threshold { return false; }
    let mut counts: HashMap<char, i32> = HashMap::new();
    for c in b.chars() { *counts.entry(c).or_default() += 1; }
    let mut common = 0;
    for c in a.chars() { if let Some(n) = counts.get_mut(&c) { if *n > 0 { *n -= 1; common += 1; } } }
    if 2.0 * common as f64 / ((la + lb) as f64) < threshold { return false; }
    similarity(a, b) >= threshold
}

#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub id: usize, pub paths: Vec<PathBuf>, pub needs_fix: bool, pub similar_artist: bool, pub similar_title: bool,
    /// Needs fixing only because of capitals ("Alice in Chains" / "Alice In Chains"),
    /// ignoring version tags.
    pub case_only: bool,
}

struct Item { artist: String, title: String, artist_n: String, title_n: String, artist_np: String, title_np: String, title_core: String, artist_no_the: String, artist_disp: String, title_disp: String }

struct Sets { parent: Vec<usize>, linked: Vec<bool>, fix: Vec<usize>, versionless: Vec<String> }
impl Sets {
    fn root(&mut self, mut x: usize) -> usize { while self.parent[x] != x { self.parent[x] = self.parent[self.parent[x]]; x = self.parent[x]; } x }
    fn join(&mut self, a: usize, b: usize, fix: bool) {
        self.linked[a] = true; self.linked[b] = true;
        let (ra, rb) = (self.root(a), self.root(b));
        if ra != rb { self.parent[ra] = rb; }
        // "Hello" and "Hello (Live)" are different versions, not a misspelling.
        if fix && self.versionless[a] != self.versionless[b] { self.fix.push(a); }
    }
    fn join_all(&mut self, members: &[usize], fix: bool) { for pair in members.windows(2) { self.join(pair[0], pair[1], fix); } }
}

fn buckets<K: std::hash::Hash + Eq>(items: &[Item], key: impl Fn(&Item) -> K) -> Vec<Vec<usize>> {
    let mut map: HashMap<K, Vec<usize>> = HashMap::new();
    for (i, item) in items.iter().enumerate() { map.entry(key(item)).or_default().push(i); }
    map.into_values().filter(|v| v.len() > 1).collect()
}
/// Within each bucket, connect every item of two distinct values that are similar enough.
/// Identical values are connected only through a similar partner, as in the Python pairs loop.
fn similar_values(sets: &mut Sets, items: &[Item], bucket: &[usize], value: impl Fn(&Item) -> &str, threshold: f64, exact_links: bool, cancel: &AtomicBool) {
    let mut by_value: HashMap<&str, Vec<usize>> = HashMap::new();
    for &i in bucket { by_value.entry(value(&items[i])).or_default().push(i); }
    let values: Vec<_> = by_value.iter().collect();
    for (n, (a, members_a)) in values.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) { return; }
        if exact_links { sets.join_all(members_a, false); }
        for (b, members_b) in &values[n + 1..] {
            if similar(a, b, threshold) { for &x in members_a.iter() { for &y in members_b.iter() { sets.join(x, y, true); } } }
        }
    }
}

pub fn find_duplicates(tracks: &[Track], cancel: &AtomicBool) -> Option<Vec<DuplicateGroup>> {
    let mut seen = HashSet::new();
    let tracks: Vec<&Track> = tracks.iter().filter(|t| seen.insert(t.path.clone()) && !norm_text(&t.title).is_empty()).collect();
    let items: Vec<Item> = tracks.iter().map(|t| Item {
        artist: t.artist.to_lowercase(), title: t.title.to_lowercase(),
        artist_n: norm_text(&t.artist), title_n: norm_text(&t.title),
        artist_np: norm_text(&strip_parenthetical(&t.artist)), title_np: norm_text(&strip_parenthetical(&t.title)),
        title_core: norm_text(&strip_parenthetical(&strip_feat(&t.title))),
        artist_no_the: { let n = norm_text(&strip_parenthetical(&t.artist)); n.strip_prefix("the ").unwrap_or(&n).trim().to_owned() },
        artist_disp: display_norm(&t.artist), title_disp: display_norm(&t.title),
    }).collect();
    let versionless = tracks.iter().map(|t| without_versions(&t.artist, &t.title)).collect();
    let mut sets = Sets { parent: (0..items.len()).collect(), linked: vec![false; items.len()], fix: Vec::new(), versionless };
    let distinct = |bucket: &[usize], key: &dyn Fn(&Item) -> String| bucket.iter().map(|&i| key(&items[i])).collect::<HashSet<_>>();

    // Exact after stripping parentheses; formatting differences need fixing.
    for bucket in buckets(&items, |i| (i.artist_np.clone(), i.title_np.clone())) {
        let fix = distinct(&bucket, &|i| format!("{}\u{0}{}", i.artist, i.title)).len() > 1;
        sets.join_all(&bucket, fix);
    }
    if cancel.load(Ordering::Relaxed) { return None; }
    // Similar titles by the same artist, similar artists for the same title.
    for bucket in buckets(&items, |i| i.artist_n.clone()) { similar_values(&mut sets, &items, &bucket, |i| &i.title_n, TITLE_SIMILARITY, false, cancel); }
    for bucket in buckets(&items, |i| i.title_n.clone()) { similar_values(&mut sets, &items, &bucket, |i| &i.artist_n, ARTIST_SIMILARITY, false, cancel); }
    if cancel.load(Ordering::Relaxed) { return None; }
    // Punctuation-only artist differences (AC/DC vs ACDC).
    for bucket in buckets(&items, |i| i.artist_np.clone()).into_iter().filter(|b| !items[b[0]].artist_np.is_empty()) {
        let variants = distinct(&bucket, &|i| i.artist_disp.clone());
        if variants.len() > 1 && variants.iter().any(|v| has_punct(v)) { sets.join_all(&bucket, true); }
    }
    // Punctuation-only title differences for the same song.
    for bucket in buckets(&items, |i| (i.artist_np.clone(), i.title_np.clone())) {
        let variants = distinct(&bucket, &|i| i.title_disp.clone());
        if variants.len() > 1 && variants.iter().any(|v| has_punct(v)) { sets.join_all(&bucket, true); }
    }
    // "The X" vs "X".
    for bucket in buckets(&items, |i| i.artist_no_the.clone()).into_iter().filter(|b| !items[b[0]].artist_no_the.is_empty()) {
        let variants = distinct(&bucket, &|i| i.artist_np.clone());
        if variants.len() > 1 && variants.iter().any(|v| v.starts_with("the ")) && variants.iter().any(|v| !v.starts_with("the ")) { sets.join_all(&bucket, true); }
    }
    // Featured-artist qualifiers in titles.
    for bucket in buckets(&items, |i| (i.artist_np.clone(), i.title_core.clone())) {
        if distinct(&bucket, &|i| format!("{}\u{0}{}", i.artist, i.title)).len() > 1 { sets.join_all(&bucket, true); }
    }
    if cancel.load(Ordering::Relaxed) { return None; }
    // Ignoring parenthetical qualifiers on either field.
    for bucket in buckets(&items, |i| i.artist_np.clone()) { similar_values(&mut sets, &items, &bucket, |i| &i.title_np, TITLE_SIMILARITY, true, cancel); }
    for bucket in buckets(&items, |i| i.title_np.clone()) { similar_values(&mut sets, &items, &bucket, |i| &i.artist_np, ARTIST_SIMILARITY, true, cancel); }
    if cancel.load(Ordering::Relaxed) { return None; }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..items.len() { if sets.linked[i] { let root = sets.root(i); components.entry(root).or_default().push(i); } }
    let fix_roots: HashSet<usize> = sets.fix.clone().into_iter().map(|i| sets.root(i)).collect();
    let mut groups: Vec<(bool, Vec<usize>)> = components.into_iter().filter(|(_, m)| m.len() > 1).map(|(root, m)| (fix_roots.contains(&root), m)).collect();
    for (_, members) in &mut groups {
        members.sort_by_cached_key(|&i| (tracks[i].artist.to_lowercase(), tracks[i].title.to_lowercase(), tracks[i].disc_id.to_lowercase()));
    }
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| tracks[a.1[0]].path.cmp(&tracks[b.1[0]].path)));
    Some(groups.into_iter().enumerate().map(|(n, (needs_fix, members))| DuplicateGroup {
        id: n + 1, needs_fix,
        similar_artist: members.iter().map(|&i| &items[i].artist_n).collect::<HashSet<_>>().len() > 1,
        similar_title: members.iter().map(|&i| &items[i].title_n).collect::<HashSet<_>>().len() > 1,
        case_only: needs_fix && members.iter().map(|&i| sets.versionless[i].to_lowercase()).collect::<HashSet<_>>().len() == 1,
        paths: members.iter().map(|&i| tracks[i].path.clone()).collect(),
    }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(n: usize, artist: &str, title: &str) -> Track { let mut t = Track::from_path(format!("/s/{n}.zip").into()); t.artist = artist.into(); t.title = title.into(); t }
    fn grouped(tracks: &[Track]) -> Vec<DuplicateGroup> { find_duplicates(tracks, &AtomicBool::new(false)).unwrap() }
    #[test]
    fn ratio_matches_difflib() {
        assert!((similarity("abcd", "bcde") - 0.75).abs() < 1e-9);
        assert!((similarity("bohemian rhapsody", "bohemian rapsody") - 32.0 / 33.0).abs() < 1e-9);
        assert_eq!(similarity("", ""), 1.0);
    }
    #[test]
    fn finds_the_python_cases() {
        let tracks = vec![
            track(1, "Queen", "Bohemian Rhapsody"), track(2, "QUEEN", "Bohemian Rapsody"),
            track(3, "The Killers", "Mr. Brightside"), track(4, "Killers", "Mr Brightside"),
            track(5, "AC/DC", "Thunderstruck"), track(6, "ACDC", "Thunderstruck"),
            track(7, "Lady Gaga", "Shallow (A Star Is Born)"), track(8, "Lady Gaga", "Shallow"),
            track(9, "ABBA", "SOS"), track(10, "ABBA", "SOS"),
            track(11, "ABBA", "Waterloo"), track(12, "", ""),
        ];
        let groups = grouped(&tracks);
        let find = |n: usize| groups.iter().find(|g| g.paths.contains(&PathBuf::from(format!("/s/{n}.zip"))));
        for (a, b) in [(1, 2), (3, 4), (5, 6), (7, 8), (9, 10)] { assert_eq!(find(a).unwrap().id, find(b).unwrap().id, "{a} {b}"); }
        assert!(find(11).is_none() && find(12).is_none());
        assert!(!find(9).unwrap().needs_fix, "identical copies are exact duplicates");
        assert!(find(1).unwrap().needs_fix && find(1).unwrap().similar_title);
        assert!(find(3).unwrap().similar_artist && find(5).unwrap().needs_fix);
        assert!(!find(5).unwrap().case_only, "AC/DC vs ACDC is punctuation");
        assert!(!find(1).unwrap().case_only, "a misspelling");
        assert!(!find(3).unwrap().case_only, "'The'");
    }
    #[test]
    fn version_tags_group_but_dont_need_fixing() {
        let tracks = vec![
            track(1, "Adele", "Hello"), track(2, "Adele", "Hello (Live)"), track(3, "Adele", "Hello [Acoustic Version]"),
            track(4, "Adele", "Hello (Thin Red Men Remix)"),
            track(6, "Aerosmith", "Walk This Way"), track(7, "Aerosmith", "Walk This Way (Duet)"),
            // A version tag plus a different spelling still needs fixing.
            track(8, "Queen", "Bohemian Rhapsody"), track(9, "Queen", "bohemian rhapsody (Live)"),
            // Brackets that aren't a version still need fixing.
            track(10, "Lady Gaga", "Shallow"), track(11, "Lady Gaga", "Shallow (A Star Is Born)"),
        ];
        let groups = grouped(&tracks);
        let find = |n: usize| groups.iter().find(|g| g.paths.contains(&PathBuf::from(format!("/s/{n}.zip")))).unwrap();
        assert_eq!(find(1).paths.len(), 4, "all versions are still shown together");
        assert!(!find(1).needs_fix && !find(6).needs_fix);
        assert!(find(8).needs_fix && find(10).needs_fix);
        assert!(find(8).case_only, "capitals and a version tag");
        assert!(!find(10).case_only, "a bracket that isn't a version");
        assert_eq!(without_versions("A", "Hello - Unplugged"), without_versions("A", "Hello"));
        assert_eq!(without_versions("A", "Live Forever"), "A\u{0}Live Forever", "a word in the title itself isn't a tag");
    }
}
