use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use rand::Rng;
use rand::seq::SliceRandom;
use walkdir::WalkDir;

use crate::config::{Config, SortMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Picture,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
}

const PICTURES: [&str; 15] = [
    "jpg", "jpeg", "png", "gif", "webp", "avif", "heic", "heif", "bmp", "tif", "tiff", "dng",
    "cr2", "nef", "arw",
];
const VIDEOS: [&str; 12] = [
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts",
];
const VIDEOS_EXTRA: [&str; 1] = ["3gp"];

fn kind_of(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if PICTURES.contains(&ext.as_str()) {
        Some(Kind::Picture)
    } else if VIDEOS.contains(&ext.as_str()) || VIDEOS_EXTRA.contains(&ext.as_str()) {
        Some(Kind::Video)
    } else {
        None
    }
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| n.starts_with('.'))
}

/// Find all pictures and videos under `cfg.media`. Hidden files and
/// directories are skipped; unreadable directories are logged and skipped.
pub fn scan(cfg: &Config) -> Vec<Item> {
    let mut walker = WalkDir::new(&cfg.media).follow_links(true);
    if !cfg.recursive {
        walker = walker.max_depth(1);
    }
    let mut items = Vec::new();
    let entries = walker
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_hidden(e.file_name()));
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                log::warn!("scan: skipping unreadable entry: {err}");
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(kind) = kind_of(entry.path()) {
            items.push(Item {
                path: entry.into_path(),
                kind,
            });
        }
    }
    items
}

