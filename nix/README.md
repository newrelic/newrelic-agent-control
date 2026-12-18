# Nix flake

The flake gives every contributor, and CI, the same pinned toolchain and the same commands. What runs on a laptop is what runs on a runner.

## Commands

| Command | What it does |
| --- | --- |
| `nix develop` | Shell with the pinned Rust toolchain (version read from `rust-version` in `Cargo.toml`), `cargo-deny`, `cargo-nextest`, `cargo-llvm-cov`, `cargo-shear`, `shellcheck`, `action-validator`, `zizmor`, `treefmt`, `prek`, `git` and `gnumake`. |
| `nix develop .#ci` | The development shell plus what the integration tests need: `bc`, `jq`, `kubectl`, `helm`, `lima`, `minikube`, `tilt` and `yq`. Used by the Nix CI jobs. |
| `nix develop .#hooks` | The same shell, and on entry git-hooks writes `.pre-commit-config.yaml` and the hooks of the clone's shared `.git/hooks`. |
| `nix fmt` | Formats Rust, Nix, TOML, YAML, Terraform, shell and the Tiltfiles (treefmt). |
| `nix flake check` | Formatting, `cargo fmt`, `cargo clippy --workspace --all-targets -D warnings`, `cargo doc`, `cargo shear` and the unit tests, as in CI. |
| `nix build` | Native on-host binaries (`newrelic-agent-control` and `newrelic-agent-control-cli`) for the current system. |
| `nix build .#x86_64-linux-musl` | Static x86_64 Linux binaries, the production target. |
| `nix build .#k8s-x86_64-linux-musl` | Static x86_64 Linux binary of the Kubernetes build (`newrelic-agent-control-k8s`). |
| `nix build .#k8s-dev-x86_64-linux-musl` | The same binary in the dev profile with version `0.0.0-dev`, used by the Tilt-based tests (`AC_PREBUILT_BINARY`). |
| `nix build .#aarch64-linux-musl` | Static aarch64 Linux binaries. |
| `nix build .#x86_64-windows-gnu` | Windows binaries (`.exe`) for the MinGW target `x86_64-pc-windows-gnu`. |
| `nix build .#image-agent-control`, `.#image-agent-control-cli` | Container images (x86_64 Linux only), built with `dockerTools` from the musl binaries. Load them with `docker load < result`. |
| `nix build .#deb-x86_64`, `.#rpm-x86_64`, `.#deb-aarch64`, `.#rpm-aarch64` | Packages built with nfpm from the musl binaries, using the `nfpms` section of `.goreleaser.yml` for layout, scripts and relations. |

The `deps-*` outputs (`deps-x86_64-linux-musl`, `deps-x86_64-linux-musl-dev`, `deps-host-dev`) build only the dependencies of the workspace and are not release artefacts. CI builds them first and pushes them to the cache, so that the jobs that follow restore them instead of all compiling them. `nextest-archive` holds the compiled tests, which CI runs without rebuilding them.

The musl and Windows builds are cross-compiled with the toolchains of nixpkgs, so they build on Linux and macOS hosts alike, without a Linux builder. The first build on macOS compiles the cross compilers, as they are not in the public binary cache; a shared cache avoids that for everyone else. The MSVC Windows target needs the Microsoft SDK, so it is still built outside Nix.

## Layout

`flake.nix` imports `nix/`, whose `default.nix` imports one module per kind of flake output. A directory holds the modules of one kind and its `default.nix` lists them; a kind that is a single file is its own module. To add a package, a check, a hook or a shell, add a file to the directory of its kind and list it there. Every file is a [flake-parts](https://flake.parts) module.

| Path | Purpose |
| --- | --- |
| `rust-lib/pkgs-overlay.nix` | The `pkgs` of every module: nixpkgs with rust-overlay. |
| `rust-lib/options.nix` | The typed `rustLib` options, readable from any module as `config.rustLib.<name>`. |
| `rust-lib/toolchain.nix` | Defines them: Rust toolchain (version from `Cargo.toml`), crane, source filter and shared build arguments. |
| `packages/` | `binaries.nix`: native build of the on-host binaries and cross builds (musl, Windows, Kubernetes), and their `deps-*` outputs. `deps.nix`: host dev dependencies and the nextest archive. `images.nix`: container images. `linux-packages.nix`: deb and rpm packages derived from `.goreleaser.yml` (`nfpm.jq` maps its `nfpms` section to an nfpm config). |
| `devshells/` | `dev.nix`: the development shell; `hooks.nix`: the same shell, with the git hooks installed on entry. |
| `formatting.nix` | treefmt: `rustfmt` from the pinned toolchain, `nixfmt`, `taplo`, `prettier` for YAML, `shfmt`, `terraform` and `tilt` for the Tiltfiles. |
| `git-hooks.nix` | git hooks (prek), installed by `nix develop .#hooks` and run in CI with `prek run --all-files`, not by `nix flake check`: treefmt, codespell, shellcheck, zizmor, action-validator, yamllint, hadolint, statix, deadnix, the `check-*` hooks, `cargo check` and clippy. |
| `guest.nix` | `guest`: the Linux system (and its architecture) that packages and VM tests are built for and run on; aarch64 Linux on Darwin hosts. |
| `checks/` | CI-equivalent checks run by `nix flake check`: `cargo.nix` has `cargo fmt`, clippy, `cargo doc`, `cargo shear` and the unit tests with `cargo nextest`. |

The default dev shell does not install the hooks, because `.git/hooks` is shared by all worktrees. Use `nix develop .#hooks` in the clone where you want them: the hooks are installed once, but `.pre-commit-config.yaml` is written in the worktree the shell is entered from, so enter it in every worktree you commit from. `prek uninstall` removes the hooks.

## CI

`.github/workflows/nix-ci.yml` runs the same jobs as the existing CI with the tools taken from the devshells and the artefacts built by this flake. Stage 1 builds the `deps-*` outputs, stage 2 the checks and binaries in parallel, stage 3 the tests (from the nextest archive), packages and images. The only third-party actions are the Nix installer and [Hestia](https://github.com/Mic92/hestia), which keeps the Nix store in the GitHub Actions cache. A pull request restores only caches written by its base branch or the default branch, so the workflow also runs on pushes to `main`. Windows, the Lima cgroup tests, the e2e wiring and aarch64 are not covered.
