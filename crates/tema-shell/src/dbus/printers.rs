use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use {
    super::{notify_wakeup, update_snapshot, DbusSnapshot},
    crate::printers::{
        helper, ipp, PpdCatalog, PrinterCommand, PrinterOptions, PrintersError,
        PrintersServiceStatus, CUPS_SOCKET_PATH,
    },
};

/// Spawns a detached worker thread (`"tema-printers-op"`) to run a printer command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_printer_command(
    system_conn: Option<zbus::Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: PrinterCommand,
) {
    if let Err(err) = thread::Builder::new()
        .name("tema-printers-op".to_string())
        .spawn(move || {
            zbus::block_on(execute_printer_command(
                system_conn,
                Path::new(CUPS_SOCKET_PATH),
                &snapshot,
                wakeup_write_fd.as_deref(),
                cmd,
            ));
        })
    {
        log::warn!("failed to spawn tema-printers-op thread: {err}");
    }
}

fn apply_refreshed_printers_and_jobs(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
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
                let prev = snap.printers.clone();
                snap.printers.service_status = PrintersServiceStatus::Available;
                if let Some(avail) = helper_available {
                    snap.printers.cups_pk_helper_available = Some(avail);
                }
                snap.printers.printers = printers;
                if let Ok(jobs) = jobs_res {
                    snap.printers.jobs = jobs;
                }
                snap.printers != prev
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
                let prev = snap.printers.clone();
                snap.printers.service_status = status;
                if let Some(avail) = helper_available {
                    snap.printers.cups_pk_helper_available = Some(avail);
                }
                snap.printers.printers.clear();
                snap.printers.jobs.clear();
                if let Some(msg) = err_msg {
                    snap.printers.last_error = Some(msg);
                }
                snap.printers != prev
            });
        }
    }
}

/// Executes a [`PrinterCommand`] against CUPS IPP and `cups-pk-helper`, updating [`DbusSnapshot`].
pub(super) async fn execute_printer_command(
    system_conn: Option<zbus::Connection>,
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PrinterCommand,
) {
    match cmd {
        PrinterCommand::Refresh => {
            let helper_available = match system_conn.as_ref() {
                Some(conn) => helper::check_helper_available(conn).await,
                None => false,
            };
            apply_refreshed_printers_and_jobs(
                snapshot,
                wakeup_write_fd,
                socket_path,
                Some(helper_available),
            );
        }
        PrinterCommand::RefreshJobs => match ipp::get_jobs(socket_path) {
            Ok(jobs) => {
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if snap.printers.jobs != jobs {
                        snap.printers.jobs = jobs;
                        true
                    } else {
                        false
                    }
                });
            }
            Err(err) => {
                log::debug!("failed to refresh CUPS jobs: {err}");
            }
        },
        PrinterCommand::DiscoverDevices => {
            let Some(conn) = system_conn.as_ref() else {
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    snap.printers.discovering = false;
                    snap.printers.discovery_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };

            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.printers.discovering = true;
                snap.printers.discovery_error = None;
                true
            });

            match helper::devices_get(conn, 10).await {
                Ok(devices) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.discovering = false;
                        snap.printers.discovered = devices;
                        snap.printers.discovery_error = None;
                        snap.printers.cups_pk_helper_available = Some(true);
                        true
                    });
                }
                Err(err) => {
                    let helper_missing = matches!(err, PrintersError::HelperUnavailable(_));
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.discovering = false;
                        snap.printers.discovery_error = Some(err.to_string());
                        if helper_missing {
                            snap.printers.cups_pk_helper_available = Some(false);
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
                    guard.printers.ppds_loading = true;
                    guard.printers.ppds_error = None;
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
                        snap.printers.ppds_loading = false;
                        snap.printers.ppds_error = None;
                        snap.printers.ppds = PpdCatalog {
                            generation: snap.printers.ppds.generation.wrapping_add(1),
                            entries: Arc::new(entries),
                        };
                        true
                    });
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.ppds_loading = false;
                        snap.printers.ppds_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::LoadPrinterOptions { name } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.printers.options_loading_for = Some(name.clone());
                true
            });

            match ipp::get_printer_options(socket_path, &name) {
                Ok(opts) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.loaded_options.insert(name.clone(), opts);
                        if snap.printers.options_loading_for.as_deref() == Some(name.as_str()) {
                            snap.printers.options_loading_for = None;
                        }
                        true
                    });
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        if snap.printers.options_loading_for.as_deref() == Some(name.as_str()) {
                            snap.printers.options_loading_for = None;
                        }
                        snap.printers.last_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::PrintTestPage { name } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.printers.busy = true;
                snap.printers.last_error = None;
                snap.printers.last_notice = None;
                true
            });

            match ipp::print_test_page(socket_path, &name) {
                Ok(job_id) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.busy = false;
                        snap.printers.last_notice =
                            Some(format!("Sent test page to {name} (job #{job_id})"));
                        true
                    });
                    apply_refreshed_printers_and_jobs(snapshot, wakeup_write_fd, socket_path, None);
                }
                Err(err) => {
                    update_snapshot(snapshot, wakeup_write_fd, |snap| {
                        snap.printers.busy = false;
                        snap.printers.last_error = Some(err.to_string());
                        true
                    });
                }
            }
        }
        PrinterCommand::ClearFeedback => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let changed =
                    snap.printers.last_error.is_some() || snap.printers.last_notice.is_some();
                snap.printers.last_error = None;
                snap.printers.last_notice = None;
                changed
            });
        }
        mutation => {
            execute_helper_mutation(system_conn, socket_path, snapshot, wakeup_write_fd, mutation)
                .await;
        }
    }
}

