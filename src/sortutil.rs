//! Pure ordering helpers for the details view's column sorting.
//!
//! Kept free of GTK types so the comparators can be unit-tested
//! directly. The GTK side (main.rs) wraps these in GtkCustomSorters;
//! the column view's own sorter machinery handles direction, so
//! everything here compares ascending only.

use std::cmp::Ordering;

/// The sortable columns of the details view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Modified,
    Type,
}

impl SortKey {
    /// Stable string form used in the view-state file.
    pub fn as_str(&self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Size => "size",
            SortKey::Modified => "modified",
            SortKey::Type => "type",
        }
    }

    pub fn from_str(s: &str) -> Option<SortKey> {
        match s {
            "name" => Some(SortKey::Name),
            "size" => Some(SortKey::Size),
            "modified" => Some(SortKey::Modified),
            "type" => Some(SortKey::Type),
            _ => None,
        }
    }
}

/// Natural ordering: case-insensitive, with runs of ASCII digits
/// compared by numeric value, so `file2` sorts before `file10`.
/// Strings that differ only by case or by leading zeros in a number
/// fall back to a plain compare of the originals, keeping the order
/// total and deterministic.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let av: Vec<char> = a.chars().flat_map(|c| c.to_lowercase()).collect();
    let bv: Vec<char> = b.chars().flat_map(|c| c.to_lowercase()).collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < av.len() && j < bv.len() {
        let (x, y) = (av[i], bv[j]);
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let run_a = digit_run(&av, i);
            let run_b = digit_run(&bv, j);
            let na = run_a.trim_start_matches('0');
            let nb = run_b.trim_start_matches('0');
            // A longer zero-stripped run is the larger number; equal
            // lengths compare lexically (digits sort by value).
            let ord = na
                .len()
                .cmp(&nb.len())
                .then_with(|| na.cmp(nb));
            if ord != Ordering::Equal {
                return ord;
            }
            i += run_a.chars().count();
            j += run_b.chars().count();
            continue;
        }
        match x.cmp(&y) {
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
            ord => return ord,
        }
    }
    // Whoever has nothing left is the prefix, and sorts first.
    match (av.len() - i).cmp(&(bv.len() - j)) {
        Ordering::Equal => a.cmp(b),
        ord => ord,
    }
}

/// The maximal run of ASCII digits starting at `start`, as a string.
fn digit_run(chars: &[char], start: usize) -> String {
    let mut s = String::new();
    for c in &chars[start..] {
        if c.is_ascii_digit() {
            s.push(*c);
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut v: Vec<&str>) -> Vec<&str> {
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    }

    #[test]
    fn numbers_sort_by_value_not_lexically() {
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("file10", "file2"), Ordering::Greater);
        assert_eq!(
            sorted(vec!["file10", "file2", "file1", "file20", "file3"]),
            vec!["file1", "file2", "file3", "file10", "file20"]
        );
    }

    #[test]
    fn case_is_folded() {
        assert_eq!(natural_cmp("apple", "Banana"), Ordering::Less);
        assert_eq!(natural_cmp("FILE2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("Report.PDF", "report.pdf"), Ordering::Less);
        // Case-only differences still order deterministically.
        assert_ne!(natural_cmp("a", "A"), Ordering::Equal);
        assert_eq!(natural_cmp("same", "same"), Ordering::Equal);
    }

    #[test]
    fn embedded_numbers_and_prefixes() {
        assert_eq!(natural_cmp("x9y", "x10y"), Ordering::Less);
        assert_eq!(natural_cmp("img_009", "img_10"), Ordering::Less);
        assert_eq!(natural_cmp("abc", "abcd"), Ordering::Less);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
        assert_eq!(natural_cmp("", ""), Ordering::Equal);
        // Equal numeric value with different zero padding: the plain
        // fallback keeps it deterministic ("a01" < "a1").
        assert_eq!(natural_cmp("a01", "a1"), Ordering::Less);
        assert_eq!(natural_cmp("a1", "a01"), Ordering::Greater);
    }

    #[test]
    fn descending_is_the_exact_reverse() {
        let asc = sorted(vec!["file10", "File2", "file1", "apple", "Banana"]);
        let mut desc = asc.clone();
        desc.sort_by(|a, b| natural_cmp(a, b).reverse());
        let mut reversed = asc.clone();
        reversed.reverse();
        assert_eq!(desc, reversed);
    }

    #[test]
    fn numeric_fields_compare_by_value() {
        // The size/modified comparators are plain i64 compares; pin
        // the semantics the GTK sorters rely on (unknown = 0/-2
        // sorts before any real value).
        let mut sizes = vec![2048i64, -2, 0, 1_000_000, 37];
        sizes.sort();
        assert_eq!(sizes, vec![-2, 0, 37, 2048, 1_000_000]);
        let mut times = vec![1_700_000_000i64, 0, 1_600_000_000, 42];
        times.sort();
        assert_eq!(times, vec![0, 42, 1_600_000_000, 1_700_000_000]);
    }

    #[test]
    fn sort_key_strings_round_trip() {
        for key in [SortKey::Name, SortKey::Size, SortKey::Modified, SortKey::Type] {
            assert_eq!(SortKey::from_str(key.as_str()), Some(key));
        }
        assert_eq!(SortKey::from_str("bogus"), None);
    }
}
