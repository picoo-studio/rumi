//! T7 resource-report boundary, not a production network sandbox.
#![allow(dead_code)] // Not wired to product execution.

use crate::workflow::{
    IsolationAssessment, OfflinePreflight, PreflightReport, PreflightRequest, ResourceCheck,
    WorkflowError,
};
use std::path::PathBuf;

pub(crate) const ISOLATION_CHECK_COMMAND: &str = "bash scripts/test-local-isolation.sh";
pub(crate) const ISOLATION_BLOCKED_REASON: &str =
    "T1 public egress denial is unverified; T7 isolation and real-model side effects are blocked";

#[derive(Default)]
pub(crate) struct LocalPreflight {
    resources: Vec<ResourceCheck>,
    manifest: Vec<LocalResource>,
}

#[derive(Clone, Debug)]
pub(crate) enum ResourceKind {
    File,
    Directory,
    Executable,
}

#[derive(Clone, Debug)]
pub(crate) struct LocalResource {
    pub name: String,
    pub path: PathBuf,
    pub kind: ResourceKind,
}

impl LocalPreflight {
    /// Mock observations cannot be used as production readiness evidence.
    #[cfg(test)]
    pub(crate) fn from_observations(resources: Vec<ResourceCheck>) -> Self {
        Self {
            resources,
            manifest: Vec::new(),
        }
    }

    pub(crate) fn new(manifest: Vec<LocalResource>) -> Result<Self, WorkflowError> {
        let mut names = std::collections::HashSet::new();
        if manifest.iter().any(|resource| {
            resource.name.trim().is_empty()
                || resource.name == "workspace"
                || !resource.path.is_absolute()
                || !names.insert(&resource.name)
        }) {
            return Err(WorkflowError::InvalidState(
                "offline manifest requires unique names and absolute local paths".into(),
            ));
        }
        Ok(Self {
            resources: Vec::new(),
            manifest,
        })
    }
}

