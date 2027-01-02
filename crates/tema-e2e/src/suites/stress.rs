use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{bail, Context};

use {
    super::SuiteContext,
    crate::{
        ipc::{is_interrupted, ConfigOverrideSession},
        oracle::RectU,
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{PresentResult, TestWindow, WaylandTestClient},
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const WARMUP_CLIENT_COUNT: usize = 2;
const STRESS_CLIENT_COUNT: usize = 20;
const WARMUP_SETTLE: Duration = Duration::from_millis(250);
const FD_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const FD_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_RSS_GROWTH_KB: u64 = 64 * 1024;
const JOURNALCTL_FRAME_COUNT: usize = 30;
const DISK_CONFIG_SETTLE: Duration = Duration::from_millis(200);

const COLOR_BASELINE: [u8; 4] = [24, 48, 88, 255];
const COLOR_ACCENT_A: [u8; 4] = [235, 92, 52, 255];
const COLOR_ACCENT_B: [u8; 4] = [64, 212, 128, 255];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "stress_twenty_client_abrupt_disconnect_fd_and_rss_hygiene",
            suite: "stress",
            run: stress_twenty_client_abrupt_disconnect_fd_and_rss_hygiene,
        },
        TestCase {
            name: "stress_journalctl_zero_per_frame_warn_error_spam",
            suite: "stress",
            run: stress_journalctl_zero_per_frame_warn_error_spam,
        },
    ]
}

fn read_proc_fd_count(pid: u32) -> anyhow::Result<usize> {
    let path = format!("/proc/{pid}/fd");
    let entries = std::fs::read_dir(&path).with_context(|| format!("failed to read {path}"))?;
    let mut count = 0usize;
    for entry in entries {
        entry.with_context(|| format!("failed to iterate {path}"))?;
        count += 1;
    }
    Ok(count)
}

fn parse_vm_rss_kb(status: &str) -> anyhow::Result<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let value = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing value on VmRSS line: {line:?}"))?;
            let kb: u64 = value
                .parse()
                .with_context(|| format!("invalid VmRSS integer `{value}`"))?;
            return Ok(kb);
        }
    }
    bail!("VmRSS line not found in /proc/<pid>/status")
}

fn read_proc_vm_rss_kb(pid: u32) -> anyhow::Result<u64> {
    let path = format!("/proc/{pid}/status");
    let contents =
        std::fs::read_to_string(&path).with_context(|| format!("failed to read {path}"))?;
    parse_vm_rss_kb(&contents)
}

fn connect_map_and_abruptly_drop(color: [u8; 4]) -> anyhow::Result<()> {
    let mut client = WaylandTestClient::connect()?;
    let mut win = client.create_window(200, 150, "tema-e2e-stress-client")?;
    win.buffers[0].fill_rgba(color)?;
    let full = RectU {
        x: 0,
        y: 0,
        width: win.buffers[0].width,
        height: win.buffers[0].height,
    };
    match client.commit_and_wait_presented(&win, 0, &[full], PRESENT_TIMEOUT)? {
        PresentResult::Presented { .. } => {}
        PresentResult::Discarded => {
            bail!("stress client initial frame was discarded by compositor");
        }
    }
    // Intentionally drop `win` and `client` without calling `destroy_window` to
    // close the Unix socket abruptly and exercise compositor EOF teardown.
    drop(win);
    drop(client);
    Ok(())
}

fn stress_twenty_client_abrupt_disconnect_fd_and_rss_hygiene(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let Some(pid) = ctx.ipc.peer_pid() else {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "SO_PEERCRED peer PID unavailable".into(),
        });
    };

    let mut session = ConfigOverrideSession::new(ctx.config_path.clone())?;
    session.apply("animations { global enabled=#false }\n")?;
    if ctx.config_path.is_some() {
        std::thread::sleep(DISK_CONFIG_SETTLE);
    }
    ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

    let res = run_abrupt_disconnect_hygiene(ctx, pid);
    let restore_res = session.restore();
    if res.is_ok() {
        restore_res?;
        if ctx.config_path.is_some() {
            std::thread::sleep(DISK_CONFIG_SETTLE);
        }
        ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
    }
    res
}

