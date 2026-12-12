//! "Natural" name order for the list: runs of ASCII digits compare as numbers, letters
//! compare ignoring ASCII case, and everything else by Unicode scalar value.
//!
//! Written here instead of taken from a crate: it is small, and the exact rules (what a
//! digit is, how ties break) must be ours to document and test.
//!
//! The order is total and deterministic: names that are equal under the natural rules
//! (`a01` and `a1`, `Readme` and `README`) fall back to plain byte order, so a sort never
//! depends on the order the entries arrived in.

use std::cmp::Ordering;
use std::str::Chars;

/// Natural comparison, then byte order as the tie-break.
pub fn compare(a: &str, b: &str) -> Ordering {
    natural(a, b).then_with(|| a.cmp(b))
}

/// The natural part alone (may be `Equal` for different strings).
fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars(), b.chars());
    loop {
        let (cx, cy) = match (peek(&x), peek(&y)) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(cx), Some(cy)) => (cx, cy),
        };
        if cx.is_ascii_digit() && cy.is_ascii_digit() {
            let o = numbers(&mut x, &mut y);
            if o != Ordering::Equal {
                return o;
            }
            continue;
        }
        x.next();
        y.next();
        let o = cx.to_ascii_lowercase().cmp(&cy.to_ascii_lowercase());
        if o != Ordering::Equal {
            return o;
        }
    }
}

fn peek(c: &Chars<'_>) -> Option<char> {
    c.clone().next()
}

/// Consumes one digit run from each side and compares their values. Runs are compared
/// as digit strings (leading zeros dropped, then length, then digits), never parsed,
/// so a 300-digit run cannot overflow.
fn numbers(x: &mut Chars<'_>, y: &mut Chars<'_>) -> Ordering {
    let (dx, dy) = (digits(x), digits(y));
    let (sx, sy) = (dx.trim_start_matches('0'), dy.trim_start_matches('0'));
    sx.len().cmp(&sy.len()).then_with(|| sx.cmp(sy))
}

fn digits<'a>(c: &mut Chars<'a>) -> &'a str {
    let s = c.as_str();
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    // Digits are ASCII, so `n` bytes are `n` chars and a char boundary.
    *c = s[n..].chars();
    &s[..n]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        v.sort_by(|a, b| compare(a, b));
        v
    }

    #[test]
    fn digits_compare_as_numbers() {
        assert_eq!(
            sorted(&["img10.png", "img2.png", "img1.png", "img100.png"]),
            ["img1.png", "img2.png", "img10.png", "img100.png"]
        );
        assert_eq!(sorted(&["2", "10", "1"]), ["1", "2", "10"]);
        // Several runs.
        assert_eq!(
            sorted(&["v1.10.0", "v1.2.10", "v1.2.9"]),
            ["v1.2.9", "v1.2.10", "v1.10.0"]
        );
    }

    #[test]
    fn leading_zeros() {
        // Equal values: the tie-break (bytes) decides, and deterministically.
        assert_eq!(natural("a01", "a1"), Ordering::Equal);
        assert_eq!(compare("a01", "a1"), Ordering::Less);
        assert_eq!(
            sorted(&["a1", "a001", "a01", "a2"]),
            ["a001", "a01", "a1", "a2"]
        );
        assert_eq!(compare("0", "00"), Ordering::Less);
        assert_eq!(compare("x0010", "x9"), Ordering::Greater);
    }

    #[test]
    fn very_long_digit_runs_do_not_overflow() {
        let big = "9".repeat(400);
        let bigger = format!("1{}", "0".repeat(400));
        assert_eq!(compare(&big, &bigger), Ordering::Less);
        assert_eq!(
            compare(&format!("{big}a"), &format!("{big}b")),
            Ordering::Less
        );
        let padded = format!("{}{}", "0".repeat(1000), "5");
        assert_eq!(natural(&padded, "5"), Ordering::Equal);
        assert_eq!(compare("4", &padded), Ordering::Less);
        // u64::MAX + 1 still compares right.
        assert_eq!(
            compare("18446744073709551615", "18446744073709551616"),
            Ordering::Less
        );
    }

    #[test]
    fn ascii_case_is_ignored_then_breaks_ties() {
        assert_eq!(sorted(&["b", "A", "a", "B"]), ["A", "a", "B", "b"]);
        assert_eq!(
            sorted(&["README.md", "main.rs", "Cargo.toml"]),
            ["Cargo.toml", "main.rs", "README.md"]
        );
        assert_eq!(natural("Readme", "README"), Ordering::Equal);
        assert_eq!(compare("README", "Readme"), Ordering::Less);
    }

    #[test]
    fn japanese_and_other_scripts() {
        // Not a locale collation: kana and kanji by code point, digits still numeric.
        assert_eq!(
            sorted(&[
                "東京10.txt",
                "東京9.txt",
                "あいう",
                "アイウ",
                "大阪",
                "1.txt"
            ]),
            [
                "1.txt",
                "あいう",
                "アイウ",
                "大阪",
                "東京9.txt",
                "東京10.txt"
            ]
        );
        // Full-width digits are not ASCII digits: compared as characters.
        assert_eq!(compare("ファイル２", "ファイル１０"), Ordering::Greater);
        // Non-ASCII case is not folded (as the archive format itself, spec §6.4).
        assert_ne!(natural("É", "é"), Ordering::Equal);
    }

    #[test]
    fn prefixes_and_mixed_runs() {
        assert_eq!(compare("a", "a1"), Ordering::Less);
        assert_eq!(compare("a", "ab"), Ordering::Less);
        assert_eq!(compare("", "a"), Ordering::Less);
        // A digit run against a letter: as characters ('1' < 'a').
        assert_eq!(compare("a1", "ab"), Ordering::Less);
        assert_eq!(compare("1a", "a"), Ordering::Less);
        assert_eq!(compare("x.10", "x.9z"), Ordering::Greater);
    }

    #[test]
    fn total_order_on_a_mixed_set() {
        let names = [
            "a", "A", "a1", "a01", "a10", "a2", "B", "b", "_x", "東", "1", "01", "10", "Z9", "z10",
            "z09",
        ];
        for x in names {
            assert_eq!(compare(x, x), Ordering::Equal);
            for y in names {
                assert_eq!(compare(x, y), compare(y, x).reverse(), "{x} {y}");
                if x != y {
                    assert_ne!(compare(x, y), Ordering::Equal, "{x} {y}");
                }
                for z in names {
                    if compare(x, y).is_le() && compare(y, z).is_le() {
                        assert!(compare(x, z).is_le(), "{x} {y} {z}");
                    }
                }
            }
        }
    }
}
