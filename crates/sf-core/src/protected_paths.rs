//! Repository files whose change an agent must not slip past a person.
//!
//! The rules look only at paths and line counts, so tests written inside a
//! source file are not covered.

use serde::{Deserialize, Serialize};

use crate::policy::Decision;

/// One protected set of files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedPath {
    /// Glob on the path from the repository root. `*` and `?` stay within one
    /// path segment, and a segment of `**` matches any number of segments.
    pub pattern: String,
    /// Whether changes that only add lines or files are fine.
    #[serde(default)]
    pub allow_additions: bool,
}

/// Which files are protected and what happens when a pull request changes one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedPaths {
    /// The protected files.
    pub rules: Vec<ProtectedPath>,
    /// `Allow` turns the guard off, `Ask` opens a draft that a person must
    /// review, `Deny` refuses the pull request.
    #[serde(default)]
    pub on_match: Decision,
}

/// How a pull request changes one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Path after the change, or the removed path.
    pub path: String,
    /// Path before a rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    /// Whether the file was removed.
    #[serde(default)]
    pub removed: bool,
    /// Added lines.
    pub additions: u64,
    /// Deleted lines.
    pub deletions: u64,
}

const ADDITIONS_ALLOWED: &[&str] = &[
    "**/tests/**",
    "**/test/**",
    "**/__tests__/**",
    "**/e2e/**",
    "**/*_test.*",
    "**/*.test.*",
    "**/*.spec.*",
    "**/test_*.py",
];

const NO_CHANGE_ALLOWED: &[&str] = &[
    ".github/**",
    ".gitlab-ci.yml",
    "**/.pre-commit-config.yaml",
    "**/clippy.toml",
    "**/.clippy.toml",
    "**/.eslintrc*",
    "**/eslint.config.*",
    "**/pytest.ini",
    "**/jest.config.*",
    "**/vitest.config.*",
    "**/playwright.config.*",
];

impl ProtectedPaths {
    /// The rules used until an organisation chooses its own: tests may only
    /// grow, and lint and CI configuration needs a person.
    #[must_use]
    pub fn recommended() -> Self {
        let rules = |patterns: &[&str], allow_additions| {
            patterns
                .iter()
                .map(|pattern| ProtectedPath {
                    pattern: (*pattern).to_owned(),
                    allow_additions,
                })
                .collect::<Vec<_>>()
        };
        let mut all = rules(ADDITIONS_ALLOWED, true);
        all.extend(rules(NO_CHANGE_ALLOWED, false));
        Self {
            rules: all,
            on_match: Decision::Ask,
        }
    }

    /// Merges a lower level into this one; the result protects at least as much.
    #[must_use]
    pub fn narrow(mut self, child: Self) -> Self {
        for rule in child.rules {
            match self
                .rules
                .iter_mut()
                .find(|own| own.pattern == rule.pattern)
            {
                Some(own) => own.allow_additions &= rule.allow_additions,
                None => self.rules.push(rule),
            }
        }
        self.on_match = self.on_match.max(child.on_match);
        self
    }

    /// Returns the changes that touch a protected file, whatever `on_match` says.
    #[must_use]
    pub fn hits<'a>(&self, changes: &'a [FileChange]) -> Vec<&'a FileChange> {
        changes
            .iter()
            .filter(|change| self.rules.iter().any(|rule| rule.is_hit_by(change)))
            .collect()
    }
}

impl ProtectedPath {
    fn is_hit_by(&self, change: &FileChange) -> bool {
        if let Some(previous) = &change.previous_path
            && self.matches(previous)
        {
            return true;
        }
        self.matches(&change.path)
            && (!self.allow_additions || change.removed || change.deletions > 0)
    }

