use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use zbus::{object_server::SignalEmitter, ObjectPath, OwnedObjectPath};

/// Callback invoked when a portal `Request` or `Session` is closed.
pub type CloseCallback = Box<dyn FnOnce() + Send + 'static>;

type CloseSlot = Arc<Mutex<Option<CloseCallback>>>;

#[derive(Default)]
struct RegistryState {
    requests: HashMap<String, (OwnedObjectPath, CloseSlot)>,
    sessions: HashMap<String, (OwnedObjectPath, CloseSlot)>,
}

fn take_callback(slot: &CloseSlot) -> Option<CloseCallback> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn invoke_slot_once(slot: &CloseSlot) {
    if let Some(cb) = take_callback(slot) {
        cb();
    }
}

async fn unexport_interface<I: zbus::object_server::Interface>(
    server: &zbus::ObjectServer,
    path: &ObjectPath<'_>,
) {
    match server.remove::<I, _>(path).await {
        Ok(_) | Err(zbus::Error::InterfaceNotFound) => {}
        Err(err) => log::debug!("failed to unexport portal interface at {path}: {err}"),
    }
}

/// Exported at caller-supplied handle path as `org.freedesktop.impl.portal.Request`.
pub struct PortalRequest {
    path: OwnedObjectPath,
    registry: PortalRegistry,
    on_close: CloseSlot,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl PortalRequest {
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        self.registry.remove_request_entry(&self.path);
        invoke_slot_once(&self.on_close);
        unexport_interface::<Self>(server, &self.path).await;
    }
}

/// Exported at caller-supplied session_handle path as `org.freedesktop.impl.portal.Session` (version = 1).
pub struct PortalSession {
    path: OwnedObjectPath,
    registry: PortalRegistry,
    on_close: CloseSlot,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl PortalSession {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        self.registry.remove_session_entry(&self.path);
        invoke_slot_once(&self.on_close);
        unexport_interface::<Self>(server, &self.path).await;
    }