fn run_abrupt_disconnect_hygiene(
    ctx: &mut SuiteContext<'_>,
    pid: u32,
) -> anyhow::Result<TestOutcome> {
    for i in 0..WARMUP_CLIENT_COUNT {
        if is_interrupted() {
            return Ok(TestOutcome::Skip {
                metrics: TestMetrics::default(),
                reason: "interrupted by signal".into(),
            });
        }
        let color = if i % 2 == 0 { COLOR_ACCENT_A } else { COLOR_ACCENT_B };
        connect_map_and_abruptly_drop(color)?;
    }

    std::thread::sleep(WARMUP_SETTLE);
    ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

    let fd_before = read_proc_fd_count(pid)?;
    let rss_before = read_proc_vm_rss_kb(pid)?;

    for i in 0..STRESS_CLIENT_COUNT {
        if is_interrupted() {
            return Ok(TestOutcome::Skip {
                metrics: TestMetrics::default(),
                reason: "interrupted by signal".into(),
            });
        }
        let color = if i % 2 == 0 { COLOR_ACCENT_A } else { COLOR_ACCENT_B };
        connect_map_and_abruptly_drop(color)
            .with_context(|| format!("stress client iteration {i} failed"))?;
    }

    let deadline = Instant::now() + FD_POLL_TIMEOUT;
    let mut fd_after = read_proc_fd_count(pid)?;
    while fd_after > fd_before && Instant::now() < deadline {
        std::thread::sleep(FD_POLL_INTERVAL);
        ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
        fd_after = read_proc_fd_count(pid)?;
    }
    let rss_after = read_proc_vm_rss_kb(pid)?;

    let fd_delta = fd_after as i64 - fd_before as i64;
    let rss_delta_kb = rss_after as i64 - rss_before as i64;
    let rss_growth_kb = rss_after.saturating_sub(rss_before);
    let metrics = TestMetrics {
        fd_delta: Some(fd_delta),
        rss_delta_kb: Some(rss_delta_kb),
        ..TestMetrics::default()
    };

    let fd_leaked = fd_after > fd_before;
    let rss_exceeded = rss_growth_kb > MAX_RSS_GROWTH_KB;
    if fd_leaked || rss_exceeded {
        let mut reasons = Vec::new();
        if fd_leaked {
            reasons.push(format!(
                "compositor FD count grew from {fd_before} to {fd_after} (fd_delta={fd_delta})"
            ));
        }
        if rss_exceeded {
            reasons.push(format!(
                "compositor VmRSS grew by {rss_growth_kb} kB ({rss_before} -> {rss_after} kB, limit {MAX_RSS_GROWTH_KB} kB)"
            ));
        }
        return Ok(TestOutcome::Fail {
            metrics,
            reason: reasons.join("; "),
            artifacts: Vec::new(),
        });
    }

    Ok(TestOutcome::Pass(metrics))
}

fn clamped_toggle_rect(win: &TestWindow) -> anyhow::Result<RectU> {
    let w = win.buffers[0].width.min(win.buffers[1].width);
    let h = win.buffers[0].height.min(win.buffers[1].height);
    let rw = 16.min(w);
    let rh = 16.min(h);
    if rw == 0 || rh == 0 {
        bail!("window buffer has zero dimension ({w}x{h})");
    }
    let x = 32.min(w - rw);
    let y = 32.min(h - rh);
    Ok(RectU { x, y, width: rw, height: rh })
}

fn parse_journalctl_warn_error_lines(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "-- No entries --")
        .collect()
}

