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
        // Without another `/`, a glob matches a name at any depth. But one
        // that starts above the search root can go on below it if it has a
        // class that matches a `/`, such as `src[!a]*.rs`.
        if !pattern.contains(['/', '[']) || glob.starts_with('#') {
            rewritten.push(glob.to_string());
            continue;
        }
        let pattern = match pattern.strip_prefix('/') {
            None if !pattern.contains('/') => format!("/**/{pattern}"),
            rest => format!("/{}", rest.unwrap_or(pattern)),
        };
        let rests = after_names(names, &pattern, case_insensitive)?;
        if rests.is_empty() && negation.is_empty() {
            rewritten.push(NO_FILE.to_string());
        }
        for rest in rests {
            rewritten.push(format!("{negation}/{rest}{directory}"));
        }
    }
    Ok(rewritten)
}

/// What is left of `pattern` to match below the directories in `names`. A `**`
/// can match any number of them, which leaves more than one possibility.
fn after_names(names: &[String], pattern: &str, case_insensitive: bool) -> Result<Vec<String>> {
    let path = format!("/{}/", names.join("/"));
    let mut rests = Vec::new();
    for (start, rest) in cuts(tokens(pattern)) {
        if !rest.is_empty()
            && !rests.contains(&rest)
            && globset::GlobBuilder::new(&start)
                .literal_separator(true)
                .case_insensitive(case_insensitive)
                .build()?
                .compile_matcher()
                .is_match(&path)
        {
            rests.push(rest);
        }
    }
    Ok(rests)
}

/// Split a glob into characters and whole classes such as `[!a-z]`.
fn tokens(mut glob: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    while let Some(first) = glob.chars().next() {
        let length = match first {
            '[' => glob
                .match_indices(']')
                .map(|(at, _)| at + 1)
                // A `]` that comes first belongs to the class.
                .find(|&end| !matches!(&glob[..end], "[]" | "[!]" | "[^]"))
                .unwrap_or(glob.len()),
            _ => first.len_utf8(),
        };
        let (token, rest) = glob.split_at(length);
        tokens.push(token);
        glob = rest;
    }
    tokens
}

/// Cut a glob behind each token that can match a `/`. The first part has to
/// match the directories above the search root, the second one is the rest.
///
/// A cut in an alternate leaves out the others: `{a/b,c}/d` gives `{a/}` and
/// `{b}/d`, besides `{a/b,c}/` and `d`. So there is one cut per token at most.
fn cuts(mut tokens: Vec<&str>) -> Vec<(String, String)> {
    // This matches the same, but has a `/` behind the `**`.
    if tokens.ends_with(&["/", "*", "*"]) {
        tokens.extend(["/", "*"]);
    }
    let mut cuts = Vec::new();
    let (mut at, mut name) = (0, 0);
    while at < tokens.len() {
        let next = at + 1;
        match tokens[at] {
            "/" => {
                // A `**` can go on behind the cut.
                let is_recursive = tokens[name..at] == ["*", "*"];
                let rest = if is_recursive { name } else { next };
                cuts.push((tokens[..next].concat(), tokens[rest..].concat()));
                name = next;
            }
            "{" => {
                let mut depth = 0;
                let mut is_nested = |token: &&str| {
                    match *token {
                        "{" => depth += 1,
                        "}" => depth -= 1,
                        _ => {}
                    }
                    depth > 0
                };
                let length = tokens[at..].iter().take_while(|t| is_nested(t)).count();
                let end = at + length;
                for alternate in tokens[next..end].split(|t| !is_nested(t) && *t == ",") {
                    for (start, rest) in self::cuts(alternate.to_vec()) {
                        cuts.push((
                            format!("{}{start}}}", tokens[..next].concat()),
                            format!("{{{rest}{}", tokens[end..].concat()),
                        ));
                    }
                }
                at = end;
            }
            // Behind a class, `**` is the same as `*`. The empty alternate
            // keeps it that way at the start of the rest.
            class if class.starts_with('[') => {
                cuts.push((
                    tokens[..next].concat(),
                    format!("{{}}{}", tokens[next..].concat()),
                ));
            }
            _ => {}
        }
        at += 1;
    }
    cuts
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
            (&["src"], "!src/app/**", &["!/app/**/*"]),
            (&["src", "app"], "src/**", &["/**/*"]),
            (&["src"], r"src\app\*.rs", &["/app/*.rs"]),
            // A glob without a `/` matches a name at any depth.
            (&["src"], "*.rs", &["*.rs"]),
            (&["src"], "!target/", &["!target/"]),
            (&["src"], "!target/ ", &["!target/"]),
            // `**` can stop in front of the search root or go on below it.
            (&["src"], "**/src/*.rs", &["/**/src/*.rs", "/*.rs"]),
            (&["a", "b"], "a/**/c", &["/**/c"]),
            (&["src"], "/**", &["/**/*"]),
            // The names can be matched by wildcards, classes and alternates.
            (&["src"], "s*/a.rs", &["/a.rs"]),
            (&["src"], "[!a-r]rc/a.rs", &["/a.rs"]),
            (&["src"], "{lib,src}/{a,b}.rs", &["/{a,b}.rs"]),
            (&["src"], "{lib,src/{a,b/c}}/*.rs", &["/{{a,b/c}}/*.rs"]),
            (&["src", "b"], "{lib,src/{a,b/c}}/*.rs", &["/{{c}}/*.rs"]),
            // A class can match a `/`.
            (&["src"], "[s/]rc[]/]*.rs", &["/{}*.rs"]),
            (&["src"], "src[!a]*.rs", &["/**/src[!a]*.rs", "/{}*.rs"]),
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
        let parts = ["**", "a", "*b", "[!a]", "{a,b}", "{a/b,b}", "{a/**,b}"];
        let mut globs = Vec::new();
        for first in parts {
            for second in parts {
                globs.push(format!("{first}/{second}"));
                globs.push(format!("{first}[/b]{second}"));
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
