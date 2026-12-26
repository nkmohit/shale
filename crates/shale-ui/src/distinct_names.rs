//! Tells apart items that share a name, for text that is both painted and announced.

/// Returns one name per `(name, path)` item, in order, such that no two are equal ignoring case.
///
/// A name that nothing else uses is returned unchanged. Items that share a name get the shortest
/// trailing part of their parent path that tells them apart, such as "notes (work)". Items that a
/// path cannot tell apart, including those with an empty path, are numbered in order, such as
/// "Memory (1)" and "Memory (2)".
#[must_use]
pub(crate) fn distinct_names(items: &[(&str, &str)]) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    if items.len() == 1 {
        return vec![items[0].0.to_owned()];
    }
    let same = |a: &str, b: &str| {
        if a.is_ascii() && b.is_ascii() {
            a.eq_ignore_ascii_case(b)
        } else {
            a.to_lowercase() == b.to_lowercase()
        }
    };
    let lower_names: Vec<std::borrow::Cow<'_, str>> = items
        .iter()
        .map(|(name, _)| {
            if name.is_ascii() {
                std::borrow::Cow::Borrowed(*name)
            } else {
                std::borrow::Cow::Owned(name.to_lowercase())
            }
        })
        .collect();
    let parents: Vec<Vec<&str>> = items
        .iter()
        .map(|(name, path)| {
            // Windows roots use backslashes, whatever platform the tests run on.
            let mut parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
            // The last component usually repeats the name. A custom name keeps it.
            if parts.last().is_some_and(|last| same(last, name)) {
                parts.pop();
            }
            parts
        })
        .collect();
    let tail = |idx: usize, depth: usize| {
        let parts = &parents[idx];
        parts[parts.len().saturating_sub(depth)..].join("/")
    };

    let with_paths: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(idx, (name, _))| {
            let rivals: Vec<usize> = (0..items.len())
                .filter(|&other| other != idx && same(&lower_names[other], &lower_names[idx]))
                .collect();
            let max_depth = parents[idx].len();
            if rivals.is_empty() || max_depth == 0 {
                return (*name).to_owned();
            }
            let depth = (1..=max_depth)
                .find(|&depth| {
                    let my_tail = tail(idx, depth);
                    rivals
                        .iter()
                        .all(|&rival| !same(&tail(rival, depth), &my_tail))
                })
                .unwrap_or(max_depth);
            format!("{name} ({})", tail(idx, depth))
        })
        .collect();

    // Numbers skip names that are already in use, such as a server really called "Memory (2)".
    let lower_with_paths: Vec<String> = with_paths.iter().map(|name| name.to_lowercase()).collect();
    let mut taken: Vec<String> = lower_with_paths.clone();
    with_paths
        .into_iter()
        .enumerate()
        .map(|(idx, name)| {
            let my_lower = &lower_with_paths[idx];
            if lower_with_paths
                .iter()
                .filter(|other| *other == my_lower)
                .count()
                == 1
            {
                return name;
            }
            let mut number = 1;
            loop {
                let numbered = format!("{name} ({number})");
                let numbered_lower = numbered.to_lowercase();
                if !taken.contains(&numbered_lower) {
                    taken.push(numbered_lower);
                    return numbered;
                }
                number += 1;
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::distinct_names;

    #[test]
    fn equal_names_are_told_apart_by_the_shortest_parent_path_or_a_number() {
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: &[Case] = &[
            ("no items", &[], &[]),
            (
                "unique names stay short",
                &[("docs", "/home/a/docs"), ("notes", "/home/a/notes")],
                &["docs", "notes"],
            ),
            (
                "parent folder",
                &[
                    ("notes", "/home/a/work/notes"),
                    ("docs", "/home/a/docs"),
                    ("notes", "/home/a/personal/notes"),
                ],
                &["notes (work)", "docs", "notes (personal)"],
            ),
            (
                "equal parents need one more level, but only where they collide",
                &[
                    ("notes", "/clients/acme/work/notes"),
                    ("notes", "/clients/globex/work/notes"),
                    ("notes", "/clients/personal/notes"),
                ],
                &[
                    "notes (acme/work)",
                    "notes (globex/work)",
                    "notes (personal)",
                ],
            ),
            (
                "names and parents that differ only in case sound the same",
                &[("Notes", "/a/Work/Notes"), ("notes", "/b/work/notes")],
                &["Notes (a/Work)", "notes (b/work)"],
            ),
            (
                "Windows roots",
                &[
                    ("notes", r"\\?\C:\Users\a\work\notes"),
                    ("notes", r"\\?\C:\Users\a\personal\notes"),
                ],
                &["notes (work)", "notes (personal)"],
            ),
            (
                "one path ends with the other",
                &[("notes", "/work/notes"), ("notes", "/old/work/notes")],
                &["notes (work)", "notes (old/work)"],
            ),
            (
                "a custom name keeps the last component",
                &[("notes", "/a/2025"), ("notes", "/a/2026")],
                &["notes (2025)", "notes (2026)"],
            ),
            (
                "no path",
                &[("Memory", ""), ("github", ""), ("memory", "")],
                &["Memory (1)", "github", "memory (2)"],
            ),
            (
                "a number that is already a name is skipped",
                &[("Memory", ""), ("Memory (2)", ""), ("Memory", "")],
                &["Memory (1)", "Memory (2)", "Memory (3)"],
            ),
            (
                "a path suffix that is already a name is numbered",
                &[
                    ("notes", "/work/notes"),
                    ("notes", "/home/notes"),
                    ("notes (work)", "/x"),
                ],
                &["notes (work) (1)", "notes (home)", "notes (work) (2)"],
            ),
        ];
        for (case, items, expected) in cases {
            assert_eq!(distinct_names(items), *expected, "{case}");
        }
    }
}
