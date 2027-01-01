use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use {
    super::{notify_wakeup, update_snapshot, SharedDbusSnapshot},
    crate::printers::{
        helper, ipp, PpdCatalog, PrinterCommand, PrinterOptions, PrintersError,
        PrintersServiceStatus, CUPS_SOCKET_PATH,
    },
    tema_dbus::blocking::BlockingClient,
};

const PRINTER_DBUS_TIMEOUT: Duration = Duration::from_secs(120);

static PRINTER_OP_LOCK: Mutex<()> = Mutex::new(());

fn command_needs_dbus(cmd: &PrinterCommand) -> bool {
    match cmd {
        PrinterCommand::Refresh
        | PrinterCommand::DiscoverDevices
        | PrinterCommand::AddPrinter { .. }
        | PrinterCommand::DeletePrinter { .. }
        | PrinterCommand::SetDefault { .. }
        | PrinterCommand::SetEnabled { .. }
        | PrinterCommand::SetAcceptJobs { .. }
        | PrinterCommand::ResumePrinter { .. }
        | PrinterCommand::SetShared { .. }
        | PrinterCommand::UpdateDetails { .. }
        | PrinterCommand::SaveOptions { .. }
        | PrinterCommand::CancelJob { .. }
        | PrinterCommand::HoldJob { .. }
        | PrinterCommand::ResumeJob { .. }
        | PrinterCommand::RestartJob { .. } => true,
        PrinterCommand::RefreshJobs
        | PrinterCommand::LoadPpds
        | PrinterCommand::LoadPrinterOptions { .. }
        | PrinterCommand::PrintTestPage { .. }
        | PrinterCommand::ClearFeedback => false,
    }
}

fn is_printer_mutation(cmd: &PrinterCommand) -> bool {
    match cmd {
        PrinterCommand::PrintTestPage { .. }
        | PrinterCommand::AddPrinter { .. }
        | PrinterCommand::DeletePrinter { .. }
        | PrinterCommand::SetDefault { .. }
        | PrinterCommand::SetEnabled { .. }
        | PrinterCommand::SetAcceptJobs { .. }
        | PrinterCommand::ResumePrinter { .. }
        | PrinterCommand::SetShared { .. }
        | PrinterCommand::UpdateDetails { .. }
        | PrinterCommand::SaveOptions { .. }
        | PrinterCommand::CancelJob { .. }
        | PrinterCommand::HoldJob { .. }
        | PrinterCommand::ResumeJob { .. }
        | PrinterCommand::RestartJob { .. } => true,
        PrinterCommand::Refresh
        | PrinterCommand::RefreshJobs
        | PrinterCommand::DiscoverDevices
        | PrinterCommand::LoadPpds
        | PrinterCommand::LoadPrinterOptions { .. }
        | PrinterCommand::ClearFeedback => false,
    }
}

/// Spawns a detached worker thread (`"tema-printers-op"`) to run a printer command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_printer_command(
    snapshot: SharedDbusSnapshot,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: PrinterCommand,
) {
    if matches!(cmd, PrinterCommand::ClearFeedback) {
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            if snap.printers.last_error.is_none() && snap.printers.last_notice.is_none() {
                return false;
            }
            let printers = snap.printers_mut();
            printers.last_error = None;
            printers.last_notice = None;
            true
        });
        return;
    }

    if matches!(cmd, PrinterCommand::RefreshJobs) {
        if PRINTER_OP_LOCK.try_lock().is_err() {
            return;
        }
        let skip = {
            let snap = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            snap.printers.busy || snap.printers.discovering
        };
        if skip {
            return;
        }
    }

    let set_discovering = matches!(cmd, PrinterCommand::DiscoverDevices);
    if set_discovering {
        let already_discovering = {
            let mut guard = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.printers.discovering {
                true
            } else {
                let printers = Arc::make_mut(&mut *guard).printers_mut();
                printers.discovering = true;
                printers.discovery_error = None;
                false
            }
        };
        if already_discovering {
            return;
        }
        notify_wakeup(wakeup_write_fd.as_deref());
    }

    let set_busy = is_printer_mutation(&cmd);
    if set_busy {
        let already_busy = {
            let mut guard = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.printers.busy {
                true
            } else {
                let printers = Arc::make_mut(&mut *guard).printers_mut();
                printers.busy = true;
                printers.last_error = None;
                printers.last_notice = None;
                false
            }
        };
        if already_busy {
            return;
        }
        notify_wakeup(wakeup_write_fd.as_deref());
    }

    let snapshot_for_thread = Arc::clone(&snapshot);
    let wakeup_for_thread = wakeup_write_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-printers-op".to_string())
        .spawn(move || {
            let _guard = PRINTER_OP_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut system_client = if command_needs_dbus(&cmd) {
                BlockingClient::connect_system(PRINTER_DBUS_TIMEOUT).ok()
            } else {
                None
            };
            execute_printer_command(
                system_client.as_mut(),
                Path::new(CUPS_SOCKET_PATH),
                &snapshot_for_thread,
                wakeup_for_thread.as_deref(),
                cmd,
            );
        })
    {
        log::warn!("failed to spawn tema-printers-op thread: {err}");
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            let printers = snap.printers_mut();
            if set_discovering {
                printers.discovering = false;
            }
            if set_busy {
                printers.busy = false;
            }
            printers.last_error = Some(format!("Failed to start printer worker: {err}"));
            true
        });
    }
}

