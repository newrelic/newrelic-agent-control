//! OCI-backed [`PackageManager`] implementation that downloads, extracts and retains packages on disk.
use super::downloader::OCIPackageDownloader;
use crate::agent_control::agent_id::AgentID;
use crate::agent_control::defaults::PACKAGES_FOLDER_NAME;
use crate::oci::OciClientError;
use crate::oci::artifact_definitions::LocalAgentPackage;
use crate::package::manager::{
    AgentPackagesRemover, InstalledPackageData, PackageData, PackageManager,
};
use crate::package::oci::downloader::OCIPackageArtifactDownloader;
use crate::package::post_download_hook_executor::{
    PostDownloadHookExecutionError, PostDownloadHookExecutor,
};
use crate::utils::process_group::ProcessGroupSpawner;
use fs::directory_manager::{DirectoryManager, DirectoryManagerFs};
use fs::file::LocalFile;
use fs::file::reader::FileReader;
use std::collections::HashMap;
use std::fmt::Display;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;
use tracing::{debug, error, warn};

/// [`OCIPackageManager`] backed by the default OCI downloader and filesystem directory manager.
pub type DefaultOCIPackageManager =
    OCIPackageManager<OCIPackageArtifactDownloader, DirectoryManagerFs>;

/// Manages OCI packages on disk: downloads, extracts, and retains the most recent installs.
// This is expected to be thread-safe
pub struct OCIPackageManager<D, DM>
where
    D: OCIPackageDownloader,
    DM: DirectoryManager,
{
    downloader: D,
    directory_manager: DM,
    remote_dir: PathBuf,
    latest_installed_packages: Mutex<HashMap<AgentID, InstalledPackageData>>,
    process_groups: ProcessGroupSpawner,
}

/// Errors returned by the OCI package manager.
#[derive(Debug, Error)]
pub enum OCIPackageManagerError {
    /// Downloading the OCI artifact failed.
    #[error("error attempting to download OCI artifact: {0}")]
    Download(OciClientError),
    /// Installing the OCI artifact failed (filesystem error).
    #[error("error attempting to install OCI artifact: {0}")]
    Install(io::Error),
    /// Uninstalling the OCI artifact failed (filesystem error).
    #[error("error attempting to uninstall OCI artifact: {0}")]
    Uninstall(io::Error),
    /// Removing an agent's packages directory failed (filesystem error).
    #[error("error attempting to remove agent packages directory {path}: {source}")]
    RemoveAgentPackages {
        path: String,
        #[source]
        source: io::Error,
    },
    /// Extracting the downloaded archive failed.
    #[error("error extracting archive while installing OCI artifact: {0}")]
    Extraction(String),
    /// The computed package path suffix contained a non-normal component.
    // Naming produces a non-normalized suffix. Should not happen but we can identify bugs with it.
    #[error("Package reference naming validation produces a non-normalized suffix: {0}")]
    NotNormalSuffix(String),
    /// One or more packages could not be removed during the retention purge.
    #[error("errors removing packages: {0}")]
    RetainPackageErrors(RetainPackageErrors),
    /// The package's post-download hook failed.
    #[error("post-download hook execution failed: {0}")]
    PostDownloadHook(#[from] PostDownloadHookExecutionError),
}

/// Collection of per-package errors gathered while purging retained packages.
#[derive(Debug, Default)]
pub struct RetainPackageErrors(Vec<(String, OCIPackageManagerError)>);
impl RetainPackageErrors {
    /// Records an error for the given package id.
    pub fn push(&mut self, package_id: String, error: OCIPackageManagerError) {
        self.0.push((package_id, error));
    }
    /// Returns `true` when no errors have been recorded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl Display for RetainPackageErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let errors = self
            .0
            .iter()
            .map(|(package_id, error)| format!("package_id: {package_id}, error: {error}"))
            .reduce(|acc, s| format!("{acc}, {s}"))
            .unwrap_or_default();
        write!(f, "[{errors}]")?;
        Ok(())
    }
}

const TEMP_PCK_LOCATION: &str = "__temp_packages";
const INSTALLED_PCK_LOCATION: &str = "stored_packages";

