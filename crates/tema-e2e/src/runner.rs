use std::{path::PathBuf, time::Instant};

use crate::cli::CliArgs;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Pass,
    Fail,
    Skip,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct TestMetrics {
    pub max_channel_diff: Option<u8>,
    pub diff_pixels: Option<u64>,
    pub damage_pct: Option<f32>,
    pub fps: Option<f32>,
    pub zero_copy_pct: Option<u8>,
    pub missed_vblanks: Option<u32>,
    pub safety_margin_us: Option<u32>,
    pub fd_delta: Option<i64>,
    pub rss_delta_kb: Option<i64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TestResult {
    pub name: String,
    pub suite: String,
    pub status: TestStatus,
    pub duration_ms: u64,
    pub metrics: TestMetrics,
    pub reason: Option<String>,
    pub artifacts: Vec<PathBuf>,
}

#[allow(dead_code)]
pub enum TestOutcome {
    Pass(TestMetrics),
    Fail { metrics: TestMetrics, reason: String, artifacts: Vec<PathBuf> },
    Skip { metrics: TestMetrics, reason: String },
}

pub struct TestCase<C> {
    pub name: &'static str,
    pub suite: &'static str,
    pub run: fn(&mut C) -> anyhow::Result<TestOutcome>,
}

pub fn select_tests<'a, C>(tests: &'a [TestCase<C>], args: &CliArgs) -> Vec<&'a TestCase<C>> {
    tests
        .iter()
        .filter(|t| {
            let suite_match = if args.all || args.suites.is_empty() {
                true
            } else {
                args.suites.iter().any(|s| s == t.suite)
            };
            let filter_match = match args.filter {
                Some(ref sub) => t.name.contains(sub.as_str()),
                None => true,
            };
            suite_match && filter_match
        })
        .collect()
}

pub fn run_tests<C, F>(
    tests: &[&TestCase<C>],
    ctx: &mut C,
    mut is_interrupted: F,
) -> Vec<TestResult>
where
    F: FnMut() -> bool,
{
    let mut results = Vec::with_capacity(tests.len());
    for test in tests {
        if is_interrupted() {
            results.push(TestResult {
                name: test.name.to_string(),
                suite: test.suite.to_string(),
                status: TestStatus::Skip,
                duration_ms: 0,
                metrics: TestMetrics::default(),
                reason: Some("interrupted by signal".to_string()),
                artifacts: Vec::new(),
            });
            continue;
        }

        let start = Instant::now();
        let outcome = (test.run)(ctx);
        let duration_ms = start.elapsed().as_millis() as u64;

        let result = match outcome {
            Ok(TestOutcome::Pass(metrics)) => TestResult {
                name: test.name.to_string(),
                suite: test.suite.to_string(),
                status: TestStatus::Pass,
                duration_ms,
                metrics,
                reason: None,
                artifacts: Vec::new(),
            },
            Ok(TestOutcome::Fail { metrics, reason, artifacts }) => TestResult {
                name: test.name.to_string(),
                suite: test.suite.to_string(),
                status: TestStatus::Fail,
                duration_ms,
                metrics,
                reason: Some(reason),
                artifacts,
            },
            Ok(TestOutcome::Skip { metrics, reason }) => TestResult {
                name: test.name.to_string(),
                suite: test.suite.to_string(),
                status: TestStatus::Skip,
                duration_ms,
                metrics,
                reason: Some(reason),
                artifacts: Vec::new(),
            },
            Err(err) => TestResult {
                name: test.name.to_string(),
                suite: test.suite.to_string(),
                status: TestStatus::Fail,
                duration_ms,
                metrics: TestMetrics::default(),
                reason: Some(format!("{err:#}")),
                artifacts: Vec::new(),
            },
        };
        results.push(result);
    }
    results
}

pub fn compute_exit_code(results: &[TestResult]) -> u8 {
    if results.iter().any(|r| r.status == TestStatus::Fail) {
        1
    } else {
        0
    }
}

pub fn format_table(results: &[TestResult]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;

    let _ =
        writeln!(out, "{:<6}  {:<12}  {:<42}  {:>8}  DETAILS", "STATUS", "SUITE", "TEST", "TIME");
    for r in results {
        let status_str = match r.status {
            TestStatus::Pass => {
                passed += 1;
                "PASS"
            }
            TestStatus::Fail => {
                failed += 1;
                "FAIL"
            }
            TestStatus::Skip => {
                skipped += 1;
                "SKIP"
            }
        };
        let mut details = Vec::new();
        if let Some(d) = r.metrics.max_channel_diff {
            details.push(format!("diff={d}"));
        }
        if let Some(pct) = r.metrics.damage_pct {
            details.push(format!("damage={pct:.3}%"));
        }
        if let Some(fps) = r.metrics.fps {
            details.push(format!("fps={fps:.1}"));
        }
        if let Some(ref reason) = r.reason {
            details.push(reason.clone());
        }
        if !r.artifacts.is_empty() {
            details.push(format!("artifacts={}", r.artifacts.len()));
        }
        let _ = writeln!(
            out,
            "{:<6}  {:<12}  {:<42}  {:>6}ms  {}",
            status_str,
            r.suite,
            r.name,
            r.duration_ms,
            details.join(" ")
        );
    }
    let _ = writeln!(out, "\nSummary: {passed} passed, {failed} failed, {skipped} skipped");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass_test(_: &mut ()) -> anyhow::Result<TestOutcome> {
        Ok(TestOutcome::Pass(TestMetrics::default()))
    }

    fn fail_test(_: &mut ()) -> anyhow::Result<TestOutcome> {
        Ok(TestOutcome::Fail {
            metrics: TestMetrics::default(),
            reason: "mismatch".to_string(),
            artifacts: vec![],
        })
    }

    fn skip_test(_: &mut ()) -> anyhow::Result<TestOutcome> {
        Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "unsupported".to_string(),
        })
    }

    #[test]
    fn runner_filters_by_suite_and_substring_and_computes_exit_code() {
        let cases = vec![
            TestCase { name: "damage_single_16x16", suite: "damage", run: pass_test },
            TestCase { name: "damage_double_16x16", suite: "damage", run: fail_test },
            TestCase {
                name: "occlusion_idle_zero_fps",
                suite: "occlusion",
                run: skip_test,
            },
        ];

        let args = CliArgs {
            all: false,
            suites: vec!["damage".to_string()],
            filter: Some("single".to_string()),
            output: None,
            config_path: None,
            artifacts_dir: PathBuf::from("/tmp/tema-e2e-artifacts"),
            json: false,
            list: false,
        };
        let selected = select_tests(&cases, &args);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "damage_single_16x16");

        let pass_results = run_tests(&selected, &mut (), || false);
        assert_eq!(compute_exit_code(&pass_results), 0);

        let all_args = CliArgs { all: true, suites: vec![], filter: None, ..args };
        let all_selected = select_tests(&cases, &all_args);
        assert_eq!(all_selected.len(), 3);
        let all_results = run_tests(&all_selected, &mut (), || false);
        assert_eq!(compute_exit_code(&all_results), 1);

        let only_skip = run_tests(&[&cases[2]], &mut (), || false);
        assert_eq!(only_skip[0].status, TestStatus::Skip);
        assert_eq!(compute_exit_code(&only_skip), 0);
    }
}