fn apply_refreshed_printers_and_jobs(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    socket_path: &Path,
    helper_available: Option<bool>,
) {
    match ipp::get_printers(socket_path) {
        Ok(printers) => {
            let jobs_res = ipp::get_jobs(socket_path);
            if let Err(ref err) = jobs_res {
                log::debug!("failed to refresh CUPS jobs: {err}");
            }
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let mut next = (*snap.printers).clone();
                next.service_status = PrintersServiceStatus::Available;
                if let Some(avail) = helper_available {
                    next.cups_pk_helper_available = Some(avail);
                }
                next.printers = printers;
                if let Ok(jobs) = jobs_res {
                    next.jobs = jobs;
                }
                if *snap.printers != next {
                    snap.printers = Arc::new(next);
                    true
                } else {
                    false
                }
            });
        }
        Err(err) => {
            let status = match err {
                PrintersError::CupsUnavailable(_) => PrintersServiceStatus::CupsUnavailable,
                _ => PrintersServiceStatus::Error,
            };
            log::debug!("failed to refresh CUPS printers: {err}");
            let err_msg = (status == PrintersServiceStatus::Error).then(|| err.to_string());
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let mut next = (*snap.printers).clone();
                next.service_status = status;
                if let Some(avail) = helper_available {
                    next.cups_pk_helper_available = Some(avail);
                }
                next.printers.clear();
                next.jobs.clear();
                if let Some(msg) = err_msg {
                    next.last_error = Some(msg);
                }
                if *snap.printers != next {
                    snap.printers = Arc::new(next);
                    true
                } else {
                    false
                }
            });
        }
    }
}