impl<D, DM> OCIPackageManager<D, DM>
where
    D: OCIPackageDownloader,
    DM: DirectoryManager,
{
    /// Creates a package manager that stores packages under `remote_dir`.
    pub fn new(downloader: D, directory_manager: DM, remote_dir: PathBuf) -> Self {
        Self {
            downloader,
            directory_manager,
            remote_dir,
            latest_installed_packages: Mutex::new(HashMap::new()),
            process_groups: ProcessGroupSpawner::default(),
        }
    }

    /// Runs the post-download hooks with the given spawner instead of the default one.
    pub fn with_process_groups(mut self, process_groups: ProcessGroupSpawner) -> Self {
        self.process_groups = process_groups;
        self
    }

    /// Downloads and installs the OCI package specified in `package_data`.
    /// The package is first downloaded to `temp_package_path` and then extracted to `package_path`.
    fn install_archive(
        &self,
        package_data: &PackageData,
        tmp_download_path: &Path,
        install_path: &Path,
    ) -> Result<InstalledPackageData, OCIPackageManagerError> {
        self.directory_manager
            .create(tmp_download_path)
            .map_err(OCIPackageManagerError::Install)?;

        let downloaded_package = self
            .downloader
            .download(package_data, tmp_download_path)
            .map_err(OCIPackageManagerError::Download)?;

        self.extract_package(&downloaded_package, install_path)
            .inspect_err(|e| warn!("OCI package installation failed: {}", e))?;

        debug!("OCI package installed at {}", install_path.display());
        Ok(InstalledPackageData {
            id: package_data.id.clone(),
            installation_path: install_path.to_path_buf(),
        })
    }

    // The hook runs on **every** install, including when the package files were already present on
    // disk (an Agent Control restart, or a rollback to a previously-installed version). This is
    // intentional: the hook performs host-side setup/validation that can go stale (kernel changes,
    // missing headers, removed directories), so skipping it when the files are present could start
    // an agent whose prerequisites are no longer met. A non-zero exit fails the install so the
    // agent is not started.
    fn run_post_download_hook(
        &self,
        package_data: &PackageData,
        install_path: &Path,
    ) -> Result<(), OCIPackageManagerError> {
        let Some(hook) = package_data.post_download_hook.as_ref() else {
            return Ok(());
        };
        debug!(
            "Executing post-download hook for package {}",
            package_data.id
        );
        let executor = PostDownloadHookExecutor::new(install_path.to_path_buf())
            .with_process_groups(self.process_groups.clone());
        executor.execute(hook)?;
        Ok(())
    }

    /// Extract the downloaded package file from `download_filepath` to `extract_dir`.
    /// if the extraction is successful, returns the `extract_dir` path.
    /// otherwise if deletes the `extract_dir` and returns an error.
    fn extract_package(
        &self,
        package: &LocalAgentPackage,
        extract_dir: &Path,
    ) -> Result<(), OCIPackageManagerError> {
        // Build and create destination directory
        self.directory_manager
            .create(extract_dir)
            .map_err(OCIPackageManagerError::Install)?;

        package.extract(extract_dir).map_err(|e| {
            _ = self.directory_manager.delete(extract_dir).inspect_err(|e| {
                error!("Failed to delete extraction directory after extraction failure: {e}")
            });
            OCIPackageManagerError::Extraction(e.to_string())
        })?;

        debug!(
            "Package extraction succeeded. Written to {}",
            extract_dir.display()
        );
        Ok(())
    }

    /// Retains the given installed package and the previously retained one, uninstalling any other installed packages for the agent.
    fn retain_packages(
        &self,
        agent_id: &AgentID,
        installed_package: InstalledPackageData,
    ) -> Result<(), OCIPackageManagerError> {
        let mut pkg_to_retain = vec![installed_package.clone()];
        if let Some(previous_package) = self
            .latest_installed_packages
            .lock()
            .expect("fail to acquire lock")
            .insert(agent_id.clone(), installed_package)
        {
            pkg_to_retain.push(previous_package);
        };

        let installed_packages = self.installed_packages(agent_id)?;

        let mut errors = RetainPackageErrors::default();
        for pck_to_remove in installed_packages {
            if pkg_to_retain.contains(&pck_to_remove) {
                continue;
            }
            debug!(
                "Removing {} package {}",
                pck_to_remove.id,
                pck_to_remove.installation_path.display()
            );
            if let Err(e) = self.uninstall(agent_id, pck_to_remove.clone()) {
                errors.push(pck_to_remove.id, e);
            }
        }
        if !errors.is_empty() {
            return Err(OCIPackageManagerError::RetainPackageErrors(errors));
        }

        Ok(())
    }

    /// Lists all installed packages for the given agent.
    fn installed_packages(
        &self,
        agent_id: &AgentID,
    ) -> Result<Vec<InstalledPackageData>, OCIPackageManagerError> {
        let installed_packages_dir =
            get_generic_package_location_path(&self.remote_dir, agent_id, INSTALLED_PCK_LOCATION);

        let mut installed_packages = vec![];
        let id_dirs = LocalFile
            .dir_entries(&installed_packages_dir)
            .map_err(OCIPackageManagerError::Install)?;

        for id_path in id_dirs {
            if !id_path.is_dir() {
                debug!(
                    "Unexpected file found on packages id dir: {}",
                    id_path.display()
                );
                continue;
            }

            let Some(package_id) = id_path.file_name().map(|name| name.to_string_lossy()) else {
                debug!(
                    "Unexpected file found on packages id dir: {}",
                    id_path.display()
                );
                continue;
            };
            let package_dirs = LocalFile
                .dir_entries(&id_path)
                .map_err(OCIPackageManagerError::Install)?;
            for package_dir in package_dirs {
                if !package_dir.is_dir() {
                    debug!(
                        "Unexpected file found on packages dir: {}",
                        package_dir.display()
                    );
                    continue;
                }
                installed_packages.push(InstalledPackageData {
                    id: package_id.to_string(),
                    installation_path: package_dir,
                });
            }
        }
        Ok(installed_packages)
    }
}

