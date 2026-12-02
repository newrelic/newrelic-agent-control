//! On-host resource cleaner that wipes a removed sub-agent's fleet data, logs and OpAMP instance id

use fs::directory_manager::DirectoryManager;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use tracing::{debug, info, instrument, warn};

use crate::agent_control::agent_id::AgentID;
use crate::agent_control::config::SubAgentsMap;
use crate::agent_control::defaults::RESERVED_AGENT_IDS;
use crate::agent_type::agent_type_id::AgentTypeID;
use crate::agent_type::definition::AgentTypeDefinition;
use crate::agent_type::registry::{AgentTypeRegistry, AgentTypeRegistryError};
use crate::agent_type::runtime_config::Deployment;
use crate::agent_type::runtime_config::on_host::filesystem::DeclaredPaths;
use crate::opamp::instance_id::storer::{InstanceIDStorer, StorerError};
use crate::package::manager::AgentPackagesRemover;
use crate::package::oci::package_manager::OCIPackageManagerError;
use crate::sub_agent::on_host::managed_process::spawned_process::log_files::agent_log_dir;
use crate::sub_agent::on_host::process_group_tracker::{
    ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup,
};
use crate::values::config_repository::{ConfigRepository, ConfigRepositoryError};

use super::{ResourceCleaner, ResourceCleanerError};

/// On-host implementation of [`ResourceCleaner`] that wipes a sub-agent's fleet data by
/// delegating to the same storers that wrote it, also recursively deletes the sub-agent's
/// dedicated filesystem and log directories and its installed packages (via the
/// [`AgentPackagesRemover`], which owns the on-disk package layout), regardless of what it
/// contains, because the agent has been removed from the fleet.
/// The same removal logic is reused at startup by [`Self::cleanup_stale_agents`] to reclaim the
/// resources of agents removed from the fleet config while Agent Control was stopped.
pub struct OnHostCleaner<S, C, D, P, R, T>
where
    S: InstanceIDStorer,
    C: ConfigRepository,
    D: DirectoryManager,
    P: AgentPackagesRemover,
    R: AgentTypeRegistry,
    T: ProcessGroupTracker,
{
    instance_id_storer: Arc<S>,
    config_repo: Arc<C>,
    agent_filesystem_base: PathBuf,
    fleet_data_base: PathBuf,
    log_dir: PathBuf,
    dir_manager: Arc<D>,
    package_remover: Arc<P>,
    registry: Arc<R>,
    shared_filesystem_base: PathBuf,
    process_group_tracker: T,
}