async fn execute_helper_mutation(
    system_conn: Option<zbus::Connection>,
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PrinterCommand,
) {
    let Some(conn) = system_conn.as_ref() else {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            snap.printers.busy = false;
            snap.printers.last_error = Some("System D-Bus unavailable".to_string());
            snap.printers.last_notice = None;
            true
        });
        return;
    };

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.printers.busy = true;
        snap.printers.last_error = None;
        snap.printers.last_notice = None;
        true
    });

    let mut deleted_name: Option<String> = None;
    let mut reload_options_for: Option<String> = None;
    let mut notice: Option<String> = None;

    let res = match cmd {
        PrinterCommand::AddPrinter { name, uri, ppd, info, location } => {
            let r = helper::printer_add_and_enable(conn, &name, &uri, &ppd, &info, &location).await;
            if r.is_ok() {
                notice = Some(format!("Added printer {name}"));
            }
            r
        }
        PrinterCommand::DeletePrinter { name } => {
            let r = helper::printer_delete(conn, &name).await;
            if r.is_ok() {
                notice = Some(format!("Removed printer {name}"));
                deleted_name = Some(name);
            }
            r
        }
        PrinterCommand::SetDefault { name } => {
            let r = helper::printer_set_default(conn, &name).await;
            if r.is_ok() {
                notice = Some(format!("Set {name} as default printer"));
            }
            r
        }
        PrinterCommand::SetEnabled { name, enabled } => {
            let r = helper::printer_set_enabled(conn, &name, enabled).await;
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
            let r = helper::printer_set_accept_jobs(conn, &name, accepting).await;
            if r.is_ok() {
                notice = Some(if accepting {
                    format!("{name} is now accepting jobs")
                } else {
                    format!("{name} is now rejecting jobs")
                });
            }
            r
        }
        PrinterCommand::SetShared { name, shared } => {
            let r = helper::printer_set_shared(conn, &name, shared).await;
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
            let r = helper::printer_update_details(
                conn,
                &name,
                &info,
                &location,
                &device_uri,
                shared,
                new_ppd.as_deref(),
            )
            .await;
            if r.is_ok() {
                notice = Some(format!("Updated printer {name}"));
                reload_options_for = Some(name);
            }
            r
        }
        PrinterCommand::SaveOptions { name, changes } => {
            let r = helper::printer_save_options(conn, &name, &changes).await;
            if r.is_ok() {
                notice = Some(format!("Saved printing options for {name}"));
                reload_options_for = Some(name);
            }
            r
        }
        PrinterCommand::CancelJob { job_id } => {
            let r = helper::job_cancel(conn, job_id).await;
            if r.is_ok() {
                notice = Some(format!("Canceled job #{job_id}"));
            }
            r
        }
        PrinterCommand::HoldJob { job_id } => {
            let r = helper::job_hold(conn, job_id).await;
            if r.is_ok() {
                notice = Some(format!("Held job #{job_id}"));
            }
            r
        }
        PrinterCommand::ResumeJob { job_id } => {
            let r = helper::job_resume(conn, job_id).await;
            if r.is_ok() {
                notice = Some(format!("Resumed job #{job_id}"));
            }
            r
        }
        PrinterCommand::RestartJob { job_id } => {
            let r = helper::job_restart(conn, job_id).await;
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
                snap.printers.busy = false;
                snap.printers.cups_pk_helper_available = Some(true);
                snap.printers.last_notice = notice;
                if let Some(name) = deleted_name {
                    snap.printers.loaded_options.remove(&name);
                }
                if let Some((name, opts)) = reloaded_opts {
                    snap.printers.loaded_options.insert(name, opts);
                }
                true
            });

            apply_refreshed_printers_and_jobs(snapshot, wakeup_write_fd, socket_path, None);
        }
        Err(err) => {
            let helper_missing = matches!(err, PrintersError::HelperUnavailable(_));
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.printers.busy = false;
                snap.printers.last_error = Some(err.to_string());
                if helper_missing {
                    snap.printers.cups_pk_helper_available = Some(false);
                }
                true
            });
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
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.printers.last_error = Some("Something failed".to_string());
            snap.printers.last_notice = Some("Something succeeded".to_string());
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        zbus::block_on(execute_printer_command(
            None,
            Path::new("/nonexistent/cups.sock"),
            &snapshot,
            Some(&write_fd),
            PrinterCommand::ClearFeedback,
        ));

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.printers.last_error, None);
        assert_eq!(snap.printers.last_notice, None);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn refresh_against_missing_socket_marks_cups_unavailable() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        let missing =
            std::env::temp_dir().join(format!("tema-printers-missing-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&missing);

        zbus::block_on(execute_printer_command(
            None,
            &missing,
            &snapshot,
            Some(&write_fd),
            PrinterCommand::Refresh,
        ));

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.printers.service_status, PrintersServiceStatus::CupsUnavailable);
        assert_eq!(snap.printers.cups_pk_helper_available, Some(false));
        assert!(snap.printers.printers.is_empty());
        assert!(snap.printers.jobs.is_empty());
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn discover_devices_and_mutations_without_system_conn_report_error() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let missing = Path::new("/nonexistent/cups.sock");

        zbus::block_on(execute_printer_command(
            None,
            missing,
            &snapshot,
            None,
            PrinterCommand::DiscoverDevices,
        ));
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.printers.discovering);
            assert_eq!(snap.printers.discovery_error.as_deref(), Some("System D-Bus unavailable"));
        }

        zbus::block_on(execute_printer_command(
            None,
            missing,
            &snapshot,
            None,
            PrinterCommand::SetDefault { name: "hp".to_string() },
        ));
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.printers.busy);
            assert_eq!(snap.printers.last_error.as_deref(), Some("System D-Bus unavailable"));
        }
    }

    #[test]
    fn load_ppds_returns_early_when_already_loaded_or_loading() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.printers.ppds_loading = true;
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        zbus::block_on(execute_printer_command(
            None,
            Path::new("/nonexistent/cups.sock"),
            &snapshot,
            Some(&write_fd),
            PrinterCommand::LoadPpds,
        ));
        assert_eq!(drain_fd(&read_fd), 0);
        assert!(snapshot.lock().unwrap().printers.ppds_loading);
        assert_eq!(snapshot.lock().unwrap().printers.ppds_error, None);
    }
}
