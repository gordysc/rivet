//! The actions that agents get, the group of each one, and why the others stay with the person.

use crate::actions::{self, ActionSpec, Effect};

/// The argument that makes a repeated change safe. No action has a field with this name.
pub(super) const KEY: &str = "idempotency_key";

/// Actions that no agent can call at any level, each with its reason.
///
/// Sign-in, passwords, two-step codes, tokens and invite codes need no line here. They are not
/// actions, because an action can't carry a secret.
const EXCEPTIONS: &[(&str, &str)] = &[
    ("agents.set_permission", "Only the person decides what an agent may do."),
    ("agents.clear_download_folder", "Only the person decides where an agent saves files."),
    ("agents.set_workspace_hidden", "Only the person decides which workspaces stay hidden."),
    ("agents.set_channel_hidden", "Only the person decides which conversations stay hidden."),
    ("agents.test_connection", "It tests the connection that an agent already uses."),
    ("preferences.set_mcp", "Only the person turns agent access on or off."),
    ("imports.upload", "The archive holds the private conversations of another workspace. An owner chooses it at the window."),
    ("exports.download", "The archive holds the private conversations of other people. An admin saves it at the window."),
    ("archives.cancel_transfer", "It stops a transfer that only the person can start."),
];

/// Each group, what it is for, and the first part of the action names in it.
const GROUPS: &[(&str, &[&str])] = &[
    ("messages", &["messages", "threads", "pins", "saved", "links", "drafts", "scheduled", "reminders"]),
    ("channels", &["channels", "bookmarks", "sections"]),
    ("people", &["members", "profile", "presence", "status", "dnd", "groups"]),
    ("search", &["search", "activity", "news"]),
    ("files", &["files"]),
    ("lists", &["lists"]),
    ("canvases", &["canvases"]),
    ("commands", &["commands", "interactions", "modals"]),
    ("workspace", &["workspaces", "invites", "audit", "emoji", "apps", "imports", "exports", "holds"]),
    ("app", &["window", "preferences", "notifications"]),
];

/// Whether an agent can ever call this action. The window still checks each grant.
pub(super) fn allowed(spec: &ActionSpec) -> bool {
    spec.effect != Effect::Local && EXCEPTIONS.iter().all(|(name, _)| *name != spec.name)
}

/// The group that holds an action, or `None` for an area without one. A test refuses that.
fn group(spec: &ActionSpec) -> Option<&'static str> {
    let area = spec.name.split('.').next()?;
    GROUPS.iter().find(|(_, areas)| areas.contains(&area)).map(|(name, _)| *name)
}

/// The groups that one client asked for. This keeps its context small. It is not a permission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Groups(
    /// Group names from [`GROUPS`]. An empty list means every group.
    Vec<&'static str>,
);

impl Groups {
    /// Reads names with commas between them, such as `messages,channels`.
    ///
    /// # Errors
    /// Returns advice with every valid name if one name is unknown or the list is empty.
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let names: Option<Vec<_>> =
            text.split(',').map(|name| GROUPS.iter().map(|(known, _)| *known).find(|known| *known == name.trim())).collect();
        names.map(Self).ok_or_else(|| {
            let known: Vec<_> = GROUPS.iter().map(|(name, _)| *name).collect();
            format!("Use one or more of these tool groups, with commas between them: {}.", known.join(", "))
        })
    }

    /// The text that [`Self::parse`] reads, or `None` for every group.
    pub(super) fn text(&self) -> Option<String> {
        (!self.0.is_empty()).then(|| self.0.join(","))
    }

    /// Whether the client asked for the group of this action.
    pub(super) fn offers(&self, spec: &ActionSpec) -> bool {
        self.0.is_empty() || group(spec).is_some_and(|name| self.0.contains(&name))
    }
}

/// Finds an action that an agent can call, by its name on the wire.
/// `None` for `groups` offers every group.
pub(super) fn find(name: &str, groups: Option<&Groups>) -> Option<&'static ActionSpec> {
    actions::find(name).filter(|spec| allowed(spec) && groups.is_none_or(|groups| groups.offers(spec)))
}

#[cfg(test)]
mod tests {
    //! Keeps the catalog complete when someone adds an action.
    use super::*;
    use crate::actions::ACTIONS;

    /// Each action is a tool in one group, or is an exception with a reason.
    #[test]
    fn each_action_is_a_tool_or_an_exception() {
        for spec in ACTIONS {
            let reason = EXCEPTIONS.iter().find(|(name, _)| *name == spec.name).map(|(_, reason)| *reason);
            assert_eq!(allowed(spec), reason.is_none(), "{}: add a reason to EXCEPTIONS, or let agents call it", spec.name);
            assert!(reason.is_none_or(|text| text.ends_with('.')), "{}", spec.name);
            assert!(reason.is_some() || group(spec).is_some(), "{}: add its area to GROUPS", spec.name);
        }
        for (name, _) in EXCEPTIONS {
            assert!(actions::find(name).is_some(), "{name} is no longer an action");
        }
        for (name, areas) in GROUPS {
            for area in *areas {
                let prefix = format!("{area}.");
                assert!(ACTIONS.iter().any(|spec| spec.name.starts_with(&prefix)), "{name} names {area}, which has no action");
                assert_eq!(GROUPS.iter().filter(|(_, other)| other.contains(area)).count(), 1, "{area} is in two groups");
            }
        }
    }

    /// People read this list to decide what an agent may do, so it must match the registry.
    #[test]
    fn the_guide_lists_every_tool() {
        let guide = include_str!("../../../../docs/agents.md");
        for (name, _) in GROUPS {
            let mut tools: Vec<_> =
                ACTIONS.iter().filter(|spec| allowed(spec) && group(spec) == Some(*name)).map(|spec| spec.name).collect();
            tools.sort_unstable();
            let row = format!("| `{name}` | `{}` |", tools.join("`, `"));
            assert!(guide.lines().any(|line| line == row), "put this row in docs/agents.md:\n{row}");
        }
        let rows = guide.lines().filter(|line| line.starts_with("| `") && line.matches('`').count() > 2).count();
        assert_eq!(rows, GROUPS.len(), "docs/agents.md has a row for a group that no longer exists");
    }

    /// A client gets only the groups that it named. A wrong name never means every group.
    #[test]
    fn groups_narrow_the_list() {
        let groups = Groups::parse("messages, files").unwrap();
        assert_eq!(groups.text().as_deref(), Some("messages,files"));
        assert!(find("messages.send", Some(&groups)).is_some());
        assert!(find("files.list", Some(&groups)).is_some());
        assert!(find("channels.create", Some(&groups)).is_none());
        assert!(find("channels.create", Some(&Groups::default())).is_some());
        assert!(find("agents.set_permission", Some(&Groups::default())).is_none());
        for wrong in ["", "everything", "messages,"] {
            assert!(Groups::parse(wrong).unwrap_err().contains("messages, channels"), "{wrong}");
        }
    }
}
