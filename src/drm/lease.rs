use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use {
    super::{Connector, DrmResources},
    crate::kms::{ConnectorId, ConnectorState, CrtcId, PlaneId, PlaneType},
};

/// A connected `non_desktop` DRM connector available for leasing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseableConnector {
    pub connector_id: ConnectorId,
    pub name: String,
    pub description: String,
    pub possible_crtcs: BTreeSet<CrtcId>,
}

/// Delta of connected `non_desktop` connectors across a resource resync.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorDiff {
    pub added: Vec<LeaseableConnector>,
    pub removed: Vec<ConnectorId>,
}

/// Active KMS lease tracked by [`DrmLeaseManager`].
#[derive(Clone, Debug)]
pub struct ActiveLease {
    pub lease_id: u64,
    pub lessee_id: u32,
    pub connectors: Vec<ConnectorId>,
    pub crtcs: Vec<CrtcId>,
    pub planes: Vec<PlaneId>,
}

/// Error returned when allocating KMS objects or creating a DRM lease.
#[derive(Debug)]
pub enum LeaseAllocError {
    EmptyRequest,
    ConnectorUnavailable(ConnectorId),
    NoFreeCrtc(ConnectorId),
    NoFreePrimaryPlane { connector_id: ConnectorId, crtc_id: CrtcId },
    KmsIoctl(std::io::Error),
}

impl fmt::Display for LeaseAllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRequest => write!(f, "lease request contains no connectors"),
            Self::ConnectorUnavailable(id) => {
                write!(f, "connector {} is unavailable or already leased", id.raw())
            }
            Self::NoFreeCrtc(id) => {
                write!(f, "no free CRTC available for connector {}", id.raw())
            }
            Self::NoFreePrimaryPlane { connector_id, crtc_id } => write!(
                f,
                "no free primary plane for connector {} on CRTC {}",
                connector_id.raw(),
                crtc_id.raw()
            ),
            Self::KmsIoctl(err) => write!(f, "DRM lease ioctl failed: {err}"),
        }
    }
}

impl std::error::Error for LeaseAllocError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::KmsIoctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LeaseAllocError {
    fn from(err: std::io::Error) -> Self {
        Self::KmsIoctl(err)
    }
}

fn format_connector_description(connector: &Connector) -> String {
    let make = connector.manufacturer_id.trim();
    let model = connector.model_name.as_deref().map(str::trim).unwrap_or("");
    let combined = match (make.is_empty(), model.is_empty()) {
        (false, false) => format!("{make} {model}"),
        (false, true) => make.to_owned(),
        (true, false) => model.to_owned(),
        (true, true) => String::new(),
    };
    if combined.is_empty() {
        connector.interface_name.clone()
    } else {
        combined
    }
}

/// Tracks connected `non_desktop` DRM connectors and active KMS leases on one GPU.
#[derive(Default, Debug)]
pub struct DrmLeaseManager {
    connectors: BTreeMap<ConnectorId, LeaseableConnector>,
    active_leases: Vec<ActiveLease>,
    next_lease_id: u64,
}

impl DrmLeaseManager {
    fn is_connector_leased(&self, connector_id: ConnectorId) -> bool {
        self.active_leases
            .iter()
            .any(|lease| lease.connectors.contains(&connector_id))
    }

    /// Reconciles tracked connected `non_desktop` connectors with `resources`,
    /// returning newly added unleased connectors and removed connector IDs.
    pub fn sync_connectors(&mut self, resources: &DrmResources) -> ConnectorDiff {
        let next: BTreeMap<ConnectorId, LeaseableConnector> = resources
            .connectors
            .iter()
            .filter(|(_, connector)| {
                matches!(connector.state, ConnectorState::Connected) && connector.non_desktop
            })
            .map(|(id, connector)| {
                (
                    *id,
                    LeaseableConnector {
                        connector_id: *id,
                        name: connector.interface_name.clone(),
                        description: format_connector_description(connector),
                        possible_crtcs: connector.crtcs.clone(),
                    },
                )
            })
            .collect();

        let removed = self
            .connectors
            .keys()
            .filter(|id| !next.contains_key(id))
            .copied()
            .collect();

        let added = next
            .iter()
            .filter(|(id, _)| !self.connectors.contains_key(id) && !self.is_connector_leased(**id))
            .map(|(_, connector)| connector.clone())
            .collect();

        self.connectors = next;
        ConnectorDiff { added, removed }
    }