    #[zbus(signal)]
    pub async fn closed(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Tracks active exported `Request` and `Session` object paths so they can be
/// unexported individually or torn down cleanly when `xdg-desktop-portal` exits.
#[derive(Clone, Default)]
pub struct PortalRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

impl PortalRegistry {
    /// Creates an empty portal object registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn reserve_request(&self, path: &OwnedObjectPath, slot: &CloseSlot) -> zbus::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = path.as_str();
        if guard.requests.contains_key(key) {
            return Err(zbus::Error::Failure(format!("object already exported at {path}")));
        }
        guard
            .requests
            .insert(key.to_string(), (path.clone(), Arc::clone(slot)));
        Ok(())
    }

    fn rollback_request(&self, path: &OwnedObjectPath, slot: &CloseSlot) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, existing)) = guard.requests.get(path.as_str()) {
            if Arc::ptr_eq(existing, slot) {
                guard.requests.remove(path.as_str());
            }
        }
    }

    fn remove_request_entry(&self, path: &ObjectPath<'_>) -> Option<CloseSlot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.requests.remove(path.as_str()).map(|(_, slot)| slot)
    }

    fn reserve_session(&self, path: &OwnedObjectPath, slot: &CloseSlot) -> zbus::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = path.as_str();
        if guard.sessions.contains_key(key) {
            return Err(zbus::Error::Failure(format!("object already exported at {path}")));
        }
        guard
            .sessions
            .insert(key.to_string(), (path.clone(), Arc::clone(slot)));
        Ok(())
    }

    fn rollback_session(&self, path: &OwnedObjectPath, slot: &CloseSlot) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, existing)) = guard.sessions.get(path.as_str()) {
            if Arc::ptr_eq(existing, slot) {
                guard.sessions.remove(path.as_str());
            }
        }
    }

    fn remove_session_entry(&self, path: &ObjectPath<'_>) -> Option<CloseSlot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(path.as_str()).map(|(_, slot)| slot)
    }

    /// Exports an `org.freedesktop.impl.portal.Request` object at `path`.
    pub async fn export_request(
        &self,
        conn: &zbus::Connection,
        path: OwnedObjectPath,
        on_close: CloseCallback,
    ) -> zbus::Result<()> {
        let slot: CloseSlot = Arc::new(Mutex::new(Some(on_close)));
        self.reserve_request(&path, &slot)?;

        let obj = PortalRequest {
            path: path.clone(),
            registry: self.clone(),
            on_close: Arc::clone(&slot),
        };
        match conn.object_server().at(&path, obj).await {
            Ok(None) => Ok(()),
            Ok(Some(_)) => {
                self.rollback_request(&path, &slot);
                Err(zbus::Error::Failure(format!("object already exported at {path}")))
            }
            Err(err) => {
                self.rollback_request(&path, &slot);
                Err(err)
            }
        }
    }

    /// Removes a completed `Request` from the registry and unexports it without invoking `on_close`.
    pub async fn remove_request(&self, conn: &zbus::Connection, path: &ObjectPath<'_>) {
        if let Some(slot) = self.remove_request_entry(path) {
            let _ = take_callback(&slot);
        }
        unexport_interface::<PortalRequest>(conn.object_server(), path).await;
    }

    /// Exports an `org.freedesktop.impl.portal.Session` object at `path`.
    pub async fn export_session(
        &self,
        conn: &zbus::Connection,
        path: OwnedObjectPath,
        on_close: CloseCallback,
    ) -> zbus::Result<()> {
        let slot: CloseSlot = Arc::new(Mutex::new(Some(on_close)));
        self.reserve_session(&path, &slot)?;

        let obj = PortalSession {
            path: path.clone(),
            registry: self.clone(),
            on_close: Arc::clone(&slot),
        };
        match conn.object_server().at(&path, obj).await {
            Ok(None) => Ok(()),
            Ok(Some(_)) => {
                self.rollback_session(&path, &slot);
                Err(zbus::Error::Failure(format!("object already exported at {path}")))
            }
            Err(err) => {
                self.rollback_session(&path, &slot);
                Err(err)
            }
        }
    }

    /// Closes an active `Session` from the backend, emitting `Closed` before unexporting.
    pub async fn close_session_from_backend(&self, conn: &zbus::Connection, path: &ObjectPath<'_>) {
        if let Ok(iface_ref) = conn
            .object_server()
            .interface::<_, PortalSession>(path)
            .await
        {
            if let Err(err) = PortalSession::closed(iface_ref.signal_emitter()).await {
                log::debug!("failed to emit Session.Closed at {path}: {err}");
            }
        }
        if let Some(slot) = self.remove_session_entry(path) {
            invoke_slot_once(&slot);
        }
        unexport_interface::<PortalSession>(conn.object_server(), path).await;
    }

    /// Drains all tracked requests and sessions, invokes remaining `on_close` callbacks, and unexports them.
    pub async fn close_all(&self, conn: &zbus::Connection) {
        let (requests, sessions) = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let requests: Vec<_> = guard.requests.drain().map(|(_, v)| v).collect();
            let sessions: Vec<_> = guard.sessions.drain().map(|(_, v)| v).collect();
            (requests, sessions)
        };

        let server = conn.object_server();
        for (path, slot) in requests {
            invoke_slot_once(&slot);
            unexport_interface::<PortalRequest>(server, &path).await;
        }
        for (path, slot) in sessions {
            invoke_slot_once(&slot);
            unexport_interface::<PortalSession>(server, &path).await;
        }
    }

    /// Returns `(active_requests, active_sessions)`.
    pub fn active_counts(&self) -> (usize, usize) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (guard.requests.len(), guard.sessions.len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn close_callback_invokes_at_most_once() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_cb = Arc::clone(&count);
        let slot: CloseSlot = Arc::new(Mutex::new(Some(Box::new(move || {
            count_cb.fetch_add(1, Ordering::SeqCst);
        }))));

        invoke_slot_once(&slot);
        invoke_slot_once(&slot);
        invoke_slot_once(&slot);

        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn registry_tracks_reserves_rejects_duplicates_and_removes_entries() {
        let registry = PortalRegistry::new();
        assert_eq!(registry.active_counts(), (0, 0));

        let req_path =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/t1").unwrap();
        let req_closed = Arc::new(AtomicUsize::new(0));
        let req_closed_cb = Arc::clone(&req_closed);
        let req_slot: CloseSlot = Arc::new(Mutex::new(Some(Box::new(move || {
            req_closed_cb.fetch_add(1, Ordering::SeqCst);
        }))));
        registry.reserve_request(&req_path, &req_slot).unwrap();
        assert_eq!(registry.active_counts(), (1, 0));

        // Duplicate reserve must fail without clobbering the existing entry.
        let dup_called = Arc::new(AtomicUsize::new(0));
        let dup_called_cb = Arc::clone(&dup_called);
        let dup_slot: CloseSlot = Arc::new(Mutex::new(Some(Box::new(move || {
            dup_called_cb.fetch_add(1, Ordering::SeqCst);
        }))));
        let dup_err = registry.reserve_request(&req_path, &dup_slot).unwrap_err();
        assert!(matches!(dup_err, zbus::Error::Failure(_)));
        assert_eq!(registry.active_counts(), (1, 0));

        // Rollback with a non-matching slot must not remove the original entry.
        registry.rollback_request(&req_path, &dup_slot);
        assert_eq!(registry.active_counts(), (1, 0));

        let removed = registry.remove_request_entry(&req_path).unwrap();
        invoke_slot_once(&removed);
        assert_eq!(req_closed.load(Ordering::SeqCst), 1);
        assert_eq!(dup_called.load(Ordering::SeqCst), 0);
        assert_eq!(registry.active_counts(), (0, 0));

        // Session reserve, version == 1, rollback, and removal.
        let sess_path =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/s1").unwrap();
        let sess_slot: CloseSlot = Arc::new(Mutex::new(Some(Box::new(|| {}))));
        let sess = PortalSession {
            path: sess_path.clone(),
            registry: registry.clone(),
            on_close: Arc::clone(&sess_slot),
        };
        assert_eq!(sess.version(), 1);

        registry.reserve_session(&sess_path, &sess_slot).unwrap();
        assert_eq!(registry.active_counts(), (0, 1));
        assert!(registry.reserve_session(&sess_path, &sess_slot).is_err());
        registry.rollback_session(&sess_path, &sess_slot);
        assert_eq!(registry.active_counts(), (0, 0));
    }
}
