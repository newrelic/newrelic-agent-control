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

## Comments on abstractions

A comment on an abstraction (trait, generic function or type) states what the item does using the abstraction's own vocabulary, in one line where possible.

- Do not name a concrete implementation. Document that detail on the implementation itself.
- Do not say who calls it or why, and do not describe a scenario that uses it. The caller's reason belongs at the call site.
- Link related items (``[`Self::example`]``) instead of explaining them again.
- Add a second sentence only for a contract the signature cannot show, such as an error case, an ordering, or what `None` or an empty result means.
- If the only caller or implementation changed, the comment must still be true.

```rust
// 👍 Good:
pub trait ProcessGroupTracker {
    /// Creates a new group and starts the command as its first member.
    fn spawn_process_in_new_group(&self, id: &GroupId, command: Command)
        -> Result<(Self::Group, Child), ProcessGroupTrackerError>;

    /// Gets all groups ever created with [`Self::spawn_process_in_new_group`] that still exist.
    fn tracked_groups(&self) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}

// 👎 Bad:
pub trait ProcessGroupTracker {
    /// Creates a new group and starts the command as its first member. On Unix the process leads
    /// a new process group.
    fn spawn_process_in_new_group(&self, id: &GroupId, command: Command)
        -> Result<(Self::Group, Child), ProcessGroupTrackerError>;

    /// The groups that exist now, including those a previous Agent Control run left behind, so
    /// the ones of agents that are gone can be killed.
    fn tracked_groups(&self) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}
```
