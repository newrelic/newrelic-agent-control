# Area map

Classify every changed file by the first row whose pattern matches, then read the listed documents from the head side of the diff before reviewing that file. This table only routes. The rules themselves are in the documents it names.

"Every file in `docs/style/`" means whatever that folder holds at the head, listed fresh on each run. If a document named below doesn't exist at the head, skip it and name it in the scope line.

| Area | Changed path | Read before reviewing |
|---|---|---|
| Out of scope | `.github/**`, `**/*.ps1`, `**/*.psm1`, Helm charts (`**/Chart.yaml`, `**/templates/**`), `build/**` | Nothing. List the file under Out of scope with the reason "v1 doesn't review CI, Helm or PowerShell". |
| Dependencies | `Cargo.lock`, and `Cargo.toml` edits that only change versions | `docs/RELEASE.md`, for whether a change file is expected. |
| Changelog | `.changelog/*.yaml` | `docs/RELEASE.md`, `.changelog/TEMPLATE.yaml` |
| Agent types | `agent-control/agent-type-registry/**` | `docs/INTEGRATING_AGENTS.md`, `docs/VARIABLE_INTERPOLATION.md`, `docs/agent_type.md` |
| Docs | `docs/**`, `README.md`, `CONTRIBUTING.md` | The changed document itself, and the `docs-sync` skill for drift. If the change edits `docs/style/` or `docs/RELEASE.md`, review the rest of the change against the edited version. |
| Tests | `**/tests/**`, `test/**`, and `mod tests` blocks inside any `.rs` file | Every file in `docs/style/`, starting with `testing.md` |
| Rust code | any other `*.rs` | Every file in `docs/style/`, and the "Code conventions" section of the root `CLAUDE.md` |
| Other | anything else (`Makefile`, `Tiltfile`, `Dockerfiles/**`, scripts) | Root `CLAUDE.md`. Review only against rules a document states for that file type. Otherwise list the file under Out of scope with the reason "no documented conventions". |

## Surfaces that docs describe

A change to one of these is the usual cause of docs drift. When the diff touches one, the drift check in step 4 of `SKILL.md` has to cover it:

| Code surface | Where it's documented |
|---|---|
| CLI commands, flags and their defaults (`agent-control/src/cli/**`, `agent-control/src/bin/**`) | `docs/DEVELOPMENT.md`, `docs/agent_type.md`, `docs/INTEGRATING_AGENTS.md` |
| Agent Control config keys and defaults | `docs/CONFIG.md` |
| On-disk paths, file names and directory layout | `docs/AC_repositories_and_files.md`, `docs/CONFIG.md` |
| Agent type schema, variables and namespaces | `docs/INTEGRATING_AGENTS.md`, `docs/VARIABLE_INTERPOLATION.md`, `docs/agent_type.md` |
| Package and OCI handling (`agent-control/src/package/**`, `agent-control/src/oci/**`) | `docs/package_manager.md` |
| OpAMP messages, remote config and remote update (`agent-control/src/opamp/**`) | `docs/opamp-communication-flows/`, `docs/ac-remote-update/` |

This table is a starting point, not the scope. The drift check still greps all of `docs/` for every identifier the diff renames or removes.
