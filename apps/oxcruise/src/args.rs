use std::path::PathBuf;

use clap::{ArgGroup, Parser};
use oxcruise_config::Level;
use oxcruise_rules::RuleOverride;

/// Flags that only make sense for a check; the other modes refuse them.
const CHECK_ONLY: &[&str] = &[
    "format",
    "paths",
    "quiet",
    "ignore_pattern",
    "rule",
    "production",
    "symbols",
    "fix",
    "fix_dry_run",
    "fix_dangerously",
    "max_depth",
    "max_warnings",
    "baseline",
    "fail_on_stale_baseline",
    "affected",
    "affected_files",
    "diff",
    "workspace",
    "report_unused_disable_directives",
    "threads",
];

/// Flags that a check has but `--visualize` refuses: it writes a report, it does not gate.
const NOT_FOR_VISUALIZE: &[&str] = &[
    "format",
    "fix",
    "fix_dry_run",
    "fix_dangerously",
    "quiet",
    "max_warnings",
    "fail_on_stale_baseline",
    "affected",
    "affected_files",
    "workspace",
];

/// Flags that a check has but `--write-baseline` refuses: it writes a baseline file, it does not report or gate.
const NOT_FOR_WRITE_BASELINE: &[&str] = &[
    "format",
    "fix_dry_run",
    "quiet",
    "max_warnings",
    "baseline",
    "fail_on_stale_baseline",
    "diff",
];

/// Flags that `--prune-baseline` refuses: pruning operates on the full graph and does not fix or scope by workspace.
const NOT_FOR_PRUNE_BASELINE: &[&str] = &[
    "format",
    "fix",
    "fix_dry_run",
    "fix_dangerously",
    "quiet",
    "max_warnings",
    "baseline",
    "fail_on_stale_baseline",
    "diff",
    "workspace",
];

/// [`CHECK_ONLY`] without `--format` (`--rules` accepts `-c` and `--cwd` to show effective levels and plugin/forbid rules).
const NOT_FOR_RULES: &[&str] = &[
    "paths",
    "quiet",
    "ignore_pattern",
    "rule",
    "production",
    "symbols",
    "fix",
    "fix_dry_run",
    "fix_dangerously",
    "max_depth",
    "max_warnings",
    "baseline",
    "fail_on_stale_baseline",
    "affected",
    "affected_files",
    "diff",
    "workspace",
    "report_unused_disable_directives",
    "threads",
];

#[derive(Debug, Parser)]
#[command(
    name = "oxcruise",
    version,
    about = "Zero-config architecture rules, unused code detection, and graph visualization",
    group(
        ArgGroup::new("mode")
            .args([
                "init",
                "migrate",
                "rules",
                "print_config",
                "visualize",
                "write_baseline",
                "prune_baseline",
            ])
            .multiple(false)
    )
)]
pub struct Cli {
    /// Files, directories or globs where the graph starts. The default is `entries` from the config file, or `.`
    pub paths: Vec<String>,

