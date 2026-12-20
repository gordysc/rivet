//! Actions for channels, direct messages, channel membership, and channel preferences.

use rivet_client::store::{ChannelPatch, PendingId};
use rivet_core::channel::{
    Archive, Browse, BrowseFilter, BrowseOutput, Channel, ChannelEntry, ChannelKind, Create, Delete, Invite, Join, Leave, MAX_PURPOSE,
    MAX_TOPIC, MakePrivate, MarkRead, Members, MembersOutput, Membership, OpenDirect, Remove, SetPreferences, Unarchive, Update,
    normalize_name,
};
use rivet_core::{ApiError, ChannelId, Empty, EventSeq, MemberId, SectionId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;

/// Lists the signed-in member's joined conversations with unread and mention counts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListChannels {
    /// Include archived channels when `true`.
    #[serde(default)]
    pub include_archived: bool,
    /// Return only conversations with unread non-muted messages when `true`.
    #[serde(default)]
    pub unread_only: bool,
    /// Continue from next_offset with the same filters.
    #[serde(default)]
    pub offset: usize,
    /// Maximum rows. External requests default to ten and accept up to 25.
    pub limit: Option<usize>,
}
impl_no_secret!(ListChannels { include_archived, unread_only, offset, limit });

/// One conversation row matching what the sidebar shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConversationView {
    /// Channel metadata.
    pub channel: Channel,
    /// Display title (channel name, or other participants' names for direct messages).
    pub title: String,
    /// Signed-in member's read position, mute/star flags, and notification overrides.
    pub membership: Membership,
    /// Whether the conversation has unread messages after `membership.last_read`.
    pub has_unread: bool,
    /// Exact count for an external read. The local sidebar only tracks a flag.
    pub unread: Option<i64>,
    /// Unread mention count (or unread messages in direct messages).
    pub mentions: i64,
    /// Custom sidebar section holding this conversation, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<SectionId>,
}
impl_no_secret!(ConversationView { channel, title, membership, has_unread, unread, mentions, section });

/// Joined conversations returned by [`ListChannels`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListChannelsOutput {
    /// Joined channels and direct messages in stable name order.
    pub channels: Vec<ConversationView>,
    /// Position of the next page in this ordering, absent at the end.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_offset: Option<usize>,
}
impl_no_secret!(ListChannelsOutput { channels, next_offset });

impl Action for ListChannels {
    const NAME: &'static str = "channels.list";
    const DESCRIPTION: &'static str = "List joined channels and direct messages with unread counts.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListChannelsOutput;

    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let limit = self.limit.unwrap_or(10);
        if !(1..=25).contains(&limit) {
            return done(Err(ActionError::invalid("Request between one and 25 channels.")));
        }
        let mut page = match self.page(app, limit, true) {
            Ok(page) => page,
            Err(error) => return done(Err(error)),
        };
        let channels = page.channels.iter().map(|row| row.channel.id).collect();
        call_workspace_api(
            app,
            rivet_core::channel::UnreadCounts { channels },
            move |_, answer| {
                let counts = answer?;
                let requested = page.channels.len();
                page.channels.retain_mut(|row| {
                    let Some(count) = counts.iter().find(|count| count.channel == row.channel.id) else { return false };
                    row.membership.last_read = count.last_read;
                    row.membership.mentions = count.mentions;
                    row.unread = Some(count.unread);
                    row.has_unread = count.unread > 0;
                    row.mentions = count.mentions;
                    true
                });
                if page.channels.len() != requested {
                    // Membership changed while the server counted. The old offset is no longer safe.
                    page.next_offset = None;
                }
                Ok(page)
            },
            done,
        );
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        done(self.page(app, self.limit.unwrap_or(usize::MAX), false));
    }
}

impl ListChannels {
    /// Uses the same order for the local sidebar and for each agent page.
    fn page(&self, app: &App, limit: usize, external: bool) -> Result<ListChannelsOutput, ActionError> {
        require_workspace(app)?;
        let home = app.home.as_ref().ok_or_else(ActionError::no_workspace)?;
        let mut channels: Vec<ConversationView> = home
            .store
            .channels()
            // Count and page the same visible set. Even the unread query must omit hidden IDs.
            .filter(|entry| !external || crate::mcp::visible(app, Some(home.store.workspace().id), Some(entry.channel.id)))
            .filter(|entry| self.include_archived || !entry.channel.archived)
            .filter_map(|entry| {
                let unread = home.store.unread(entry.channel.id);
                if self.unread_only && (!unread.has_unread || entry.membership.muted) {
                    return None;
                }
                Some(ConversationView {
                    title: home.channel_title(&entry.channel),
                    channel: entry.channel.clone(),
                    membership: entry.membership.clone(),
                    has_unread: unread.has_unread,
                    unread: None,
                    mentions: unread.mentions,
                    section: home.store.sections().section_for(entry.channel.id),
                })
            })
            .collect();
        channels.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()).then_with(|| a.channel.id.cmp(&b.channel.id)));
        let end = self.offset.saturating_add(limit);
        let next_offset = (end < channels.len()).then_some(end);
        let channels = channels.into_iter().skip(self.offset).take(limit).collect();
        Ok(ListChannelsOutput { channels, next_offset })
    }
}