impl<S, C, D, P, R, T> OnHostCleaner<S, C, D, P, R, T>
where
    S: InstanceIDStorer,
    C: ConfigRepository,
    D: DirectoryManager,
    P: AgentPackagesRemover,
    R: AgentTypeRegistry,
    T: ProcessGroupTracker,
{
    /// Builds a cleaner delegating to the given instance-id storer, config repository and package
    /// remover, and resolving shared-filesystem paths through the agent type registry.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        instance_id_storer: Arc<S>,
        config_repo: Arc<C>,
        agent_filesystem_base: PathBuf,
        fleet_data_base: PathBuf,
        log_dir: PathBuf,
        dir_manager: Arc<D>,
        package_remover: Arc<P>,
        registry: Arc<R>,
        shared_filesystem_base: PathBuf,
        process_group_tracker: T,
    ) -> Self {
        Self {
            instance_id_storer,
            config_repo,
            agent_filesystem_base,
            fleet_data_base,
            log_dir,
            dir_manager,
            package_remover,
            registry,
            shared_filesystem_base,
            process_group_tracker,
        }
    }

    /// Kills the process groups of one agent.
    fn kill_agent_groups(&self, agent_id: &AgentID) -> Result<(), OnHostCleanerError> {
        let groups = self
            .process_group_tracker
            .tracked_groups()
            .map_err(OnHostCleanerError::ProcessGroups)?;
        Self::kill_all(
            groups
                .into_iter()
                .filter(|group| group.agent_id() == agent_id),
        );
        Ok(())
    }

    /// Kills the process groups of every agent that is not in `configured`, which also catches the
    /// processes a previous Agent Control run left behind for an agent that was removed.
    fn kill_groups_not_in(&self, configured: &SubAgentsMap) -> Result<(), OnHostCleanerError> {
        let groups = self
            .process_group_tracker
            .tracked_groups()
            .map_err(OnHostCleanerError::ProcessGroups)?;
        Self::kill_all(
            groups
                .into_iter()
                .filter(|group| !configured.contains_key(group.agent_id())),
        );
        Ok(())
    }

    fn kill_all(groups: impl Iterator<Item = T::Group>) {
        for group in groups {
            let agent_id = group.agent_id().clone();
            info!(%agent_id, "Killing the process group of an agent no longer in the fleet config");
            if let Err(err) = group.kill() {
                warn!(%agent_id, %err, "Failed to kill a process group");
            }
        }
    }

    /// Deletes all on-disk resources Agent Control owns for `agent_id`: its stored remote config,
    /// its OpAMP instance id, its dedicated filesystem and fleet-data and log directories, and its
    /// installed packages.
    fn remove_agent_resources(&self, agent_id: &AgentID) -> Result<(), OnHostCleanerError> {
        debug!(%agent_id, "Cleaning remote config data");
        self.config_repo
            .delete_remote(agent_id)
            .map_err(OnHostCleanerError::RemoteConfig)?;

        debug!(%agent_id, "Cleaning opamp identifier data");
        self.instance_id_storer
            .delete(agent_id)
            .map_err(OnHostCleanerError::InstanceId)?;

        self.delete_agent_dir(&self.fleet_data_base, agent_id)?;
        self.delete_agent_dir(&self.agent_filesystem_base, agent_id)?;
        self.delete_dir(agent_log_dir(&self.log_dir, agent_id))?;

        debug!(%agent_id, "Cleaning agent packages");
        self.package_remover
            .remove(agent_id)
            .map_err(OnHostCleanerError::Packages)?;

        Ok(())
    }

    /// Deletes `base.join(agent_id)`, one of the fixed per-agent directories (filesystem,
    /// fleet-data).
    fn delete_agent_dir(&self, base: &Path, agent_id: &AgentID) -> Result<(), OnHostCleanerError> {
        self.delete_dir(base.join(agent_id))
    }

    /// Deletes `dir`, logging and wrapping any failure with the path for context.
    fn delete_dir(&self, dir: PathBuf) -> Result<(), OnHostCleanerError> {
        debug!(path = ?dir, "Cleaning agent directory");
        self.dir_manager
            .delete(&dir)
            .map_err(|source| OnHostCleanerError::Filesystem { path: dir, source })
    }

    /// Cleans up everything left behind by agents that are not present in the provided [SubAgentsMap].
    pub fn cleanup_stale_agents(&self, configured: &SubAgentsMap) {
        if let Err(err) = self.kill_groups_not_in(configured) {
            warn!(%err, "Failed to kill the process groups of agents no longer in fleet config");
        }
        self.purge_stale_agents(configured.keys().map(|id| id.as_str()));
        self.reconcile_shared_filesystem(configured);
    }

    /// Reclaims the per-agent resources of any agent that is no longer in the agents config.
    fn purge_stale_agents<'a>(&self, configured_agent_ids: impl IntoIterator<Item = &'a str>) {
        let skip: HashSet<String> = configured_agent_ids
            .into_iter()
            .map(String::from)
            .chain(RESERVED_AGENT_IDS.iter().map(|id| id.to_string()))
            .collect();

        let mut names: HashSet<String> = HashSet::new();
        names.extend(self.agent_dir_names(&self.agent_filesystem_base));
        names.extend(self.agent_dir_names(&self.fleet_data_base));

        for name in names {
            if skip.contains(&name) {
                continue;
            }
            let agent_id = match AgentID::try_from(name.as_str()) {
                Ok(id) => id,
                Err(err) => {
                    warn!(?err, name, "skipping stale directory with invalid agent id");
                    continue;
                }
            };
            tracing::info!(%agent_id, "reclaiming resources of agent no longer in fleet config");
            if let Err(err) = self.remove_agent_resources(&agent_id) {
                warn!(?err, %agent_id, "failed to reclaim stale agent resources");
            }
        }
    }

    /// Lists the immediate child directory names under `base` (the per-agent subdirectories).
    /// A missing `base` yields no names; a listing error is logged and treated as empty.
    fn agent_dir_names(&self, base: &Path) -> impl Iterator<Item = String> {
        self.dir_manager
            .list(base)
            .inspect_err(|err| warn!(?err, ?base, "cannot list agent directory for stale cleanup"))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
    }

    fn get_definition(
        &self,
        agent_type: &AgentTypeID,
    ) -> Result<AgentTypeDefinition, OnHostCleanerError> {
        self.registry
            .get(agent_type)
            .map_err(|source| OnHostCleanerError::AgentTypeResolution {
                agent_type: agent_type.clone(),
                source: Box::new(source),
            })
    }

    /// The shared-filesystem paths an agent type declares. A non-on-host type declares none.
    fn declared_shared_paths(&self, definition: &AgentTypeDefinition) -> DeclaredPaths {
        match &definition.runtime_config.deployment {
            Deployment::Host(on_host) => on_host
                .shared_filesystem()
                .declared_paths(&self.shared_filesystem_base),
            Deployment::K8s(_) => DeclaredPaths::default(),
        }
    }

    /// All per-agent filesystem paths an agent type declares, rooted at the agent's dir.
    fn declared_agent_filesystem_paths(
        &self,
        agent_id: &AgentID,
        definition: &AgentTypeDefinition,
    ) -> DeclaredPaths {
        let agent_dir = self.agent_filesystem_base.join(agent_id.as_str());
        match &definition.runtime_config.deployment {
            Deployment::Host(on_host) => on_host.filesystem().declared_paths(&agent_dir),
            Deployment::K8s(_) => DeclaredPaths::default(),
        }
    }

    /// Union of shared-filesystem paths declared by every agent in `agents`. Once combined, no two
    /// agents may claim the same `exclusive` path, and a `dirs` node is safe to remove only once
    /// none of them still declares it.
    fn declared_shared_paths_from_all_agents(
        &self,
        agents: &SubAgentsMap,
    ) -> Result<DeclaredPaths, OnHostCleanerError> {
        let mut all_shared_paths = DeclaredPaths::default();
        for config in agents.values() {
            let definition = self.get_definition(&config.agent_type)?;
            let paths = self.declared_shared_paths(&definition);
            all_shared_paths.exclusive.extend(paths.exclusive);
            all_shared_paths.dirs.extend(paths.dirs);
        }
        Ok(all_shared_paths)
    }

    /// Reconciles both the per-agent and shared filesystems when an agent type version changes.
    /// Per-agent filesystem: paths declared by `old_type` but absent in `new_type` are deleted.
    /// Shared filesystem: only paths that no currently active agent still declares are deleted.
    /// This prevents removing paths that are co-owned by another agent.
    fn reconcile_filesystems_on_version_bump(
        &self,
        agent_id: &AgentID,
        old_type: &AgentTypeID,
        new_type: &AgentTypeID,
        active_agents: &SubAgentsMap,
    ) -> Result<(), OnHostCleanerError> {
        let old_def = self.get_definition(old_type)?;
        let new_def = self.get_definition(new_type)?;
        let old_agent = self.declared_agent_filesystem_paths(agent_id, &old_def);
        let new_agent = self.declared_agent_filesystem_paths(agent_id, &new_def);
        delete_stale_paths(&old_agent, &new_agent)
            .map_err(|(path, source)| OnHostCleanerError::AgentFilesystem { path, source })?;

        let old_shared = self.declared_shared_paths(&old_def);
        let active_shared = self.declared_shared_paths_from_all_agents(active_agents)?;
        delete_stale_paths(&old_shared, &active_shared)
            .map_err(|(path, source)| OnHostCleanerError::SharedFilesystem { path, source })?;

        Ok(())
    }

    /// Removes `agent_type`'s shared paths that no agent in `active_agents` still declares: its
    /// files, whole managed directories, and co-owned directories nobody else references anymore.
    fn remove_orphaned_shared_paths(
        &self,
        agent_type: &AgentTypeID,
        active_agents: &SubAgentsMap,
    ) -> Result<(), OnHostCleanerError> {
        let definition = self.get_definition(agent_type)?;
        let declared = self.declared_shared_paths(&definition);
        let active = self.declared_shared_paths_from_all_agents(active_agents)?;
        delete_stale_paths(&declared, &active)
            .map_err(|(path, source)| OnHostCleanerError::SharedFilesystem { path, source })
    }

    /// Deletes shared paths no configured agent declares: exclusive paths no longer claimed by
    /// anyone, and `dirs` nodes no configured agent references anymore.
    fn reconcile_shared_filesystem(&self, configured: &SubAgentsMap) {
        let mut exclusive = HashSet::new();
        let mut dirs = HashSet::new();
        for agent_config in configured.values() {
            match self.get_definition(&agent_config.agent_type) {
                Ok(definition) => {
                    let declared = self.declared_shared_paths(&definition);
                    exclusive.extend(declared.exclusive);
                    dirs.extend(declared.dirs);
                }
                Err(err) => {
                    warn!(
                        ?err,
                        "skipping shared filesystem reconcile: an agent type could not be resolved"
                    );
                    return;
                }
            }
        }

        if let Err(err) = reconcile_shared_dir(&self.shared_filesystem_base, &exclusive, &dirs) {
            warn!(?err, base = ?self.shared_filesystem_base, "shared filesystem reconcile failed");
        }
    }
}

/// Deletes paths in `old` that are absent in `new`. Returns the offending `(path, io::Error)` on
/// failure so the caller can wrap it into the appropriate error variant via `map_err`.
fn delete_stale_paths(
    old: &DeclaredPaths,
    new: &DeclaredPaths,
) -> Result<(), (PathBuf, io::Error)> {
    for path in old
        .exclusive
        .difference(&new.exclusive)
        .chain(old.dirs.difference(&new.dirs))
    {
        remove_path(path).map_err(|e| (path.clone(), e))?;
    }
    Ok(())
}

/// Deletes a file, a symlink (never its target) or a whole directory subtree at `path`. A missing
/// path is not an error.
fn remove_path(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Recursively deletes paths under `dir` not declared by any configured agent. For a subdirectory
/// found along the way:
/// - in `exclusive`: kept whole, not descended into (an individually-owned file or a whole managed
///   subtree can't have stray contents pruned from it).
/// - in `dirs` (but not `exclusive`): kept, and recursed into to prune stray contents.
/// - in neither (no configured agent declares it): removed wholesale, not descended into.
///
/// A non-directory entry not in `exclusive` is removed. Symlinks are never followed: one not in
/// `exclusive` is removed as a link, even if it points to a directory.
fn reconcile_shared_dir(
    dir: &Path,
    exclusive: &HashSet<PathBuf>,
    dirs: &HashSet<PathBuf>,
) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        // `DirEntry::file_type` does not follow symlinks.
        if entry.file_type()?.is_dir() {
            if exclusive.contains(&path) {
                continue;
            }
            if dirs.contains(&path) {
                reconcile_shared_dir(&path, exclusive, dirs)?;
            } else {
                remove_path(&path)?;
            }
        } else if !exclusive.contains(&path) {
            remove_path(&path)?;
        }
    }
    Ok(())
}