    /// Returns all currently connected `non_desktop` connectors not held by an active lease.
    pub fn available_connectors(&self) -> Vec<LeaseableConnector> {
        self.connectors
            .iter()
            .filter(|(id, _)| !self.is_connector_leased(**id))
            .map(|(_, connector)| connector.clone())
            .collect()
    }

    /// Returns the set of CRTCs currently reserved by active leases.
    pub fn leased_crtcs(&self) -> BTreeSet<CrtcId> {
        self.active_leases
            .iter()
            .flat_map(|lease| lease.crtcs.iter().copied())
            .collect()
    }

    /// Returns the set of planes currently reserved by active leases.
    pub fn leased_planes(&self) -> BTreeSet<PlaneId> {
        self.active_leases
            .iter()
            .flat_map(|lease| lease.planes.iter().copied())
            .collect()
    }

    /// Allocates disjoint free CRTCs and primary planes for `requested` connectors,
    /// excluding `desktop_crtcs`, `desktop_planes`, and resources held by active leases.
    pub fn allocate_objects(
        &self,
        resources: &DrmResources,
        desktop_crtcs: &BTreeSet<CrtcId>,
        desktop_planes: &BTreeSet<PlaneId>,
        requested: &[ConnectorId],
    ) -> Result<(Vec<CrtcId>, Vec<PlaneId>, Vec<u32>), LeaseAllocError> {
        if requested.is_empty() {
            return Err(LeaseAllocError::EmptyRequest);
        }

        let mut seen_connectors = BTreeSet::new();
        for &connector_id in requested {
            if !seen_connectors.insert(connector_id)
                || !self.connectors.contains_key(&connector_id)
                || self.is_connector_leased(connector_id)
            {
                return Err(LeaseAllocError::ConnectorUnavailable(connector_id));
            }
            let Some(connector) = resources.connectors.get(&connector_id) else {
                return Err(LeaseAllocError::ConnectorUnavailable(connector_id));
            };
            if !matches!(connector.state, ConnectorState::Connected) || !connector.non_desktop {
                return Err(LeaseAllocError::ConnectorUnavailable(connector_id));
            }
        }

        let mut used_crtcs: BTreeSet<CrtcId> =
            desktop_crtcs.union(&self.leased_crtcs()).copied().collect();
        let mut used_planes: BTreeSet<PlaneId> = desktop_planes
            .union(&self.leased_planes())
            .copied()
            .collect();

        let mut assigned_crtcs = Vec::with_capacity(requested.len());
        let mut assigned_planes = Vec::with_capacity(requested.len());

        fn assign_recursive(
            idx: usize,
            requested: &[ConnectorId],
            resources: &DrmResources,
            used_crtcs: &mut BTreeSet<CrtcId>,
            used_planes: &mut BTreeSet<PlaneId>,
            assigned_crtcs: &mut Vec<CrtcId>,
            assigned_planes: &mut Vec<PlaneId>,
        ) -> Result<(), LeaseAllocError> {
            let Some(&connector_id) = requested.get(idx) else {
                return Ok(());
            };
            let connector = &resources.connectors[&connector_id];
            let mut candidate_crtcs: Vec<CrtcId> = connector.crtcs.iter().copied().collect();
            if let Some(current) = connector.current_crtc {
                if let Some(pos) = candidate_crtcs.iter().position(|&id| id == current) {
                    candidate_crtcs.remove(pos);
                    candidate_crtcs.insert(0, current);
                }
            }

            let mut first_free_crtc = None;
            let mut last_sub_error = None;

            for crtc_id in candidate_crtcs {
                if used_crtcs.contains(&crtc_id) {
                    continue;
                }
                let Some(crtc) = resources.crtcs.get(&crtc_id) else {
                    continue;
                };
                if crtc.index >= u32::BITS as usize {
                    continue;
                }
                if first_free_crtc.is_none() {
                    first_free_crtc = Some(crtc_id);
                }
                let crtc_mask = 1u32 << crtc.index;

                for (&plane_id, plane) in &resources.planes {
                    if plane.kind != PlaneType::Primary
                        || used_planes.contains(&plane_id)
                        || (plane.possible_crtcs & crtc_mask) == 0
                    {
                        continue;
                    }

                    used_crtcs.insert(crtc_id);
                    used_planes.insert(plane_id);
                    assigned_crtcs.push(crtc_id);
                    assigned_planes.push(plane_id);

                    match assign_recursive(
                        idx + 1,
                        requested,
                        resources,
                        used_crtcs,
                        used_planes,
                        assigned_crtcs,
                        assigned_planes,
                    ) {
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            last_sub_error = Some(err);
                            assigned_planes.pop();
                            assigned_crtcs.pop();
                            used_planes.remove(&plane_id);
                            used_crtcs.remove(&crtc_id);
                        }
                    }
                }
            }

            if let Some(err) = last_sub_error {
                Err(err)
            } else if let Some(crtc_id) = first_free_crtc {
                Err(LeaseAllocError::NoFreePrimaryPlane { connector_id, crtc_id })
            } else {
                Err(LeaseAllocError::NoFreeCrtc(connector_id))
            }
        }

