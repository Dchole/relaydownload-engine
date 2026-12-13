//! Batch links: one address with a range in it stands for many, as in
//! `https://example.com/photos/img[001-120].jpg`.

/// The most links one pattern may stand for.
pub const MAX_BATCH: usize = 10_000;

/// The links a pattern stands for, in order. A range is `[FIRST-LAST]` of
/// numbers (`[1-20]`, or `[001-120]` to keep the zeros) or of single
/// letters (`[a-z]`), with an optional step (`[0-100:5]`); several ranges
/// give every combination. Text without a range is the one link it is.
/// Brackets that aren't a range (an IPv6 address, say) are left alone.
pub fn expand_batch(pattern: &str) -> Result<Vec<String>, String> {
    let pattern = pattern.trim();
    let mut parts: Vec<Vec<String>> = Vec::new();
    let mut text = String::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find(']').map(|c| open + c) else {
            break;
        };
        match range(&rest[open + 1..close])? {
            Some(values) => {
                text.push_str(&rest[..open]);
                parts.push(vec![std::mem::take(&mut text)]);
                parts.push(values);
            }
            None => text.push_str(&rest[..=close]),
        }
        rest = &rest[close + 1..];
    }
    text.push_str(rest);
    parts.push(vec![text]);

    let count = parts
        .iter()
        .try_fold(1usize, |n, p| n.checked_mul(p.len()))
        .filter(|n| *n <= MAX_BATCH)
        .ok_or_else(|| format!("That is more than {MAX_BATCH} links."))?;
    let mut links = Vec::with_capacity(count);
    let mut index = vec![0; parts.len()];
    loop {
        links.push(
            parts
                .iter()
                .zip(&index)
                .map(|(p, &i)| p[i].as_str())
                .collect(),
        );
        // Count up, the last range fastest.
        let mut k = parts.len();
        loop {
            if k == 0 {
                return Ok(links);
            }
            k -= 1;
            index[k] += 1;
            if index[k] < parts[k].len() {
                break;
            }
            index[k] = 0;
        }
    }
}

/// The values of `FIRST-LAST[:STEP]`, or `None` if it isn't a range.
fn range(inner: &str) -> Result<Option<Vec<String>>, String> {
    let (span, step) = match inner.split_once(':') {
        Some((span, step)) => match step.parse::<u64>() {
            Ok(s) if s > 0 => (span, s),
            Ok(_) => return Err(format!("A step of 0 in [{inner}] never ends.")),
            Err(_) => return Ok(None),
        },
        None => (inner, 1),
    };
    let Some((first, last)) = span.split_once('-') else {
        return Ok(None);
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(first) && digits(last) {
        let (a, b): (u64, u64) = match (first.parse(), last.parse()) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return Err(format!("The numbers in [{inner}] are too big.")),
        };
        let width = if first.starts_with('0') && first.len() > 1 {
            first.len()
        } else {
            0
        };
        let n = a.abs_diff(b) / step + 1;
        if n > MAX_BATCH as u64 {
            return Err(format!("That is more than {MAX_BATCH} links."));
        }
        let values = (0..n)
            .map(|i| if a <= b { a + i * step } else { a - i * step })
            .map(|v| format!("{v:0width$}"))
            .collect();
        return Ok(Some(values));
    }
    let letter = |s: &str| {
        let mut c = s.chars();
        c.next()
            .filter(|ch| ch.is_ascii_alphabetic() && c.next().is_none())
    };
    if let (Some(a), Some(b)) = (letter(first), letter(last)) {
        if a.is_ascii_lowercase() != b.is_ascii_lowercase() {
            return Ok(None);
        }
        let (a, b) = (a as u8, b as u8);
        let values = if a <= b {
            (a..=b)
                .step_by(step as usize)
                .map(|c| (c as char).to_string())
                .collect()
        } else {
            (b..=a)
                .rev()
                .step_by(step as usize)
                .map(|c| (c as char).to_string())
                .collect()
        };
        return Ok(Some(values));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_letters() {
        assert_eq!(
            expand_batch("https://x.org/img[08-11].jpg").unwrap(),
            [
                "https://x.org/img08.jpg",
                "https://x.org/img09.jpg",
                "https://x.org/img10.jpg",
                "https://x.org/img11.jpg"
            ]
        );
        assert_eq!(
            expand_batch("https://x.org/[a-b]/[1-2]").unwrap(),
            [
                "https://x.org/a/1",
                "https://x.org/a/2",
                "https://x.org/b/1",
                "https://x.org/b/2"
            ]
        );
        assert_eq!(
            expand_batch("https://x.org/p[0-10:5]").unwrap(),
            ["https://x.org/p0", "https://x.org/p5", "https://x.org/p10"]
        );
        assert_eq!(
            expand_batch("https://x.org/p[3-1]").unwrap(),
            ["https://x.org/p3", "https://x.org/p2", "https://x.org/p1"]
        );
    }

    #[test]
    fn not_ranges() {
        assert_eq!(
            expand_batch(" https://x.org/a.zip ").unwrap(),
            ["https://x.org/a.zip"]
        );
        assert_eq!(
            expand_batch("http://[::1]:8080/f[1-2]").unwrap(),
            ["http://[::1]:8080/f1", "http://[::1]:8080/f2"]
        );
        assert_eq!(
            expand_batch("https://x.org/[a-Z]").unwrap(),
            ["https://x.org/[a-Z]"]
        );
        assert_eq!(
            expand_batch("https://x.org/[1-2").unwrap(),
            ["https://x.org/[1-2"]
        );
        assert!(expand_batch("https://x.org/[1-100000]").is_err());
        assert!(expand_batch("https://x.org/[1-200]/[1-200]").is_err());
        assert!(expand_batch("https://x.org/[1-2:0]").is_err());
    }
}