impl<S, C, D, P, R, T> ResourceCleaner for OnHostCleaner<S, C, D, P, R, T>
where
    S: InstanceIDStorer,
    C: ConfigRepository,
    D: DirectoryManager,
    P: AgentPackagesRemover,
    R: AgentTypeRegistry,
    T: ProcessGroupTracker,
{
    #[instrument(skip_all, name = "agent_resource_clean", fields(%agent_id))]
    fn on_agent_removed(
        &self,
        agent_id: &AgentID,
        agent_type: &AgentTypeID,
        active_agents: &SubAgentsMap,
    ) -> Result<(), ResourceCleanerError> {
        if agent_id == &AgentID::AgentControl {
            return Err(OnHostCleanerError::AgentControlId.into());
        }
        self.kill_agent_groups(agent_id)?;
        self.remove_agent_resources(agent_id)?;
        self.remove_orphaned_shared_paths(agent_type, active_agents)?;
        Ok(())
    }

    #[instrument(skip_all, name = "agent_version_bump_reconcile", fields(%agent_id))]
    fn on_agent_type_version_update(
        &self,
        agent_id: &AgentID,
        old_agent_type: &AgentTypeID,
        new_agent_type: &AgentTypeID,
        active_agents: &SubAgentsMap,
    ) -> Result<(), ResourceCleanerError> {
        self.reconcile_filesystems_on_version_bump(
            agent_id,
            old_agent_type,
            new_agent_type,
            active_agents,
        )?;
        Ok(())
    }

    #[instrument(skip_all, name = "agent_type_replaced_cleanup", fields(%agent_id))]
    fn on_agent_type_replaced(
        &self,
        agent_id: &AgentID,
        old_agent_type: &AgentTypeID,
        _new_agent_type: &AgentTypeID,
        active_agents: &SubAgentsMap,
    ) -> Result<(), ResourceCleanerError> {
        self.remove_agent_resources(agent_id)?;
        self.remove_orphaned_shared_paths(old_agent_type, active_agents)?;
        Ok(())
    }
}