/// Returns the installation path for the given package under `base_path`.
pub fn get_package_path(
    base_path: &Path,
    agent_id: &AgentID,
    pck_data: &PackageData,
) -> Result<PathBuf, OCIPackageManagerError> {
    get_generic_package_path(base_path, agent_id, INSTALLED_PCK_LOCATION, pck_data)
}

fn get_temp_package_path(
    base_path: &Path,
    agent_id: &AgentID,
    pck_data: &PackageData,
) -> Result<PathBuf, OCIPackageManagerError> {
    get_generic_package_path(base_path, agent_id, TEMP_PCK_LOCATION, pck_data)
}

fn get_generic_package_path(
    base_path: &Path,
    agent_id: &AgentID,
    location: &str,
    package_data: &PackageData,
) -> Result<PathBuf, OCIPackageManagerError> {
    let package_id_path = get_generic_package_location_path(base_path, agent_id, location);
    Ok(package_id_path
        .join(&package_data.id)
        .join(compute_path_suffix(package_data)?))
}
fn get_generic_package_location_path(
    base_path: &Path,
    agent_id: &AgentID,
    location: &str,
) -> PathBuf {
    get_agent_packages_dir(base_path, agent_id).join(location)
}

fn get_agent_packages_dir(base_path: &Path, agent_id: &AgentID) -> PathBuf {
    base_path.join(PACKAGES_FOLDER_NAME).join(agent_id)
}