/// Browses visible workspace channels via `channels.browse`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BrowseChannels {
    /// Part of a channel name or description. Empty lists all visible channels.
    #[serde(default)]
    pub query: String,
    /// Pagination cursor from a previous [`BrowseOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Include archived channels when `filter` is [`BrowseFilter::All`].
    #[serde(default)]
    pub include_archived: bool,
    /// Subset of channels to return.
    #[serde(default)]
    pub filter: BrowseFilter,
}
impl_no_secret!(BrowseChannels { query, after, include_archived, filter });

impl Action for BrowseChannels {
    const NAME: &'static str = "channels.browse";
    const DESCRIPTION: &'static str = "Browse public channels and joined private channels in the workspace.";
    const EFFECT: Effect = Effect::Read;
    type Output = BrowseOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let req = Browse { query: self.query, after: self.after, include_archived: self.include_archived, filter: self.filter };
        call_workspace_api(app, req, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Creates a public or private channel in the open workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateChannel {
    /// Channel name, normalized via [`normalize_name`].
    pub name: String,
    /// Optional description of what the channel is for.
    #[serde(default)]
    pub purpose: String,
    /// When `true`, creates a private channel visible only to invited members.
    #[serde(default)]
    pub private: bool,
}
impl_no_secret!(CreateChannel { name, purpose, private });

impl Action for CreateChannel {
    const NAME: &'static str = "channels.create";
    const DESCRIPTION: &'static str = "Create a new public or private channel.";
    const EFFECT: Effect = Effect::Access;
    type Output = ChannelEntry;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match normalize_name(&self.name) {
            Ok(name) => name,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let purpose = self.purpose.trim().to_owned();
        if purpose.chars().count() > MAX_PURPOSE {
            done(Err(ActionError::invalid(format!("Channel descriptions can be up to {MAX_PURPOSE} characters."))));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create(app, Create { name, purpose, private: self.private }, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Joins a public channel by ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct JoinChannel {
    /// Public channel to join.
    pub channel: ChannelId,
}
impl_no_secret!(JoinChannel { channel });

impl Action for JoinChannel {
    const NAME: &'static str = "channels.join";
    const DESCRIPTION: &'static str = "Join a public channel by ID.";
    const EFFECT: Effect = Effect::Access;
    type Output = ChannelEntry;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_join(app, self.channel, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Leaves a joined channel by ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LeaveChannel {
    /// Channel to leave.
    pub channel: ChannelId,
}
impl_no_secret!(LeaveChannel { channel });

impl Action for LeaveChannel {
    const NAME: &'static str = "channels.leave";
    const DESCRIPTION: &'static str = "Leave a channel by ID.";
    const EFFECT: Effect = Effect::Access;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_leave(app, self.channel, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Opens or creates a direct message or group direct message with the listed members.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenDirectChannel {
    /// Other member IDs (empty for a self-DM, one for a 1:1 DM, up to eight for a group DM).
    pub members: Vec<MemberId>,
}
impl_no_secret!(OpenDirectChannel { members });

impl Action for OpenDirectChannel {
    const NAME: &'static str = "channels.open_direct";
    const DESCRIPTION: &'static str = "Open or start a direct message with one or more members.";
    const EFFECT: Effect = Effect::Access;
    type Output = ChannelEntry;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_open_direct(app, self.members, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a channel's name, topic, or description (`None` leaves a field unchanged).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateChannel {
    /// Channel to update.
    pub channel: ChannelId,
    /// Replacement channel name, normalized via [`normalize_name`].
    #[serde(default)]
    pub name: Option<String>,
    /// Replacement topic (empty string clears it).
    #[serde(default)]
    pub topic: Option<String>,
    /// Replacement description (empty string clears it).
    #[serde(default)]
    pub purpose: Option<String>,
}
impl_no_secret!(UpdateChannel { channel, name, topic, purpose });

impl Action for UpdateChannel {
    const NAME: &'static str = "channels.update";
    const DESCRIPTION: &'static str = "Update a channel's name, topic, or description.";
    const EFFECT: Effect = Effect::Write;
    type Output = Channel;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match self.name {
            Some(raw) => match normalize_name(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let topic = match self.topic {
            Some(raw) => {
                let trimmed = raw.trim().to_owned();
                if trimmed.chars().count() > MAX_TOPIC {
                    done(Err(ActionError::invalid(format!("Channel topics can be up to {MAX_TOPIC} characters."))));
                    return;
                }
                Some(trimmed)
            }
            None => None,
        };
        let purpose = match self.purpose {
            Some(raw) => {
                let trimmed = raw.trim().to_owned();
                if trimmed.chars().count() > MAX_PURPOSE {
                    done(Err(ActionError::invalid(format!("Channel descriptions can be up to {MAX_PURPOSE} characters."))));
                    return;
                }
                Some(trimmed)
            }
            None => None,
        };
        if name.is_none() && topic.is_none() && purpose.is_none() {
            done(Err(ActionError::invalid("Provide at least one field to update: name, topic, or purpose.")));
            return;
        }
        let patch = ChannelPatch { name: name.clone(), topic: topic.clone(), purpose: purpose.clone(), ..ChannelPatch::default() };
        let req = Update { channel: self.channel, name, topic, purpose };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update(app, req, patch, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Archives a channel so no new messages can be posted to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArchiveChannel {
    /// Channel to archive.
    pub channel: ChannelId,
}
impl_no_secret!(ArchiveChannel { channel });

impl Action for ArchiveChannel {
    const NAME: &'static str = "channels.archive";
    const DESCRIPTION: &'static str = "Archive a channel so it becomes read-only.";
    const EFFECT: Effect = Effect::Access;
    type Output = Channel;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_archived(app, self.channel, true, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Reopens an archived channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnarchiveChannel {
    /// Archived channel to reopen.
    pub channel: ChannelId,
}
impl_no_secret!(UnarchiveChannel { channel });

impl Action for UnarchiveChannel {
    const NAME: &'static str = "channels.unarchive";
    const DESCRIPTION: &'static str = "Unarchive a channel so members can post again.";
    const EFFECT: Effect = Effect::Access;
    type Output = Channel;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_archived(app, self.channel, false, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Irreversibly converts a public channel into a private channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MakeChannelPrivate {
    /// Public channel to convert to private.
    pub channel: ChannelId,
}
impl_no_secret!(MakeChannelPrivate { channel });

impl Action for MakeChannelPrivate {
    const NAME: &'static str = "channels.make_private";
    const DESCRIPTION: &'static str = "Permanently convert a public channel into a private channel.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = Channel;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_make_private(app, self.channel, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Permanently deletes a channel and all of its messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteChannel {
    /// Channel to delete permanently.
    pub channel: ChannelId,
}
impl_no_secret!(DeleteChannel { channel });

impl Action for DeleteChannel {
    const NAME: &'static str = "channels.delete";
    const DESCRIPTION: &'static str = "Permanently delete a channel and all of its messages.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_delete(app, self.channel, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists members of a channel via `channels.members`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListChannelMembers {
    /// Channel whose members to list.
    pub channel: ChannelId,
    /// Optional search filter matched against display name or full name.
    #[serde(default)]
    pub query: String,
    /// Pagination cursor from [`MembersOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
}
impl_no_secret!(ListChannelMembers { channel, query, after });

impl Action for ListChannelMembers {
    const NAME: &'static str = "channels.members";
    const DESCRIPTION: &'static str = "List the members of a channel.";
    const EFFECT: Effect = Effect::Read;
    type Output = MembersOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let req = Members { channel: self.channel, query: self.query, after: self.after };
        call_workspace_api(app, req, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Adds one or more workspace members to a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InviteToChannel {
    /// Channel to add members to.
    pub channel: ChannelId,
    /// Member IDs to add.
    pub members: Vec<MemberId>,
}
impl_no_secret!(InviteToChannel { channel, members });

impl Action for InviteToChannel {
    const NAME: &'static str = "channels.invite";
    const DESCRIPTION: &'static str = "Add workspace members to a channel.";
    const EFFECT: Effect = Effect::Access;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.members.is_empty() {
            done(Err(ActionError::invalid("Choose at least one member to add.")));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_invite(app, self.channel, self.members, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Removes a member from a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveChannelMember {
    /// Channel to remove the member from.
    pub channel: ChannelId,
    /// Member ID to remove.
    pub member: MemberId,
}
impl_no_secret!(RemoveChannelMember { channel, member });

impl Action for RemoveChannelMember {
    const NAME: &'static str = "channels.remove_member";
    const DESCRIPTION: &'static str = "Remove a member from a channel.";
    const EFFECT: Effect = Effect::Access;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_remove_member(app, self.channel, self.member, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Marks a channel as read up to `seq` (or up to the channel's latest message when omitted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkChannelRead {
    /// Channel to mark as read.
    pub channel: ChannelId,
    /// Event sequence to mark read up to; defaults to the channel's newest message.
    #[serde(default)]
    pub seq: Option<EventSeq>,
}
impl_no_secret!(MarkChannelRead { channel, seq });

impl Action for MarkChannelRead {
    const NAME: &'static str = "channels.mark_read";
    const DESCRIPTION: &'static str = "Mark a channel read up to a given sequence or its newest message.";
    const EFFECT: Effect = Effect::Write;
    type Output = Membership;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let seq = match self.seq {
            Some(seq) => seq,
            None => match app.home.as_ref().and_then(|h| h.store.channel(self.channel)) {
                Some(entry) => entry.channel.last_seq,
                None => {
                    done(Err(ActionError::not_found("That channel wasn't found in this workspace.")));
                    return;
                }
            },
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_mark_read(app, self.channel, seq, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Stars or mutes a channel for the signed-in member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetChannelPreferences {
    /// Channel to update.
    pub channel: ChannelId,
    /// When `Some`, sets whether notifications are muted for this channel.
    #[serde(default)]
    pub muted: Option<bool>,
    /// When `Some`, sets whether this channel is starred at the top of the sidebar.
    #[serde(default)]
    pub starred: Option<bool>,
}
impl_no_secret!(SetChannelPreferences { channel, muted, starred });

impl Action for SetChannelPreferences {
    const NAME: &'static str = "channels.set_preferences";
    const DESCRIPTION: &'static str = "Star, unstar, mute, or unmute a channel.";
    const EFFECT: Effect = Effect::Write;
    type Output = Membership;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.muted.is_none() && self.starred.is_none() {
            done(Err(ActionError::invalid("Provide muted or starred to update.")));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_preferences(app, self.channel, self.muted, self.starred, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and existing `App` UI methods.

/// Shared path for `channels.browse`.
pub(crate) fn dispatch_browse(
    app: &mut App,
    request: Browse,
    on_done: impl FnOnce(&mut App, Result<BrowseOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `channels.create`.
pub(crate) fn dispatch_create(
    app: &mut App,
    request: Create,
    on_done: impl FnOnce(&mut App, Result<ChannelEntry, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `channels.join`.
pub(crate) fn dispatch_join(
    app: &mut App,
    channel: ChannelId,
    on_done: impl FnOnce(&mut App, Result<ChannelEntry, ApiError>) + Send + 'static,
) {
    app.backend.call(Join { channel }, on_done);
}

/// Shared path for `channels.leave`.
pub(crate) fn dispatch_leave(app: &mut App, channel: ChannelId, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    app.backend.call(Leave { channel }, on_done);
}

/// Shared path for `channels.openDirect`.
pub(crate) fn dispatch_open_direct(
    app: &mut App,
    members: Vec<MemberId>,
    on_done: impl FnOnce(&mut App, Result<ChannelEntry, ApiError>) + Send + 'static,
) {
    app.backend.call(OpenDirect { members }, on_done);
}

/// Shared path for `channels.members`.
pub(crate) fn dispatch_members(
    app: &mut App,
    request: Members,
    on_done: impl FnOnce(&mut App, Result<MembersOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `channels.invite`.
pub(crate) fn dispatch_invite(
    app: &mut App,
    channel: ChannelId,
    members: Vec<MemberId>,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    app.backend.call(Invite { channel, members }, on_done);
}

/// Shared path for `channels.remove`.
pub(crate) fn dispatch_remove_member(
    app: &mut App,
    channel: ChannelId,
    member: MemberId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    app.backend.call(Remove { channel, member }, on_done);
}

/// Shared path for `channels.delete`.
pub(crate) fn dispatch_delete(app: &mut App, channel: ChannelId, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    app.backend.call(Delete { channel }, on_done);
}

/// Shared optimistic path for `channels.update`.
pub(crate) fn dispatch_update(
    app: &mut App,
    request: Update,
    patch: ChannelPatch,
    on_done: impl FnOnce(&mut App, Result<Channel, ApiError>) + Send + 'static,
) {
    let channel = request.channel;
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let pending_id = home.store.begin_channel_update(channel, patch);
    app.backend.call(request, move |app, answer| {
        settle_channel_update(app, workspace, pending_id, &answer);
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `channels.archive` and `channels.unarchive`.
pub(crate) fn dispatch_set_archived(
    app: &mut App,
    channel: ChannelId,
    archived: bool,
    on_done: impl FnOnce(&mut App, Result<Channel, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let pending_id = home.store.begin_channel_update(channel, ChannelPatch { archived: Some(archived), ..ChannelPatch::default() });
    if archived {
        app.backend.call(Archive { channel }, move |app, answer| {
            settle_channel_update(app, workspace, pending_id, &answer);
            on_done(app, answer);
        });
    } else {
        app.backend.call(Unarchive { channel }, move |app, answer| {
            settle_channel_update(app, workspace, pending_id, &answer);
            on_done(app, answer);
        });
    }
    app.changed();
}

/// Shared optimistic path for `channels.makePrivate`.
pub(crate) fn dispatch_make_private(
    app: &mut App,
    channel: ChannelId,
    on_done: impl FnOnce(&mut App, Result<Channel, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let pending_id = home.store.begin_channel_update(channel, ChannelPatch { kind: Some(ChannelKind::Private), ..ChannelPatch::default() });
    app.backend.call(MakePrivate { channel }, move |app, answer| {
        settle_channel_update(app, workspace, pending_id, &answer);
        on_done(app, answer);
    });
    app.changed();
}

/// Settles or rolls back an optimistic channel update in [`rivet_client::store::Store`].
fn settle_channel_update(app: &mut App, workspace: WorkspaceId, pending_id: Option<PendingId>, answer: &Result<Channel, ApiError>) {
    let Some(pending_id) = pending_id else { return };
    if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
        return;
    }
    match answer {
        Ok(channel) => {
            if let Some(home) = &mut app.home {
                home.store.finish_channel_update(pending_id, channel.clone());
            }
        }
        Err(_) => {
            if let Some(home) = &mut app.home {
                home.store.fail_pending(pending_id);
            }
        }
    }
}

/// Shared optimistic path for `channels.markRead`.
pub(crate) fn dispatch_mark_read(
    app: &mut App,
    channel: ChannelId,
    seq: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Membership, ApiError>) + Send + 'static,
) {
    let pending_id = if let Some(home) = &mut app.home {
        let pending_id = home.store.begin_mark_read(channel, seq);
        home.manual_unread.remove(&channel);
        home.read_told.insert(channel, seq);
        pending_id
    } else {
        None
    };
    app.on_channel_marked_read(channel);
    app.sync_notifications_shell();
    app.backend.call(MarkRead { channel, seq }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(_) => {
                    if let Some(pid) = pending_id {
                        home.store.finish_mark_read(pid);
                    }
                }
                Err(_) => {
                    if let Some(pid) = pending_id {
                        home.store.fail_pending(pid);
                    }
                    if home.read_told.get(&channel) == Some(&seq) {
                        home.read_told.remove(&channel);
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `channels.setPreferences`.
pub(crate) fn dispatch_set_preferences(
    app: &mut App,
    channel: ChannelId,
    muted: Option<bool>,
    starred: Option<bool>,
    on_done: impl FnOnce(&mut App, Result<Membership, ApiError>) + Send + 'static,
) {
    let mut muted_pending = None;
    let mut starred_pending = None;
    if let Some(home) = &mut app.home {
        if let Some(m) = muted {
            muted_pending = home.store.begin_channel_muted(channel, m);
        }
        if let Some(s) = starred {
            starred_pending = home.store.begin_channel_starred(channel, s);
        }
    }
    app.backend.call(SetPreferences { channel, muted, starred }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(_) => {
                    if let Some(pid) = muted_pending {
                        home.store.finish_channel_muted(pid);
                    }
                    if let Some(pid) = starred_pending {
                        home.store.finish_channel_starred(pid);
                    }
                }
                Err(_) => {
                    if let Some(pid) = muted_pending {
                        home.store.fail_pending(pid);
                    }
                    if let Some(pid) = starred_pending {
                        home.store.fail_pending(pid);
                    }
                }
            }
        }
        on_done(app, answer);
    });
}
