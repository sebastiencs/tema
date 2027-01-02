use std::{ffi::OsString, path::PathBuf};

use anyhow::bail;

pub const DEFAULT_ARTIFACTS_DIR: &str = "/tmp/tema-e2e-artifacts";

pub const USAGE: &str = "\
Usage: tema-e2e [OPTIONS]

Options:
  --all                    Run all suites (default if neither --all, --suite, nor --list is given)
  --suite <LIST>           Comma-separated suite names (e.g. damage,occlusion)
  --filter <SUBSTR>        Only run tests whose name contains SUBSTR
  --output <NAME>          Target output name (default: currently focused output)
  --config <PATH>          Mutate config file on disk for config-matrix tests (restored on exit)
  --artifacts-dir <DIR>    Failure artifact directory (default: /tmp/tema-e2e-artifacts)
  --json                   Print results as JSON
  --list                   List registered tests and exit
  -h, --help               Show this help message
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliArgs {
    pub all: bool,
    pub suites: Vec<String>,
    pub filter: Option<String>,
    pub output: Option<String>,
    pub config_path: Option<PathBuf>,
    pub artifacts_dir: PathBuf,
    pub json: bool,
    pub list: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliParse {
    Help,
    Args(CliArgs),
}

impl CliArgs {
    pub fn parse() -> anyhow::Result<CliParse> {
        Self::parse_from(std::env::args_os().skip(1))
    }

    pub fn parse_from<I, S>(args: I) -> anyhow::Result<CliParse>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut all = false;
        let mut suites: Vec<String> = Vec::new();
        let mut filter: Option<String> = None;
        let mut output: Option<String> = None;
        let mut config_path: Option<PathBuf> = None;
        let mut artifacts_dir = PathBuf::from(DEFAULT_ARTIFACTS_DIR);
        let mut json = false;
        let mut list = false;

        let mut iter = args.into_iter().map(Into::into).peekable();
        while let Some(raw) = iter.next() {
            let arg = raw
                .into_string()
                .map_err(|os| anyhow::anyhow!("non-UTF-8 argument: {:?}", os))?;

            if arg == "-h" || arg == "--help" {
                return Ok(CliParse::Help);
            } else if arg == "--all" {
                all = true;
            } else if arg == "--json" {
                json = true;
            } else if arg == "--list" {
                list = true;
            } else if let Some(val) = take_flag_value(&arg, "--suite", &mut iter)? {
                let parsed: Vec<String> = val
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                if parsed.is_empty() {
                    bail!("--suite requires at least one suite name");
                }
                suites.extend(parsed);
            } else if let Some(val) = take_flag_value(&arg, "--filter", &mut iter)? {
                if val.is_empty() {
                    bail!("--filter requires a non-empty substring");
                }
                filter = Some(val);
            } else if let Some(val) = take_flag_value(&arg, "--output", &mut iter)? {
                if val.is_empty() {
                    bail!("--output requires a non-empty output name");
                }
                output = Some(val);
            } else if let Some(val) = take_flag_value(&arg, "--config", &mut iter)? {
                if val.is_empty() {
                    bail!("--config requires a file path");
                }
                config_path = Some(PathBuf::from(val));
            } else if let Some(val) = take_flag_value(&arg, "--artifacts-dir", &mut iter)? {
                if val.is_empty() {
                    bail!("--artifacts-dir requires a directory path");
                }
                artifacts_dir = PathBuf::from(val);
            } else {
                bail!("unknown or unexpected argument `{arg}`");
            }
        }

        if !all && suites.is_empty() && !list {
            all = true;
        }

        Ok(CliParse::Args(Self {
            all,
            suites,
            filter,
            output,
            config_path,
            artifacts_dir,
            json,
            list,
        }))
    }
}

fn take_flag_value<I>(
    arg: &str,
    flag: &str,
    iter: &mut std::iter::Peekable<I>,
) -> anyhow::Result<Option<String>>
where
    I: Iterator<Item = OsString>,
{
    if arg == flag {
        let next = iter
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing value for `{flag}`"))?;
        let val = next
            .into_string()
            .map_err(|os| anyhow::anyhow!("non-UTF-8 value for `{flag}`: {:?}", os))?;
        return Ok(Some(val));
    }
    if let Some(rest) = arg.strip_prefix(flag) {
        if let Some(val) = rest.strip_prefix('=') {
            return Ok(Some(val.to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_suites_filter_output_config_and_defaults_to_all() {
        let default_run = match CliArgs::parse_from(["--json"]).unwrap() {
            CliParse::Args(a) => a,
            CliParse::Help => panic!("unexpected Help"),
        };
        assert_eq!(
            default_run,
            CliArgs {
                all: true,
                suites: vec![],
                filter: None,
                output: None,
                config_path: None,
                artifacts_dir: PathBuf::from(DEFAULT_ARTIFACTS_DIR),
                json: true,
                list: false,
            }
        );

        let list_only = match CliArgs::parse_from(["--list"]).unwrap() {
            CliParse::Args(a) => a,
            CliParse::Help => panic!("unexpected Help"),
        };
        assert!(!list_only.all);
        assert!(list_only.list);

        let specific = match CliArgs::parse_from([
            "--suite",
            "damage,occlusion",
            "--filter",
            "16x16",
            "--output",
            "DP-1",
            "--config=/tmp/config.kdl",
            "--artifacts-dir",
            "/tmp/out-artifacts",
        ])
        .unwrap()
        {
            CliParse::Args(a) => a,
            CliParse::Help => panic!("unexpected Help"),
        };
        assert_eq!(
            specific,
            CliArgs {
                all: false,
                suites: vec!["damage".to_string(), "occlusion".to_string()],
                filter: Some("16x16".to_string()),
                output: Some("DP-1".to_string()),
                config_path: Some(PathBuf::from("/tmp/config.kdl")),
                artifacts_dir: PathBuf::from("/tmp/out-artifacts"),
                json: false,
                list: false,
            }
        );

        assert_eq!(CliArgs::parse_from(["--help"]).unwrap(), CliParse::Help);
        assert!(CliArgs::parse_from(["--unknown"]).is_err());
        assert!(CliArgs::parse_from(["--suite"]).is_err());
        assert!(CliArgs::parse_from(["--suite", ","]).is_err());
    }
}