    /// Write a starter config file. The default is `oxcruise.config.ts`. Use `-c` to choose the file and its format
    #[arg(long, help_heading = "Mode Options", conflicts_with_all = CHECK_ONLY)]
    pub init: bool,
    /// Convert a dependency-cruiser config (found automatically, or FILE) to the `-c` file. The default target is `oxcruise.config.ts`
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        require_equals = true,
        help_heading = "Mode Options",
        conflicts_with_all = CHECK_ONLY
    )]
    pub migrate: Option<Option<PathBuf>>,
    /// Write a self-contained HTML architecture report (graph, insights and violations) to FILE. The default is `oxcruise-report.html`
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        require_equals = true,
        help_heading = "Mode Options",
        conflicts_with_all = NOT_FOR_VISUALIZE
    )]
    pub visualize: Option<Option<PathBuf>>,
    /// Open the generated report in the default browser. Requires `--visualize`
    #[arg(long, help_heading = "Mode Options", requires = "visualize")]
    pub open: bool,
    /// List the built-in rules by category. Use `-f json` to print them as JSON
    #[arg(long, help_heading = "Mode Options", conflicts_with_all = NOT_FOR_RULES)]
    pub rules: bool,
    /// Print the resolved config as JSON, with `extends` applied and the level of every category
    #[arg(long, help_heading = "Mode Options", conflicts_with_all = CHECK_ONLY)]
    pub print_config: bool,

    /// The config file to read. With `--init` or `--migrate`, the file to write
    #[arg(short, long, value_name = "FILE", help_heading = "Config Options")]
    pub config: Option<PathBuf>,
    /// Opt out of automatic per-package nested config discovery in monorepos
    #[arg(long, help_heading = "Config Options")]
    pub disable_nested_config: bool,
    /// Override a rule level (`<rule>=<level>`) or option (`<rule>:<option>=<value>`).
    /// Level overrides apply across all per-file `overrides`. Option values accept bare values or
    /// JSON (`{"enum":false}`), and rules that are `off` stay `off`. Repeat the flag for more rules
    #[arg(long, value_name = "SPEC", help_heading = "Config Options")]
    pub rule: Vec<String>,
    /// Report unused or unknown `oxcruise-ignore-*` directives (`off`, `warn`, or `error`; default `warn` when passed without a value)
    #[arg(
        long,
        value_name = "LEVEL",
        num_args = 0..=1,
        default_missing_value = "warn",
        value_parser = parse_level_arg,
        help_heading = "Config Options"
    )]
    pub report_unused_disable_directives: Option<Level>,

    /// Leave out modules that match these globs, in addition to `ignorePatterns`. Repeat the flag for more globs
    #[arg(long, value_name = "GLOB", help_heading = "Input Options")]
    pub ignore_pattern: Vec<String>,
    /// Follow dependencies at most N hops from the entries. Deeper modules are not in the graph, so no output or rule sees them
    #[arg(long, value_name = "N", help_heading = "Input Options")]
    pub max_depth: Option<u32>,
    /// Only report violations in files changed since GIT_REF (default: `HEAD`) and their transitive dependents
    #[arg(
        long,
        value_name = "GIT_REF",
        num_args = 0..=1,
        default_missing_value = "HEAD",
        help_heading = "Input Options"
    )]
    pub affected: Option<String>,
    /// Only report violations in these changed files and their transitive dependents (for non-git CI). Repeat the flag for more files
    #[arg(long, value_name = "FILE", help_heading = "Input Options")]
    pub affected_files: Vec<String>,
    /// Compare against GIT_REF (default: `HEAD`). In check mode, report only newly introduced violations; with `--visualize`, highlight the diff and blast radius
    #[arg(
        long,
        value_name = "GIT_REF",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "HEAD",
        conflicts_with_all = ["affected", "affected_files"],
        help_heading = "Input Options"
    )]
    pub diff: Option<String>,
    /// Only report violations (and apply fixes) in matching workspace packages (by package name or directory glob). Repeat for more workspaces
    #[arg(long, value_name = "GLOB", help_heading = "Input Options")]
    pub workspace: Vec<String>,

    /// The output format: default, long, json, github, gitlab, markdown, sarif, text, or plugin/reporter
    #[arg(
        short,
        long,
        value_name = "FORMAT",
        default_value = "default",
        help_heading = "Output Options"
    )]
    pub format: String,
    /// Extract exports and the names that each import uses, for `json` output, `--visualize` and plugins.
    /// Rules that need them enable this flag
    #[arg(long, help_heading = "Input Options")]
    pub symbols: bool,

    /// Apply safe automatic fixes (`unused-exports`, `unused-packages`, and plugin rules), repeating until convergence
    #[arg(long, help_heading = "Output Options")]
    pub fix: bool,
    /// Preview first-pass automatic fixes without modifying files on disk and report what would be fixed
    #[arg(long, help_heading = "Output Options")]
    pub fix_dry_run: bool,
    /// Also apply destructive fixes, such as deleting files reported by `unused-modules`. Implies `--fix` unless `--fix-dry-run` is passed
    #[arg(long, help_heading = "Output Options")]
    pub fix_dangerously: bool,

    /// Production mode for `unused-exports`, `unused-packages`, `unused-modules` and `type-only-dependencies`.
    /// The rules ignore tests and dev entries, and they do not check `devDependencies`
    #[arg(long, help_heading = "Input Options")]
    pub production: bool,

    /// Report errors only. Warnings still count for the warning limits
    #[arg(long, help_heading = "Output Options")]
    pub quiet: bool,

    /// Exit with an error when there are more than N warnings. Use `0` to fail on any warning
    #[arg(long, value_name = "N", help_heading = "Handle warnings")]
    pub max_warnings: Option<u32>,

    /// Ignore violations listed in FILE. Oxcruise reports only violations that are not in the baseline
    #[arg(long, value_name = "FILE", help_heading = "Baseline Options")]
    pub baseline: Option<PathBuf>,
    /// Write all current violations to FILE as a baseline, and overwrite FILE if it exists
    #[arg(
        long,
        value_name = "FILE",
        help_heading = "Baseline Options",
        conflicts_with_all = NOT_FOR_WRITE_BASELINE
    )]
    pub write_baseline: Option<PathBuf>,
    /// Remove stale entries from an existing baseline FILE without adding new violations
    #[arg(
        long,
        value_name = "FILE",
        help_heading = "Baseline Options",
        conflicts_with_all = NOT_FOR_PRUNE_BASELINE
    )]
    pub prune_baseline: Option<PathBuf>,
    /// Exit with an error when the baseline contains entries that no longer match a violation. Requires `--baseline`
    #[arg(long, help_heading = "Baseline Options", requires = "baseline")]
    pub fail_on_stale_baseline: bool,

    /// The number of worker threads. The default is all cores
    #[arg(
        long,
        value_name = "N",
        value_parser = parse_threads,
        help_heading = "Runtime Options"
    )]
    pub threads: Option<usize>,
    /// Run as if the command started in DIR
    #[arg(long, value_name = "DIR", help_heading = "Runtime Options")]
    pub cwd: Option<PathBuf>,
}

