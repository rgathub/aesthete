use crate::scanner::Item;

/// Expand caption codes: `%f` path, `%n` file name, `%u` 1-based position,
/// `%l` count, `%w`/`%h` source size (empty when unknown), `%%` literal.
/// Unknown codes are kept verbatim. Nothing is executed.
pub fn format_caption(
    fmt: &str,
    item: &Item,
    pos: usize,
    count: usize,
    size: Option<(u32, u32)>,
) -> String {
    let mut out = String::with_capacity(fmt.len() + 32);
    let mut chars = fmt.chars();
    // Single left-to-right pass: substituted values are appended to `out`
    // and never scanned again, so a `%` inside a path is not re-expanded.
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.clone().next() {
            Some('f') => out.push_str(&item.path.to_string_lossy()),
            Some('n') => {
                if let Some(n) = item.path.file_name() {
                    out.push_str(&n.to_string_lossy());
                }
            }
            Some('u') => out.push_str(&pos.to_string()),
            Some('l') => out.push_str(&count.to_string()),
            Some('w') => {
                if let Some((w, _)) = size {
                    out.push_str(&w.to_string());
                }
            }
            Some('h') => {
                if let Some((_, h)) = size {
                    out.push_str(&h.to_string());
                }
            }
            Some('%') => out.push('%'),
            // Unknown code or trailing '%': keep verbatim.
            Some(_) | None => {
                out.push('%');
                continue;
            }
        }
        chars.next();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::Kind;
    use std::path::PathBuf;

    fn item(p: &str) -> Item {
        Item {
            path: PathBuf::from(p),
            kind: Kind::Picture,
        }
    }

    #[test]
    fn position_count_and_name() {
        assert_eq!(
            format_caption("%u/%l %n", &item("/m/a.jpg"), 3, 12, None),
            "3/12 a.jpg"
        );
    }

    #[test]
    fn size_unknown_is_empty() {
        assert_eq!(format_caption("%w×%h", &item("/m/a.jpg"), 1, 1, None), "×");
    }

    #[test]
    fn size_known() {
        assert_eq!(
            format_caption("%wx%h", &item("/m/a.jpg"), 1, 1, Some((640, 480))),
            "640x480"
        );
    }

    #[test]
    fn path_code() {
        assert_eq!(
            format_caption("%f", &item("/m/sub/a.jpg"), 1, 1, None),
            "/m/sub/a.jpg"
        );
    }

    #[test]
    fn literal_percent() {
        assert_eq!(
            format_caption("100%%", &item("/m/a.jpg"), 1, 1, None),
            "100%"
        );
    }

    #[test]
    fn unknown_code_kept_verbatim() {
        assert_eq!(
            format_caption("%q %n", &item("/m/a.jpg"), 1, 1, None),
            "%q a.jpg"
        );
    }

    #[test]
    fn trailing_percent_kept() {
        assert_eq!(format_caption("50%", &item("/m/a.jpg"), 1, 1, None), "50%");
    }

    #[test]
    fn percent_in_path_is_not_re_expanded() {
        assert_eq!(
            format_caption("%f|%n", &item("/m/100%u%l.jpg"), 7, 9, None),
            "/m/100%u%l.jpg|100%u%l.jpg"
        );
    }

    #[test]
    fn non_ascii_text_passes_through() {
        assert_eq!(
            format_caption("é%n→", &item("/m/ü.jpg"), 1, 1, None),
            "éü.jpg→"
        );
    }

    #[test]
    fn name_of_path_without_file_name_is_empty() {
        assert_eq!(format_caption("[%n]", &item("/"), 1, 1, None), "[]");
    }
}
