/// Ripgrep-style glob overrides, shared by indexed filtering and full walks.
use std::path::Path;

use anyhow::Result;
use tgrep_core::walker::{Override, OverrideBuilder};

/// How the glob overrides treat one file. As in ripgrep, a glob decision takes
/// precedence over every other filter, including `-t`/`-T`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobDecision {
    /// A positive glob matched the file.
    Include,
    /// A negated glob matched the file or one of its directories, or positive
    /// globs exist and none matched the file.
    Exclude,
    /// No glob applies, so later filters decide.
    Unmatched,
}

pub struct GlobFilter {
    overrides: Override,
    globs: Vec<(String, bool)>,
}

impl Default for GlobFilter {
    fn default() -> Self {
        Self {
            overrides: Override::empty(),
            globs: Vec::new(),
        }
    }
}

impl GlobFilter {
    /// Compile `-g/--glob` and `--iglob` patterns into a reusable filter.
    ///
    /// Patterns prefixed with `!` become exclusions; others become inclusions.
    /// `case_insensitive` applies to `globs` only — `iglobs` are always
    /// case-insensitive. Returns an error if any pattern fails to compile.
    pub fn new(globs: &[String], iglobs: &[String], case_insensitive: bool) -> Result<Self> {
        let mut filter = Self {
            globs: globs
                .iter()
                .map(|glob| (glob.replace('\\', "/"), case_insensitive))
                .chain(iglobs.iter().map(|glob| (glob.replace('\\', "/"), true)))
                .collect(),
            ..Default::default()
        };
        filter.overrides = filter.walk_overrides(Path::new(""))?;
        Ok(filter)
    }

    pub fn walk_overrides(&self, root: &Path) -> Result<Override> {
        let mut builder = OverrideBuilder::new(root);
        for (glob, case_insensitive) in &self.globs {
            builder.case_insensitive(*case_insensitive)?.add(glob)?;
        }
        Ok(builder.build()?)
    }

    /// Returns true if the glob list is empty (no filtering needed).
    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    /// Whether any positive (non-`!`) glob was given. Such a glob makes the
    /// globs decide every file, so `-t`/`-T` no longer apply.
    pub fn has_includes(&self) -> bool {
        self.overrides.num_whitelists() > 0
    }

    /// Check if a path passes this glob filter.
    #[cfg(test)]
    pub fn matches(&self, path: &str) -> bool {
        self.decide(path) != GlobDecision::Exclude
    }

    /// Classify a file path against the globs.
    pub fn decide(&self, path: &str) -> GlobDecision {
        if self.is_empty() {
            return GlobDecision::Unmatched;
        }
        // Index paths use `/`; only Windows paths also use `\` as a separator.
        let normalized;
        let path = if cfg!(windows) && path.contains('\\') {
            normalized = path.replace('\\', "/");
            &*normalized
        } else {
            path
        };
        // A directory exclusion prunes its whole subtree in a filesystem walk.
        for (end, _) in path.match_indices('/') {
            if self.overrides.matched(&path[..end], true).is_ignore() {
                return GlobDecision::Exclude;
            }
        }
        let matched = self.overrides.matched(path, false);
        if matched.is_whitelist() {
            GlobDecision::Include
        } else if matched.is_ignore() {
            GlobDecision::Exclude
        } else {
            GlobDecision::Unmatched
        }
    }
}

/// Matches nothing below the search root. As with any other positive glob, the
/// files that it does not match are excluded.
const NO_FILE: &str = "/..";

