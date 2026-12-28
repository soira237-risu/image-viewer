//! Natural ("human") ordering of file names: `img2.jpg` < `img10.jpg`, case-insensitive, like
//! Windows Explorer.

use std::cmp::Ordering;

#[derive(Debug, PartialEq, Eq)]
enum Chunk<'a> {
    Text(&'a str),
    Number(&'a str),
}

fn chunks(s: &str) -> impl Iterator<Item = Chunk<'_>> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let is_digit = first.is_ascii_digit();
        let end = rest.find(|c: char| c.is_ascii_digit() != is_digit).unwrap_or(rest.len());
        let (chunk, tail) = rest.split_at(end);
        rest = tail;
        Some(if is_digit { Chunk::Number(chunk) } else { Chunk::Text(chunk) })
    })
}

fn cmp_numbers(a: &str, b: &str) -> Ordering {
    let ta = a.trim_start_matches('0');
    let tb = b.trim_start_matches('0');
    // longer (without leading zeros) is larger; same length compares digit by digit;
    // equal values: fewer leading zeros first ("1" < "01")
    ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then_with(|| a.len().cmp(&b.len()))
}

fn cmp_text(a: &str, b: &str) -> Ordering {
    let la = a.chars().flat_map(char::to_lowercase);
    let lb = b.chars().flat_map(char::to_lowercase);
    la.cmp(lb)
}

/// Natural comparison. Equal-looking names that differ only in case are ordered by their raw
/// bytes, so the order is total and stable.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ca = chunks(a);
    let mut cb = chunks(b);
    loop {
        let ord = match (ca.next(), cb.next()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(Chunk::Number(x)), Some(Chunk::Number(y))) => cmp_numbers(x, y),
            (Some(Chunk::Text(x)), Some(Chunk::Text(y))) => cmp_text(x, y),
            // digits sort before letters, as in Explorer
            (Some(Chunk::Number(_)), Some(Chunk::Text(_))) => Ordering::Less,
            (Some(Chunk::Text(_)), Some(Chunk::Number(_))) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
}

/// A precomputed byte key whose lexicographic order is exactly [`natural_cmp`]'s order.
///
/// Sorting names with `sort_by_cached_key(|s| NaturalKey::new(s))` walks and lowercases each
/// name once instead of on every comparison, so the sort does `O(n log n)` byte comparisons of
/// pre-encoded keys rather than `O(n log n)` chunk walks and case folds.
///
/// Encoding (byte lexicographic order matches the chunk comparison):
/// - a number chunk is `TAG_NUMBER`, its trimmed length as big-endian `u64`, the trimmed ASCII
///   digits, then the original length as big-endian `u64` (arbitrary lengths, no overflow);
/// - a text chunk is `TAG_TEXT`, its lowercased UTF-8 bytes order-preservingly escaped (`0x00` →
///   `0x01 0x01`, `0x01` → `0x01 0x02`), then `0x00` (`0x00` is below every content byte);
/// - the sequence ends with `0x00` (below both token tags), followed by the raw string bytes as
///   the final case-sensitive tie-breaker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NaturalKey(Vec<u8>);

const TAG_NUMBER: u8 = 0x01;
const TAG_TEXT: u8 = 0x02;
const END: u8 = 0x00;

fn push_text_byte(out: &mut Vec<u8>, b: u8) {
    match b {
        0x00 => out.extend_from_slice(&[0x01, 0x01]),
        0x01 => out.extend_from_slice(&[0x01, 0x02]),
        _ => out.push(b),
    }
}

fn encode_number(digits: &str, out: &mut Vec<u8>) {
    let trimmed = digits.trim_start_matches('0');
    out.extend_from_slice(&(trimmed.len() as u64).to_be_bytes());
    out.extend_from_slice(trimmed.as_bytes());
    out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
}