fn with_window<F>(
    ctx: &mut SuiteContext<'_>,
    width: u32,
    height: u32,
    title: &str,
    f: F,
) -> anyhow::Result<TestOutcome>
where
    F: FnOnce(&mut SuiteContext<'_>, &mut TestWindow) -> anyhow::Result<TestOutcome>,
{
    let mut win = ctx.wl.create_window(width, height, title)?;
    let res = f(ctx, &mut win);
    let destroy_res = ctx.wl.destroy_window(win);
    if let Err(err) = destroy_res {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let rt_res = ctx.wl.roundtrip(PRESENT_TIMEOUT);
        if let Err(err) = rt_res {
            if res.is_ok() {
                return Err(err);
            }
        }
    }
    res
}

fn stress_journalctl_zero_per_frame_warn_error_spam(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let service_active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "tema.service"])
        .status()
        .is_ok_and(|s| s.success());
    if !service_active {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "tema.service not active under systemd --user".into(),
        });
    }

    let journalctl_available = Command::new("journalctl")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !journalctl_available {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "journalctl unavailable".into(),
        });
    }

    let date_out = Command::new("date")
        .arg("+%Y-%m-%d %H:%M:%S.%6N")
        .output()
        .context("failed to execute `date` for journalctl cursor")?;
    if !date_out.status.success() {
        bail!("`date` exited with status {}", date_out.status);
    }
    let timestamp = String::from_utf8(date_out.stdout)
        .context("`date` output was not valid UTF-8")?
        .trim()
        .to_string();

    let commit_outcome = with_window(ctx, 400, 300, "tema-e2e-stress-journalctl", |ctx, win| {
        win.buffers[0].fill_rgba(COLOR_BASELINE)?;
        win.buffers[1].fill_rgba(COLOR_BASELINE)?;
        let full = RectU {
            x: 0,
            y: 0,
            width: win.buffers[0].width,
            height: win.buffers[0].height,
        };
        match ctx
            .wl
            .commit_and_wait_presented(win, 0, &[full], PRESENT_TIMEOUT)?
        {
            PresentResult::Presented { .. } => {}
            PresentResult::Discarded => {
                bail!("initial map commit was discarded by compositor");
            }
        }

        let toggle_rect = clamped_toggle_rect(win)?;
        for i in 0..JOURNALCTL_FRAME_COUNT {
            if is_interrupted() {
                return Ok(TestOutcome::Skip {
                    metrics: TestMetrics::default(),
                    reason: "interrupted by signal".into(),
                });
            }
            let buf_idx = (i + 1) % 2;
            let color = if i % 2 == 0 { COLOR_ACCENT_A } else { COLOR_ACCENT_B };
            win.buffers[buf_idx].fill_rect_rgba(toggle_rect, color)?;
            match ctx
                .wl
                .commit_and_wait_presented(win, buf_idx, &[toggle_rect], PRESENT_TIMEOUT)?
            {
                PresentResult::Presented { .. } => {}
                PresentResult::Discarded => {
                    bail!("frame {i} commit on buffer {buf_idx} was discarded by compositor");
                }
            }
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })?;

    if !matches!(commit_outcome, TestOutcome::Pass(_)) {
        return Ok(commit_outcome);
    }

    let output = Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "tema.service",
            "--since",
            &timestamp,
            "-p",
            "warning..emerg",
            "--no-pager",
            "--output=cat",
        ])
        .output()
        .context("failed to execute journalctl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("journalctl exited with status {}: {}", output.status, stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let offending = parse_journalctl_warn_error_lines(&stdout);
    if !offending.is_empty() {
        let preview: Vec<&str> = offending.iter().copied().take(5).collect();
        return Ok(TestOutcome::Fail {
            metrics: TestMetrics::default(),
            reason: format!(
                "observed {} warning/error journalctl lines for tema.service: {}",
                offending.len(),
                preview.join(" | ")
            ),
            artifacts: Vec::new(),
        });
    }

    Ok(TestOutcome::Pass(TestMetrics::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stress_suite_registers_two_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 2);
        assert!(registered.iter().all(|t| t.suite == "stress"));
        assert_eq!(registered[0].name, "stress_twenty_client_abrupt_disconnect_fd_and_rss_hygiene");
        assert_eq!(registered[1].name, "stress_journalctl_zero_per_frame_warn_error_spam");
    }

    #[test]
    fn parse_vm_rss_kb_extracts_value_from_proc_status() {
        let sample = "\
Name:\ttema
Umask:\t0022
State:\tS (sleeping)
VmPeak:\t  512000 kB
VmSize:\t  480000 kB
VmRSS:\t  123456 kB
RssAnon:\t   65432 kB
";
        assert_eq!(parse_vm_rss_kb(sample).unwrap(), 123_456);
        assert!(parse_vm_rss_kb("Name:\ttema\nVmSize:\t100 kB\n").is_err());
    }
}