/// Computes the download destination of a package [`PackageData`].
///
/// The path is computed by sanitizing the package repository and version strings to ensure it
/// is a valid filename on both Windows and Unix, and to prevent path traversal or injection.
///
/// The sanitization process:
/// 1. Prepends "oci_" to the filename to avoid reserved filenames (e.g. "CON" on Windows) and
///    to prevent the filename from being exactly "." or "..".
/// 2. Replaces directory separators (`/`, `\`) with `__`.
/// 3. Replaces any other character that is not alphanumeric, `.`, `-`, `_`, `@`, etc with `_`.
fn compute_path_suffix(package_data: &PackageData) -> Result<PathBuf, OCIPackageManagerError> {
    let package_full_reference = format!(
        "{}:{}",
        package_data.oci.repository, package_data.oci.version
    );
    let mut safe_name = String::with_capacity(package_full_reference.len() + 4);
    safe_name.push_str("oci_");
    for c in package_full_reference.chars() {
        match c {
            c if std::path::is_separator(c) => safe_name.push_str("__"),
            c if !c.is_alphanumeric() => safe_name.push('_'),
            c => safe_name.push(c),
        }
    }

    let sanitized_path = PathBuf::from(safe_name);

    // Make sure this doesn't have any non-normal component (root ref, parent dir ref, etc)
    sanitized_path.components().try_for_each(|c| match c {
        Component::Normal(_) => Ok(()),
        other => Err(OCIPackageManagerError::NotNormalSuffix(format!(
            "{other:?}"
        ))),
    })?;

    Ok(sanitized_path)
}

impl<D, DM> PackageManager for OCIPackageManager<D, DM>
where
    D: OCIPackageDownloader,
    DM: DirectoryManager,
{
    /// Installs the given OCI package for the specified agent.
    ///
    /// This method downloads the package to a temporary location and then extracts it to its final
    /// installation directory. The final location is determined based on the package data.
    ///
    /// The temporary location is deleted before this function returns, regardless of the install
    /// success or failure.
    ///
    /// # Package Retention Policy
    /// The Package Manager keeps track of the latest installed package. Each install operation executes
    /// an older packages purge operation. The purge operation retains the latest tracked package (current in execution)
    /// and new installed. The main goal of this is to avoid a never ending disk usage growth on package updates.
    fn install(
        &self,
        agent_id: &AgentID,
        package_data: PackageData,
    ) -> Result<InstalledPackageData, OCIPackageManagerError> {
        let package_path = get_package_path(&self.remote_dir, agent_id, &package_data)?;

        let installed_package = if package_path.exists() {
            debug!(
                "Package already installed at {}. Skipping download and extraction.",
                package_path.display()
            );

            InstalledPackageData {
                id: package_data.id.clone(),
                installation_path: package_path.clone(),
            }
        } else {
            let temp_package_path =
                get_temp_package_path(&self.remote_dir, agent_id, &package_data)?;

            // If we face an error during installation, we must ensure the temporary directory is deleted.
            // We hide the error of the folder if something else went wrong.
            let installed_package = self
                .install_archive(&package_data, &temp_package_path, &package_path)
                .inspect_err(|_| _ = self.directory_manager.delete(&temp_package_path))?;

            self.directory_manager
                .delete(&temp_package_path)
                .map_err(OCIPackageManagerError::Install)?;

            installed_package
        };

        self.run_post_download_hook(&package_data, &package_path)?;

        self.retain_packages(agent_id, installed_package.clone())?;

        Ok(installed_package)
    }

    fn uninstall(
        &self,
        _agent_id: &AgentID,
        package: InstalledPackageData,
    ) -> Result<(), OCIPackageManagerError> {
        self.directory_manager
            .delete(&package.installation_path)
            .map_err(OCIPackageManagerError::Uninstall)
    }
}