        assign_recursive(
            0,
            requested,
            resources,
            &mut used_crtcs,
            &mut used_planes,
            &mut assigned_crtcs,
            &mut assigned_planes,
        )?;

        let mut objects =
            Vec::with_capacity(requested.len() + assigned_crtcs.len() + assigned_planes.len());
        objects.extend(requested.iter().map(|id| id.raw()));
        objects.extend(assigned_crtcs.iter().map(|id| id.raw()));
        objects.extend(assigned_planes.iter().map(|id| id.raw()));

        Ok((assigned_crtcs, assigned_planes, objects))
    }

    pub(crate) fn record_lease(
        &mut self,
        lessee_id: u32,
        connectors: Vec<ConnectorId>,
        crtcs: Vec<CrtcId>,
        planes: Vec<PlaneId>,
    ) -> u64 {
        self.next_lease_id += 1;
        let lease_id = self.next_lease_id;
        self.active_leases
            .push(ActiveLease { lease_id, lessee_id, connectors, crtcs, planes });
        lease_id
    }

    pub(crate) fn remove_lease(&mut self, lease_id: u64) -> Option<ActiveLease> {
        let pos = self
            .active_leases
            .iter()
            .position(|lease| lease.lease_id == lease_id)?;
        Some(self.active_leases.remove(pos))
    }

    pub(crate) fn remove_leases_for_connector(
        &mut self,
        connector_id: ConnectorId,
    ) -> Vec<ActiveLease> {
        let mut removed = Vec::new();
        let mut idx = 0;
        while idx < self.active_leases.len() {
            if self.active_leases[idx].connectors.contains(&connector_id) {
                removed.push(self.active_leases.remove(idx));
            } else {
                idx += 1;
            }
        }
        removed
    }

    pub(crate) fn drain_all_leases(&mut self) -> Vec<ActiveLease> {
        std::mem::take(&mut self.active_leases)
    }

    pub(crate) fn reavailable_connectors(
        &self,
        connector_ids: &[ConnectorId],
    ) -> Vec<LeaseableConnector> {
        connector_ids
            .iter()
            .filter(|id| !self.is_connector_leased(**id))
            .filter_map(|id| self.connectors.get(id).cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use {
        super::*,
        crate::{
            drm::{
                known_format, Crtc, CrtcColorProperties, Geometry, Modifier, Plane, PlaneFormat,
                Property,
            },
            kms::{DrmFourcc, PropId, ResourceHandles},
        },
    };

    fn prop(id: u32) -> PropId {
        PropId::new(id).unwrap()
    }

    fn conn_id(id: u32) -> ConnectorId {
        ConnectorId::new(id).unwrap()
    }

    fn crtc_id(id: u32) -> CrtcId {
        CrtcId::new(id).unwrap()
    }

    fn plane_id(id: u32) -> PlaneId {
        PlaneId::new(id).unwrap()
    }

    fn test_plane(id: u32, kind: PlaneType, possible_crtcs: u32) -> (PlaneId, Plane) {
        let handle = plane_id(id);
        let value = |p| Property { value: 0, handle: prop(p) };
        let geometry = || Geometry {
            x: value(910),
            y: value(911),
            width: value(912),
            height: value(913),
        };
        let format = PlaneFormat {
            format: known_format(DrmFourcc::Xrgb8888).unwrap().clone(),
            modifiers: BTreeSet::from([Modifier::INVALID]),
        };
        (
            handle,
            Plane {
                handle,
                kind,
                crtc: geometry(),
                src: geometry(),
                formats: HashMap::from([(DrmFourcc::Xrgb8888, format)]),
                possible_crtcs,
                crtc_handle: None,
                fb_id: prop(920),
                crtc_id: prop(921),
                in_fence_fd: None,
                fb_damage_clips: None,
                fb_handle: None,
                hotspot_x: None,
                hotspot_y: None,
                size_hints: Vec::new(),
                yuv: Default::default(),
                zpos: None,
                color_pipelines: Default::default(),
                pixel_blend_mode: Default::default(),
            },
        )
    }

    fn test_crtc(id: u32, index: usize, possible_planes: &[u32]) -> (CrtcId, Crtc) {
        let handle = crtc_id(id);
        (
            handle,
            Crtc {
                handle,
                index,
                possible_planes: possible_planes.iter().copied().map(plane_id).collect(),
                active: false,
                active_prop: Some(prop(900)),
                current_mode: None,
                owned_mode_blob_id: None,
                mode_id_prop: Some(prop(901)),
                color: CrtcColorProperties {
                    gamma_lut: None,
                    gamma_lut_size: 0,
                    degamma_lut: None,
                    ctm: None,
                },
                vrr_enabled_prop: None,
                vrr_enabled: false,
            },
        )
    }

    fn test_connector(
        id: u32,
        name: &str,
        state: ConnectorState,
        non_desktop: bool,
        crtcs: &[u32],
        manufacturer_id: &str,
        model_name: Option<&str>,
    ) -> (ConnectorId, Connector) {
        let handle = conn_id(id);
        (
            handle,
            Connector {
                handler: handle,
                edid: None,
                crtcs: crtcs.iter().copied().map(crtc_id).collect(),
                preferred_mode: None,
                modes: Vec::new(),
                state,
                mm_width: 0,
                mm_height: 0,
                model_name: model_name.map(str::to_owned),
                manufacturer_id: manufacturer_id.to_owned(),
                interface_name: name.to_owned(),
                non_desktop,
                panel_orientation: None,
                vrr_capable: false,
                crtc_id_prop: Some(prop(930)),
                current_crtc: None,
                max_bpc: None,
                cta: Default::default(),
                hdr: None,
                content_type_prop: None,
                link_status: None,
            },
        )
    }

    fn make_resources(
        connectors: Vec<(ConnectorId, Connector)>,
        crtcs: Vec<(CrtcId, Crtc)>,
        planes: Vec<(PlaneId, Plane)>,
    ) -> DrmResources {
        DrmResources {
            planes: planes.into_iter().collect(),
            crtcs: crtcs.into_iter().collect(),
            encoders: BTreeMap::new(),
            connectors: connectors.into_iter().collect(),
            cursor_height: 64,
            cursor_width: 64,
            resources: ResourceHandles::default(),
        }
    }

    #[test]
    fn sync_connectors_reports_added_and_removed_non_desktop_connectors() {
        let mut manager = DrmLeaseManager::default();
        let res1 = make_resources(
            vec![
                test_connector(
                    1,
                    "DP-1",
                    ConnectorState::Connected,
                    false,
                    &[10],
                    "DEL",
                    Some("U2720Q"),
                ),
                test_connector(
                    2,
                    "DP-2",
                    ConnectorState::Connected,
                    true,
                    &[10, 11],
                    "VLV",
                    Some("Index HMD \n"),
                ),
                test_connector(
                    3,
                    "HDMI-A-1",
                    ConnectorState::Disconnected,
                    true,
                    &[10],
                    "HTC",
                    Some("Vive"),
                ),
                test_connector(4, "DP-3", ConnectorState::Connected, true, &[11], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Primary, 0b10),
            ],
        );

        let diff1 = manager.sync_connectors(&res1);
        assert!(diff1.removed.is_empty());
        assert_eq!(
            diff1.added,
            vec![
                LeaseableConnector {
                    connector_id: conn_id(2),
                    name: "DP-2".into(),
                    description: "VLV Index HMD".into(),
                    possible_crtcs: BTreeSet::from([crtc_id(10), crtc_id(11)]),
                },
                LeaseableConnector {
                    connector_id: conn_id(4),
                    name: "DP-3".into(),
                    description: "DP-3".into(),
                    possible_crtcs: BTreeSet::from([crtc_id(11)]),
                },
            ]
        );
        assert_eq!(manager.available_connectors(), diff1.added);

        // Resyncing identical state produces an empty diff.
        assert_eq!(manager.sync_connectors(&res1), ConnectorDiff::default());

        // Disconnect DP-2 and connect HDMI-A-1.
        let res2 = make_resources(
            vec![
                test_connector(
                    1,
                    "DP-1",
                    ConnectorState::Connected,
                    false,
                    &[10],
                    "DEL",
                    Some("U2720Q"),
                ),
                test_connector(
                    2,
                    "DP-2",
                    ConnectorState::Disconnected,
                    true,
                    &[10, 11],
                    "VLV",
                    Some("Index HMD"),
                ),
                test_connector(
                    3,
                    "HDMI-A-1",
                    ConnectorState::Connected,
                    true,
                    &[10],
                    "",
                    Some("Vive Pro"),
                ),
                test_connector(4, "DP-3", ConnectorState::Connected, true, &[11], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Primary, 0b10),
            ],
        );

        let diff2 = manager.sync_connectors(&res2);
        assert_eq!(diff2.removed, vec![conn_id(2)]);
        assert_eq!(
            diff2.added,
            vec![LeaseableConnector {
                connector_id: conn_id(3),
                name: "HDMI-A-1".into(),
                description: "Vive Pro".into(),
                possible_crtcs: BTreeSet::from([crtc_id(10)]),
            }]
        );
    }

    #[test]
    fn allocate_objects_assigns_disjoint_crtcs_and_primary_planes_excluding_desktop_and_leased() {
        let mut manager = DrmLeaseManager::default();
        let res = make_resources(
            vec![
                test_connector(1, "DP-1", ConnectorState::Connected, true, &[10, 11, 12], "", None),
                test_connector(2, "DP-2", ConnectorState::Connected, true, &[10, 11, 12], "", None),
            ],
            vec![test_crtc(10, 0, &[20, 30]), test_crtc(11, 1, &[21]), test_crtc(12, 2, &[22])],
            vec![
                test_plane(20, PlaneType::Primary, 0b001),
                test_plane(30, PlaneType::Overlay, 0b111),
                test_plane(21, PlaneType::Primary, 0b010),
                test_plane(22, PlaneType::Primary, 0b100),
            ],
        );
        manager.sync_connectors(&res);

        // Desktop holds CRTC 10 and plane 20.
        let desktop_crtcs = BTreeSet::from([crtc_id(10)]);
        let desktop_planes = BTreeSet::from([plane_id(20)]);

        let (crtcs, planes, objects) = manager
            .allocate_objects(&res, &desktop_crtcs, &desktop_planes, &[conn_id(1)])
            .expect("should allocate CRTC 11 and plane 21");
        assert_eq!(crtcs, vec![crtc_id(11)]);
        assert_eq!(planes, vec![plane_id(21)]);
        assert_eq!(objects, vec![1, 11, 21]);

        let lease_id = manager.record_lease(42, vec![conn_id(1)], crtcs, planes);
        assert_eq!(lease_id, 1);
        assert_eq!(manager.leased_crtcs(), BTreeSet::from([crtc_id(11)]));
        assert_eq!(manager.leased_planes(), BTreeSet::from([plane_id(21)]));
        assert_eq!(
            manager
                .available_connectors()
                .into_iter()
                .map(|c| c.connector_id)
                .collect::<Vec<_>>(),
            vec![conn_id(2)]
        );

        // Second lease gets remaining CRTC 12 + plane 22.
        let (crtcs2, planes2, objects2) = manager
            .allocate_objects(&res, &desktop_crtcs, &desktop_planes, &[conn_id(2)])
            .expect("should allocate CRTC 12 and plane 22");
        assert_eq!(crtcs2, vec![crtc_id(12)]);
        assert_eq!(planes2, vec![plane_id(22)]);
        assert_eq!(objects2, vec![2, 12, 22]);
    }

    #[test]
    fn allocate_objects_backtracks_when_earlier_connector_has_broader_crtcs() {
        let mut manager = DrmLeaseManager::default();
        let res = make_resources(
            vec![
                test_connector(1, "DP-1", ConnectorState::Connected, true, &[10, 11], "", None),
                test_connector(2, "DP-2", ConnectorState::Connected, true, &[10], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Primary, 0b10),
            ],
        );
        manager.sync_connectors(&res);

        let (crtcs, planes, _) = manager
            .allocate_objects(&res, &BTreeSet::new(), &BTreeSet::new(), &[conn_id(1), conn_id(2)])
            .expect("backtracking should assign CRTC 11 to conn 1 and CRTC 10 to conn 2");
        assert_eq!(crtcs, vec![crtc_id(11), crtc_id(10)]);
        assert_eq!(planes, vec![plane_id(21), plane_id(20)]);
    }

    #[test]
    fn allocate_objects_rejects_unavailable_or_exhausted_resources() {
        let mut manager = DrmLeaseManager::default();
        let res = make_resources(
            vec![
                test_connector(1, "DP-1", ConnectorState::Connected, false, &[10], "", None),
                test_connector(2, "DP-2", ConnectorState::Connected, true, &[10, 11], "", None),
                test_connector(3, "DP-3", ConnectorState::Connected, true, &[11], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Overlay, 0b10),
            ],
        );
        manager.sync_connectors(&res);

        assert!(matches!(
            manager.allocate_objects(&res, &BTreeSet::new(), &BTreeSet::new(), &[]),
            Err(LeaseAllocError::EmptyRequest)
        ));
        assert!(matches!(
            manager.allocate_objects(&res, &BTreeSet::new(), &BTreeSet::new(), &[conn_id(1)]),
            Err(LeaseAllocError::ConnectorUnavailable(id)) if id == conn_id(1)
        ));
        assert!(matches!(
            manager.allocate_objects(
                &res,
                &BTreeSet::new(),
                &BTreeSet::new(),
                &[conn_id(2), conn_id(2)],
            ),
            Err(LeaseAllocError::ConnectorUnavailable(id)) if id == conn_id(2)
        ));

        // CRTC 11 only has an Overlay plane (21), so conn 3 fails with NoFreePrimaryPlane.
        assert!(matches!(
            manager.allocate_objects(&res, &BTreeSet::new(), &BTreeSet::new(), &[conn_id(3)]),
            Err(LeaseAllocError::NoFreePrimaryPlane { connector_id, crtc_id: got_crtc })
                if connector_id == conn_id(3) && got_crtc == crtc_id(11)
        ));

        // Desktop takes CRTC 10: conn 2 has CRTC 11 left, which has no Primary plane.
        assert!(matches!(
            manager.allocate_objects(
                &res,
                &BTreeSet::from([crtc_id(10)]),
                &BTreeSet::new(),
                &[conn_id(2)],
            ),
            Err(LeaseAllocError::NoFreePrimaryPlane { connector_id, crtc_id: got_crtc })
                if connector_id == conn_id(2) && got_crtc == crtc_id(11)
        ));

        // Desktop takes both CRTC 10 and CRTC 11: conn 2 has NoFreeCrtc.
        assert!(matches!(
            manager.allocate_objects(
                &res,
                &BTreeSet::from([crtc_id(10), crtc_id(11)]),
                &BTreeSet::new(),
                &[conn_id(2)],
            ),
            Err(LeaseAllocError::NoFreeCrtc(id)) if id == conn_id(2)
        ));

        // Desktop takes plane 20: CRTC 10 is free, but its primary plane is taken.
        assert!(matches!(
            manager.allocate_objects(
                &res,
                &BTreeSet::new(),
                &BTreeSet::from([plane_id(20)]),
                &[conn_id(2)],
            ),
            Err(LeaseAllocError::NoFreePrimaryPlane { connector_id, .. })
                if connector_id == conn_id(2)
        ));

        // Already-leased connector is rejected.
        let lease_id =
            manager.record_lease(7, vec![conn_id(2)], vec![crtc_id(10)], vec![plane_id(20)]);
        assert!(matches!(
            manager.allocate_objects(&res, &BTreeSet::new(), &BTreeSet::new(), &[conn_id(2)]),
            Err(LeaseAllocError::ConnectorUnavailable(id)) if id == conn_id(2)
        ));
        assert!(manager.remove_lease(lease_id).is_some());
    }

    #[test]
    fn lease_lifecycle_tracks_leased_resources_and_partial_unplug_survivors() {
        let mut manager = DrmLeaseManager::default();
        let res1 = make_resources(
            vec![
                test_connector(1, "DP-1", ConnectorState::Connected, true, &[10], "", None),
                test_connector(2, "DP-2", ConnectorState::Connected, true, &[11], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Primary, 0b10),
            ],
        );
        manager.sync_connectors(&res1);
        let lease_id = manager.record_lease(
            99,
            vec![conn_id(1), conn_id(2)],
            vec![crtc_id(10), crtc_id(11)],
            vec![plane_id(20), plane_id(21)],
        );
        assert_eq!(lease_id, 1);

        // Unplug connector 1 while connector 2 remains connected.
        let res2 = make_resources(
            vec![
                test_connector(1, "DP-1", ConnectorState::Disconnected, true, &[10], "", None),
                test_connector(2, "DP-2", ConnectorState::Connected, true, &[11], "", None),
            ],
            vec![test_crtc(10, 0, &[20]), test_crtc(11, 1, &[21])],
            vec![
                test_plane(20, PlaneType::Primary, 0b01),
                test_plane(21, PlaneType::Primary, 0b10),
            ],
        );
        let diff = manager.sync_connectors(&res2);
        assert_eq!(diff.removed, vec![conn_id(1)]);
        assert!(diff.added.is_empty());

        let removed = manager.remove_leases_for_connector(conn_id(1));
        assert_eq!(removed.len(), 1);
        let surviving = manager.reavailable_connectors(&[conn_id(2)]);
        assert_eq!(surviving.len(), 1);
        assert_eq!(surviving[0].connector_id, conn_id(2));
        assert!(manager.leased_crtcs().is_empty());
        assert!(manager.leased_planes().is_empty());
    }
}
