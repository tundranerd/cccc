//! Per-file complexity ceilings from `[[overrides]]` in `cccc.toml`.
//!
//! A project-wide `max-cognitive` / `max-cyclomatic` states one ceiling for
//! every file, which is right for most code and wrong for the handful of files
//! whose complexity is deliberate (a dispatch table, a generated parser, a
//! conformance oracle). Without an override the only option is to exclude such
//! a file from the gated run and measure it in a second invocation — it then
//! drops out of the report and out of the run's cache.
//!
//! `[[overrides]]` keeps it in the one run at its own ceiling:
//!
//! ```toml
//! max-cognitive  = 5
//! max-cyclomatic = 5
//!
//! [[overrides]]
//! paths          = ["crates/conformance/src/drift.rs"]
//! max-cognitive  = 8
//! max-cyclomatic = 8
//! ```
//!
//! Matching is first-rule-wins, and each metric is merged independently over
//! the resolved global ceiling, so a rule setting only `max-cognitive` leaves
//! `max-cyclomatic` at the global value. Patterns are matched against the path
//! as reported, its bare file name, and its path relative to the config file's
//! directory — the last is what makes a project-relative rule work from any
//! working directory. `--no-config` drops the rules with the rest of the file.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use cccc_core::annotations::Limits;

use crate::config::Config;

/// The compiled `[[overrides]]` rules, ready to answer "what ceiling applies to
/// this file?".
pub struct Overrides {
    /// Compiled matchers paired with the ceilings they grant.
    rules: Vec<(GlobSet, Limits)>,
    /// Directory of the config file, for anchoring paths written relative to
    /// it.
    base: Option<PathBuf>,
    /// Directory the run started in, used to make relative report paths
    /// absolute before stripping `base`.
    cwd: Option<PathBuf>,
}

impl Overrides {
    /// Compile the config's `[[overrides]]` rules. Returns `None` when the file
    /// has none, so callers can skip matching entirely. A malformed rule (empty
    /// `paths`, no ceiling, an invalid glob) is an error rather than being
    /// silently skipped.
    pub fn build(config: &Config) -> Result<Option<Self>, String> {
        let Some(rules) = config.overrides.as_ref() else {
            return Ok(None);
        };
        let mut compiled = Vec::with_capacity(rules.len());
        for (i, rule) in rules.iter().enumerate() {
            if rule.paths.is_empty() {
                return Err(format!("overrides[{i}]: `paths` must not be empty"));
            }
            if rule.max_cognitive.is_none() && rule.max_cyclomatic.is_none() {
                return Err(format!(
                    "overrides[{i}]: set `max-cognitive` and/or `max-cyclomatic`"
                ));
            }
            let mut builder = GlobSetBuilder::new();
            for pattern in &rule.paths {
                let glob = GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| format!("overrides[{i}]: invalid path '{pattern}': {e}"))?;
                builder.add(glob);
            }
            let set = builder
                .build()
                .map_err(|e| format!("overrides[{i}]: {e}"))?;
            compiled.push((
                set,
                Limits {
                    max_cognitive: rule.max_cognitive,
                    max_cyclomatic: rule.max_cyclomatic,
                },
            ));
        }
        if compiled.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            rules: compiled,
            base: config.source_dir.clone(),
            cwd: std::env::current_dir().ok(),
        }))
    }

    /// The rule matching `path`, if any.
    pub fn get(&self, path: &Path) -> Option<Limits> {
        self.rules
            .iter()
            .find(|(set, _)| self.matches(set, path))
            .map(|(_, limits)| *limits)
    }

    fn matches(&self, set: &GlobSet, path: &Path) -> bool {
        if set.is_match(strip_cur_dir(path)) {
            return true;
        }
        if path
            .file_name()
            .is_some_and(|name| set.is_match(Path::new(name)))
        {
            return true;
        }
        let Some(base) = self.base.as_deref().filter(|b| !b.as_os_str().is_empty()) else {
            return false;
        };
        let abs = if path.is_absolute() {
            Cow::Borrowed(path)
        } else {
            match self.cwd.as_deref() {
                Some(cwd) => Cow::Owned(drop_cur_dirs(&cwd.join(path))),
                None => return false,
            }
        };
        abs.strip_prefix(drop_cur_dirs(base))
            .is_ok_and(|rel| set.is_match(drop_cur_dirs(rel)))
    }
}