fn parse_threads(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("`{s}` is not a valid thread count"))?;
    if n == 0 {
        return Err("thread count must be at least 1".to_string());
    }
    Ok(n)
}

fn parse_level_arg(s: &str) -> Result<Level, String> {
    match s {
        "off" => Ok(Level::Off),
        "warn" => Ok(Level::Warn),
        "error" => Ok(Level::Error),
        other => Err(format!(
            "invalid level `{other}`: expected `off`, `warn`, or `error`"
        )),
    }
}

/// What a run was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Init,
    Migrate,
    Rules,
    PrintConfig,
    Visualize,
    WriteBaseline,
    PruneBaseline,
    Check,
}

impl Cli {
    pub fn fix_enabled(&self) -> bool {
        self.fix || self.fix_dry_run || self.fix_dangerously
    }

    pub fn mode(&self) -> Mode {
        if self.init {
            Mode::Init
        } else if self.migrate.is_some() {
            Mode::Migrate
        } else if self.rules {
            Mode::Rules
        } else if self.print_config {
            Mode::PrintConfig
        } else if self.visualize.is_some() {
            Mode::Visualize
        } else if self.write_baseline.is_some() {
            Mode::WriteBaseline
        } else if self.prune_baseline.is_some() {
            Mode::PruneBaseline
        } else {
            Mode::Check
        }
    }
}

