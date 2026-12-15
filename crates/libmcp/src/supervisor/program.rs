//! A channel names immutable releases. An installed path names a succession
//! of inodes. In either case recovery owns the *accepted* image, not the path.
use crate::rollout::{BinaryFingerprint, fingerprint, validate_executable};
use crate::{ReleaseId, ReleaseManifest, load_release, verify_release};
#[cfg(unix)]
use std::fs::File;
use std::{io, path::PathBuf, sync::Arc};
use tokio::process::Command;

#[derive(Clone, Debug)]
pub(super) enum Selection {
    Managed {
        channel: PathBuf,
        manifest: Box<ReleaseManifest>,
    },
    Installed {
        path: PathBuf,
        stamp: BinaryFingerprint,
        generation: ReleaseId,
    },
}

impl Selection {
    pub(super) fn installed(path: PathBuf) -> io::Result<Self> {
        validate_executable(&path)?;
        Ok(Self::Installed {
            stamp: fingerprint(&path)?,
            generation: ReleaseId::digest_file(&path)?,
            path,
        })
    }

    // Cache only the observation. It confers no launch or recovery authority.
    pub(super) fn observe(&mut self) -> io::Result<&Self> {
        match self {
            Self::Managed { channel, manifest } => {
                **manifest = load_release(channel, manifest.server())?;
            }
            Self::Installed { path, stamp, .. } => {
                if fingerprint(path)? != *stamp {
                    *self = Self::installed(path.clone())?;
                }
            }
        }
        Ok(self)
    }

    pub(super) fn generation(&self) -> &ReleaseId {
        match self {
            Self::Managed { manifest, .. } => manifest.generation(),
            Self::Installed { generation, .. } => generation,
        }
    }

    pub(super) fn accepts(&self, incumbent: &Self) -> bool {
        match (self, incumbent) {
            (Self::Managed { manifest, .. }, Self::Managed { manifest: old, .. }) => {
                manifest.state().accepts(old.state())
            }
            // Direct installers own on-disk compatibility. No manifest is required.
            (Self::Installed { .. }, Self::Installed { .. }) => true,
            _ => false,
        }
    }

    pub(super) fn stable(&self) -> bool {
        matches!(self, Self::Managed { .. }) || !crate::rollout::path_contains_target(self.path())
    }

    fn path(&self) -> &std::path::Path {
        match self {
            Self::Managed { manifest, .. } => manifest.executable(),
            Self::Installed { path, .. } => path,
        }
    }
}

#[derive(Debug)]
pub(super) struct ResidentRelease {
    pub(super) image: Selection,
    #[cfg(unix)]
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "holding the lease prevents collection")
    )]
    lease: File,
}

impl ResidentRelease {
    pub(super) fn acquire(image: Selection) -> io::Result<Arc<Self>> {
        #[cfg(unix)]
        let lease = {
            let file = crate::rollout::open_owned_regular(image.path())?;
            file.try_lock_shared()?;
            file
        };
        Ok(Arc::new(Self {
            image,
            #[cfg(unix)]
            lease,
        }))
    }

    pub(super) fn command(&self) -> io::Result<Command> {
        match &self.image {
            Selection::Managed { manifest, .. } => {
                verify_release(manifest)?;
                let mut command = Command::new(manifest.executable());
                command.args(manifest.arguments());
                Ok(command)
            }
            Selection::Installed { generation, .. } => {
                // A rename between loss and recovery must not launch an unadmitted successor.
                #[cfg(target_os = "linux")]
                let path = {
                    use std::os::fd::AsRawFd as _;
                    PathBuf::from(format!("/proc/self/fd/{}", self.lease.as_raw_fd()))
                };
                #[cfg(not(target_os = "linux"))]
                let path = self.image.path().to_owned();
                if &ReleaseId::digest_file(&path)? != generation {
                    return Err(io::Error::other("installed worker changed before launch"));
                }
                Ok(Command::new(path))
            }
        }
    }
}