/// Errors produced by the [`OnHostCleaner`].
#[derive(Debug, Error)]
pub enum OnHostCleanerError {
    /// Cleanup was attempted for the reserved Agent Control id.
    #[error("attempted to clean up resources for Agent Control")]
    AgentControlId,
    /// Failed to delete the stored OpAMP instance id.
    #[error("failed to delete stored instance id: {0}")]
    InstanceId(#[source] StorerError),
    /// Failed to delete the stored remote configuration.
    #[error("failed to delete stored remote config: {0}")]
    RemoteConfig(#[source] ConfigRepositoryError),
    /// Failed to delete one of the agent's fixed per-agent directories (filesystem, fleet-data or
    /// log).
    #[error("failed to delete agent directory {path:?}: {source}")]
    Filesystem {
        /// The path in the filesystem that couldn't be deleted.
        path: PathBuf,
        /// The io error.
        #[source]
        source: std::io::Error,
    },
    /// Failed to kill the process group of an agent.
    #[error("failed to kill agent process groups: {0}")]
    ProcessGroups(#[source] ProcessGroupTrackerError),
    /// Failed to remove the agent's installed packages.
    #[error("failed to remove agent packages: {0}")]
    Packages(#[source] OCIPackageManagerError),
    /// Failed to delete a per-agent filesystem path owned by the removed or type-changed agent.
    #[error("failed to delete agent filesystem path {path:?}: {source}")]
    AgentFilesystem {
        /// The path that couldn't be deleted.
        path: PathBuf,
        /// The io error.
        #[source]
        source: std::io::Error,
    },
    /// The agent type could not be resolved, so its shared-filesystem paths are unknown.
    #[error("failed to resolve agent type {agent_type} for shared filesystem cleanup: {source}")]
    AgentTypeResolution {
        /// The agent type that could not be resolved.
        agent_type: AgentTypeID,
        /// The registry lookup error (boxed to keep the error enum small).
        #[source]
        source: Box<AgentTypeRegistryError>,
    },
    /// Failed to delete a shared-filesystem path owned by the removed agent.
    #[error("failed to delete shared filesystem path {path:?}: {source}")]
    SharedFilesystem {
        /// The shared path that couldn't be deleted.
        path: PathBuf,
        /// The io error.
        #[source]
        source: std::io::Error,
    },
}

impl From<OnHostCleanerError> for ResourceCleanerError {
    fn from(err: OnHostCleanerError) -> Self {
        Self(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::defaults::{
        AGENT_CONTROL_ID, AGENT_FILESYSTEM_FOLDER_NAME, FOLDER_NAME_FLEET_DATA,
        SHARED_FILESYSTEM_FOLDER_NAME,
    };
    use crate::agent_type::definition::AgentTypeDefinition;
    use crate::agent_type::registry::tests::MockAgentTypeRegistry;
    use crate::opamp::instance_id::storer::tests::MockInstanceIDStorer;
    use crate::package::manager::tests::MockAgentPackagesRemover;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, TestProcessGroupTracker, test_process_group_tracker,
    };
    use crate::values::config_repository::tests::MockConfigRepository;
    use ::fs::directory_manager::mock::MockDirectoryManager;
    use mockall::predicate;
    use std::path::Path;

    fn agent_id(s: &str) -> AgentID {
        AgentID::try_from(s).unwrap()
    }

    fn packages_error() -> OCIPackageManagerError {
        OCIPackageManagerError::RemoveAgentPackages {
            path: "/var/lib/newrelic-agent-control/packages/foo-agent".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        }
    }

    fn any_type_id() -> AgentTypeID {
        AgentTypeID::try_from("newrelic/com.example.foo:0.0.1").unwrap()
    }

    /// Root for the fake bases below. Under the OS temp dir so a test that accidentally exercises
    /// a real `DirectoryManager` instead of a mock can never touch a real system path.
    fn fake_root() -> PathBuf {
        std::env::temp_dir().join("newrelic-agent-control-test")
    }

    fn fs_base() -> PathBuf {
        fake_root().join(AGENT_FILESYSTEM_FOLDER_NAME)
    }

    fn fleet_base() -> PathBuf {
        fake_root().join(FOLDER_NAME_FLEET_DATA)
    }

    fn shared_base() -> PathBuf {
        fake_root().join(SHARED_FILESYSTEM_FOLDER_NAME)
    }

    fn log_base() -> PathBuf {
        fake_root().join("log")
    }

    /// A registry whose types declare no shared filesystem (empty/k8s definitions), so shared-path
    /// cleanup is a no-op. Used by the per-agent cleanup tests, which do not exercise shared paths.
    fn no_shared_registry() -> MockAgentTypeRegistry {
        let mut registry = MockAgentTypeRegistry::new();
        registry
            .expect_get()
            .returning(|id| Ok(AgentTypeDefinition::empty_with_metadata(id.clone())));
        registry
    }

    /// Builds a cleaner for shared-filesystem tests: real registry-driven paths against a real
    /// (temp) shared base, with the per-agent collaborators left unused (shared cleanup does not
    /// touch them).
    fn shared_cleaner(
        registry: MockAgentTypeRegistry,
        shared_base: PathBuf,
    ) -> OnHostCleaner<
        MockInstanceIDStorer,
        MockConfigRepository,
        MockDirectoryManager,
        MockAgentPackagesRemover,
        MockAgentTypeRegistry,
        TestProcessGroupTracker,
    > {
        OnHostCleaner::new(
            Arc::new(MockInstanceIDStorer::new()),
            Arc::new(MockConfigRepository::new()),
            fs_base(),
            fleet_base(),
            log_base(),
            Arc::new(MockDirectoryManager::new()),
            Arc::new(MockAgentPackagesRemover::new()),
            Arc::new(registry),
            shared_base,
            test_process_group_tracker(),
        )
    }

    /// A host Agent Type whose `deployment.shared_filesystem` is the given entry tree (built as a
    /// JSON value, so no YAML indentation to align).
    fn host_type_with_filesystem(filesystem: serde_json::Value) -> AgentTypeDefinition {
        let definition = serde_json::json!({
            "name": "ohi",
            "namespace": "test",
            "version": "0.0.1",
            "platform": "host",
            "operating_system": "linux",
            "variables": {},
            "deployment": { "filesystem": filesystem },
        });
        let yaml = serde_saphyr::to_string(&definition).expect("definition must serialize");
        serde_saphyr::from_str(&yaml).expect("host agent type must parse")
    }

    /// Cleaner wired for agent-filesystem reconciliation tests: real filesystem bases against a
    /// real (temp) per-agent dir, with unused collaborators stubbed out.
    fn agent_filesystem_cleaner(
        registry: MockAgentTypeRegistry,
        agent_filesystem_base: PathBuf,
    ) -> OnHostCleaner<
        MockInstanceIDStorer,
        MockConfigRepository,
        MockDirectoryManager,
        MockAgentPackagesRemover,
        MockAgentTypeRegistry,
        TestProcessGroupTracker,
    > {
        OnHostCleaner::new(
            Arc::new(MockInstanceIDStorer::new()),
            Arc::new(MockConfigRepository::new()),
            agent_filesystem_base,
            fleet_base(),
            log_base(),
            Arc::new(MockDirectoryManager::new()),
            Arc::new(MockAgentPackagesRemover::new()),
            Arc::new(registry),
            shared_base(),
            test_process_group_tracker(),
        )
    }

    fn host_type_with_shared(shared_filesystem: serde_json::Value) -> AgentTypeDefinition {
        let definition = serde_json::json!({
            "name": "ohi",
            "namespace": "test",
            "version": "0.0.1",
            "platform": "host",
            "operating_system": "linux",
            "variables": {},
            "deployment": { "shared_filesystem": shared_filesystem },
        });
        let yaml = serde_saphyr::to_string(&definition).expect("definition must serialize");
        serde_saphyr::from_str(&yaml).expect("host agent type must parse")
    }

    fn configured(agents: &[(&str, &str)]) -> SubAgentsMap {
        agents
            .iter()
            .map(|(id, agent_type)| {
                (
                    agent_id(id),
                    crate::agent_control::config::SubAgentConfig {
                        agent_type: AgentTypeID::try_from(*agent_type).unwrap(),
                    },
                )
            })
            .collect()
    }

    fn cleaner(
        instance_id_storer: MockInstanceIDStorer,
        config_repo: MockConfigRepository,
        dir_manager: MockDirectoryManager,
        package_remover: MockAgentPackagesRemover,
    ) -> OnHostCleaner<
        MockInstanceIDStorer,
        MockConfigRepository,
        MockDirectoryManager,
        MockAgentPackagesRemover,
        MockAgentTypeRegistry,
        TestProcessGroupTracker,
    > {
        OnHostCleaner::new(
            Arc::new(instance_id_storer),
            Arc::new(config_repo),
            fs_base(),
            fleet_base(),
            log_base(),
            Arc::new(dir_manager),
            Arc::new(package_remover),
            Arc::new(no_shared_registry()),
            shared_base(),
            test_process_group_tracker(),
        )
    }

    #[test]
    fn clean_deletes_instance_id_remote_config_and_agent_filesystem_dir() {
        let id = agent_id("foo-agent");
        let expected_fs_dir = fs_base().join(id.as_str());
        let expected_fleet_data_dir = fleet_base().join(id.as_str());
        let expected_log_dir = log_base().join(id.as_str());

        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer
            .expect_delete()
            .once()
            .with(predicate::eq(id.clone()))
            .returning(|_| Ok(()));

        let mut config_repo = MockConfigRepository::new();
        config_repo
            .expect_delete_remote()
            .once()
            .with(predicate::eq(id.clone()))
            .returning(|_| Ok(()));

        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_delete(&expected_fs_dir);
        dir_manager.should_delete(&expected_fleet_data_dir);
        dir_manager.should_delete(&expected_log_dir);

        let cleaner = cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            MockAgentPackagesRemover::new().removing(&[id.as_str()]),
        );

        assert!(
            cleaner
                .on_agent_removed(&id, &any_type_id(), &configured(&[]))
                .is_ok()
        );
    }

    /// When the directory manager's `delete` fails, `clean` propagates the error rather than
    /// swallowing it, annotating it with `agent filesystem directory` for context.
    #[test]
    fn clean_propagates_directory_manager_delete_error() {
        let id = agent_id("foo-agent");
        let expected_fs_dir = fs_base().join(id.as_str());
        let expected_fleet_data_dir = fleet_base().join(id.as_str());

        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer.expect_delete().returning(|_| Ok(()));
        let mut config_repo = MockConfigRepository::new();
        config_repo.expect_delete_remote().returning(|_| Ok(()));
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_delete(&expected_fleet_data_dir);
        dir_manager.should_not_delete(
            &expected_fs_dir,
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );

        let cleaner = cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            MockAgentPackagesRemover::new().removing(&[]),
        );

        let err = cleaner
            .on_agent_removed(&id, &any_type_id(), &configured(&[]))
            .unwrap_err();
        assert!(err.0.contains("failed to delete agent directory"));
        assert!(err.0.contains(&format!("{expected_fs_dir:?}")));
    }

    #[test]
    fn clean_propagates_package_removal_error() {
        let id = agent_id("foo-agent");
        let expected_fs_dir = fs_base().join(id.as_str());
        let expected_fleet_data_dir = fleet_base().join(id.as_str());
        let expected_log_dir = log_base().join(id.as_str());

        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer.expect_delete().returning(|_| Ok(()));
        let mut config_repo = MockConfigRepository::new();
        config_repo.expect_delete_remote().returning(|_| Ok(()));
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_delete(&expected_fs_dir);
        dir_manager.should_delete(&expected_fleet_data_dir);
        dir_manager.should_delete(&expected_log_dir);

        let mut package_remover = MockAgentPackagesRemover::new();
        package_remover
            .expect_remove()
            .with(predicate::eq(id.clone()))
            .once()
            .returning(|_| Err(packages_error()));

        let cleaner = cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        );

        let err = cleaner
            .on_agent_removed(&id, &any_type_id(), &configured(&[]))
            .unwrap_err();
        assert!(err.0.contains("failed to remove agent packages"));
    }

    #[test]
    fn clean_refuses_agent_control_id() {
        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer.expect_delete().never();
        let mut config_repo = MockConfigRepository::new();
        config_repo.expect_delete_remote().never();
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.expect_delete().never();
        let mut package_remover = MockAgentPackagesRemover::new();
        package_remover.expect_remove().never();

        let cleaner = cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        );

        let result =
            cleaner.on_agent_removed(&AgentID::AgentControl, &any_type_id(), &configured(&[]));

        assert!(result.is_err());
    }

    /// Orphans (agents no longer configured) are fully reclaimed — remote config, instance id,
    /// filesystem dir and packages — and discovered from BOTH the filesystem and fleet-data bases.
    /// Configured agents survive.
    #[test]
    fn purge_reclaims_orphans_from_filesystem_and_fleet_data() {
        let orphan_fs = agent_id("orphan-fs");
        let orphan_fleet = agent_id("orphan-fleet");

        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_list(
            &fs_base(),
            vec![fs_base().join("kept"), fs_base().join("orphan-fs")],
        );
        dir_manager.should_list(&fleet_base(), vec![fleet_base().join("orphan-fleet")]);
        let mut config_repo = MockConfigRepository::new();
        let mut instance_id_storer = MockInstanceIDStorer::new();
        // `remove_agent_resources` always deletes the agent's filesystem dir (idempotent),
        // regardless of which base the orphan was discovered from.
        for orphan in [&orphan_fs, &orphan_fleet] {
            dir_manager.should_delete(&fs_base().join(orphan.as_str()));
            dir_manager.should_delete(&fleet_base().join(orphan.as_str()));
            dir_manager.should_delete(&log_base().join(orphan.as_str()));
            config_repo
                .expect_delete_remote()
                .with(predicate::eq(orphan.clone()))
                .once()
                .returning(|_| Ok(()));
            instance_id_storer
                .expect_delete()
                .with(predicate::eq(orphan.clone()))
                .once()
                .returning(|_| Ok(()));
        }

        let package_remover =
            MockAgentPackagesRemover::new().removing(&["orphan-fs", "orphan-fleet"]);

        cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        )
        .purge_stale_agents(["kept"]);
    }