/// Natural ordering: digit runs compare by numeric value, other text
/// case-insensitively (ties broken by the raw strings for a total order).
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(&c) = it.peek() {
                        if !c.is_ascii_digit() {
                            break;
                        }
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (na, nb) = (take(&mut ai), take(&mut bi));
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Arrange `items` for showing: shuffled when `cfg.shuffle`, else by `cfg.sort`.
pub fn order(mut items: Vec<Item>, cfg: &Config, rng: &mut impl Rng) -> Vec<Item> {
    if cfg.shuffle {
        items.shuffle(rng);
        return items;
    }
    match cfg.sort {
        SortMode::Name => {
            items.sort_by(|a, b| natural_cmp(&a.path.to_string_lossy(), &b.path.to_string_lossy()))
        }
        SortMode::Mtime => items.sort_by_cached_key(|i| {
            let m = std::fs::metadata(&i.path).and_then(|m| m.modified()).ok();
            (m, i.path.clone())
        }),
        SortMode::None => {}
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EncoderChoice;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use std::fs;
    use std::time::{Duration, SystemTime};

    /// Built directly (not via `Config::parse_from`) so these tests do not
    /// race the env-var mutations in config's tests.
    fn cfg(dir: &Path, extra: &[&str]) -> Config {
        let mut c = Config {
            media: dir.to_path_buf(),
            delay: Duration::from_secs(10),
            shuffle: false,
            recursive: true,
            sort: SortMode::Name,
            encoder: EncoderChoice::Auto,
            gpu: None,
            width: 1920,
            height: 1080,
            fps: 30,
            caption: None,
            port: 8080,
            hls_dir: PathBuf::from("/dev/shm/hls"),
            mute: false,
            password: None,
        };
        for pair in extra.chunks(2) {
            match (pair[0], pair[1]) {
                ("--recursive", v) => c.recursive = v == "1",
                ("--shuffle", v) => c.shuffle = v == "1",
                ("--sort", "name") => c.sort = SortMode::Name,
                ("--sort", "mtime") => c.sort = SortMode::Mtime,
                ("--sort", "none") => c.sort = SortMode::None,
                other => panic!("unsupported test flag {other:?}"),
            }
        }
        c
    }

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    fn names(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn items_named(list: &[&str]) -> Vec<Item> {
        list.iter()
            .map(|n| Item {
                path: PathBuf::from(n),
                kind: Kind::Picture,
            })
            .collect()
    }

    #[test]
    fn recursive_vs_flat() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("a.jpg"));
        touch(&d.path().join("sub/b.mp4"));
        let rec = scan(&cfg(d.path(), &["--recursive", "1"]));
        assert_eq!(rec.len(), 2);
        let flat = scan(&cfg(d.path(), &["--recursive", "0"]));
        assert_eq!(names(&flat), vec!["a.jpg"]);
    }

    #[test]
    fn kinds_and_case_insensitive_extensions() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("IMG.JPG"));
        touch(&d.path().join("clip.MP4"));
        touch(&d.path().join("old.3gp"));
        let mut items = scan(&cfg(d.path(), &[]));
        items.sort_by_key(|i| i.path.clone());
        let got: Vec<_> = items
            .iter()
            .map(|i| (i.path.file_name().unwrap().to_str().unwrap(), i.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("IMG.JPG", Kind::Picture),
                ("clip.MP4", Kind::Video),
                ("old.3gp", Kind::Video)
            ]
        );
    }

    #[test]
    fn ignores_text_and_hidden() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("notes.txt"));
        touch(&d.path().join(".hidden.jpg"));
        touch(&d.path().join(".secret/inner.jpg"));
        touch(&d.path().join("noext"));
        touch(&d.path().join("ok.png"));
        assert_eq!(names(&scan(&cfg(d.path(), &[]))), vec!["ok.png"]);
    }

    #[test]
    fn empty_and_missing_folder() {
        let d = tempfile::tempdir().unwrap();
        assert!(scan(&cfg(d.path(), &[])).is_empty());
        assert!(scan(&cfg(&d.path().join("nope"), &[])).is_empty());
    }

    #[test]
    fn name_sort_is_natural() {
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path(), &["--sort", "name"]);
        let out = order(
            items_named(&["img10.jpg", "img2.jpg", "Img1.jpg", "img02.jpg"]),
            &c,
            &mut StdRng::seed_from_u64(1),
        );
        assert_eq!(
            names(&out),
            vec!["Img1.jpg", "img02.jpg", "img2.jpg", "img10.jpg"]
        );
    }

    #[test]
    fn mtime_sort_oldest_first() {
        let d = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for (n, age) in [("new.jpg", 10u64), ("old.jpg", 1000), ("mid.jpg", 500)] {
            let p = d.path().join(n);
            touch(&p);
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(age)).unwrap();
        }
        let c = cfg(d.path(), &["--sort", "mtime"]);
        let out = order(scan(&c), &c, &mut StdRng::seed_from_u64(1));
        assert_eq!(names(&out), vec!["old.jpg", "mid.jpg", "new.jpg"]);
    }

    #[test]
    fn sort_none_keeps_input_order() {
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path(), &["--sort", "none"]);
        let input = ["z.jpg", "a.jpg", "m.jpg"];
        let out = order(items_named(&input), &c, &mut StdRng::seed_from_u64(1));
        assert_eq!(names(&out), input);
    }

    #[test]
    fn shuffle_is_a_seeded_permutation() {
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path(), &["--shuffle", "1", "--sort", "name"]);
        let input: Vec<String> = (0..50).map(|i| format!("{i:02}.jpg")).collect();
        let refs: Vec<&str> = input.iter().map(|s| s.as_str()).collect();
        let a = order(items_named(&refs), &c, &mut StdRng::seed_from_u64(7));
        let b = order(items_named(&refs), &c, &mut StdRng::seed_from_u64(7));
        assert_eq!(a, b);
        assert_ne!(names(&a), input);
        let mut sorted = names(&a);
        sorted.sort();
        assert_eq!(sorted, input);
    }

    #[test]
    fn natural_cmp_edge_cases() {
        use Ordering::*;
        // Leading zeros: same value, so the raw strings break the tie.
        assert_eq!(natural_cmp("img007", "img7"), Less);
        assert_eq!(natural_cmp("img007", "img8"), Less);
        assert_eq!(natural_cmp("img010", "img9"), Greater);
        assert_eq!(natural_cmp("img0", "img00"), Less);
        // Case-insensitive, raw tie-break keeps a total order.
        assert_eq!(natural_cmp("apple", "Banana"), Less);
        assert_eq!(natural_cmp("Apple", "apple"), Less);
        assert_eq!(natural_cmp("a", "a"), Equal);
        // Digit runs longer than any integer type.
        assert_eq!(
            natural_cmp("x99999999999999999999999", "x100000000000000000000000"),
            Less
        );
        assert_eq!(
            natural_cmp(
                "x123456789012345678901234567890b",
                "x123456789012345678901234567890a"
            ),
            Greater
        );
        // Prefixes sort first; digits before letters.
        assert_eq!(natural_cmp("a", "a1"), Less);
        assert_eq!(natural_cmp("1", "a"), Less);
    }
}
