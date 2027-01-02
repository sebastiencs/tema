use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, Once,
    },
    time::Duration,
};

use {
    anyhow::{bail, Context},
    nix::sys::{
        signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
        socket::{getsockopt, sockopt::PeerCredentials},
    },
    tema_ipc::{
        encode_line, socket_path, LineBuffer, Output, PresentationStatsSnapshot, Reply, Request,
        Response, SystemInfo, Workspace,
    },
};

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("tema IPC error: {0}")]
    Server(String),
    #[error("requested output `{0}` not found")]
    OutputNotFound(String),
    #[error("requested output `{0}` is disabled")]
    OutputDisabled(String),
    #[error("no enabled output found")]
    NoEnabledOutput,
    #[error("no empty workspace available on output `{0}`")]
    NoEmptyWorkspace(String),
}

const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DPMS_WAKE_SETTLE: Duration = Duration::from_millis(250);

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static DISK_BACKUP: Mutex<Option<(PathBuf, Vec<u8>)>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();
static SIGNAL_HANDLER_ONCE: Once = Once::new();

extern "C" fn handle_signal(_sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Returns `true` if `SIGINT` or `SIGTERM` has been delivered.
pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Installs async-signal-safe `SIGINT` and `SIGTERM` handlers once.
pub fn install_signal_handlers() -> anyhow::Result<()> {
    let mut init_err: Option<nix::errno::Errno> = None;
    SIGNAL_HANDLER_ONCE.call_once(|| {
        let action =
            SigAction::new(SigHandler::Handler(handle_signal), SaFlags::empty(), SigSet::empty());
        unsafe {
            if let Err(err) = sigaction(Signal::SIGINT, &action) {
                init_err = Some(err);
                return;
            }
            if let Err(err) = sigaction(Signal::SIGTERM, &action) {
                init_err = Some(err);
            }
        }
    });
    if let Some(err) = init_err {
        return Err(err).context("failed to install SIGINT/SIGTERM handlers");
    }
    Ok(())
}

fn restore_disk_backup_locked(guard: &Option<(PathBuf, Vec<u8>)>) {
    if let Some((ref path, ref bytes)) = *guard {
        let _ = std::fs::write(path, bytes);
    }
}

fn ensure_panic_hook_installed() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let guard = DISK_BACKUP.lock().unwrap_or_else(|p| p.into_inner());
            restore_disk_backup_locked(&guard);
            drop(guard);
            prev(info);
        }));
    });
}

pub struct IpcClient {
    stream: UnixStream,
    read_buf: LineBuffer,
    peer_pid: Option<u32>,
}

