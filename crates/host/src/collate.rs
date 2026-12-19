//! Name order as `Intl.Collator(undefined, { numeric: true, sensitivity: 'base' })` gives it,
//! closely enough for file names: case and accents ignored, runs of digits by their value.

use std::cmp::Ordering;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

fn folded(text: &str) -> Vec<char> {
    text.nfd().filter(|c| !is_combining_mark(*c)).flat_map(char::to_lowercase).collect()
}

/// Compares two names case- and accent-insensitively, numbers by value.
pub(crate) fn natural(a: &str, b: &str) -> Ordering {
    let a = folded(a);
    let b = folded(b);
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let start_a = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let start_b = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let digits_a: String = a[start_a..i].iter().collect();
            let digits_b: String = b[start_b..j].iter().collect();
            let na = digits_a.trim_start_matches('0');
            let nb = digits_b.trim_start_matches('0');
            let order = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if order != Ordering::Equal {
                return order;
            }
            continue;
        }
        let order = class(a[i]).cmp(&class(b[j])).then_with(|| a[i].cmp(&b[j]));
        if order != Ordering::Equal {
            return order;
        }
        i += 1;
        j += 1;
    }
    (a.len() - i).cmp(&(b.len() - j))
}

/// ICU puts punctuation and symbols before digits, digits before letters.
fn class(c: char) -> u8 {
    if c.is_alphabetic() {
        2
    } else if c.is_numeric() {
        1
    } else {
        0
    }
}

/// Case-insensitive, accent-insensitive comparison without numeric runs
/// (`Intl.Collator(undefined, { sensitivity: 'base' })`).
pub(crate) fn base(a: &str, b: &str) -> Ordering {
    let a = folded(a);
    let b = folded(b);
    for (x, y) in a.iter().zip(b.iter()) {
        let order = class(*x).cmp(&class(*y)).then_with(|| x.cmp(y));
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_numbers_by_value_and_ignores_case() {
        let mut names = vec!["file10", "File2", "file1", "a", "B", "_x", "élan", "eagle"];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(names, vec!["_x", "a", "B", "eagle", "élan", "file1", "File2", "file10"]);
        assert_eq!(natural("Readme", "README"), Ordering::Equal);
    }
}
