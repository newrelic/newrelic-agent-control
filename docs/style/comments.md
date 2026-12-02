# Comments

## Keep them concise

Comment only where the logic is non-obvious. Prefer self-documenting names over explanatory comments.

## Do not compare with a previous approach

A comment describes the code as it is. It never compares the current approach to a previous one.

```rust
// 👍 Good:
/// Kills every member and removes the group.

// 👎 Bad:
/// Kills every member and removes the group, instead of only signaling the leader as before.
```

## Abstractions do not name implementations

A comment on an abstraction (trait, generic function or type) must not name a concrete implementation or platform (`Unix`, `Windows`, `Job Object`, `cgroup`). Document that detail on the implementation itself.

Platform-specific code (`#[cfg]` modules, the platform selector) may name its platform.

```rust
// 👍 Good:
pub trait TrackedProcessGroup {
    /// Starts the command as a member of the group.
    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError>;
}

// 👎 Bad:
pub trait TrackedProcessGroup {
    /// Starts the command as a member of the group. On Unix the process leads a new process group.
    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError>;
}
```