impl NaturalKey {
    /// The sort key of `s`. Its byte order is [`natural_cmp`]'s order for all strings.
    pub fn new(s: &str) -> Self {
        let bytes = s.as_bytes();
        // tags, terminators and the raw tie-breaker are a few extra bytes per chunk; names have
        // only a handful of chunks, so this avoids almost every reallocation.
        let mut out = Vec::with_capacity(bytes.len() + 16);
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                out.push(TAG_NUMBER);
                encode_number(&s[start..i], &mut out);
            } else {
                let start = i;
                // ASCII digit bytes never occur inside a multi-byte UTF-8 sequence, so scanning
                // bytes finds the chunk boundary at a valid char boundary.
                while i < bytes.len() && !bytes[i].is_ascii_digit() {
                    i += 1;
                }
                out.push(TAG_TEXT);
                for ch in s[start..i].chars() {
                    if ch.is_ascii() {
                        push_text_byte(&mut out, (ch as u8).to_ascii_lowercase());
                    } else {
                        for lower in ch.to_lowercase() {
                            let mut buf = [0u8; 4];
                            for &b in lower.encode_utf8(&mut buf).as_bytes() {
                                push_text_byte(&mut out, b);
                            }
                        }
                    }
                }
                out.push(END);
            }
        }
        out.push(END);
        out.extend_from_slice(bytes);
        Self(out)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Ord for NaturalKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for NaturalKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<&str> for NaturalKey {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut v: Vec<&str>) -> Vec<&str> {
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    }

    #[test]
    fn numbers_compare_by_value() {
        assert_eq!(
            sorted(vec!["img10.jpg", "img2.jpg", "img1.jpg", "img100.jpg", "img20.jpg"]),
            vec!["img1.jpg", "img2.jpg", "img10.jpg", "img20.jpg", "img100.jpg"]
        );
    }

    #[test]
    fn case_insensitive_with_stable_ties() {
        assert_eq!(sorted(vec!["b.png", "A.png", "a.png", "C.png"]), vec!["A.png", "a.png", "b.png", "C.png"]);
    }

    #[test]
    fn leading_zeros_and_long_numbers() {
        assert_eq!(sorted(vec!["p010", "p9", "p01", "p1"]), vec!["p1", "p01", "p9", "p010"]);
        // longer than u64 must not overflow
        assert_eq!(natural_cmp("x123456789012345678901234567890", "x123456789012345678901234567891"), Ordering::Less);
    }

    #[test]
    fn chapter_style_names() {
        assert_eq!(
            sorted(vec!["ch 2 p 10.jpg", "ch 10 p 1.jpg", "ch 2 p 9.jpg", "ch 1.jpg"]),
            vec!["ch 1.jpg", "ch 2 p 9.jpg", "ch 2 p 10.jpg", "ch 10 p 1.jpg"]
        );
    }

    #[test]
    fn non_ascii_text_is_compared_case_insensitively() {
        assert_eq!(natural_cmp("Ärger", "ärger2"), Ordering::Less);
        assert_eq!(sorted(vec!["사진10", "사진2"]), vec!["사진2", "사진10"]);
    }

    fn assert_same_order(a: &str, b: &str) {
        assert_eq!(
            NaturalKey::new(a).cmp(&NaturalKey::new(b)),
            natural_cmp(a, b),
            "NaturalKey and natural_cmp disagree for {a:?} vs {b:?}"
        );
    }

    #[test]
    fn natural_key_matches_natural_cmp_on_adversarial_strings() {
        let long_a = format!("x{}", "1".repeat(200));
        let long_b = format!("x{}", "1".repeat(199) + "2");
        let long_c = format!("x{}", "1".repeat(201));
        let zeroed = format!("x{}", "0".repeat(180) + "1");
        let zeroed2 = format!("x{}", "0".repeat(181) + "1");
        let huge_a = format!("x{}", "9".repeat(70_000));
        let huge_b = format!("x{}1", "9".repeat(69_999));
        let huge_c = format!("x{}", "9".repeat(70_001));
        let control = "\0\x01\x02\x7f\0\x01";
        let cases: Vec<&str> = vec![
            "",
            "0",
            "00",
            "000",
            "1",
            "01",
            "001",
            "0001",
            "9",
            "10",
            "09",
            "010",
            "99",
            "100",
            "123456789012345678901234567890",
            "123456789012345678901234567891",
            &long_a,
            &long_b,
            &long_c,
            &zeroed,
            &zeroed2,
            &huge_a,
            &huge_b,
            &huge_c,
            "a",
            "A",
            "a1",
            "A1",
            "a01",
            "a001",
            "ab",
            "a b",
            "a/b",
            "a\\b",
            "/",
            "\0",
            "\0a",
            "a\0",
            "a\0b",
            "\x01",
            "\x02",
            "\x00\x01\x00",
            control,
            "a\x001",
            "a1\0",
            "p\x012",
            "p\x0120",
            "p\x022",
            "p\x0202",
            "Ärger",
            "ärger",
            "ärger2",
            "ÄRGER",
            "straße",
            "STRASSE",
            "İstanbul",
            "i\u{307}stanbul",
            "Istanbul",
            "ı",
            "사진10",
            "사진2",
            "日本語",
            "日本",
            "語",
            "😀",
            "😁",
            "ﬀ",
            "ff",
            "FF",
            "Ωmega",
            "ωmega",
            "Σ",
            "σ",
            "ς",
            "ch2/01.jpg",
            "ch10/01.jpg",
            "x\u{0}1",
            "x\u{0}01",
            "x1\u{0}",
            "x1",
        ];
        for a in &cases {
            for b in &cases {
                assert_same_order(a, b);
            }
        }
        let mut by_natural = cases.clone();
        by_natural.sort_by(|a, b| natural_cmp(a, b));
        let mut by_key = cases.clone();
        by_key.sort_by_cached_key(|s| NaturalKey::new(s));
        assert_eq!(by_key, by_natural, "sorting with keys must match natural_cmp");
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn random_string(rng: &mut Rng) -> String {
        const PIECES: &[&str] = &[
            "a", "A", "z", "Z", "m", "M", "0", "1", "2", "9", "\0", "\x01", "\x02", "\x7f", " ", "-", ".", "/", "\\",
            "Ä", "ä", "ß", "ẞ", "İ", "ı", "Σ", "σ", "ς", "사", "진", "日", "😀", "𝟘", "e\u{301}", "\u{0301}",
        ];
        let mut s = String::new();
        let tokens = rng.below(7);
        for _ in 0..tokens {
            if rng.below(2) == 0 {
                // a digit run, sometimes with leading zeros and often longer than u64
                let zeros = rng.below(6);
                for _ in 0..zeros {
                    s.push('0');
                }
                let len = 1 + rng.below(90);
                for _ in 0..len {
                    s.push((b'0' + rng.below(10) as u8) as char);
                }
            } else {
                for _ in 0..(1 + rng.below(5)) {
                    s.push_str(PIECES[rng.below(PIECES.len())]);
                }
            }
        }
        s
    }

    #[test]
    fn natural_key_matches_natural_cmp_on_random_adversarial_pairs() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        for _ in 0..30_000 {
            let a = random_string(&mut rng);
            let b = random_string(&mut rng);
            assert_same_order(&a, &b);
        }
        // sorting a larger mixed collection with keys must match the comparator exactly
        let mut names: Vec<String> = (0..2_000).map(|_| random_string(&mut rng)).collect();
        for i in 0..50 {
            names.push(names[i].clone());
        }
        let mut by_natural = names.clone();
        by_natural.sort_by(|a, b| natural_cmp(a, b));
        let mut by_key = names;
        by_key.sort_by_cached_key(|s| NaturalKey::new(s));
        assert_eq!(by_key, by_natural);
    }

    #[test]
    fn natural_key_does_not_overflow_on_numbers_longer_than_u16_lengths() {
        let a = format!("x{}", "1".repeat(70_000));
        let b = format!("x{}", "1".repeat(69_999) + "2");
        let c = format!("x{}", "1".repeat(70_001));
        assert_eq!(NaturalKey::new(&a).cmp(&NaturalKey::new(&b)), Ordering::Less);
        assert_eq!(NaturalKey::new(&b).cmp(&NaturalKey::new(&c)), Ordering::Less);
        assert_eq!(NaturalKey::new(&a).cmp(&NaturalKey::new(&c)), Ordering::Less);
    }
}