impl IpcClient {
    pub fn connect() -> anyhow::Result<Self> {
        let path = socket_path();
        let stream = UnixStream::connect(&path).with_context(|| {
            format!("failed to connect to tema IPC socket at {}", path.display())
        })?;
        stream
            .set_read_timeout(Some(IPC_IO_TIMEOUT))
            .context("failed to set IPC read timeout")?;
        stream
            .set_write_timeout(Some(IPC_IO_TIMEOUT))
            .context("failed to set IPC write timeout")?;

        let peer_pid = getsockopt(&stream, PeerCredentials)
            .ok()
            .and_then(|creds| u32::try_from(creds.pid()).ok())
            .filter(|&pid| pid > 0);

        Ok(Self { stream, read_buf: LineBuffer::default(), peer_pid })
    }

    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    pub fn send(&mut self, request: &Request) -> anyhow::Result<Response> {
        let encoded = encode_line(request);
        self.stream
            .write_all(&encoded)
            .context("failed to write IPC request")?;
        self.stream.flush().context("failed to flush IPC request")?;

        let mut chunk = [0u8; 4096];
        loop {
            if let Some(line) = self
                .read_buf
                .next_line()
                .map_err(|e| anyhow::anyhow!("invalid IPC line: {e}"))?
            {
                let reply: Reply =
                    serde_json::from_str(&line).context("failed to parse IPC reply JSON")?;
                return match reply {
                    Reply::Ok(resp) => Ok(resp),
                    Reply::Error(msg) => Err(IpcError::Server(msg).into()),
                };
            }

            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("tema IPC socket closed before reply arrived"),
                Ok(n) => self.read_buf.push(&chunk[..n]),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("failed to read IPC reply"),
            }
        }
    }

    pub fn system_info(&mut self) -> anyhow::Result<SystemInfo> {
        match self.send(&Request::Info)? {
            Response::Info(info) => Ok(info),
            other => bail!("unexpected IPC response to Info: {other:?}"),
        }
    }

    pub fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        match self.send(&Request::Outputs)? {
            Response::Outputs(outputs) => Ok(outputs),
            other => bail!("unexpected IPC response to Outputs: {other:?}"),
        }
    }

    pub fn workspaces(&mut self) -> anyhow::Result<Vec<Workspace>> {
        match self.send(&Request::Workspaces)? {
            Response::Workspaces(workspaces) => Ok(workspaces),
            other => bail!("unexpected IPC response to Workspaces: {other:?}"),
        }
    }

    #[allow(dead_code)]
    pub fn presentation_stats(&mut self) -> anyhow::Result<PresentationStatsSnapshot> {
        match self.send(&Request::PresentationStats)? {
            Response::PresentationStats(stats) => Ok(stats),
            other => bail!("unexpected IPC response to PresentationStats: {other:?}"),
        }
    }

    pub fn focus_output(&mut self, output: &str) -> anyhow::Result<()> {
        match self.send(&Request::FocusOutput { output: output.to_string() })? {
            Response::Done => Ok(()),
            other => bail!("unexpected IPC response to FocusOutput: {other:?}"),
        }
    }

    pub fn switch_workspace(&mut self, index: u32) -> anyhow::Result<()> {
        match self.send(&Request::SwitchWorkspace { index })? {
            Response::Done => Ok(()),
            other => bail!("unexpected IPC response to SwitchWorkspace: {other:?}"),
        }
    }

    #[allow(dead_code)]
    pub fn force_full_redraw(&mut self, output: Option<String>) -> anyhow::Result<()> {
        match self.send(&Request::ForceFullRedraw { output })? {
            Response::Done => Ok(()),
            other => bail!("unexpected IPC response to ForceFullRedraw: {other:?}"),
        }
    }

    #[allow(dead_code)]
    pub fn set_config_override(&mut self, kdl: Option<String>) -> anyhow::Result<()> {
        match self.send(&Request::SetConfigOverride { kdl })? {
            Response::Done => Ok(()),
            other => bail!("unexpected IPC response to SetConfigOverride: {other:?}"),
        }
    }

    pub fn set_output_power(&mut self, output: Option<String>, on: bool) -> anyhow::Result<()> {
        match self.send(&Request::SetOutputPower { output, on })? {
            Response::Done => Ok(()),
            other => bail!("unexpected IPC response to SetOutputPower: {other:?}"),
        }
    }
}

/// Switches the target output to an empty workspace for the duration of a test run
/// and restores the original workspace and focused output on drop.
pub struct WorkspaceGuard {
    target_output: String,
    original_output: Option<String>,
    target_original_workspace: Option<u32>,
    empty_workspace: u32,
}

impl WorkspaceGuard {
    pub fn enter(ipc: &mut IpcClient, requested_output: Option<&str>) -> anyhow::Result<Self> {
        let outputs = ipc.outputs()?;
        let workspaces = ipc.workspaces()?;

        let original_output = workspaces
            .iter()
            .find(|w| w.focused)
            .and_then(|w| w.outputs.first().cloned());

        let target_output = if let Some(req) = requested_output {
            let found = outputs
                .iter()
                .find(|o| o.name == req)
                .ok_or_else(|| IpcError::OutputNotFound(req.to_string()))?;
            if !found.enabled {
                return Err(IpcError::OutputDisabled(req.to_string()).into());
            }
            found.name.clone()
        } else if let Some(ref orig) = original_output {
            if outputs.iter().any(|o| &o.name == orig && o.enabled) {
                orig.clone()
            } else {
                outputs
                    .iter()
                    .find(|o| o.enabled)
                    .map(|o| o.name.clone())
                    .ok_or(IpcError::NoEnabledOutput)?
            }
        } else {
            outputs
                .iter()
                .find(|o| o.enabled)
                .map(|o| o.name.clone())
                .ok_or(IpcError::NoEnabledOutput)?
        };

        let target_original_workspace = workspaces
            .iter()
            .find(|w| w.active && w.outputs.iter().any(|o| o == &target_output))
            .map(|w| w.index);

        let empty_workspace = workspaces
            .iter()
            .filter(|w| w.windows == 0 && w.outputs.iter().any(|o| o == &target_output))
            .min_by_key(|w| (w.active, w.index))
            .map(|w| w.index)
            .ok_or_else(|| IpcError::NoEmptyWorkspace(target_output.clone()))?;

        if outputs
            .iter()
            .find(|o| o.name == target_output)
            .is_some_and(|o| !o.powered)
        {
            ipc.set_output_power(Some(target_output.clone()), true)?;
            std::thread::sleep(DPMS_WAKE_SETTLE);
        }

        let switched_focus = original_output.as_deref() != Some(target_output.as_str());
        if switched_focus {
            ipc.focus_output(&target_output)?;
        }

        if let Err(err) = ipc.switch_workspace(empty_workspace) {
            if switched_focus {
                if let Some(ref orig) = original_output {
                    let _ = ipc.focus_output(orig);
                }
            }
            return Err(err);
        }

        Ok(Self {
            target_output,
            original_output,
            target_original_workspace,
            empty_workspace,
        })
    }