    /// Agent Control's own directory (a reserved ID) is never reclaimed.
    #[test]
    fn purge_skips_agent_control_dir() {
        let orphan = agent_id("orphan");

        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_list(&fs_base(), vec![]);
        dir_manager.should_list(
            &fleet_base(),
            vec![
                fleet_base().join(AGENT_CONTROL_ID),
                fleet_base().join("orphan"),
            ],
        );
        dir_manager.should_delete(&fs_base().join("orphan"));
        dir_manager.should_delete(&fleet_base().join("orphan"));
        dir_manager.should_delete(&log_base().join("orphan"));

        let mut config_repo = MockConfigRepository::new();
        config_repo
            .expect_delete_remote()
            .with(predicate::eq(orphan.clone()))
            .once()
            .returning(|_| Ok(()));

        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer
            .expect_delete()
            .with(predicate::eq(orphan.clone()))
            .once()
            .returning(|_| Ok(()));

        let package_remover = MockAgentPackagesRemover::new().removing(&[orphan.as_str()]);

        cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        )
        .purge_stale_agents([]);
    }

    #[test]
    fn purge_is_noop_when_there_are_no_orphans() {
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_list(&fs_base(), vec![]);
        dir_manager.should_list(&fleet_base(), vec![]);
        dir_manager.expect_delete().never();

        let mut config_repo = MockConfigRepository::new();
        config_repo.expect_delete_remote().never();
        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer.expect_delete().never();

        let package_remover = MockAgentPackagesRemover::new().removing(&[]);

        cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        )
        .purge_stale_agents(["any"]);
    }

    /// If listing one base fails, the helper logs and still reclaims orphans found in the other.
    #[test]
    fn purge_continues_when_one_base_listing_fails() {
        let orphan = agent_id("orphan");

        let mut dir_manager = MockDirectoryManager::new();
        dir_manager
            .expect_list()
            .with(predicate::eq(fs_base()))
            .return_once(|_: &Path| Err(std::io::Error::other("boom")));
        dir_manager.should_list(&fleet_base(), vec![fleet_base().join("orphan")]);
        dir_manager.should_delete(&fs_base().join("orphan"));
        dir_manager.should_delete(&fleet_base().join("orphan"));
        dir_manager.should_delete(&log_base().join("orphan"));

        let mut config_repo = MockConfigRepository::new();
        config_repo
            .expect_delete_remote()
            .with(predicate::eq(orphan.clone()))
            .once()
            .returning(|_| Ok(()));
        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer
            .expect_delete()
            .with(predicate::eq(orphan.clone()))
            .once()
            .returning(|_| Ok(()));

        let package_remover = MockAgentPackagesRemover::new().removing(&[orphan.as_str()]);

        cleaner(
            instance_id_storer,
            config_repo,
            dir_manager,
            package_remover,
        )
        .purge_stale_agents([]);
    }

    /// A removed agent's own file and whole managed directory are deleted, and the co-owned
    /// drop-zone directory they shared with another agent is kept because that agent is still
    /// active and still declares it.
    #[test]
    fn remove_orphaned_shared_paths_keeps_dir_still_owned_by_active_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();
        std::fs::create_dir_all(shared.join("ohi-configs")).unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-redis.yaml"), "redis").unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-other.yaml"), "other").unwrap();
        std::fs::create_dir_all(shared.join("additional-files")).unwrap();
        std::fs::write(shared.join("additional-files").join("app.log"), "log").unwrap();

        let definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": { "nri-redis.yaml": { "kind": "file", "text": "redis" } },
            },
            "additional-files": { "kind": "dir_content_from_map", "source": "${nr-var:ohi_additional_files}" },
        }));
        let type_id = AgentTypeID::try_from("test/ohi:0.0.1").unwrap();
        // The other agent independently declares the same co-owned drop-zone directory.
        let other_definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": { "nri-other.yaml": { "kind": "file", "text": "other" } },
            },
        }));
        let other_type_id = AgentTypeID::try_from("test/other:0.0.1").unwrap();

        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(type_id.clone(), &definition);
        registry.should_get(other_type_id.clone(), &other_definition);

        shared_cleaner(registry, shared.clone())
            .remove_orphaned_shared_paths(
                &type_id,
                &configured(&[("other-agent", "test/other:0.0.1")]),
            )
            .expect("shared path removal should succeed");

        assert!(
            !shared.join("ohi-configs").join("nri-redis.yaml").exists(),
            "the removed agent's own file must be deleted"
        );
        assert!(
            !shared.join("additional-files").exists(),
            "the removed agent's whole managed directory must be deleted"
        );
        assert!(
            shared.join("ohi-configs").is_dir(),
            "the co-owned directory must be kept: another active agent still declares it"
        );
        assert!(
            shared.join("ohi-configs").join("nri-other.yaml").exists(),
            "the other active agent's sibling file must be kept"
        );
    }

    /// A removed agent's co-owned drop-zone directory is deleted wholesale once no active agent
    /// declares it anymore.
    #[test]
    fn remove_orphaned_shared_paths_removes_dir_no_active_agent_declares_anymore() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();
        std::fs::create_dir_all(shared.join("ohi-configs")).unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-redis.yaml"), "redis").unwrap();
        std::fs::create_dir_all(shared.join("additional-files")).unwrap();
        std::fs::write(shared.join("additional-files").join("app.log"), "log").unwrap();

        let definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": { "nri-redis.yaml": { "kind": "file", "text": "redis" } },
            },
            "additional-files": { "kind": "dir_content_from_map", "source": "${nr-var:ohi_additional_files}" },
        }));
        let type_id = AgentTypeID::try_from("test/ohi:0.0.1").unwrap();
        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(type_id.clone(), &definition);

        shared_cleaner(registry, shared.clone())
            .remove_orphaned_shared_paths(&type_id, &configured(&[]))
            .expect("shared path removal should succeed");

        assert!(
            !shared.join("ohi-configs").exists(),
            "the co-owned directory must be removed: no active agent declares it anymore"
        );
        assert!(
            !shared.join("additional-files").exists(),
            "the removed agent's whole managed directory must be deleted"
        );
    }

    #[test]
    fn reconcile_deletes_orphans_and_keeps_owned() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();
        std::fs::create_dir_all(shared.join("ohi-configs")).unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-redis.yaml"), "redis").unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-orphan.yaml"), "orphan").unwrap();
        std::fs::create_dir_all(shared.join("additional-files")).unwrap();
        std::fs::write(shared.join("additional-files").join("dynamic.log"), "dyn").unwrap();
        std::fs::write(shared.join("top-orphan.txt"), "top").unwrap();

        let definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": { "nri-redis.yaml": { "kind": "file", "text": "redis" } },
            },
            "additional-files": { "kind": "dir_content_from_map", "source": "${nr-var:ohi_additional_files}" },
        }));
        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(
            AgentTypeID::try_from("test/redis:0.0.1").unwrap(),
            &definition,
        );

        shared_cleaner(registry, shared.clone())
            .reconcile_shared_filesystem(&configured(&[("redis-agent", "test/redis:0.0.1")]));

        assert!(
            shared.join("ohi-configs").join("nri-redis.yaml").exists(),
            "a configured agent's file must be kept"
        );
        assert!(
            !shared.join("ohi-configs").join("nri-orphan.yaml").exists(),
            "an orphan file in a co-owned dir must be deleted"
        );
        assert!(
            !shared.join("top-orphan.txt").exists(),
            "a top-level orphan file must be deleted"
        );
        assert!(
            shared.join("additional-files").join("dynamic.log").exists(),
            "contents of a currently-owned managed directory must be kept"
        );
        assert!(
            shared.join("ohi-configs").is_dir(),
            "a co-owned directory a configured agent still declares must be kept"
        );
    }

    /// A leftover directory no configured agent declares anymore is removed wholesale, not just
    /// emptied of its stray contents.
    #[test]
    fn reconcile_shared_dir_removes_directory_no_configured_agent_declares() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();
        std::fs::create_dir_all(shared.join("stale-configs")).unwrap();
        std::fs::write(shared.join("stale-configs").join("leftover.yaml"), "old").unwrap();

        // No configured agent declares anything, so the registry is never consulted.
        let registry = MockAgentTypeRegistry::new();

        shared_cleaner(registry, shared.clone()).reconcile_shared_filesystem(&configured(&[]));

        assert!(
            !shared.join("stale-configs").exists(),
            "a directory no configured agent declares must be removed wholesale"
        );
    }

    /// Creates a symlink at `link` pointing to the directory `target`. On Windows this needs
    /// administrator rights or Developer Mode.
    fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(target_family = "unix")]
        return std::os::unix::fs::symlink(target, link);
        #[cfg(target_family = "windows")]
        return std::os::windows::fs::symlink_dir(target, link);
    }

    /// Creates a symlink at `link` pointing to the file `target`. On Windows this needs
    /// administrator rights or Developer Mode.
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(target_family = "unix")]
        return std::os::unix::fs::symlink(target, link);
        #[cfg(target_family = "windows")]
        return std::os::windows::fs::symlink_file(target, link);
    }

    /// A declared `dir` replaced by a symlink is not followed, so content outside the shared
    /// filesystem is never pruned.
    #[test]
    fn reconcile_does_not_follow_symlink_at_declared_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().join("shared");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("user-config.yaml"), "keep me").unwrap();
        symlink_dir(&outside, &shared.join("ohi-configs")).unwrap();

        let definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": { "nri-redis.yaml": { "kind": "file", "text": "redis" } },
            },
        }));
        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(
            AgentTypeID::try_from("test/redis:0.0.1").unwrap(),
            &definition,
        );

        shared_cleaner(registry, shared.clone())
            .reconcile_shared_filesystem(&configured(&[("redis-agent", "test/redis:0.0.1")]));

        assert!(
            outside.join("user-config.yaml").exists(),
            "content outside the shared filesystem must never be deleted"
        );
    }

    /// An undeclared symlink to a file is removed as a link, leaving its target untouched.
    #[test]
    fn reconcile_removes_undeclared_file_symlink_but_not_its_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().join("shared");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("user-config.yaml"), "keep me").unwrap();
        symlink_file(
            &outside.join("user-config.yaml"),
            &shared.join("stray-link.yaml"),
        )
        .unwrap();

        // No configured agent declares anything, so the registry is never consulted.
        let registry = MockAgentTypeRegistry::new();

        shared_cleaner(registry, shared.clone()).reconcile_shared_filesystem(&configured(&[]));

        assert!(
            outside.join("user-config.yaml").exists(),
            "the target of a symlink must never be deleted"
        );
        assert!(
            std::fs::symlink_metadata(shared.join("stray-link.yaml")).is_err(),
            "an undeclared symlink must be removed"
        );
    }

    /// An undeclared symlink whose target no longer exists is removed too.
    #[test]
    fn reconcile_removes_undeclared_dangling_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        symlink_file(&tmp.path().join("missing"), &shared.join("dangling")).unwrap();

        // No configured agent declares anything, so the registry is never consulted.
        let registry = MockAgentTypeRegistry::new();

        shared_cleaner(registry, shared.clone()).reconcile_shared_filesystem(&configured(&[]));

        assert!(
            std::fs::symlink_metadata(shared.join("dangling")).is_err(),
            "an undeclared dangling symlink must be removed"
        );
    }

    /// An `exclusive` path is kept whole even if it unexpectedly exists on disk as a directory.
    #[test]
    fn reconcile_keeps_exclusive_path_even_if_unexpectedly_a_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();
        // `declared-file` is declared as `kind: file`, but on disk it is (unexpectedly) a
        // directory with stray contents.
        std::fs::create_dir_all(shared.join("declared-file")).unwrap();
        std::fs::write(shared.join("declared-file").join("stray.txt"), "stray").unwrap();

        let definition = host_type_with_shared(serde_json::json!({
            "declared-file": { "kind": "file", "text": "hi" },
        }));
        let type_id = AgentTypeID::try_from("test/ohi:0.0.1").unwrap();
        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(type_id, &definition);

        shared_cleaner(registry, shared.clone())
            .reconcile_shared_filesystem(&configured(&[("ohi-agent", "test/ohi:0.0.1")]));

        assert!(
            shared.join("declared-file").is_dir(),
            "an exclusive path is kept whole even if its on-disk shape doesn't match what was declared"
        );
        assert!(
            shared.join("declared-file").join("stray.txt").exists(),
            "contents under an exclusive path are not pruned, since it's treated as an opaque unit"
        );
    }

    /// On a type bump all per-agent paths declared by the old type but absent in the new type are
    /// deleted. Files present in both types are kept.
    #[test]
    fn on_type_change_reconciles_agent_filesystem() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fs_base = tmp.path().to_path_buf();
        let agent = agent_id("my-agent");
        let agent_dir = fs_base.join(agent.as_str());
        std::fs::create_dir_all(&agent_dir).unwrap();

        std::fs::write(agent_dir.join("config.yaml"), "cfg").unwrap();
        std::fs::write(agent_dir.join("removed.yaml"), "old").unwrap();
        std::fs::create_dir_all(agent_dir.join("logging.d")).unwrap();
        std::fs::write(agent_dir.join("logging.d").join("syslog.yaml"), "log").unwrap();
        std::fs::write(agent_dir.join("other.db"), "state").unwrap();

        let old_type_id = AgentTypeID::try_from("test/oldagent:0.0.1").unwrap();
        let new_type_id = AgentTypeID::try_from("test/newagent:0.0.2").unwrap();

        let old_definition = host_type_with_filesystem(serde_json::json!({
            "config.yaml":  { "kind": "file", "text": "cfg" },
            "removed.yaml": { "kind": "file", "text": "old" },
            "logging.d":    { "kind": "dir_content_from_map", "source": "${nr-var:logs}" },
            "other.db": { "kind": "file", "text": "state" },
        }));
        let new_definition = host_type_with_filesystem(serde_json::json!({
            "config.yaml": { "kind": "file", "text": "cfg" },
        }));

        let mut registry = MockAgentTypeRegistry::new();
        // old_type: one lookup (get_definition). new_type: two lookups (get_definition +
        // declared_shared_paths_from_all_agents for the bumped agent in active_agents).
        registry.should_get(old_type_id.clone(), &old_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(new_type_id.clone(), &new_definition);

        // active_agents contains this agent at its new type, mirroring what production passes.
        let active = configured(&[(agent.as_str(), "test/newagent:0.0.2")]);
        agent_filesystem_cleaner(registry, fs_base.clone())
            .reconcile_filesystems_on_version_bump(&agent, &old_type_id, &new_type_id, &active)
            .expect("reconcile must succeed");

        assert!(
            agent_dir.join("config.yaml").exists(),
            "file present in both types must be kept"
        );
        assert!(
            !agent_dir.join("removed.yaml").exists(),
            "file absent in new type must be deleted"
        );
        assert!(
            !agent_dir.join("logging.d").exists(),
            "managed dir absent in new type must be deleted"
        );
        assert!(
            !agent_dir.join("other.db").exists(),
            "file absent in new type must be deleted"
        );
    }

    /// On a type bump, a `kind: dir` node the old type declared but the new type drops is removed
    /// as a directory, not just emptied of its child file.
    #[test]
    fn on_type_change_removes_dir_absent_in_new_type() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fs_base = tmp.path().to_path_buf();
        let agent = agent_id("my-agent");
        let agent_dir = fs_base.join(agent.as_str());
        std::fs::create_dir_all(agent_dir.join("extra")).unwrap();
        std::fs::write(agent_dir.join("extra").join("a.yaml"), "a").unwrap();

        let old_type_id = AgentTypeID::try_from("test/oldagent:0.0.1").unwrap();
        let new_type_id = AgentTypeID::try_from("test/newagent:0.0.2").unwrap();

        let old_definition = host_type_with_filesystem(serde_json::json!({
            "extra": {
                "kind": "dir",
                "entries": { "a.yaml": { "kind": "file", "text": "a" } },
            },
        }));
        let new_definition = host_type_with_filesystem(serde_json::json!({}));

        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(old_type_id.clone(), &old_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(new_type_id.clone(), &new_definition);

        let active = configured(&[(agent.as_str(), "test/newagent:0.0.2")]);
        agent_filesystem_cleaner(registry, fs_base.clone())
            .reconcile_filesystems_on_version_bump(&agent, &old_type_id, &new_type_id, &active)
            .expect("reconcile must succeed");

        assert!(
            !agent_dir.join("extra").exists(),
            "a dir node absent in the new type must be removed, not just emptied"
        );
    }

    /// On a type bump, shared paths absent from the new type are deleted. Paths declared in both
    /// types are kept. Managed dirs absent in the new type are removed. A co-owned directory the
    /// new type still declares is kept.
    #[test]
    fn on_type_change_removes_shared_paths_absent_in_new_type() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();

        std::fs::create_dir_all(shared.join("ohi-configs")).unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-redis.yaml"), "redis").unwrap();
        std::fs::write(shared.join("ohi-configs").join("nri-old.yaml"), "old").unwrap();
        std::fs::write(shared.join("other.yaml"), "data").unwrap();
        std::fs::create_dir_all(shared.join("old-managed")).unwrap();
        std::fs::write(shared.join("old-managed").join("file.log"), "log").unwrap();

        let old_type_id = AgentTypeID::try_from("test/oldagent:0.0.1").unwrap();
        let new_type_id = AgentTypeID::try_from("test/newagent:0.0.2").unwrap();

        let old_definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": {
                    "nri-redis.yaml": { "kind": "file", "text": "redis" },
                    "nri-old.yaml":   { "kind": "file", "text": "old" },
                },
            },
            "other.yaml": { "kind": "file", "text": "data" },
            "old-managed": { "kind": "dir_content_from_map", "source": "${nr-var:m}" },
        }));
        // New type keeps only redis.yaml; drops nri-old.yaml, other.yaml, old-managed.
        let new_definition = host_type_with_shared(serde_json::json!({
            "ohi-configs": {
                "kind": "dir",
                "entries": {
                    "nri-redis.yaml": { "kind": "file", "text": "redis" },
                },
            },
        }));

        let mut registry = MockAgentTypeRegistry::new();
        // old_type: one lookup. new_type: two (get_definition + union for bumped agent).
        registry.should_get(old_type_id.clone(), &old_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(new_type_id.clone(), &new_definition);

        let result = shared_cleaner(registry, shared.clone())
            .reconcile_filesystems_on_version_bump(
                &agent_id("test-agent"),
                &old_type_id,
                &new_type_id,
                &configured(&[("test-agent", "test/newagent:0.0.2")]),
            );

        assert!(result.is_ok(), "reconcile must succeed: {result:?}");
        assert!(
            shared.join("ohi-configs").join("nri-redis.yaml").exists(),
            "file present in both types must be kept"
        );
        assert!(
            !shared.join("ohi-configs").join("nri-old.yaml").exists(),
            "ephemeral file absent in new type must be deleted"
        );
        assert!(
            !shared.join("other.yaml").exists(),
            "file absent in new type must be deleted"
        );
        assert!(
            !shared.join("old-managed").exists(),
            "managed dir absent in new type must be deleted"
        );
        assert!(
            shared.join("ohi-configs").is_dir(),
            "a co-owned directory still declared by the new type must be kept"
        );
    }

    /// On a type bump, a `kind: dir` node the old type declared but the new type drops is removed
    /// wholesale, as long as no other active agent declares it either.
    #[test]
    fn on_type_change_removes_shared_dir_no_active_agent_declares() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();

        std::fs::create_dir_all(shared.join("old-configs")).unwrap();
        std::fs::write(shared.join("old-configs").join("a.yaml"), "a").unwrap();

        let old_type_id = AgentTypeID::try_from("test/oldagent:0.0.1").unwrap();
        let new_type_id = AgentTypeID::try_from("test/newagent:0.0.2").unwrap();

        let old_definition = host_type_with_shared(serde_json::json!({
            "old-configs": {
                "kind": "dir",
                "entries": { "a.yaml": { "kind": "file", "text": "a" } },
            },
        }));
        let new_definition = host_type_with_shared(serde_json::json!({}));

        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(old_type_id.clone(), &old_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(new_type_id.clone(), &new_definition);

        shared_cleaner(registry, shared.clone())
            .reconcile_filesystems_on_version_bump(
                &agent_id("test-agent"),
                &old_type_id,
                &new_type_id,
                &configured(&[("test-agent", "test/newagent:0.0.2")]),
            )
            .expect("reconcile must succeed");

        assert!(
            !shared.join("old-configs").exists(),
            "a dir node no active agent declares anymore must be removed, not just emptied"
        );
    }

    /// A shared path dropped by the type-bumped agent must NOT be deleted if another active agent
    /// still declares the same path.
    #[test]
    fn on_type_change_keeps_shared_path_still_owned_by_another_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared = tmp.path().to_path_buf();

        std::fs::write(shared.join("co-owned.yaml"), "data").unwrap();
        std::fs::write(shared.join("exclusive.yaml"), "data").unwrap();

        let old_type_id = AgentTypeID::try_from("test/oldagent:0.0.1").unwrap();
        let new_type_id = AgentTypeID::try_from("test/newagent:0.0.2").unwrap();
        let other_type_id = AgentTypeID::try_from("test/otheragent:0.0.1").unwrap();

        // Old type declares both files; new type declares neither.
        let old_definition = host_type_with_shared(serde_json::json!({
            "co-owned.yaml":  { "kind": "file", "text": "data" },
            "exclusive.yaml": { "kind": "file", "text": "data" },
        }));
        let new_definition = host_type_with_shared(serde_json::json!({}));
        // The other active agent independently declares the co-owned file.
        let other_definition = host_type_with_shared(serde_json::json!({
            "co-owned.yaml": { "kind": "file", "text": "data" },
        }));

        let mut registry = MockAgentTypeRegistry::new();
        // old_type: one lookup. new_type: two (get_definition + union for bumped agent).
        // other_type: one (union for other agent).
        registry.should_get(old_type_id.clone(), &old_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(new_type_id.clone(), &new_definition);
        registry.should_get(other_type_id.clone(), &other_definition);

        let active_agents = configured(&[
            ("test-agent", "test/newagent:0.0.2"),
            ("other-agent", "test/otheragent:0.0.1"),
        ]);

        shared_cleaner(registry, shared.clone())
            .reconcile_filesystems_on_version_bump(
                &agent_id("test-agent"),
                &old_type_id,
                &new_type_id,
                &active_agents,
            )
            .expect("reconcile must succeed");

        assert!(
            shared.join("co-owned.yaml").exists(),
            "path still declared by another active agent must not be deleted"
        );
        assert!(
            !shared.join("exclusive.yaml").exists(),
            "path not declared by any active agent must be deleted"
        );
    }

    #[test]
    fn type_replaced_wipes_all_per_agent_resources() {
        let old_type = AgentTypeID::try_from("test/old_agent:0.1.0").unwrap();
        let new_type = AgentTypeID::try_from("test/new_agent:0.1.0").unwrap();
        let id = agent_id("my-agent");

        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer
            .expect_delete()
            .once()
            .with(predicate::eq(id.clone()))
            .returning(|_| Ok(()));

        let mut config_repo = MockConfigRepository::new();
        config_repo
            .expect_delete_remote()
            .once()
            .with(predicate::eq(id.clone()))
            .returning(|_| Ok(()));

        let expected_fs_dir = fs_base().join(id.as_str());
        let expected_fleet_data_dir = fleet_base().join(id.as_str());
        let expected_log_dir = log_base().join(id.as_str());
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.should_delete(&expected_fs_dir);
        dir_manager.should_delete(&expected_fleet_data_dir);
        dir_manager.should_delete(&expected_log_dir);
        dir_manager.expect_list().returning(|_| Ok(vec![]));

        let mut package_remover = MockAgentPackagesRemover::new();
        package_remover
            .expect_remove()
            .once()
            .with(predicate::eq(id.clone()))
            .returning(|_| Ok(()));

        let mut registry = MockAgentTypeRegistry::new();
        registry
            .expect_get()
            .returning(|id| Ok(AgentTypeDefinition::empty_with_metadata(id.clone())));

        OnHostCleaner::new(
            Arc::new(instance_id_storer),
            Arc::new(config_repo),
            fs_base(),
            fleet_base(),
            log_base(),
            Arc::new(dir_manager),
            Arc::new(package_remover),
            Arc::new(registry),
            shared_base(),
            test_process_group_tracker(),
        )
        .on_agent_type_replaced(&id, &old_type, &new_type, &SubAgentsMap::default())
        .expect("type replacement must succeed");
    }

    fn counting_tracker(agents: &[&str]) -> CountingProcessGroupTracker {
        CountingProcessGroupTracker::tracking(agents.iter().map(|id| agent_id(id)).collect())
    }

    /// A cleaner whose collaborators accept every cleanup, so a test looks only at the groups
    /// killed through the tracker.
    fn cleaner_accepting_cleanup(
        tracker: CountingProcessGroupTracker,
    ) -> OnHostCleaner<
        MockInstanceIDStorer,
        MockConfigRepository,
        MockDirectoryManager,
        MockAgentPackagesRemover,
        MockAgentTypeRegistry,
        CountingProcessGroupTracker,
    > {
        let mut instance_id_storer = MockInstanceIDStorer::new();
        instance_id_storer.expect_delete().returning(|_| Ok(()));
        let mut config_repo = MockConfigRepository::new();
        config_repo.expect_delete_remote().returning(|_| Ok(()));
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager.expect_list().returning(|_| Ok(Vec::new()));
        dir_manager.expect_delete().returning(|_| Ok(()));
        let mut package_remover = MockAgentPackagesRemover::new();
        package_remover.expect_remove().returning(|_| Ok(()));
        OnHostCleaner::new(
            Arc::new(instance_id_storer),
            Arc::new(config_repo),
            fs_base(),
            fleet_base(),
            log_base(),
            Arc::new(dir_manager),
            Arc::new(package_remover),
            Arc::new(no_shared_registry()),
            shared_base(),
            tracker,
        )
    }

    fn sorted(mut agent_ids: Vec<AgentID>) -> Vec<AgentID> {
        agent_ids.sort_by_key(|id| id.to_string());
        agent_ids
    }

    #[test]
    fn on_agent_removed_kills_every_group_of_the_removed_agent_only() {
        let tracker = counting_tracker(&["agent-a", "agent-b", "agent-a"]);
        let cleaner = cleaner_accepting_cleanup(tracker.clone());

        cleaner
            .on_agent_removed(
                &agent_id("agent-a"),
                &any_type_id(),
                &SubAgentsMap::default(),
            )
            .unwrap();

        assert_eq!(
            tracker.killed_agent_ids(),
            vec![agent_id("agent-a"), agent_id("agent-a")]
        );
    }

    #[test]
    fn on_agent_removed_kills_nothing_for_an_agent_without_groups() {
        let tracker = counting_tracker(&["agent-b"]);
        let cleaner = cleaner_accepting_cleanup(tracker.clone());

        cleaner
            .on_agent_removed(
                &agent_id("agent-a"),
                &any_type_id(),
                &SubAgentsMap::default(),
            )
            .unwrap();

        assert_eq!(tracker.kills(), 0);
    }

    /// A group that cannot be killed does not stop the other groups from being killed, nor the
    /// agent's resources from being removed: the failure is logged.
    #[test]
    fn on_agent_removed_goes_on_when_a_group_cannot_be_killed() {
        let tracker = counting_tracker(&["agent-a", "agent-a"]);
        tracker.fail_kills();
        let cleaner = cleaner_accepting_cleanup(tracker.clone());

        cleaner
            .on_agent_removed(
                &agent_id("agent-a"),
                &any_type_id(),
                &SubAgentsMap::default(),
            )
            .unwrap();

        assert_eq!(tracker.kills(), 2);
    }

    #[test]
    fn cleanup_stale_agents_kills_the_groups_of_unconfigured_agents() {
        let tracker = counting_tracker(&["agent-a", "agent-b", "agent-c"]);
        let cleaner = cleaner_accepting_cleanup(tracker.clone());
        let configured = configured(&[("agent-b", "newrelic/com.example.foo:0.0.1")]);

        cleaner.cleanup_stale_agents(&configured);

        assert_eq!(
            sorted(tracker.killed_agent_ids()),
            vec![agent_id("agent-a"), agent_id("agent-c")]
        );
    }

    #[test]
    fn cleanup_stale_agents_keeps_the_groups_of_configured_agents() {
        let tracker = counting_tracker(&["agent-a"]);
        let cleaner = cleaner_accepting_cleanup(tracker.clone());
        let configured = configured(&[("agent-a", "newrelic/com.example.foo:0.0.1")]);

        cleaner.cleanup_stale_agents(&configured);

        assert_eq!(tracker.kills(), 0);
    }

    /// A group that cannot be killed does not stop the rest of the startup cleanup: the agent
    /// directories are still listed.
    #[test]
    fn cleanup_stale_agents_goes_on_when_a_group_cannot_be_killed() {
        let tracker = counting_tracker(&["agent-a"]);
        tracker.fail_kills();
        let mut dir_manager = MockDirectoryManager::new();
        dir_manager
            .expect_list()
            .times(2)
            .returning(|_| Ok(Vec::new()));
        let cleaner = OnHostCleaner::new(
            Arc::new(MockInstanceIDStorer::new()),
            Arc::new(MockConfigRepository::new()),
            fs_base(),
            fleet_base(),
            log_base(),
            Arc::new(dir_manager),
            Arc::new(MockAgentPackagesRemover::new()),
            Arc::new(no_shared_registry()),
            shared_base(),
            tracker,
        );

        cleaner.cleanup_stale_agents(&SubAgentsMap::default());
    }
}