/// Parse repeatable `--rule` specs (`<rule>=<level>` or `<rule>:<option>=<value>`).
/// Collects all syntax errors and returns them together.
pub fn parse_rule_overrides(specs: &[String]) -> Result<Vec<RuleOverride>, Vec<String>> {
    let parse_level = |rule: &str, raw: &str| -> Result<Level, String> {
        let unquoted = if raw.starts_with('"') {
            serde_json::from_str::<String>(raw).ok()
        } else {
            None
        };
        let candidate = unquoted.as_deref().unwrap_or(raw);
        serde_json::from_value(serde_json::Value::String(candidate.to_string())).map_err(|_| {
            format!("invalid level `{raw}` for rule `{rule}`: expected `off`, `warn`, or `error`")
        })
    };

    let mut out = Vec::with_capacity(specs.len());
    let mut errors = vec![];
    for spec in specs {
        let Some((lhs, rhs)) = spec.split_once('=') else {
            errors.push(format!(
                "invalid `--rule` value `{spec}`: expected `<rule>=<level>` or `<rule>:<option>=<value>`"
            ));
            continue;
        };
        if lhs.is_empty() {
            errors.push(format!(
                "invalid `--rule` value `{spec}`: expected `<rule>=<level>` or `<rule>:<option>=<value>`"
            ));
            continue;
        }
        if let Some((rule, option)) = lhs.split_once(':') {
            if rule.is_empty() || option.is_empty() {
                errors.push(format!(
                    "invalid `--rule` value `{spec}`: expected `<rule>:<option>=<value>`"
                ));
                continue;
            }
            if option == "level" {
                match parse_level(rule, rhs) {
                    Ok(level) => out.push(RuleOverride::Level {
                        rule: rule.to_string(),
                        level,
                    }),
                    Err(e) => errors.push(e),
                }
            } else {
                let value = if rhs.starts_with(['{', '[', '"']) {
                    match serde_json::from_str::<serde_json::Value>(rhs) {
                        Ok(v) => v,
                        Err(e) => {
                            errors.push(format!(
                                "invalid JSON value `{rhs}` for `{rule}:{option}`: {e}"
                            ));
                            continue;
                        }
                    }
                } else {
                    serde_json::from_str::<serde_json::Value>(rhs)
                        .unwrap_or_else(|_| serde_json::Value::String(rhs.to_string()))
                };
                out.push(RuleOverride::Option {
                    rule: rule.to_string(),
                    key: option.to_string(),
                    value,
                });
            }
        } else {
            match parse_level(lhs, rhs) {
                Ok(level) => out.push(RuleOverride::Level {
                    rule: lhs.to_string(),
                    level,
                }),
                Err(e) => errors.push(e),
            }
        }
    }

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_flag_lists_agree() {
        assert_eq!(CHECK_ONLY[0], "format");
        assert_eq!(&CHECK_ONLY[1..], NOT_FOR_RULES);
    }

    #[test]
    fn rules_mode_accepts_config_and_cwd() {
        assert!(Cli::try_parse_from(["oxcruise", "--rules", "-c", "oxcruise.json"]).is_ok());
        assert!(Cli::try_parse_from(["oxcruise", "--rules", "--cwd", "sub"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "oxcruise",
                "-c",
                "oxcruise.json",
                "--cwd",
                "sub",
                "--rule",
                "unused-exports=off",
            ])
            .is_ok()
        );
    }

    #[test]
    fn baseline_flag_conflicts_and_requirements() {
        // `--fail-on-stale-baseline` requires `--baseline`
        assert!(Cli::try_parse_from(["oxcruise", "--fail-on-stale-baseline"]).is_err());
        assert!(
            Cli::try_parse_from([
                "oxcruise",
                "--baseline",
                "base.json",
                "--fail-on-stale-baseline",
            ])
            .is_ok()
        );
        // `--baseline` and `--write-baseline` conflict
        assert!(
            Cli::try_parse_from([
                "oxcruise",
                "--baseline",
                "a.json",
                "--write-baseline",
                "b.json",
            ])
            .is_err()
        );
        // `--write-baseline` conflicts with other modes and reporting/gating flags
        assert!(Cli::try_parse_from(["oxcruise", "--write-baseline", "b.json", "--init"]).is_err());
        assert!(
            Cli::try_parse_from(["oxcruise", "--write-baseline", "b.json", "-f", "json"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["oxcruise", "--write-baseline", "b.json", "--quiet"]).is_err()
        );
        // `--write-baseline` with `--fix` is allowed
        let cli = Cli::try_parse_from(["oxcruise", "--write-baseline", "b.json", "--fix"]).unwrap();
        assert_eq!(cli.mode(), Mode::WriteBaseline);
        assert!(cli.fix);
    }

    #[test]
    fn parse_rule_overrides_parses_levels_and_values() {
        let specs: Vec<String> = [
            "unused-exports=off",
            "unused-modules:level=warn",
            "unused-exports:types=false",
            "unused-exports:duplicates=aliases",
            r#"unused-exports:members={"enum":false}"#,
            r#"unused-exports:ignore=["src/gen/**"]"#,
            "acme/max-fan-out:max=10",
            r#"unused-exports:duplicates="off""#,
            r#"unused-exports:level="warn""#,
            r#"unused-modules="off""#,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_rule_overrides(&specs).unwrap();
        assert_eq!(
            parsed,
            vec![
                RuleOverride::Level {
                    rule: "unused-exports".into(),
                    level: Level::Off,
                },
                RuleOverride::Level {
                    rule: "unused-modules".into(),
                    level: Level::Warn,
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "types".into(),
                    value: json!(false),
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "duplicates".into(),
                    value: json!("aliases"),
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "members".into(),
                    value: json!({ "enum": false }),
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "ignore".into(),
                    value: json!(["src/gen/**"]),
                },
                RuleOverride::Option {
                    rule: "acme/max-fan-out".into(),
                    key: "max".into(),
                    value: json!(10),
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "duplicates".into(),
                    value: json!("off"),
                },
                RuleOverride::Level {
                    rule: "unused-exports".into(),
                    level: Level::Warn,
                },
                RuleOverride::Level {
                    rule: "unused-modules".into(),
                    level: Level::Off,
                },
            ]
        );
    }

    #[test]
    fn parse_rule_overrides_reports_all_errors_at_once() {
        let specs: Vec<String> = [
            "missing-equals",
            "=error",
            "unused-exports:=true",
            ":types=false",
            "unused-exports=nope",
            "unused-exports:members={enum:false}",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let errs = parse_rule_overrides(&specs).unwrap_err();
        assert_eq!(errs.len(), 6, "{errs:?}");
        assert!(errs[4].contains("invalid level `nope`"), "{errs:?}");
        assert!(errs[5].contains("invalid JSON value"), "{errs:?}");
    }
}