    pub fn target_output(&self) -> &str {
        &self.target_output
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        let Ok(mut ipc) = IpcClient::connect() else {
            return;
        };
        if let Some(orig_ws) = self.target_original_workspace {
            if orig_ws != self.empty_workspace {
                let _ = ipc.focus_output(&self.target_output);
                let _ = ipc.switch_workspace(orig_ws);
            }
        }
        if let Some(ref orig_out) = self.original_output {
            if orig_out != &self.target_output {
                let _ = ipc.focus_output(orig_out);
            }
        }
    }
}

/// Applies temporary KDL configuration overrides either ephemerally over a dedicated
/// `IpcClient` (default) or by mutating a config file on disk with `Drop`,
/// `std::panic::set_hook`, and async-signal-safe `SIGINT`/`SIGTERM` restore support.
#[allow(dead_code)]
pub struct ConfigOverrideSession {
    client: Option<IpcClient>,
    disk_path: Option<PathBuf>,
}

#[allow(dead_code)]
impl ConfigOverrideSession {
    pub fn new(config_path: Option<PathBuf>) -> anyhow::Result<Self> {
        install_signal_handlers()?;
        match config_path {
            None => {
                let client = IpcClient::connect()?;
                Ok(Self { client: Some(client), disk_path: None })
            }
            Some(path) => {
                ensure_panic_hook_installed();
                let original = std::fs::read(&path)
                    .with_context(|| format!("failed to read config file at {}", path.display()))?;
                let mut guard = DISK_BACKUP.lock().unwrap_or_else(|p| p.into_inner());
                *guard = Some((path.clone(), original));
                drop(guard);
                Ok(Self { client: None, disk_path: Some(path) })
            }
        }
    }

    pub fn apply(&mut self, kdl: &str) -> anyhow::Result<()> {
        if let Some(ref mut client) = self.client {
            client.set_config_override(Some(kdl.to_string()))
        } else if let Some(ref path) = self.disk_path {
            std::fs::write(path, kdl.as_bytes())
                .with_context(|| format!("failed to write config override to {}", path.display()))
        } else {
            bail!("ConfigOverrideSession already restored");
        }
    }

    pub fn restore(&mut self) -> anyhow::Result<()> {
        if let Some(mut client) = self.client.take() {
            client.set_config_override(None)?;
        }
        if self.disk_path.take().is_some() {
            let mut guard = DISK_BACKUP.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((path, bytes)) = guard.take() {
                std::fs::write(&path, &bytes).with_context(|| {
                    format!("failed to restore config file at {}", path.display())
                })?;
            }
        }
        Ok(())
    }
}

impl Drop for ConfigOverrideSession {
    fn drop(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = client.set_config_override(None);
        }
        if self.disk_path.take().is_some() {
            let mut guard = DISK_BACKUP.lock().unwrap_or_else(|p| p.into_inner());
            restore_disk_backup_locked(&guard);
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_config_override_session_restores_original_bytes_on_drop() {
        let dir = std::env::temp_dir().join(format!("tema-e2e-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.kdl");
        let original = "animations { global enabled=#true }\n";
        std::fs::write(&cfg_path, original).unwrap();

        {
            let mut session = ConfigOverrideSession::new(Some(cfg_path.clone())).unwrap();
            session
                .apply("animations { global enabled=#false }\n")
                .unwrap();
            assert_ne!(std::fs::read_to_string(&cfg_path).unwrap(), original);
        }

        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original);
        assert!(!is_interrupted());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
