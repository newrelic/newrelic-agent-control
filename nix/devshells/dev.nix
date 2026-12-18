# Development shell with the pinned toolchain and the tools CI uses. The build inputs of the
# on-host package (libiconv on Darwin) come from the package itself.
_: {
  perSystem =
    {
      config,
      pkgs,
      ...
    }:
    {
      # The dev shell plus the tools the integration and e2e jobs need, so that CI installs nothing
      # else: Lima VMs, a local Kubernetes cluster and its tooling.
      devShells.ci = config.devShells.dev.overrideAttrs (old: {
        nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
          pkgs.bc
          pkgs.jq
          pkgs.kubectl
          pkgs.kubernetes-helm
          pkgs.lima
          pkgs.minikube
          pkgs.tilt
          pkgs.yq-go
        ];
      });

      devShells.dev = config.rustLib.craneLib.devShell {
        inputsFrom = [ config.packages.default ];

        # git-hooks.nix defines the hooks and hooks.nix installs them, not this shell: `.git/hooks`
        # is shared by all worktrees, so installing here would change the commits of worktrees
        # that are not in the shell.
        packages = [
          config.pre-commit.settings.package
          config.treefmt.build.wrapper
          pkgs.action-validator
          pkgs.cargo-deny
          pkgs.cargo-llvm-cov
          pkgs.cargo-nextest
          pkgs.cargo-shear
          pkgs.git
          pkgs.gnumake
          pkgs.shellcheck
          pkgs.zizmor
        ]
        ++ config.pre-commit.settings.enabledPackages;
      };
    };
}