impl OfflinePreflight for LocalPreflight {
    fn check(&mut self, request: &PreflightRequest) -> Result<PreflightReport, WorkflowError> {
        if request.workspace.as_os_str().is_empty() {
            return Err(WorkflowError::InvalidState(
                "preflight workspace is empty".into(),
            ));
        }
        let mut names = std::collections::HashSet::new();
        if !request.workspace.is_absolute()
            || request
                .required_resources
                .iter()
                .any(|name| name.trim().is_empty() || name == "workspace" || !names.insert(name))
        {
            return Err(WorkflowError::InvalidState("preflight needs an absolute workspace and unique nonempty resource names; workspace is checked separately".into()));
        }
        let workspace = match std::fs::metadata(&request.workspace) {
            Ok(metadata) => ResourceCheck {
                resource: "workspace".into(),
                available: metadata.is_dir(),
                detail: (!metadata.is_dir()).then(|| "workspace is not a directory".into()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ResourceCheck {
                resource: "workspace".into(),
                available: false,
                detail: Some("workspace is missing".into()),
            },
            Err(error) => {
                return Err(WorkflowError::Unavailable(format!(
                    "workspace preflight failed: {error}"
                )))
            }
        };
        let mut resources = request
            .required_resources
            .iter()
            .map(|name| {
                if let Some(resource) = self.manifest.iter().find(|resource| &resource.name == name)
                {
                    return inspect_resource(resource);
                }
                match self
                    .resources
                    .iter()
                    .find(|resource| &resource.resource == name)
                {
                    Some(resource) => Ok(resource.clone()),
                    None => Ok(ResourceCheck {
                        resource: name.clone(),
                        available: false,
                        detail: Some(
                            "resource has no local observation; no download attempted".into(),
                        ),
                    }),
                }
            })
            .collect::<Result<Vec<_>, WorkflowError>>()?;
        resources.insert(0, workspace);
        Ok(PreflightReport {
            resources,
            isolation: IsolationAssessment::Blocked {
                reason: format!("{ISOLATION_BLOCKED_REASON}; loopback-only reproduction: {ISOLATION_CHECK_COMMAND}"),
            },
        })
    }
}

fn inspect_resource(resource: &LocalResource) -> Result<ResourceCheck, WorkflowError> {
    let metadata = match std::fs::metadata(&resource.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ResourceCheck {
                resource: resource.name.clone(),
                available: false,
                detail: Some(format!("missing local path: {}", resource.path.display())),
            })
        }
        Err(error) => {
            return Err(WorkflowError::Unavailable(format!(
                "{} preflight failed: {error}",
                resource.name
            )))
        }
    };
    let mut available = match resource.kind {
        ResourceKind::Directory => metadata.is_dir(),
        ResourceKind::File => metadata.is_file() && metadata.len() > 0,
        ResourceKind::Executable => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
    };
    if available {
        if matches!(resource.kind, ResourceKind::Directory) {
            let mut entries = std::fs::read_dir(&resource.path).map_err(|error| {
                WorkflowError::Unavailable(format!("{} cannot be read: {error}", resource.name))
            })?;
            available = entries
                .next()
                .transpose()
                .map_err(|error| {
                    WorkflowError::Unavailable(format!("{} cannot be read: {error}", resource.name))
                })?
                .is_some();
        } else {
            std::fs::File::open(&resource.path).map_err(|error| {
                WorkflowError::Unavailable(format!("{} cannot be read: {error}", resource.name))
            })?;
        }
    }
    Ok(ResourceCheck {
        resource: resource.name.clone(),
        available,
        detail: (!available).then(|| {
            format!(
                "invalid kind or empty local resource: {}",
                resource.path.display()
            )
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_resources_do_not_imply_network_isolation() {
        let mut preflight = LocalPreflight::from_observations(vec![ResourceCheck {
            resource: "model".into(),
            available: true,
            detail: None,
        }]);
        let report = preflight
            .check(&PreflightRequest {
                workspace: std::env::current_dir().unwrap(),
                required_resources: vec!["model".into(), "runtime".into()],
            })
            .unwrap();
        assert!(report.resources[0].available);
        assert!(report.resources[1].available);
        assert!(!report.resources[2].available);
        match report.isolation {
            IsolationAssessment::Blocked { reason } => {
                assert!(reason.contains(ISOLATION_BLOCKED_REASON));
                assert!(reason.contains(ISOLATION_CHECK_COMMAND));
            }
            other => panic!("unexpected isolation result: {other:?}"),
        }
        let _probe = include_str!("../../scripts/test-local-isolation.sh");
    }

    #[test]
    fn empty_workspace_is_explicitly_rejected() {
        assert!(LocalPreflight::default()
            .check(&PreflightRequest {
                workspace: "".into(),
                required_resources: Vec::new(),
            })
            .is_err());
    }

    #[test]
    fn manifest_checks_real_local_paths_without_download_or_execution() {
        let dir = crate::workflow::testing::RepositoryTempDir::new();
        let model = dir.0.join("mock-model");
        std::fs::write(&model, b"mock, not a real model").unwrap();
        let cache = dir.0.join("cache");
        std::fs::create_dir(&cache).unwrap();
        let mut preflight = LocalPreflight::new(vec![
            LocalResource {
                name: "model".into(),
                path: model,
                kind: ResourceKind::File,
            },
            LocalResource {
                name: "cache".into(),
                path: cache.clone(),
                kind: ResourceKind::Directory,
            },
            LocalResource {
                name: "runtime".into(),
                path: dir.0.join("absent-runtime"),
                kind: ResourceKind::Executable,
            },
        ])
        .unwrap();
        let request = PreflightRequest {
            workspace: dir.0.clone(),
            required_resources: vec![
                "model".into(),
                "cache".into(),
                "runtime".into(),
                "unknown".into(),
            ],
        };
        let report = preflight.check(&request).unwrap();
        assert!(report.resources[0].available);
        assert!(report.resources[1].available);
        assert!(report.resources[2..]
            .iter()
            .all(|resource| !resource.available));
        assert!(matches!(
            report.isolation,
            IsolationAssessment::Blocked { .. }
        ));
        std::fs::write(cache.join("pinned-dependency"), b"mock").unwrap();
        assert!(preflight.check(&request).unwrap().resources[2].available);
        let mut missing = request;
        missing.workspace = dir.0.join("missing-workspace");
        assert!(!preflight.check(&missing).unwrap().resources[0].available);
    }

    #[test]
    fn empty_files_duplicate_names_and_nonabsolute_resources_fail_closed() {
        let dir = crate::workflow::testing::RepositoryTempDir::new();
        let path = dir.0.join("empty");
        std::fs::write(&path, b"").unwrap();
        let resource = LocalResource {
            name: "model".into(),
            path: path.clone(),
            kind: ResourceKind::File,
        };
        assert!(LocalPreflight::new(vec![resource.clone(), resource.clone()]).is_err());
        assert!(LocalPreflight::new(vec![LocalResource {
            path: "relative".into(),
            ..resource.clone()
        }])
        .is_err());
        let mut preflight = LocalPreflight::new(vec![resource]).unwrap();
        assert!(
            !preflight
                .check(&PreflightRequest {
                    workspace: dir.0.clone(),
                    required_resources: vec!["model".into()]
                })
                .unwrap()
                .resources[1]
                .available
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&path, b"mock executable, never run").unwrap();
            let mut preflight = LocalPreflight::new(vec![LocalResource {
                name: "tool".into(),
                path: path.clone(),
                kind: ResourceKind::Executable,
            }])
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let request = PreflightRequest {
                workspace: dir.0.clone(),
                required_resources: vec!["tool".into()],
            };
            assert!(!preflight.check(&request).unwrap().resources[1].available);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(preflight.check(&request).unwrap().resources[1].available);
        }
    }
}