impl<D, DM> AgentPackagesRemover for OCIPackageManager<D, DM>
where
    D: OCIPackageDownloader,
    DM: DirectoryManager,
{
    fn remove(&self, agent_id: &AgentID) -> Result<(), OCIPackageManagerError> {
        let packages_dir = get_agent_packages_dir(&self.remote_dir, agent_id);
        debug!(%agent_id, path = %packages_dir.display(), "Removing agent packages directory");
        self.directory_manager
            .delete(&packages_dir)
            .map_err(|source| OCIPackageManagerError::RemoveAgentPackages {
                path: packages_dir.display().to_string(),
                source,
            })?;

        self.latest_installed_packages
            .lock()
            .expect("fail to acquire packages lock")
            .remove(agent_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    use crate::agent_type::runtime_config::on_host::executable::rendered::{Args, Env};
    use crate::agent_type::runtime_config::on_host::package::rendered::{
        Oci, PostDownloadHook, Repository, Version,
    };
    use crate::oci::artifact_definitions::PackageMediaType;
    use crate::package::oci::downloader::tests::MockOCIDownloader;
    use crate::utils::extract::tests::TestDataHelper;
    use fs::directory_manager::mock::MockDirectoryManager;
    use fs::file::writer::FileWriter;
    use mockall::predicate::eq;
    use std::collections::HashMap;

    use tempfile::tempdir;

    const TEST_PACKAGE_ID: &str = "test-package";

    fn test_package_data() -> PackageData {
        PackageData {
            id: TEST_PACKAGE_ID.to_string(),
            oci: Oci {
                repository: Repository::from_str("library/busybox").unwrap(),
                version: Version::from_str(
                    "latest@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                )
                .unwrap(),
                public_key_url: None,
            },
            post_download_hook: None,
        }
    }

    fn new_local_package(path: &Path) -> LocalAgentPackage {
        LocalAgentPackage::new(PackageMediaType::AgentPackageLayerTarGz, path.to_path_buf())
    }

    fn new_package_version(version: &str) -> PackageData {
        PackageData {
            id: TEST_PACKAGE_ID.to_string(),
            oci: Oci {
                repository: Repository::from_str("newrelic/fake-agent").unwrap(),
                version: Version::from_str(version).unwrap(),
                public_key_url: None,
            },
            post_download_hook: None,
        }
    }

    fn fake_compressed_package(download_dir: &Path) -> LocalAgentPackage {
        DirectoryManagerFs.create(download_dir).unwrap();
        let downloaded_file = download_dir.join("layer_digest.tar.gz");
        let tmp_dir_to_compress = tempdir().unwrap();
        TestDataHelper::compress_tar_gz(tmp_dir_to_compress.path(), downloaded_file.as_path());

        new_local_package(&downloaded_file)
    }

    #[test]
    fn test_removes_untracked_packages_on_install() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();

        let root_dir = tempdir().unwrap();

        downloader
            .expect_download()
            .times(1)
            .returning(move |_, download_dir| Ok(fake_compressed_package(download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        let untracked_package_path =
            get_package_path(root_dir.path(), &agent_id, &new_package_version("v0")).unwrap();
        DirectoryManagerFs.create(&untracked_package_path).unwrap();

        assert!(untracked_package_path.exists());

        let old_package = pm.install(&agent_id, new_package_version("v1")).unwrap();
        assert!(!untracked_package_path.exists());
        assert!(old_package.installation_path.exists());
    }

    #[test]
    fn test_removes_only_packages_from_agent_id() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();

        let root_dir = tempdir().unwrap();

        downloader
            .expect_download()
            .times(1)
            .returning(move |_, download_dir| Ok(fake_compressed_package(download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        // Existing package from a different agent id should not be removed
        let other_agent_package = get_package_path(
            root_dir.path(),
            &AgentID::try_from("other-agent-id").unwrap(),
            &new_package_version("v0"),
        )
        .unwrap();
        DirectoryManagerFs.create(&other_agent_package).unwrap();

        // Spurious file at installed packages level should not be removed
        let pkg_id_dir =
            get_generic_package_location_path(root_dir.path(), &agent_id, INSTALLED_PCK_LOCATION);
        DirectoryManagerFs.create(&pkg_id_dir).unwrap();
        let pkg_id_level_spurious_file = pkg_id_dir.join("pkg_id_spurious_file");
        LocalFile
            .write(&pkg_id_level_spurious_file, "content".to_string())
            .unwrap();

        let current_package = pm.install(&agent_id, new_package_version("v1")).unwrap();
        assert!(current_package.installation_path.exists());
        assert!(other_agent_package.exists());
        assert!(pkg_id_level_spurious_file.exists());
    }

    #[test]
    fn test_removes_older_packages_when_new_installs() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();

        let root_dir = tempdir().unwrap();

        downloader
            .expect_download()
            .times(3)
            .returning(move |_, download_dir| Ok(fake_compressed_package(download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        let old_package = pm.install(&agent_id, new_package_version("v1")).unwrap();
        assert!(old_package.installation_path.exists());

        let previous_package = pm.install(&agent_id, new_package_version("v2")).unwrap();
        assert!(old_package.installation_path.exists());
        assert!(previous_package.installation_path.exists());

        let current_package = pm.install(&agent_id, new_package_version("v3")).unwrap();
        assert!(!old_package.installation_path.exists());
        assert!(previous_package.installation_path.exists());
        assert!(current_package.installation_path.exists());
    }

    #[test]
    fn test_supports_rollback() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();

        let root_dir = tempdir().unwrap();

        downloader
            .expect_download()
            .times(3)
            .returning(move |_, download_dir| Ok(fake_compressed_package(download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        let v1_package = pm.install(&agent_id, new_package_version("v1")).unwrap();
        assert!(v1_package.installation_path.exists());

        let v2_package = pm.install(&agent_id, new_package_version("v2")).unwrap();
        assert!(v1_package.installation_path.exists());
        assert!(v2_package.installation_path.exists());

        let v1_rollback_package = pm.install(&agent_id, new_package_version("v1")).unwrap();
        assert!(v1_package.installation_path.exists());
        assert!(v2_package.installation_path.exists());
        assert!(v1_rollback_package.installation_path.exists());

        let v3_package = pm.install(&agent_id, new_package_version("v3")).unwrap();
        assert!(v3_package.installation_path.exists());
        assert!(v1_package.installation_path.exists());
        assert!(v1_rollback_package.installation_path.exists());
        assert!(!v2_package.installation_path.exists());
    }

    #[test]
    fn test_install_success() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let root_dir = tempdir().unwrap();
        let download_dir =
            get_temp_package_path(root_dir.path(), &agent_id, &package_data).unwrap();

        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir.clone()))
            .once()
            .returning(move |_, _| Ok(fake_compressed_package(&download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );
        let installed = pm.install(&agent_id, package_data).unwrap();

        TestDataHelper::test_data_uncompressed(installed.installation_path.as_path());

        assert_eq!(installed.id, TEST_PACKAGE_ID.to_string());
    }

    #[test]
    fn test_install_extraction_failure() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let root_dir = tempdir().unwrap();
        let download_dir =
            get_temp_package_path(root_dir.path(), &agent_id, &package_data).unwrap();

        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir.clone()))
            .once()
            .returning(move |_, _| {
                // Mock downloader behavior creating a compressed file with known content, but WRONG FORMAT
                DirectoryManagerFs.create(&download_dir).unwrap();
                let downloaded_file = download_dir.join("layer_digest.tar.gz");
                let tmp_dir_to_compress = tempdir().unwrap();
                TestDataHelper::compress_zip(tmp_dir_to_compress.path(), downloaded_file.as_path());

                Ok(new_local_package(&downloaded_file))
            });

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        let err = pm.install(&agent_id, package_data).unwrap_err();
        assert!(matches!(err, OCIPackageManagerError::Extraction(_)));
    }

    #[test]
    fn test_install_directory_creation_failure() {
        let downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let temp_dir = tempdir().unwrap();
        let remote_dir = temp_dir.path().to_path_buf();

        let download_dir = get_temp_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        directory_manager
            .expect_create()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Err(io::Error::other("error creating directory")));

        directory_manager
            .expect_delete()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        let pm = OCIPackageManager::new(downloader, directory_manager, remote_dir);

        let result = pm.install(&agent_id, package_data);

        assert!(matches!(result, Err(OCIPackageManagerError::Install(_))));
    }

    #[test]
    fn test_install_download_failure() {
        let mut downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let temp_dir = tempdir().unwrap();
        let remote_dir = temp_dir.path().to_path_buf();

        let download_dir = get_temp_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        directory_manager
            .expect_create()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        directory_manager
            .expect_delete()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir))
            .once()
            .returning(|_, _| Err(OciClientError::FetchArtifact("download failed".into())));

        let pm = OCIPackageManager::new(downloader, directory_manager, remote_dir);

        let result = pm.install(&agent_id, package_data);

        assert!(matches!(result, Err(OCIPackageManagerError::Download(_))));
    }

    #[test]
    fn test_install_final_directory_creation_failure() {
        let mut downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let temp_dir = tempdir().unwrap();
        let remote_dir = temp_dir.path().to_path_buf();

        let download_dir = get_temp_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        let downloaded_file = download_dir.join("layer_digest.tar.gz");
        let install_dir = get_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        directory_manager
            .expect_create()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir.clone()))
            .once()
            .returning(move |_, _| Ok(new_local_package(&downloaded_file)));

        directory_manager
            .expect_create()
            .with(eq(install_dir.clone()))
            .once()
            .returning(|_| Err(io::Error::other("error creating directory")));

        directory_manager
            .expect_delete()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        let pm = OCIPackageManager::new(downloader, directory_manager, remote_dir);

        let result = pm.install(&agent_id, package_data);

        assert!(matches!(result, Err(OCIPackageManagerError::Install(_))));
    }

    #[test]
    fn test_install_cleanup_failure() {
        let mut downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();

        let temp_dir = tempdir().unwrap();
        let remote_dir = temp_dir.path().to_path_buf();

        let download_dir = get_temp_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        let install_dir = get_package_path(&remote_dir, &agent_id, &package_data).unwrap();

        directory_manager
            .expect_create()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        directory_manager
            .expect_create()
            .with(eq(install_dir.clone()))
            .once()
            .returning(|_| Ok(()));

        let download_dir_copy = download_dir.clone();
        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir.clone()))
            .once()
            .returning(move |_, _| Ok(fake_compressed_package(&download_dir_copy)));

        directory_manager
            .expect_delete()
            .with(eq(download_dir.clone()))
            .once()
            .returning(|_| Err(io::Error::other("error deleting directory")));

        let pm = OCIPackageManager::new(downloader, directory_manager, remote_dir);

        let result = pm.install(&agent_id, package_data);

        assert!(matches!(result, Err(OCIPackageManagerError::Install(_))));
    }

    #[test]
    fn test_uninstall_success() {
        let downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_path = PathBuf::from("/path/to/package");

        directory_manager
            .expect_delete()
            .with(eq(package_path.clone()))
            .once()
            .returning(|_| Ok(()));

        let pm = OCIPackageManager::new(downloader, directory_manager, PathBuf::from("/tmp/base"));
        let installed_package = InstalledPackageData {
            id: TEST_PACKAGE_ID.to_string(),
            installation_path: package_path,
        };
        let result = pm.uninstall(&agent_id, installed_package);

        assert!(result.is_ok());
    }

    #[test]
    fn test_uninstall_failure() {
        let downloader = MockOCIDownloader::new();
        let mut directory_manager = MockDirectoryManager::new();

        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_path = PathBuf::from("/path/to/package");

        directory_manager
            .expect_delete()
            .with(eq(package_path.clone()))
            .once()
            .returning(|_| Err(io::Error::other("error deleting directory")));

        let temp_dir = tempdir().unwrap();

        let pm =
            OCIPackageManager::new(downloader, directory_manager, temp_dir.path().to_path_buf());
        let installed_package = InstalledPackageData {
            id: TEST_PACKAGE_ID.to_string(),
            installation_path: package_path,
        };
        let result = pm.uninstall(&agent_id, installed_package);

        assert!(matches!(result, Err(OCIPackageManagerError::Uninstall(_))));
    }

    #[test]
    fn test_install_skips_download_if_already_installed() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let package_data = test_package_data();
        let remote_dir = tempdir().unwrap();

        let install_dir = get_package_path(remote_dir.path(), &agent_id, &package_data).unwrap();

        std::fs::create_dir_all(&install_dir).expect("Failed to create dir");

        downloader.expect_download().times(0);

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(remote_dir.path()),
        );

        let installed = pm.install(&agent_id, package_data).unwrap();

        assert_eq!(installed.installation_path, install_dir);
        assert_eq!(installed.id, TEST_PACKAGE_ID);
    }

    #[test]
    fn test_install_runs_hook_even_when_package_already_present() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let mut package_data = test_package_data();
        package_data.post_download_hook = Some(PostDownloadHook {
            path: "nr-agent-control-nonexistent-hook-command".to_string(),
            args: Args(vec![]),
            env: Env(HashMap::new()),
        });

        let remote_dir = tempdir().unwrap();
        let install_dir = get_package_path(remote_dir.path(), &agent_id, &package_data).unwrap();
        std::fs::create_dir_all(&install_dir).expect("Failed to create dir");

        // Package already on disk, so no download.
        downloader.expect_download().times(0);

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(remote_dir.path()),
        );

        // The hook always fails, so a PostDownloadHook error proves it ran. If it were skipped when
        // the package is already present (pre-fix behavior), install() would return Ok.
        let result = pm.install(&agent_id, package_data);
        assert!(matches!(
            result,
            Err(OCIPackageManagerError::PostDownloadHook(_))
        ));
    }

    #[test]
    fn test_install_fails_when_post_download_hook_fails() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let mut package_data = test_package_data();
        package_data.post_download_hook = Some(PostDownloadHook {
            path: "nr-agent-control-nonexistent-hook-command".to_string(),
            args: Args(vec![]),
            env: Env(HashMap::new()),
        });

        let root_dir = tempdir().unwrap();
        let download_dir =
            get_temp_package_path(root_dir.path(), &agent_id, &package_data).unwrap();

        downloader
            .expect_download()
            .with(eq(package_data.clone()), eq(download_dir.clone()))
            .once()
            .returning(move |_, _| Ok(fake_compressed_package(&download_dir)));

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        let result = pm.install(&agent_id, package_data);
        assert!(matches!(
            result,
            Err(OCIPackageManagerError::PostDownloadHook(_))
        ));
    }

    #[test]
    fn test_install_runs_successful_hook_when_package_already_present() {
        let mut downloader = MockOCIDownloader::new();
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let mut package_data = test_package_data();
        // Cross-platform hook that exits 0 with no side effects: run the test binary with `--list`,
        // which makes the test harness list its tests and exit successfully.
        let test_bin = std::env::current_exe().expect("path to the running test executable");
        package_data.post_download_hook = Some(PostDownloadHook {
            path: test_bin.to_string_lossy().to_string(),
            args: Args(vec!["--list".to_string()]),
            env: Env(HashMap::new()),
        });

        let remote_dir = tempdir().unwrap();
        let install_dir = get_package_path(remote_dir.path(), &agent_id, &package_data).unwrap();
        std::fs::create_dir_all(&install_dir).expect("Failed to create dir");

        // Package already on disk, so no download.
        downloader.expect_download().times(0);

        let pm = OCIPackageManager::new(
            downloader,
            DirectoryManagerFs,
            PathBuf::from(remote_dir.path()),
        );

        let installed = pm
            .install(&agent_id, package_data)
            .expect("install with a successful hook should succeed");
        assert_eq!(installed.installation_path, install_dir);
    }

    #[test]
    fn test_remove_agent_packages_deletes_only_that_agent() {
        let agent_id_to_remove = AgentID::try_from("agent-id").unwrap();
        let other_agent_id = AgentID::try_from("other-agent-id").unwrap();
        let root_dir = tempdir().unwrap();

        let agent_package =
            get_package_path(root_dir.path(), &agent_id_to_remove, &test_package_data()).unwrap();
        let other_package =
            get_package_path(root_dir.path(), &other_agent_id, &test_package_data()).unwrap();
        DirectoryManagerFs.create(&agent_package).unwrap();
        DirectoryManagerFs.create(&other_package).unwrap();

        let pm = OCIPackageManager::new(
            MockOCIDownloader::new(),
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        pm.remove(&agent_id_to_remove).unwrap();

        assert!(!get_agent_packages_dir(root_dir.path(), &agent_id_to_remove).exists());
        assert!(
            !pm.latest_installed_packages
                .lock()
                .unwrap()
                .contains_key(&agent_id_to_remove)
        );

        assert!(other_package.exists());
    }

    #[test]
    fn test_remove_agent_packages_is_ok_when_missing() {
        let agent_id = AgentID::try_from("agent-id").unwrap();
        let root_dir = tempdir().unwrap();

        let pm = OCIPackageManager::new(
            MockOCIDownloader::new(),
            DirectoryManagerFs,
            PathBuf::from(root_dir.path()),
        );

        assert!(pm.remove(&agent_id).is_ok());
    }
}