    /// Whether the pattern covers `path`.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        let pattern: Vec<&str> = self.pattern.split('/').collect();
        let path: Vec<&str> = path.split('/').collect();
        let mut reachable = vec![false; path.len() + 1];
        reachable[0] = true;
        for segment in pattern {
            let mut next = vec![false; path.len() + 1];
            if segment == "**" {
                let mut open = false;
                for (index, slot) in next.iter_mut().enumerate() {
                    open |= reachable[index];
                    *slot = open;
                }
            } else {
                for (index, name) in path.iter().enumerate() {
                    next[index + 1] = reachable[index] && segment_matches(segment, name);
                }
            }
            reachable = next;
        }
        reachable[path.len()]
    }
}

fn segment_matches(pattern: &str, name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let mut reachable = vec![false; name.len() + 1];
    reachable[0] = true;
    for symbol in pattern.chars() {
        let mut next = vec![false; name.len() + 1];
        if symbol == '*' {
            let mut open = false;
            for (index, slot) in next.iter_mut().enumerate() {
                open |= reachable[index];
                *slot = open;
            }
        } else {
            for (index, letter) in name.iter().enumerate() {
                next[index + 1] = reachable[index] && (symbol == '?' || symbol == *letter);
            }
        }
        reachable = next;
    }
    reachable[name.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, allow_additions: bool) -> ProtectedPath {
        ProtectedPath {
            pattern: pattern.to_owned(),
            allow_additions,
        }
    }

    fn change(path: &str, additions: u64, deletions: u64) -> FileChange {
        FileChange {
            path: path.to_owned(),
            previous_path: None,
            removed: false,
            additions,
            deletions,
        }
    }

    #[test]
    fn globs_follow_path_segments() {
        for (pattern, path, expected) in [
            ("**/tests/**", "tests/a.rs", true),
            ("**/tests/**", "crates/x/tests/deep/a.rs", true),
            ("**/tests/**", "crates/contests/a.rs", false),
            ("**/*.spec.*", "web/e2e/a.spec.ts", true),
            ("**/*.spec.*", "a.spec.ts", true),
            ("*.toml", "crates/x/Cargo.toml", false),
            ("*.toml", "Cargo.toml", true),
            (".github/**", ".github/workflows/ci.yml", true),
            (".github/**", "docs/.github/x", false),
            ("**/test_*.py", "pkg/test_a.py", true),
            ("**/test_*.py", "pkg/contest_a.py", false),
            ("a?c", "abc", true),
            ("a?c", "a/c", false),
            ("**", "any/thing", true),
            ("docs", "docs/a.md", false),
        ] {
            assert_eq!(
                rule(pattern, false).matches(path),
                expected,
                "{pattern} on {path}"
            );
        }
    }

    #[test]
    fn many_wildcards_stay_fast() {
        let pattern = format!("{}b", "*a".repeat(200));
        assert!(!rule(&pattern, false).matches(&"a".repeat(2_000)));
    }

    #[test]
    fn recommended_rules_let_tests_grow_but_not_shrink() {
        let guard = ProtectedPaths::recommended();
        let removed = FileChange {
            removed: true,
            ..change("src/a.test.ts", 0, 0)
        };
        let moved_away = FileChange {
            previous_path: Some("tests/a.rs".to_owned()),
            ..change("old/a.rs", 0, 0)
        };
        let changes = [
            change("tests/new.rs", 40, 0),
            change("tests/old.rs", 3, 1),
            removed.clone(),
            moved_away.clone(),
            change("src/lib.rs", 5, 9),
            change("eslint.config.js", 1, 0),
        ];
        assert_eq!(guard.on_match, Decision::Ask);
        assert_eq!(
            guard.hits(&changes),
            vec![&changes[1], &removed, &moved_away, &changes[5]]
        );
    }

    #[test]
    fn a_child_level_can_only_protect_more() {
        let parent = ProtectedPaths {
            rules: vec![rule("a", false), rule("b", true)],
            on_match: Decision::Ask,
        };
        let child = ProtectedPaths {
            rules: vec![rule("a", true), rule("b", false), rule("c", true)],
            on_match: Decision::Allow,
        };
        let merged = parent.narrow(child);
        assert_eq!(
            merged.rules,
            vec![rule("a", false), rule("b", false), rule("c", true)]
        );
        assert_eq!(merged.on_match, Decision::Ask);
    }
}