/// Drop every `.` component, so `cwd.join("./a.ts")` normalizes to
/// `cwd/a.ts` and a config-relative pattern can match it. `components()`
/// normalizes interior `.` itself but a `join` still leaves the substring in
/// the path, so rebuilding is what actually removes it.
fn drop_cur_dirs(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect()
}

/// Drop a leading `./` so a pattern written `a.ts` matches a report path
/// spelled `./a.ts`.
fn strip_cur_dir(path: &Path) -> Cow<'_, Path> {
    match path.strip_prefix(".") {
        Ok(stripped) if !stripped.as_os_str().is_empty() => Cow::Borrowed(stripped),
        _ => Cow::Borrowed(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overrides(toml: &str, base: Option<&str>) -> Overrides {
        let mut config: Config = toml::from_str(toml).unwrap();
        config.source_dir = base.map(PathBuf::from);
        Overrides::build(&config).unwrap().expect("rules")
    }

    #[test]
    fn no_rules_yields_none() {
        let config: Config = toml::from_str("").unwrap();
        assert!(Overrides::build(&config).unwrap().is_none());
    }

    #[test]
    fn exact_path_matches_as_written() {
        let o = overrides(
            "[[overrides]]\npaths = [\"crates/drift.rs\"]\nmax-cognitive = 8\n",
            None,
        );
        assert_eq!(
            o.get(Path::new("crates/drift.rs")),
            Some(Limits {
                max_cognitive: Some(8),
                max_cyclomatic: None
            })
        );
        assert_eq!(o.get(Path::new("crates/other.rs")), None);
    }

    #[test]
    fn leading_cur_dir_is_ignored() {
        let o = overrides(
            "[[overrides]]\npaths = [\"a.ts\"]\nmax-cyclomatic = 9\n",
            None,
        );
        assert!(o.get(Path::new("./a.ts")).is_some());
    }

    #[test]
    fn bare_file_name_matches_at_any_depth() {
        let o = overrides(
            "[[overrides]]\npaths = [\"drift.rs\"]\nmax-cognitive = 8\n",
            None,
        );
        assert!(
            o.get(Path::new("crates/conformance/src/drift.rs"))
                .is_some()
        );
    }

    #[test]
    fn glob_matches_a_subtree() {
        let o = overrides(
            "[[overrides]]\npaths = [\"**/*.test.ts\"]\nmax-cognitive = 20\n",
            None,
        );
        assert!(o.get(Path::new("src/a/b.test.ts")).is_some());
        assert!(o.get(Path::new("b.test.ts")).is_some());
        assert_eq!(o.get(Path::new("src/b.ts")), None);
    }

    #[test]
    fn path_relative_to_the_config_dir_matches() {
        let base = std::env::current_dir().unwrap().join("cfg_base_stub");
        let o = overrides(
            "[[overrides]]\npaths = [\"src/drift.rs\"]\nmax-cognitive = 8\n",
            base.to_str(),
        );
        assert!(o.get(Path::new("cfg_base_stub/src/drift.rs")).is_some());
    }

    #[test]
    fn first_matching_rule_wins() {
        let o = overrides(
            "[[overrides]]\npaths = [\"a.ts\"]\nmax-cognitive = 8\n\
             [[overrides]]\npaths = [\"*.ts\"]\nmax-cognitive = 99\n",
            None,
        );
        assert_eq!(o.get(Path::new("a.ts")).unwrap().max_cognitive, Some(8));
    }

    #[test]
    fn missing_paths_is_rejected_by_the_schema() {
        assert!(toml::from_str::<Config>("[[overrides]]\nmax-cognitive = 8\n").is_err());
    }

    #[test]
    fn empty_paths_is_an_error() {
        let config: Config =
            toml::from_str("[[overrides]]\npaths = []\nmax-cognitive = 8\n").unwrap();
        assert!(Overrides::build(&config).is_err());
    }

    #[test]
    fn rule_without_a_ceiling_is_an_error() {
        let config: Config = toml::from_str("[[overrides]]\npaths = [\"a.ts\"]\n").unwrap();
        assert!(Overrides::build(&config).is_err());
    }

    #[test]
    fn invalid_glob_is_an_error() {
        let config: Config =
            toml::from_str("[[overrides]]\npaths = [\"a[b\"]\nmax-cognitive = 8\n").unwrap();
        assert!(Overrides::build(&config).is_err());
    }
}