/// Rewrite globs for paths relative to the search root.
///
/// ripgrep matches a glob against the path that it prints: `-g 'src/*.rs'`
/// selects `src/a.rs` in a search of `src`. Walks, indexes and servers filter
/// paths relative to the search root, where the same glob is `/*.rs`. `names`
/// are the directory names that lead to the search root, here `src`.
pub fn below(names: &[String], globs: &[String], case_insensitive: bool) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(globs.to_vec());
    }
    // Report an invalid glob as it was typed.
    GlobFilter::new(globs, &[], case_insensitive)?;
    let mut rewritten = Vec::new();
    for glob in globs {
        // The parser ignores trailing blanks.
        let glob = glob.replace('\\', "/");
        let glob = glob.trim_end();
        let (negation, pattern) = match glob.strip_prefix('!') {
            Some(pattern) => ("!", pattern),
            None => ("", glob),
        };
        // A final `/` restricts the glob to directories.
        let (pattern, directory) = match pattern.strip_suffix('/') {
            Some(pattern) => (pattern, "/"),
            None => (pattern, ""),
        };
        // Without another `/`, a glob matches a name at any depth.
        if !pattern.contains('/') || glob.starts_with('#') {
            rewritten.push(glob.to_string());
            continue;
        }
        let before = rewritten.len();
        for pattern in expand_alternates(pattern.strip_prefix('/').unwrap_or(pattern)) {
            for rest in after_names(names, &pattern, case_insensitive)? {
                rewritten.push(format!("{negation}/{rest}{directory}"));
            }
        }
        if rewritten.len() == before && negation.is_empty() {
            rewritten.push(NO_FILE.to_string());
        }
    }
    Ok(rewritten)
}

/// What is left of `pattern` to match below the directories in `names`. A `**`
/// can match any number of them, which leaves more than one possibility.
fn after_names(names: &[String], pattern: &str, case_insensitive: bool) -> Result<Vec<String>> {
    let parts: Vec<&str> = pattern.split('/').collect();
    let mut positions = std::collections::BTreeSet::from([0]);
    for name in names {
        let mut next = std::collections::BTreeSet::new();
        for mut at in positions {
            while parts.get(at) == Some(&"**") {
                next.insert(at);
                at += 1;
            }
            if let Some(part) = parts.get(at)
                && globset::GlobBuilder::new(part)
                    .literal_separator(true)
                    .case_insensitive(case_insensitive)
                    .build()?
                    .compile_matcher()
                    .is_match(name)
            {
                next.insert(at + 1);
            }
        }
        positions = next;
    }
    Ok(positions
        .into_iter()
        .filter(|&at| at < parts.len())
        .map(|at| parts[at..].join("/"))
        .collect())
}