/// Executes a [`PrinterCommand`] against CUPS IPP and `cups-pk-helper`, updating [`DbusSnapshot`].
pub(super) fn execute_printer_command(
    system_client: Option<&mut BlockingClient>,
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PrinterCommand,
) {
    match cmd {
        PrinterCommand::Refresh => {
            let helper_available = match system_client {
                Some(client) => helper::check_helper_available(client),
                None => false,
            };
            apply_refreshed_printers_and_jobs(
                snapshot,
                wakeup_write_fd,
                socket_path,
                Some(helper_available),
            );
        }
        PrinterCommand::RefreshJobs => {
            let prev_job_count = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .printers
                .jobs
                .len();
            match ipp::get_jobs(socket_path) {
                Ok(jobs) => {
                    let refreshed_printers = if prev_job_count > jobs.len() {
                        match ipp::get_printers(socket_path) {
                            Ok(printers) => Some(printers),
                            Err(err) => {
                                log::debug!(
                                    "failed to refresh CUPS printers after job completion: {err}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let jobs_changed = snap.printers.jobs != jobs;
                        let printers_changed = refreshed_printers
                            .as_ref()
                            .is_some_and(|p| snap.printers.printers != *p);
                        if !jobs_changed && !printers_changed {
                            return false;
                        }
                        let snap_printers = snap.printers_mut();
                        if jobs_changed {
                            snap_printers.jobs = jobs;
                        }
                        if let Some(printers) = refreshed_printers {
                            if printers_changed {
                                snap_printers.printers = printers;
                            }
                        }
                        true
                    });
                }
                Err(err) => {
                    log::debug!("failed to refresh CUPS jobs: {err}");
                }
            }
        }
        PrinterCommand::DiscoverDevices => {
            let Some(client) = system_client else {
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    let printers = snap.printers_mut();
                    printers.discovering = false;
                    printers.discovery_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };

            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let printers = snap.printers_mut();
                printers.discovering = true;
                printers.discovery_error = None;
                true
            });

            match helper::devices_get(client, 10) {
                Ok(devices) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.discovering = false;
                        printers.discovered = devices;
                        printers.discovery_error = None;
                        printers.cups_pk_helper_available = Some(true);
                        true
                    });
                }
                Err(err) => {
                    let helper_missing = matches!(err, PrintersError::HelperUnavailable(_));
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.discovering = false;
                        printers.discovery_error = Some(err.to_string());
                        if helper_missing {
                            printers.cups_pk_helper_available = Some(false);
                        }
                        true
                    });
                }
            }
        }
        PrinterCommand::LoadPpds => {
            let should_load = {
                let mut guard = snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !guard.printers.ppds.entries.is_empty() || guard.printers.ppds_loading {
                    false
                } else {
                    let printers = Arc::make_mut(&mut *guard).printers_mut();
                    printers.ppds_loading = true;
                    printers.ppds_error = None;
                    true
                }
            };
            if !should_load {
                return;
            }
            notify_wakeup(wakeup_write_fd);

            match ipp::get_ppds(socket_path) {
                Ok(entries) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.ppds_loading = false;
                        printers.ppds_error = None;
                        printers.ppds = PpdCatalog {
                            generation: printers.ppds.generation.wrapping_add(1),
                            entries: Arc::new(entries),
                        };
                        true
                    });
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.ppds_loading = false;
                        printers.ppds_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::LoadPrinterOptions { name } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.printers_mut().options_loading_for = Some(name.clone());
                true
            });

            match ipp::get_printer_options(socket_path, &name) {
                Ok(opts) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.loaded_options.insert(name.clone(), opts);
                        if printers.options_loading_for.as_deref() == Some(name.as_str()) {
                            printers.options_loading_for = None;
                        }
                        true
                    });
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        if printers.options_loading_for.as_deref() == Some(name.as_str()) {
                            printers.options_loading_for = None;
                        }
                        printers.last_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::PrintTestPage { name } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let printers = snap.printers_mut();
                printers.busy = true;
                printers.last_error = None;
                printers.last_notice = None;
                true
            });

            match ipp::print_test_page(socket_path, &name) {
                Ok(job_id) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.busy = false;
                        printers.last_notice =
                            Some(format!("Sent test page to {name} (job #{job_id})"));
                        true
                    });
                    apply_refreshed_printers_and_jobs(snapshot, wakeup_write_fd, socket_path, None);
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        let printers = snap.printers_mut();
                        printers.busy = false;
                        printers.last_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::ClearFeedback => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.printers.last_error.is_none() && snap.printers.last_notice.is_none() {
                    return false;
                }
                let printers = snap.printers_mut();
                printers.last_error = None;
                printers.last_notice = None;
                true
            });
        }
        mutation => {
            execute_helper_mutation(
                system_client,
                socket_path,
                snapshot,
                wakeup_write_fd,
                mutation,
            );
        }
    }
}

