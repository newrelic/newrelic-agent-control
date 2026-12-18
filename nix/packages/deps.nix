# Dependency-only builds, exposed as outputs so that CI builds them first and pushes them to the
# binary cache before the jobs that consume them start.
_: {
  perSystem =
    { config, ... }:
    {
      packages.deps-host-dev = config.rustLib.depsHostDev;
    };
}