/// Expand the alternates that contain a `/`: `{a/b,c}/d` is `a/b/d` or `c/d`.
fn expand_alternates(pattern: &str) -> Vec<String> {
    let (mut depth, mut commas, mut has_slash, mut class) = (0, Vec::new(), false, None);
    for (at, c) in pattern.char_indices() {
        match c {
            // A `]` that comes first belongs to the class.
            ']' if class.is_some_and(|start| !matches!(&pattern[start..at], "[" | "[!" | "[^")) => {
                class = None;
            }
            _ if class.is_some() => {}
            '[' => class = Some(at),
            '{' => {
                if depth == 0 {
                    (commas, has_slash) = (vec![at], false);
                }
                depth += 1;
            }
            ',' if depth == 1 => commas.push(at),
            '/' if depth > 0 => has_slash = true,
            '}' => {
                depth -= 1;
                if depth == 0 && has_slash {
                    commas.push(at);
                    return commas
                        .windows(2)
                        .map(|ends| &pattern[ends[0] + 1..ends[1]])
                        // Like an empty alternate in any other glob.
                        .filter(|alternate| !alternate.is_empty())
                        .flat_map(|alternate| {
                            let (start, end) = (&pattern[..commas[0]], &pattern[at + 1..]);
                            expand_alternates(&format!("{start}{alternate}{end}"))
                        })
                        .collect();
                }
            }
            _ => {}
        }
    }
    vec![pattern.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_filter_passes_all() {
        let f = GlobFilter::new(&[], &[], false).unwrap();
        assert!(f.matches("anything"));
        assert!(f.is_empty());
    }

    #[test]
    fn include_patterns() {
        let f = GlobFilter::new(&["**/*.cs".to_string()], &[], false).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(f.matches("bar.cs"));
        assert!(!f.matches("src/foo/bar.rs"));
    }

    #[test]
    fn exclude_patterns() {
        let f = GlobFilter::new(&["!.git".to_string()], &[], false).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(!f.matches(".git"));
        assert!(!f.matches("foo/.git"));
    }

    #[test]
    fn include_and_exclude() {
        let f = GlobFilter::new(
            &["**/*.cs".to_string(), "!**/test/**".to_string()],
            &[],
            false,
        )
        .unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(!f.matches("src/test/bar.cs"));
        assert!(!f.matches("src/foo/bar.rs"));
    }

    #[test]
    fn backslash_normalization() {
        let f = GlobFilter::new(&[r"**\*.cs".to_string()], &[], false).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
    }

    #[test]
    fn globs_are_case_sensitive_by_default() {
        // ripgrep matches `-g` patterns case-sensitively unless asked otherwise.
        let f = GlobFilter::new(&["**/*.CS".to_string()], &[], false).unwrap();
        assert!(!f.matches("src/foo/bar.cs"));
        assert!(f.matches("src/foo/BAR.CS"));
    }

    #[test]
    fn glob_case_insensitive_flag_applies_to_globs() {
        let f = GlobFilter::new(&["**/*.CS".to_string()], &[], true).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(f.matches("src/foo/BAR.CS"));
    }

    #[test]
    fn iglob_patterns_are_always_case_insensitive() {
        let f = GlobFilter::new(&[], &["**/*.CS".to_string()], false).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(f.matches("src/foo/BAR.CS"));
    }

    #[test]
    fn iglob_negation_excludes_case_insensitively() {
        let f = GlobFilter::new(&[], &["!**/*.CS".to_string()], false).unwrap();
        assert!(!f.matches("src/foo/bar.cs"));
        assert!(f.matches("src/foo/bar.rs"));
    }

    #[test]
    fn special_characters_are_literal() {
        // Characters like `+` and `(` should be treated as literal glob chars
        let f = GlobFilter::new(&["**/(test)+.cs".to_string()], &[], false).unwrap();
        assert!(f.matches("src/(test)+.cs"));
        assert!(!f.matches("src/testtest.cs"));
    }

    #[test]
    fn glob_character_class() {
        let f = GlobFilter::new(&["**/*.[ch]".to_string()], &[], false).unwrap();
        assert!(f.matches("src/main.c"));
        assert!(f.matches("src/main.h"));
        assert!(!f.matches("src/main.rs"));
    }

    #[test]
    fn question_mark_wildcard() {
        let f = GlobFilter::new(&["**/*.?s".to_string()], &[], false).unwrap();
        assert!(f.matches("src/foo.cs"));
        assert!(f.matches("src/foo.rs"));
        assert!(f.matches("src/foo.ts"));
        assert!(!f.matches("src/foo.css"));
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn globs_are_rewritten_for_the_search_root() {
        for (names, glob, expected) in [
            (&[][..], "src/*.rs", &["src/*.rs"][..]),
            (&["src"], "src/*.rs", &["/*.rs"]),
            (&["src"], "/src/app/", &["/app/"]),
            (&["src"], "!src/app/**", &["!/app/**"]),
            (&["src", "app"], "src/**", &["/**"]),
            (&["src"], r"src\app\*.rs", &["/app/*.rs"]),
            // A glob without a `/` matches a name at any depth.
            (&["src"], "*.rs", &["*.rs"]),
            (&["src"], "!target/", &["!target/"]),
            (&["src"], "!target/ ", &["!target/"]),
            // `**` can stop in front of the search root or go on below it.
            (&["src"], "**/src/*.rs", &["/**/src/*.rs", "/*.rs"]),
            (&["a", "b"], "a/**/c", &["/**/c"]),
            // The names can be matched by wildcards, classes and alternates.
            (&["src"], "s*/a.rs", &["/a.rs"]),
            (&["src"], "[!a-r]rc/a.rs", &["/a.rs"]),
            (&["src"], "{lib,src}/{a,b}.rs", &["/{a,b}.rs"]),
            (
                &["src"],
                "{lib,src/{a,b/c}}/*.rs",
                &["/a/*.rs", "/b/c/*.rs"],
            ),
            // An argument is matched as typed.
            (&["..", "lib"], "../lib/*.rs", &["/*.rs"]),
            (&["", "tmp", "lib"], "/tmp/lib/*.rs", &[NO_FILE]),
            // Out of reach: such a glob still excludes everything else, while
            // there is nothing left to exclude.
            (&["src"], "lib/*.rs", &[NO_FILE]),
            (&["src"], "!lib/*.rs", &[]),
            (&["src"], "/src", &[NO_FILE]),
        ] {
            assert_eq!(
                below(&strings(names), &strings(&[glob]), false).unwrap(),
                strings(expected),
                "{glob} below {names:?}"
            );
        }
        let (names, glob) = (strings(&["src"]), strings(&["SRC/*.rs"]));
        assert_eq!(below(&names, &glob, true).unwrap(), ["/*.rs"]);
        assert_eq!(below(&names, &glob, false).unwrap(), [NO_FILE]);

        let error = below(&names, &strings(&["src/[a"]), false).unwrap_err();
        assert!(error.to_string().contains("src/[a"), "{error}");
    }

    #[test]
    fn rewritten_globs_select_the_same_files() {
        let names = ["a", "b"];
        let parts = ["**", "a", "*b", "[!a]", "{a,b}", "{a/b,b}"];
        let mut globs = Vec::new();
        for first in parts {
            for second in parts {
                globs.push(format!("{first}/{second}"));
                for third in parts {
                    globs.push(format!("{first}/{second}/{third}"));
                }
            }
        }
        for glob in globs {
            let typed = GlobFilter::new(std::slice::from_ref(&glob), &[], false).unwrap();
            for first in names {
                for second in names {
                    let root = strings(&[first, second]);
                    let globs = below(&root, std::slice::from_ref(&glob), false).unwrap();
                    let rewritten = GlobFilter::new(&globs, &[], false).unwrap();
                    for third in names {
                        for file in [
                            third.to_string(),
                            format!("{third}/a"),
                            format!("{third}/b/a"),
                        ] {
                            assert_eq!(
                                typed.decide(&format!("{first}/{second}/{file}")),
                                rewritten.decide(&file),
                                "{glob} below {root:?}: {file}, {globs:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn directory_prefix_pattern() {
        let f = GlobFilter::new(&["src/**".to_string()], &[], false).unwrap();
        assert!(f.matches("src/foo/bar.cs"));
        assert!(!f.matches("lib/foo/bar.cs"));
    }

    #[test]
    fn bare_extension_matches_at_any_depth() {
        // "*.cs" without path separator should match at any depth (like ripgrep --glob)
        let f = GlobFilter::new(&["*.cs".to_string()], &[], false).unwrap();
        assert!(f.matches("bar.cs"));
        assert!(f.matches("src/foo/bar.cs"));
        assert!(!f.matches("src/foo/bar.rs"));
    }

    #[test]
    fn decide_classifies_files() {
        let empty = GlobFilter::default();
        assert_eq!(empty.decide("a.rs"), GlobDecision::Unmatched);
        assert!(!empty.has_includes());

        let include = GlobFilter::new(&["*.txt".to_string()], &[], false).unwrap();
        assert!(include.has_includes());
        assert_eq!(include.decide("data/a.txt"), GlobDecision::Include);
        // With a positive glob, an unmatched file is excluded outright.
        assert_eq!(include.decide("data/a.rs"), GlobDecision::Exclude);

        let exclude =
            GlobFilter::new(&["!*.txt".to_string(), "!vendor".to_string()], &[], false).unwrap();
        assert!(!exclude.has_includes());
        assert_eq!(exclude.decide("data/a.txt"), GlobDecision::Exclude);
        assert_eq!(exclude.decide("vendor/a.rs"), GlobDecision::Exclude);
        assert_eq!(exclude.decide("data/a.rs"), GlobDecision::Unmatched);
    }
}