fn execute_helper_mutation(
    system_client: Option<&mut BlockingClient>,
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PrinterCommand,
) {
    let Some(client) = system_client else {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let printers = snap.printers_mut();
            printers.busy = false;
            printers.last_error = Some("System D-Bus unavailable".to_string());
            printers.last_notice = None;
            true
        });
        return;
    };

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let printers = snap.printers_mut();
        printers.busy = true;
        printers.last_error = None;
        printers.last_notice = None;
        true
    });

    let mut deleted_name: Option<String> = None;
    let mut reload_options_for: Option<String> = None;
    let mut needs_options_reload_on_error: Option<String> = None;
    let mut notice: Option<String> = None;

    let res = match cmd {
        PrinterCommand::AddPrinter { name, uri, ppd, info, location } => {
            let r = helper::printer_add_and_enable(client, &name, &uri, &ppd, &info, &location);
            if r.is_ok() {
                notice = Some(format!("Added printer {name}"));
            }
            r
        }
        PrinterCommand::DeletePrinter { name } => {
            let r = helper::printer_delete(client, &name);
            if r.is_ok() {
                notice = Some(format!("Removed printer {name}"));
                deleted_name = Some(name);
            }
            r
        }
        PrinterCommand::SetDefault { name } => {
            let r = helper::printer_set_default(client, &name);
            if r.is_ok() {
                notice = Some(format!("Set {name} as default printer"));
            }
            r
        }
        PrinterCommand::SetEnabled { name, enabled } => {
            let r = helper::printer_set_enabled(client, &name, enabled);
            if r.is_ok() {
                notice = Some(if enabled {
                    format!("Enabled printer {name}")
                } else {
                    format!("Paused printer {name}")
                });
            }
            r
        }
        PrinterCommand::SetAcceptJobs { name, accepting } => {
            let r = helper::printer_set_accept_jobs(client, &name, accepting);
            if r.is_ok() {
                notice = Some(if accepting {
                    format!("{name} is now accepting jobs")
                } else {
                    format!("{name} is now rejecting jobs")
                });
            }
            r
        }
        PrinterCommand::ResumePrinter { name } => {
            let r = match helper::printer_set_enabled(client, &name, true) {
                Ok(()) => helper::printer_set_accept_jobs(client, &name, true),
                Err(err) => Err(err),
            };
            if r.is_ok() {
                notice = Some(format!("Resumed printer {name}"));
            }
            r
        }
        PrinterCommand::SetShared { name, shared } => {
            let r = helper::printer_set_shared(client, &name, shared);
            if r.is_ok() {
                notice = Some(if shared {
                    format!("Shared printer {name}")
                } else {
                    format!("Stopped sharing printer {name}")
                });
            }
            r
        }
        PrinterCommand::UpdateDetails { name, info, location, device_uri, shared, new_ppd } => {
            needs_options_reload_on_error = Some(name.clone());
            let r = helper::printer_update_details(
                client,
                &name,
                &info,
                &location,
                &device_uri,
                shared,
                new_ppd.as_deref(),
            );
            if r.is_ok() {
                notice = Some(format!("Updated printer {name}"));
                reload_options_for = Some(name);
            }
            r
        }
        PrinterCommand::SaveOptions { name, changes } => {
            needs_options_reload_on_error = Some(name.clone());
            let r = helper::printer_save_options(client, &name, &changes);
            if r.is_ok() {
                notice = Some(format!("Saved printing options for {name}"));
                reload_options_for = Some(name);
            }
            r
        }
        PrinterCommand::CancelJob { job_id } => {
            let r = helper::job_cancel(client, job_id);
            if r.is_ok() {
                notice = Some(format!("Canceled job #{job_id}"));
            }
            r
        }
        PrinterCommand::HoldJob { job_id } => {
            let r = helper::job_hold(client, job_id);
            if r.is_ok() {
                notice = Some(format!("Held job #{job_id}"));
            }
            r
        }
        PrinterCommand::ResumeJob { job_id } => {
            let r = helper::job_resume(client, job_id);
            if r.is_ok() {
                notice = Some(format!("Resumed job #{job_id}"));
            }
            r
        }
        PrinterCommand::RestartJob { job_id } => {
            let r = helper::job_restart(client, job_id);
            if r.is_ok() {
                notice = Some(format!("Restarted job #{job_id}"));
            }
            r
        }
        PrinterCommand::Refresh
        | PrinterCommand::RefreshJobs
        | PrinterCommand::DiscoverDevices
        | PrinterCommand::LoadPpds
        | PrinterCommand::LoadPrinterOptions { .. }
        | PrinterCommand::PrintTestPage { .. }
        | PrinterCommand::ClearFeedback => return,
    };

    match res {
        Ok(()) => {
            let reloaded_opts: Option<(String, PrinterOptions)> =
                reload_options_for.and_then(|printer_name| {
                    match ipp::get_printer_options(socket_path, &printer_name) {
                        Ok(opts) => Some((printer_name, opts)),
                        Err(err) => {
                            log::debug!(
                                "failed to reload options for printer {printer_name}: {err}"
                            );
                            None
                        }
                    }
                });

            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let printers = snap.printers_mut();
                printers.busy = false;
                printers.cups_pk_helper_available = Some(true);
                printers.last_notice = notice;
                if let Some(name) = deleted_name {
                    printers.loaded_options.remove(&name);
                }
                if let Some((name, opts)) = reloaded_opts {
                    printers.loaded_options.insert(name, opts);
                }
                true
            });

            apply_refreshed_printers_and_jobs(snapshot, wakeup_write_fd, socket_path, None);
        }
        Err(err) => {
            let helper_missing = matches!(err, PrintersError::HelperUnavailable(_));
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let printers = snap.printers_mut();
                printers.busy = false;
                printers.last_error = Some(err.to_string());
                if helper_missing {
                    printers.cups_pk_helper_available = Some(false);
                }
                true
            });
            if !helper_missing {
                apply_refreshed_printers_and_jobs(snapshot, wakeup_write_fd, socket_path, None);
                if let Some(printer_name) = needs_options_reload_on_error {
                    match ipp::get_printer_options(socket_path, &printer_name) {
                        Ok(opts) => {
                            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                                snap.printers_mut()
                                    .loaded_options
                                    .insert(printer_name, opts);
                                true
                            });
                        }
                        Err(reload_err) => {
                            log::debug!(
                                "failed to reload options for printer {printer_name}: {reload_err}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::create_wakeup_pipe, std::os::fd::AsRawFd};

    fn drain_fd(fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 64];
        let mut total = 0usize;
        loop {
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
                continue;
            }
            break;
        }
        total
    }

    #[test]
    fn clear_feedback_clears_error_and_notice() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let printers = snap.printers_mut();
            printers.last_error = Some("Something failed".to_string());
            printers.last_notice = Some("Something succeeded".to_string());
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        execute_printer_command(
            None,
            Path::new("/nonexistent/cups.sock"),
            &snapshot,
            Some(&write_fd),
            PrinterCommand::ClearFeedback,
        );

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.printers.last_error, None);
        assert_eq!(snap.printers.last_notice, None);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn refresh_against_missing_socket_marks_cups_unavailable() {
        use crate::dbus::{new_shared_snapshot, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        let missing =
            std::env::temp_dir().join(format!("tema-printers-missing-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&missing);

        execute_printer_command(
            None,
            &missing,
            &snapshot,
            Some(&write_fd),
            PrinterCommand::Refresh,
        );

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.printers.service_status, PrintersServiceStatus::CupsUnavailable);
        assert_eq!(snap.printers.cups_pk_helper_available, Some(false));
        assert!(snap.printers.printers.is_empty());
        assert!(snap.printers.jobs.is_empty());
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn discover_devices_and_mutations_without_system_conn_report_error() {
        use crate::dbus::{new_shared_snapshot, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let missing = Path::new("/nonexistent/cups.sock");

        execute_printer_command(None, missing, &snapshot, None, PrinterCommand::DiscoverDevices);
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.printers.discovering);
            assert_eq!(snap.printers.discovery_error.as_deref(), Some("System D-Bus unavailable"));
        }

        execute_printer_command(
            None,
            missing,
            &snapshot,
            None,
            PrinterCommand::SetDefault { name: "hp".to_string() },
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.printers.busy);
            assert_eq!(snap.printers.last_error.as_deref(), Some("System D-Bus unavailable"));
        }
    }

    #[test]
    fn load_ppds_returns_early_when_already_loaded_or_loading() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.printers_mut().ppds_loading = true;
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        execute_printer_command(
            None,
            Path::new("/nonexistent/cups.sock"),
            &snapshot,
            Some(&write_fd),
            PrinterCommand::LoadPpds,
        );
        assert_eq!(drain_fd(&read_fd), 0);
        assert!(snapshot.lock().unwrap().printers.ppds_loading);
        assert_eq!(snapshot.lock().unwrap().printers.ppds_error, None);
    }

    fn read_http_request(stream: &mut std::os::unix::net::UnixStream) -> Vec<u8> {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "EOF before HTTP headers");
            buf.extend_from_slice(&tmp[..n]);
        };
        let header_str = std::str::from_utf8(&buf[..header_end + 2]).unwrap();
        let content_length = header_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_length {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "EOF before HTTP body");
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_length);
        body
    }

    fn write_ipp_http_response(stream: &mut std::os::unix::net::UnixStream, payload: &[u8]) {
        use std::io::Write;
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(hdr.as_bytes()).unwrap();
        stream.write_all(payload).unwrap();
        stream.flush().unwrap();
    }

    fn push_ipp_attr(buf: &mut Vec<u8>, tag: u8, name: &str, value: &[u8]) {
        buf.push(tag);
        buf.extend_from_slice(&(name.len() as u16).to_be_bytes());
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
        buf.extend_from_slice(value);
    }

    fn build_ipp_response_header(status: u16, req_id: i32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[2, 0]);
        buf.extend_from_slice(&status.to_be_bytes());
        buf.extend_from_slice(&req_id.to_be_bytes());
        buf.push(ipp::TAG_OPERATION_ATTRIBUTES);
        push_ipp_attr(&mut buf, ipp::VAL_CHARSET, "attributes-charset", b"utf-8");
        buf
    }

    #[test]
    fn spawn_clear_feedback_is_sync_and_busy_guards_duplicate_mutations() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let printers = snap.printers_mut();
            printers.busy = true;
            printers.last_error = Some("Previous error".to_string());
            printers.last_notice = Some("Previous notice".to_string());
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_fd = Arc::new(write_fd);

        // ClearFeedback runs synchronously even while busy == true.
        spawn_printer_command(
            Arc::clone(&snapshot),
            Some(Arc::clone(&write_fd)),
            PrinterCommand::ClearFeedback,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.printers.last_error, None);
            assert_eq!(snap.printers.last_notice, None);
            assert!(snap.printers.busy);
        }
        assert!(drain_fd(&read_fd) > 0);

        // While busy == true, duplicate mutations and RefreshJobs return early without spawning.
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let printers = snap.printers_mut();
            printers.last_error = Some("Keep error".to_string());
            printers.last_notice = Some("Keep notice".to_string());
        });
        spawn_printer_command(
            Arc::clone(&snapshot),
            Some(Arc::clone(&write_fd)),
            PrinterCommand::ResumePrinter { name: "Office".to_string() },
        );
        spawn_printer_command(
            Arc::clone(&snapshot),
            Some(Arc::clone(&write_fd)),
            PrinterCommand::RefreshJobs,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.printers.busy);
            assert_eq!(snap.printers.last_error.as_deref(), Some("Keep error"));
            assert_eq!(snap.printers.last_notice.as_deref(), Some("Keep notice"));
        }
        assert_eq!(drain_fd(&read_fd), 0);

        // While discovering == true, duplicate DiscoverDevices and RefreshJobs return early.
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let printers = snap.printers_mut();
            printers.busy = false;
            printers.discovering = true;
            printers.discovery_error = Some("Keep discovery error".to_string());
        });
        spawn_printer_command(
            Arc::clone(&snapshot),
            Some(Arc::clone(&write_fd)),
            PrinterCommand::DiscoverDevices,
        );
        spawn_printer_command(
            Arc::clone(&snapshot),
            Some(Arc::clone(&write_fd)),
            PrinterCommand::RefreshJobs,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.printers.discovering);
            assert_eq!(snap.printers.discovery_error.as_deref(), Some("Keep discovery error"));
        }
        assert_eq!(drain_fd(&read_fd), 0);
    }

    #[test]
    fn refresh_jobs_refreshes_printers_when_job_count_drops() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "tema-printers-refresh-jobs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("cups.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            // Request 1: OP_GET_JOBS returns 1 active job (count unchanged: 1 -> 1).
            {
                let (mut stream, _) = listener.accept().unwrap();
                let body = read_http_request(&mut stream);
                let op_id = u16::from_be_bytes([body[2], body[3]]);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                assert_eq!(op_id, ipp::OP_GET_JOBS);

                let mut resp = build_ipp_response_header(ipp::STATUS_OK, req_id);
                resp.push(ipp::TAG_JOB_ATTRIBUTES);
                push_ipp_attr(&mut resp, ipp::VAL_INTEGER, "job-id", &7i32.to_be_bytes());
                push_ipp_attr(
                    &mut resp,
                    ipp::VAL_URI,
                    "job-printer-uri",
                    b"ipp://localhost:631/printers/Office",
                );
                push_ipp_attr(&mut resp, ipp::VAL_NAME_WITHOUT_LANG, "job-name", b"Report");
                push_ipp_attr(&mut resp, ipp::VAL_ENUM, "job-state", &5i32.to_be_bytes());
                resp.push(ipp::TAG_END_OF_ATTRIBUTES);
                write_ipp_http_response(&mut stream, &resp);
            }

            // Request 2: OP_GET_JOBS returns 0 jobs (count drops: 1 -> 0).
            {
                let (mut stream, _) = listener.accept().unwrap();
                let body = read_http_request(&mut stream);
                let op_id = u16::from_be_bytes([body[2], body[3]]);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                assert_eq!(op_id, ipp::OP_GET_JOBS);

                let mut resp = build_ipp_response_header(ipp::STATUS_CLIENT_NOT_FOUND, req_id);
                resp.push(ipp::TAG_END_OF_ATTRIBUTES);
                write_ipp_http_response(&mut stream, &resp);
            }

            // Request 3 & 4: triggered automatically by get_printers(socket_path).
            {
                let (mut stream, _) = listener.accept().unwrap();
                let body = read_http_request(&mut stream);
                let op_id = u16::from_be_bytes([body[2], body[3]]);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                assert_eq!(op_id, ipp::OP_CUPS_GET_DEFAULT);

                let mut resp = build_ipp_response_header(ipp::STATUS_OK, req_id);
                resp.push(ipp::TAG_PRINTER_ATTRIBUTES);
                push_ipp_attr(&mut resp, ipp::VAL_NAME_WITHOUT_LANG, "printer-name", b"Office");
                resp.push(ipp::TAG_END_OF_ATTRIBUTES);
                write_ipp_http_response(&mut stream, &resp);
            }

            {
                let (mut stream, _) = listener.accept().unwrap();
                let body = read_http_request(&mut stream);
                let op_id = u16::from_be_bytes([body[2], body[3]]);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                assert_eq!(op_id, ipp::OP_CUPS_GET_PRINTERS);

                let mut resp = build_ipp_response_header(ipp::STATUS_OK, req_id);
                resp.push(ipp::TAG_PRINTER_ATTRIBUTES);
                push_ipp_attr(&mut resp, ipp::VAL_NAME_WITHOUT_LANG, "printer-name", b"Office");
                push_ipp_attr(&mut resp, ipp::VAL_ENUM, "printer-state", &3i32.to_be_bytes());
                resp.push(ipp::TAG_END_OF_ATTRIBUTES);
                write_ipp_http_response(&mut stream, &resp);
            }
        });

        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let printers = snap.printers_mut();
            printers.printers = vec![crate::printers::PrinterInfo {
                name: "Office".to_string(),
                state: crate::printers::PrinterState::Processing,
                ..Default::default()
            }];
            printers.jobs = vec![crate::printers::PrintJob {
                id: 7,
                printer_name: "Office".to_string(),
                title: "Report".to_string(),
                state: crate::printers::JobState::Processing,
                ..Default::default()
            }];
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        // First RefreshJobs: count stays at 1 -> does NOT call get_printers.
        execute_printer_command(
            None,
            &sock_path,
            &snapshot,
            Some(&write_fd),
            PrinterCommand::RefreshJobs,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.printers.jobs.len(), 1);
            assert_eq!(snap.printers.printers[0].state, crate::printers::PrinterState::Processing);
        }
        let _ = drain_fd(&read_fd);

        // Second RefreshJobs: job count drops 1 -> 0 -> calls get_printers and updates state to Idle.
        execute_printer_command(
            None,
            &sock_path,
            &snapshot,
            Some(&write_fd),
            PrinterCommand::RefreshJobs,
        );
        server.join().unwrap();

        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.printers.jobs.is_empty());
            assert_eq!(snap.printers.printers.len(), 1);
            assert_eq!(snap.printers.printers[0].name, "Office");
            assert_eq!(snap.printers.printers[0].state, crate::printers::PrinterState::Idle);
            assert!(snap.printers.printers[0].is_default);
        }
        assert!(drain_fd(&read_fd) > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
