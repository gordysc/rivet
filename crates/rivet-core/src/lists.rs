//! Work-tracking lists with typed fields, items, subitems, saved views, templates and comments.
//!
//! A list belongs to one channel or stands alone in a workspace. Standalone lists stay private to
//! their owner until shared with people or channels with view or edit access. Lists owned by a
//! channel follow that channel's access rules.
//!
//! # Safe schema changes while items exist
//!
//! - Adding a field leaves existing items unset for that field without rewriting existing rows.
//! - Renaming or reordering a field keeps every item value intact because values are keyed by
//!   [`FieldId`].
//! - Deleting a field removes its values from all items and strips the field from every saved view
//!   on the list (a board view grouped by the deleted field becomes a table view).
//! - Adding, renaming, recolouring or reordering an option keeps every item value intact because
//!   values store [`OptionId`].
//! - Deleting an option clears single-choice cells that held it, removes it from multiple-choice
//!   cells (clearing the cell if no options remain), and strips it from saved view filters.
//! - A field's [`FieldKind`] never changes after creation.
//!
//! # Item ordering
//!
//! Items and subitems are ordered by ASCII fractional-index keys ([`rank_between`]) so moving an
//! item writes only the moved row instead of renumbering every sibling.

use std::collections::{BTreeMap, HashSet};

use jiff::Timestamp;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    ApiError, ChannelId, Empty, EventSeq, FieldId, FileId, ListCommentId, ListId, ListItemId, ListViewId, MemberId, OptionId, method,
};

// ---------------------------------------------------------------------------
// Limits (named constants with reasons)
// ---------------------------------------------------------------------------

/// Maximum lists in one workspace so directories and gateway access sets stay fast to load.
pub const MAX_LISTS_PER_WORKSPACE: usize = 500;
/// Maximum lists attached to one channel so the channel list bar stays quick to scan.
pub const MAX_LISTS_PER_CHANNEL: usize = 50;
/// Maximum Unicode scalar values in a list name so headers stay on one line.
pub const MAX_LIST_NAME: usize = 120;
/// Maximum Unicode scalar values in a list description so headers stay concise.
pub const MAX_LIST_DESCRIPTION: usize = 1000;
/// Maximum bytes in an optional emoji short name, matching channel bookmarks.
pub const MAX_EMOJI: usize = 100;

/// Maximum typed fields in one list so table widths and per-item value joins stay bounded.
pub const MAX_FIELDS_PER_LIST: usize = 40;
/// Maximum Unicode scalar values in a field name so table column headers remain legible.
pub const MAX_FIELD_NAME: usize = 80;

/// Maximum selectable options in one choice field so pickers and board columns stay manageable.
pub const MAX_OPTIONS_PER_FIELD: usize = 50;
/// Maximum Unicode scalar values in a choice option name so badges fit in cells.
pub const MAX_OPTION_NAME: usize = 80;

/// Maximum total items (top-level items and subitems) in one list to bound scans and duplication.
pub const MAX_ITEMS_PER_LIST: usize = 5_000;
/// Maximum subitems under one parent item so expanding a row stays fast.
pub const MAX_SUBITEMS_PER_ITEM: usize = 100;
/// Maximum Unicode scalar values in an item title; longer details belong in a `long_text` field.
pub const MAX_ITEM_TITLE: usize = 300;
/// Maximum byte length of one fractional-index rank key before rebalancing a single sibling group.
pub const MAX_RANK_LEN: usize = 512;

/// Maximum Unicode scalar values in a single-line `text` field value.
pub const MAX_TEXT_VALUE: usize = 500;
/// Maximum Unicode scalar values in a multi-line `long_text` field value.
pub const MAX_LONG_TEXT_VALUE: usize = 10_000;
/// Maximum Unicode scalar values in a `link` field URL, matching channel bookmarks.
pub const MAX_URL_VALUE: usize = 2_000;
/// Maximum Unicode scalar values in an optional `link` display label.
pub const MAX_LINK_LABEL: usize = 200;
/// Maximum people assigned in one multi-person field cell to bound assignment notifications.
pub const MAX_PEOPLE_PER_VALUE: usize = 20;
/// Maximum options selected in one multiple-choice field cell.
pub const MAX_CHOICES_PER_VALUE: usize = 20;
/// Maximum field values accepted in a single item create or update request.
pub const MAX_VALUES_PER_UPDATE: usize = MAX_FIELDS_PER_LIST;

/// Maximum saved views on one list so view tabs remain easy to navigate.
pub const MAX_VIEWS_PER_LIST: usize = 20;
/// Maximum Unicode scalar values in a saved view name.
pub const MAX_VIEW_NAME: usize = 80;
/// Maximum filter clauses on one view or item query to keep filtered SQL scans fast.
pub const MAX_VIEW_FILTERS: usize = 10;
/// Maximum Unicode scalar values in a `text_contains` filter query.
pub const MAX_FILTER_TEXT: usize = 200;
/// Maximum option IDs in one `has_option` filter clause.
pub const MAX_FILTER_OPTIONS: usize = 20;

/// Maximum comments on one list item to bound thread storage and paging.
pub const MAX_COMMENTS_PER_ITEM: usize = 500;
/// Maximum Unicode scalar values in one item comment.
pub const MAX_COMMENT_TEXT: usize = 4_000;

/// Maximum combined member and channel shares on one standalone list to keep access checks fast.
pub const MAX_SHARES_PER_LIST: usize = 100;

/// Default number of lists returned on one page of `lists.list`.
pub const DEFAULT_LIST_PAGE: u32 = 50;
/// Maximum number of lists returned on one page of `lists.list`.
pub const MAX_LIST_PAGE: u32 = 100;
/// Default number of items returned on one page of `lists.listItems`.
pub const DEFAULT_ITEM_PAGE: u32 = 50;
/// Maximum number of items returned on one page of `lists.listItems`.
pub const MAX_ITEM_PAGE: u32 = 100;
/// Default number of comments returned on one page of `lists.listComments`.
pub const DEFAULT_COMMENT_PAGE: u32 = 50;
/// Maximum number of comments returned on one page of `lists.listComments`.
pub const MAX_COMMENT_PAGE: u32 = 100;

/// Helper returning [`DEFAULT_LIST_PAGE`] for serde when `limit` is omitted.
const fn default_list_page() -> u32 {
    DEFAULT_LIST_PAGE
}

/// Helper returning [`DEFAULT_ITEM_PAGE`] for serde when `limit` is omitted.
const fn default_item_page() -> u32 {
    DEFAULT_ITEM_PAGE
}

/// Helper returning [`DEFAULT_COMMENT_PAGE`] for serde when `limit` is omitted.
const fn default_comment_page() -> u32 {
    DEFAULT_COMMENT_PAGE
}

// ---------------------------------------------------------------------------
// Core domain types
// ---------------------------------------------------------------------------

/// Metadata for a work-tracking list, independent of who views it.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkList {
    /// The list's ID.
    pub id: ListId,
    /// Display name, up to [`MAX_LIST_NAME`] characters.
    pub name: String,
    /// Optional emoji short name without colons.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Optional description of what the list tracks.
    #[serde(default)]
    pub description: String,
    /// Member who created and owns the list.
    pub owner: MemberId,
    /// Owning channel when this is a channel list, or `None` when standalone.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Whether the list is archived and read-only.
    #[serde(default)]
    pub archived: bool,
    /// When the list was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the list metadata last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Effective permission level a caller holds on a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListAccess {
    /// Read the list, items, views, comments and attached files.
    View,
    /// View plus create, edit, move, complete and delete items, comments, fields and views.
    Edit,
    /// Edit plus manage standalone shares, archive, unarchive and delete the list.
    Manage,
}

/// Permission level granted by a share on a standalone list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ShareAccess {
    /// Recipients can read the list, its items and its comments.
    View,
    /// Recipients can read and modify items, comments and (for non-guests) structure.
    Edit,
}

/// Who a standalone list share grants access to.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ShareTarget {
    /// One workspace member.
    Member(MemberId),
    /// Everyone who can read the given channel.
    Channel(ChannelId),
}

/// One share record on a standalone list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListShare {
    /// The list being shared.
    pub list: ListId,
    /// Person or channel granted access.
    pub target: ShareTarget,
    /// Permission level granted by this share.
    pub access: ShareAccess,
    /// Who granted or last updated the share.
    pub shared_by: MemberId,
    /// When the share was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the share last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Summary row returned by `lists.list`, pairing a [`WorkList`] with the caller's access level.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSummary {
    /// The list metadata.
    pub list: WorkList,
    /// Effective access level of the caller.
    pub access: ListAccess,
}

/// Full metadata, fields and saved views for one list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListDetail {
    /// The list metadata.
    pub list: WorkList,
    /// Effective access level of the caller.
    pub access: ListAccess,
    /// Typed fields in display order.
    pub fields: Vec<Field>,
    /// Saved views in display order.
    pub views: Vec<ListView>,
    /// Workspace event log position reflected by this snapshot.
    pub seq: EventSeq,
}

/// The fixed type of a column on a list. Cannot change after creation.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum FieldKind {
    /// Single-line text value.
    Text,
    /// Multi-line text value.
    LongText,
    /// Finite floating-point number.
    Number,
    /// Boolean flag.
    Checkbox,
    /// Calendar date (`YYYY-MM-DD`).
    Date,
    /// One or many workspace members (controlled by [`Field::allow_multiple`]).
    Person,
    /// Exactly one option from [`Field::options`].
    SingleChoice,
    /// One or more options from [`Field::options`].
    MultiChoice,
    /// An `http` or `https` web link with an optional display label.
    Link,
    /// One uploaded workspace file.
    File,
}

/// Named colour palette for choice options.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum OptionColor {
    /// Neutral gray badge.
    #[default]
    Gray,
    /// Red badge.
    Red,
    /// Orange badge.
    Orange,
    /// Yellow badge.
    Yellow,
    /// Green badge.
    Green,
    /// Teal badge.
    Teal,
    /// Blue badge.
    Blue,
    /// Indigo badge.
    Indigo,
    /// Purple badge.
    Purple,
    /// Pink badge.
    Pink,
}

/// One selectable option on a [`FieldKind::SingleChoice`] or [`FieldKind::MultiChoice`] field.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    /// The option's ID.
    pub id: OptionId,
    /// Display label, up to [`MAX_OPTION_NAME`] characters.
    pub name: String,
    /// Named colour for the badge.
    pub color: OptionColor,
    /// Zero-based display order inside the field.
    pub position: u32,
}

/// Input specification for creating one choice option alongside a new choice field.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewOption {
    /// Display label, up to [`MAX_OPTION_NAME`] characters.
    pub name: String,
    /// Named colour for the badge.
    #[serde(default)]
    pub color: OptionColor,
}

/// One typed column on a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    /// The field's ID.
    pub id: FieldId,
    /// The list this field belongs to.
    pub list: ListId,
    /// Column name, up to [`MAX_FIELD_NAME`] characters.
    pub name: String,
    /// Immutable value type enforced by the server.
    pub kind: FieldKind,
    /// Whether a [`FieldKind::Person`] field accepts more than one member. Always `false` for other kinds.
    #[serde(default)]
    pub allow_multiple: bool,
    /// Zero-based column order on the list.
    pub position: u32,
    /// Selectable choices in display order for choice fields; empty for other kinds.
    #[serde(default)]
    pub options: Vec<ChoiceOption>,
}

/// A validated link cell value containing an `http`/`https` URL and an optional label.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkValue {
    /// Target `http://` or `https://` URL.
    pub url: String,
    /// Optional single-line display label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// One typed cell value stored on a [`ListItem`] for a [`Field`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FieldValue {
    /// Single-line text value for [`FieldKind::Text`].
    Text(String),
    /// Multi-line text value for [`FieldKind::LongText`].
    LongText(String),
    /// Finite number value for [`FieldKind::Number`].
    Number(f64),
    /// Boolean value for [`FieldKind::Checkbox`].
    Checkbox(bool),
    /// Calendar date value for [`FieldKind::Date`].
    Date(#[cfg_attr(feature = "schema", schemars(with = "String"))] Date),
    /// Assigned workspace member IDs for [`FieldKind::Person`].
    Person(Vec<MemberId>),
    /// Selected option ID for [`FieldKind::SingleChoice`].
    SingleChoice(OptionId),
    /// Selected option IDs for [`FieldKind::MultiChoice`].
    MultiChoice(Vec<OptionId>),
    /// Web link value for [`FieldKind::Link`].
    Link(LinkValue),
    /// Attached workspace file ID for [`FieldKind::File`].
    File(FileId),
}

impl FieldValue {
    /// Returns the [`FieldKind`] this value corresponds to.
    #[must_use]
    pub const fn kind(&self) -> FieldKind {
        match self {
            Self::Text(_) => FieldKind::Text,
            Self::LongText(_) => FieldKind::LongText,
            Self::Number(_) => FieldKind::Number,
            Self::Checkbox(_) => FieldKind::Checkbox,
            Self::Date(_) => FieldKind::Date,
            Self::Person(_) => FieldKind::Person,
            Self::SingleChoice(_) => FieldKind::SingleChoice,
            Self::MultiChoice(_) => FieldKind::MultiChoice,
            Self::Link(_) => FieldKind::Link,
            Self::File(_) => FieldKind::File,
        }
    }
}

/// One row or subitem in a work-tracking list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListItem {
    /// The item's ID.
    pub id: ListItemId,
    /// The list this item belongs to.
    pub list: ListId,
    /// Parent item ID for a subitem (one level deep), or `None` for a top-level item.
    #[serde(default)]
    pub parent: Option<ListItemId>,
    /// Short single-line title of the item.
    pub title: String,
    /// ASCII fractional-index key ordering this item among its siblings.
    pub position: String,
    /// Whether the item is marked completed.
    #[serde(default)]
    pub completed: bool,
    /// When the item was marked completed, if it is completed.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub completed_at: Option<Timestamp>,
    /// Who marked the item completed, if known.
    #[serde(default)]
    pub completed_by: Option<MemberId>,
    /// Typed field values keyed by [`FieldId`]. Unset fields are omitted.
    #[serde(default)]
    pub values: BTreeMap<FieldId, FieldValue>,
    /// Number of direct subitems under this item (always `0` on subitems).
    #[serde(default)]
    pub subitem_count: u32,
    /// Number of comments on this item.
    #[serde(default)]
    pub comment_count: u32,
    /// Who created this item.
    pub created_by: MemberId,
    /// When this item was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When this item or any of its field values last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// One comment in an item's discussion thread.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListComment {
    /// The comment's ID.
    pub id: ListCommentId,
    /// The list owning the item.
    pub list: ListId,
    /// The item this comment belongs to.
    pub item: ListItemId,
    /// Member who wrote the comment.
    pub author: MemberId,
    /// Workspace event sequence of when the comment was created.
    pub seq: EventSeq,
    /// Comment body text.
    pub text: String,
    /// When the comment was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the comment was last edited, if ever.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub edited_at: Option<Timestamp>,
}

/// Layout style of a saved view.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ViewKind {
    /// Tabular rows and columns.
    #[default]
    Table,
    /// Columns grouped by a [`FieldKind::SingleChoice`] or [`FieldKind::Person`] field.
    Board,
}

/// One filter condition saved on a view or passed directly to `lists.listItems`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemFilter {
    /// Match items by completion state.
    Completed {
        /// `true` for completed items, `false` for open items.
        value: bool,
    },
    /// Match items where `field` is empty (`empty == true`) or set (`empty == false`).
    IsEmpty {
        /// Field to inspect.
        field: FieldId,
        /// `true` to match unset cells, `false` to match populated cells.
        empty: bool,
    },
    /// Case-insensitive substring match against a `text`, `long_text` or `link` field.
    TextContains {
        /// Field to match against.
        field: FieldId,
        /// Substring to search for, up to [`MAX_FILTER_TEXT`] characters.
        query: String,
    },
    /// Exact match against a `checkbox` field (unset counts as `false`).
    Checkbox {
        /// Checkbox field to inspect.
        field: FieldId,
        /// Desired boolean state.
        value: bool,
    },
    /// Inclusive numeric range against a `number` field.
    NumberRange {
        /// Number field to inspect.
        field: FieldId,
        /// Optional inclusive minimum.
        #[serde(default)]
        min: Option<f64>,
        /// Optional inclusive maximum.
        #[serde(default)]
        max: Option<f64>,
    },
    /// Inclusive calendar date range against a `date` field.
    DateRange {
        /// Date field to inspect.
        field: FieldId,
        /// Optional inclusive start date.
        #[serde(default)]
        #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
        from: Option<Date>,
        /// Optional inclusive end date.
        #[serde(default)]
        #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
        to: Option<Date>,
    },
    /// Match items whose `person` field includes `member`.
    HasPerson {
        /// Person field to inspect.
        field: FieldId,
        /// Required assigned member.
        member: MemberId,
    },
    /// Match items whose `single_choice` or `multi_choice` field includes at least one of `options`.
    HasOption {
        /// Choice field to inspect.
        field: FieldId,
        /// One or more option IDs from `field`.
        options: Vec<OptionId>,
    },
}

/// What a list's items are sorted by.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SortTarget {
    /// Manual list order (`position`).
    #[default]
    Position,
    /// Case-insensitive item title.
    Title,
    /// Creation timestamp.
    CreatedAt,
    /// Last update timestamp.
    UpdatedAt,
    /// Completion state (`false` before `true` in ascending order).
    Completed,
    /// Value of one typed field in the list (`null` values always sort last).
    Field {
        /// Field to sort by.
        field: FieldId,
    },
}

/// Sort direction for [`ItemSort`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Smallest or earliest first.
    #[default]
    Asc,
    /// Largest or newest first.
    Desc,
}

/// Sort specification saved on a view or passed to `lists.listItems`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemSort {
    /// Built-in column or typed field to sort by.
    #[serde(default)]
    pub target: SortTarget,
    /// Ascending or descending order.
    #[serde(default)]
    pub direction: SortDirection,
}

/// Board column filter for paging one column of a board view.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GroupFilter {
    /// Items whose grouping field is unset.
    Unassigned,
    /// Items assigned to one choice option on a `single_choice` grouping field.
    Option {
        /// Option ID identifying the board column.
        option: OptionId,
    },
    /// Items assigned to one member on a `person` grouping field.
    Person {
        /// Member ID identifying the board column.
        member: MemberId,
    },
}

/// A saved table or board view on a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListView {
    /// The view's ID.
    pub id: ListViewId,
    /// The list this view belongs to.
    pub list: ListId,
    /// Display name shown on the view tab.
    pub name: String,
    /// Table or board layout.
    pub kind: ViewKind,
    /// Grouping field for [`ViewKind::Board`]; always `None` for [`ViewKind::Table`].
    #[serde(default)]
    pub group_by: Option<FieldId>,
    /// Filter clauses applied when opening this view.
    #[serde(default)]
    pub filters: Vec<ItemFilter>,
    /// Optional sort order; `None` uses manual item position.
    #[serde(default)]
    pub sort: Option<ItemSort>,
    /// Ordered field IDs displayed by this view; empty shows all fields.
    #[serde(default)]
    pub visible_fields: Vec<FieldId>,
    /// Zero-based tab order on the list.
    pub position: u32,
    /// Who created the view.
    pub created_by: MemberId,
    /// When the view was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the view last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// How [`UpdateView`] changes an optional field such as `group_by` or `sort`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "snake_case")]
pub enum OptionalChange<T> {
    /// Leave the existing value unchanged.
    #[default]
    Keep,
    /// Set or replace the value.
    Set(T),
    /// Clear the value to `None`.
    Clear,
}

/// How [`MoveItem`] changes an item's parent relationship.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "parent", rename_all = "snake_case")]
pub enum ParentChange {
    /// Keep the item's current parent (or top-level status).
    #[default]
    Keep,
    /// Move the item to the top level of the list.
    TopLevel,
    /// Move the item under `parent` as a subitem (one level deep).
    Under(ListItemId),
}

// ---------------------------------------------------------------------------
// Built-in templates
// ---------------------------------------------------------------------------

/// Built-in starter templates for creating new lists.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListTemplateKind {
    /// Milestones, owners, status, priority and due dates.
    ProjectTracker,
    /// Bug reports, severity, triage status, area and links.
    BugTriage,
    /// New teammate onboarding phases, buddy, target date and checklist.
    Onboarding,
}

/// One field definition inside a built-in [`ListTemplate`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateField {
    /// Column name.
    pub name: String,
    /// Column type.
    pub kind: FieldKind,
    /// Whether a person field accepts multiple members.
    #[serde(default)]
    pub allow_multiple: bool,
    /// Initial choices for choice fields.
    #[serde(default)]
    pub options: Vec<NewOption>,
}

/// One default view definition inside a built-in [`ListTemplate`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateView {
    /// View tab name.
    pub name: String,
    /// Table or board layout.
    pub kind: ViewKind,
    /// Zero-based index into [`ListTemplate::fields`] when `kind == ViewKind::Board`.
    #[serde(default)]
    pub group_by_field_index: Option<usize>,
}

/// Description and schema blueprint for one built-in list template.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTemplate {
    /// Template identifier to pass in [`Create::template`].
    pub kind: ListTemplateKind,
    /// Default name suggested for the new list.
    pub name: String,
    /// Default emoji short name for the new list.
    pub emoji: String,
    /// Short summary of what the template tracks.
    pub description: String,
    /// Starter fields created with the list.
    pub fields: Vec<TemplateField>,
    /// Starter views created with the list.
    pub views: Vec<TemplateView>,
}

/// Returns the catalog of built-in starter templates in display order.
#[must_use]
pub fn builtin_templates() -> Vec<ListTemplate> {
    vec![
        template_spec(ListTemplateKind::ProjectTracker),
        template_spec(ListTemplateKind::BugTriage),
        template_spec(ListTemplateKind::Onboarding),
    ]
}

/// Returns the full schema definition for one built-in [`ListTemplateKind`].
#[must_use]
pub fn template_spec(kind: ListTemplateKind) -> ListTemplate {
    let opt = |name: &str, color: OptionColor| NewOption { name: name.into(), color };
    match kind {
        ListTemplateKind::ProjectTracker => ListTemplate {
            kind,
            name: "Project tracker".into(),
            emoji: "clipboard".into(),
            description: "Track tasks, owners, status, and due dates.".into(),
            fields: vec![
                TemplateField {
                    name: "Status".into(),
                    kind: FieldKind::SingleChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("Not started", OptionColor::Gray),
                        opt("In progress", OptionColor::Blue),
                        opt("Blocked", OptionColor::Red),
                        opt("Done", OptionColor::Green),
                    ],
                },
                TemplateField {
                    name: "Priority".into(),
                    kind: FieldKind::SingleChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("Low", OptionColor::Gray),
                        opt("Medium", OptionColor::Yellow),
                        opt("High", OptionColor::Orange),
                        opt("Urgent", OptionColor::Red),
                    ],
                },
                TemplateField { name: "Owner".into(), kind: FieldKind::Person, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Due date".into(), kind: FieldKind::Date, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Notes".into(), kind: FieldKind::LongText, allow_multiple: false, options: Vec::new() },
            ],
            views: vec![
                TemplateView { name: "All tasks".into(), kind: ViewKind::Table, group_by_field_index: None },
                TemplateView { name: "By status".into(), kind: ViewKind::Board, group_by_field_index: Some(0) },
            ],
        },
        ListTemplateKind::BugTriage => ListTemplate {
            kind,
            name: "Bug triage".into(),
            emoji: "bug".into(),
            description: "Log bugs, set severity, and track fixes.".into(),
            fields: vec![
                TemplateField {
                    name: "Status".into(),
                    kind: FieldKind::SingleChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("New", OptionColor::Purple),
                        opt("Triaged", OptionColor::Blue),
                        opt("In progress", OptionColor::Yellow),
                        opt("Fixed", OptionColor::Green),
                        opt("Won't fix", OptionColor::Gray),
                    ],
                },
                TemplateField {
                    name: "Severity".into(),
                    kind: FieldKind::SingleChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("Low", OptionColor::Gray),
                        opt("Medium", OptionColor::Yellow),
                        opt("High", OptionColor::Orange),
                        opt("Critical", OptionColor::Red),
                    ],
                },
                TemplateField { name: "Assignee".into(), kind: FieldKind::Person, allow_multiple: false, options: Vec::new() },
                TemplateField {
                    name: "Area".into(),
                    kind: FieldKind::MultiChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("Server", OptionColor::Blue),
                        opt("Desktop", OptionColor::Teal),
                        opt("Mobile", OptionColor::Indigo),
                        opt("Docs", OptionColor::Gray),
                    ],
                },
                TemplateField { name: "Issue link".into(), kind: FieldKind::Link, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Attachment".into(), kind: FieldKind::File, allow_multiple: false, options: Vec::new() },
            ],
            views: vec![
                TemplateView { name: "All bugs".into(), kind: ViewKind::Table, group_by_field_index: None },
                TemplateView { name: "Triage board".into(), kind: ViewKind::Board, group_by_field_index: Some(0) },
            ],
        },
        ListTemplateKind::Onboarding => ListTemplate {
            kind,
            name: "Onboarding".into(),
            emoji: "wave".into(),
            description: "Guide new teammates through their first weeks.".into(),
            fields: vec![
                TemplateField {
                    name: "Phase".into(),
                    kind: FieldKind::SingleChoice,
                    allow_multiple: false,
                    options: vec![
                        opt("Before day one", OptionColor::Gray),
                        opt("Week one", OptionColor::Blue),
                        opt("First month", OptionColor::Teal),
                        opt("Done", OptionColor::Green),
                    ],
                },
                TemplateField { name: "Buddy".into(), kind: FieldKind::Person, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Target date".into(), kind: FieldKind::Date, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Done".into(), kind: FieldKind::Checkbox, allow_multiple: false, options: Vec::new() },
                TemplateField { name: "Resource".into(), kind: FieldKind::Link, allow_multiple: false, options: Vec::new() },
            ],
            views: vec![
                TemplateView { name: "Checklist".into(), kind: ViewKind::Table, group_by_field_index: None },
                TemplateView { name: "By phase".into(), kind: ViewKind::Board, group_by_field_index: Some(0) },
            ],
        },
    }
}

// ---------------------------------------------------------------------------
// Validation helpers (never echo user input in error messages)
// ---------------------------------------------------------------------------

/// Checks a single-line required name against `max_chars` and rejects control characters.
fn check_single_line<'a>(
    input: &'a str,
    max_chars: usize,
    empty_msg: &str,
    too_long_msg: &str,
    control_msg: &str,
) -> Result<&'a str, ApiError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::invalid(empty_msg));
    }
    if trimmed.chars().count() > max_chars {
        return Err(ApiError::invalid(too_long_msg));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ApiError::invalid(control_msg));
    }
    Ok(trimmed)
}

/// Checks a list's display name and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, too long, or holds control characters.
pub fn check_list_name(input: &str) -> Result<&str, ApiError> {
    check_single_line(
        input,
        MAX_LIST_NAME,
        "Give the list a name.",
        &format!("List names can be up to {MAX_LIST_NAME} characters."),
        "List names must stay on one line.",
    )
}

/// Checks a list's description and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the description is too long or holds disallowed control characters.
pub fn check_list_description(input: &str) -> Result<&str, ApiError> {
    let trimmed = input.trim();
    if trimmed.chars().count() > MAX_LIST_DESCRIPTION {
        return Err(ApiError::invalid(format!("List descriptions can be up to {MAX_LIST_DESCRIPTION} characters.")));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err(ApiError::invalid("List descriptions cannot contain control characters."));
    }
    Ok(trimmed)
}

/// Checks an optional emoji short name for a list. Empty input returns `Ok(None)`.
///
/// # Errors
///
/// Returns [`ApiError`] when the short name is too long or holds disallowed characters.
pub fn check_emoji(input: &str) -> Result<Option<&str>, ApiError> {
    let emoji = input.trim();
    if emoji.is_empty() {
        return Ok(None);
    }
    let named = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-+':".contains(c);
    if emoji.len() > MAX_EMOJI || !emoji.chars().all(named) {
        return Err(ApiError::invalid("That isn't a valid emoji name."));
    }
    Ok(Some(emoji))
}

/// Checks a field's display name and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, too long, or holds control characters.
pub fn check_field_name(input: &str) -> Result<&str, ApiError> {
    check_single_line(
        input,
        MAX_FIELD_NAME,
        "Give the field a name.",
        &format!("Field names can be up to {MAX_FIELD_NAME} characters."),
        "Field names must stay on one line.",
    )
}

/// Checks a choice option's display name and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, too long, or holds control characters.
pub fn check_option_name(input: &str) -> Result<&str, ApiError> {
    check_single_line(
        input,
        MAX_OPTION_NAME,
        "Give the option a name.",
        &format!("Option names can be up to {MAX_OPTION_NAME} characters."),
        "Option names must stay on one line.",
    )
}

/// Checks a saved view's display name and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, too long, or holds control characters.
pub fn check_view_name(input: &str) -> Result<&str, ApiError> {
    check_single_line(
        input,
        MAX_VIEW_NAME,
        "Give the view a name.",
        &format!("View names can be up to {MAX_VIEW_NAME} characters."),
        "View names must stay on one line.",
    )
}

/// Checks an item's title and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the title is empty, too long, or holds control characters.
pub fn check_item_title(input: &str) -> Result<&str, ApiError> {
    check_single_line(
        input,
        MAX_ITEM_TITLE,
        "Give the item a title.",
        &format!("Item titles can be up to {MAX_ITEM_TITLE} characters."),
        "Item titles must stay on one line.",
    )
}

/// Checks an item comment's text and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the comment is empty, too long, or holds disallowed control characters.
pub fn check_comment_text(input: &str) -> Result<&str, ApiError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::invalid("Write a comment first."));
    }
    if trimmed.chars().count() > MAX_COMMENT_TEXT {
        return Err(ApiError::invalid(format!("Comments can be up to {MAX_COMMENT_TEXT} characters.")));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err(ApiError::invalid("Comments cannot contain control characters."));
    }
    Ok(trimmed)
}

/// Checks a `link` field's URL and returns it trimmed. Only `http://` and `https://` links with a
/// host are accepted. Never repeats the link in errors.
///
/// # Errors
///
/// Returns [`ApiError`] when the link is empty, too long, malformed, or uses another scheme.
pub fn check_url(input: &str) -> Result<&str, ApiError> {
    let link = input.trim();
    if link.is_empty() {
        return Err(ApiError::invalid("Enter a web link."));
    }
    if link.chars().count() > MAX_URL_VALUE {
        return Err(ApiError::invalid(format!("Links can be up to {MAX_URL_VALUE} characters.")));
    }
    if link.chars().any(char::is_control) {
        return Err(ApiError::invalid("That isn't a valid web link."));
    }
    let parsed = Url::parse(link).map_err(|_| ApiError::invalid("That isn't a valid web link."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::invalid("Links must start with http:// or https://."));
    }
    let Some((scheme, rest)) = link.split_once("://") else {
        return Err(ApiError::invalid("Links must start with http:// or https://."));
    };
    if !scheme.eq_ignore_ascii_case(parsed.scheme()) {
        return Err(ApiError::invalid("Links must start with http:// or https://."));
    }
    if rest.starts_with(['/', '\\']) || parsed.host_str().is_none_or(str::is_empty) {
        return Err(ApiError::invalid("That isn't a valid web link."));
    }
    Ok(link)
}

/// Checks an optional display label on a `link` field. Empty input returns `Ok(None)`.
///
/// # Errors
///
/// Returns [`ApiError`] when the label is too long or holds control characters.
pub fn check_link_label(input: &str) -> Result<Option<&str>, ApiError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_LINK_LABEL {
        return Err(ApiError::invalid(format!("Link labels can be up to {MAX_LINK_LABEL} characters.")));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ApiError::invalid("Link labels must stay on one line."));
    }
    Ok(Some(trimmed))
}

/// Validates and normalizes one [`FieldValue`] against the schema of `field` (without database
/// lookups for members or files).
///
/// Returns `Ok(None)` when the normalized value is empty (for example an empty `person` or
/// `multi_choice` vector, or an empty text string), signalling that the cell should be cleared.
///
/// # Errors
///
/// Returns [`ApiError`] when the value's type does not match `field.kind`, exceeds a length or
/// cardinality limit, uses a non-finite number, holds an invalid URL, or references an option not
/// present on `field`.
pub fn normalize_field_value(field: &Field, value: FieldValue) -> Result<Option<FieldValue>, ApiError> {
    if value.kind() != field.kind {
        return Err(ApiError::invalid("That value doesn't match the field's type."));
    }
    match value {
        FieldValue::Text(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_TEXT_VALUE {
                return Err(ApiError::invalid(format!("Text values can be up to {MAX_TEXT_VALUE} characters.")));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(ApiError::invalid("Text field values must stay on one line."));
            }
            Ok(Some(FieldValue::Text(trimmed.to_owned())))
        }
        FieldValue::LongText(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_LONG_TEXT_VALUE {
                return Err(ApiError::invalid(format!("Long text values can be up to {MAX_LONG_TEXT_VALUE} characters.")));
            }
            if trimmed.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                return Err(ApiError::invalid("Long text values cannot contain control characters."));
            }
            Ok(Some(FieldValue::LongText(trimmed.to_owned())))
        }
        FieldValue::Number(num) => {
            if !num.is_finite() {
                return Err(ApiError::invalid("Enter a finite number."));
            }
            // Normalise `-0.0` to `0.0` so equality and sorting behave consistently.
            let clean = if num == 0.0 { 0.0 } else { num };
            Ok(Some(FieldValue::Number(clean)))
        }
        FieldValue::Checkbox(checked) => Ok(Some(FieldValue::Checkbox(checked))),
        FieldValue::Date(date) => Ok(Some(FieldValue::Date(date))),
        FieldValue::Person(members) => {
            let mut seen = HashSet::with_capacity(members.len());
            let unique: Vec<MemberId> = members.into_iter().filter(|m| seen.insert(*m)).collect();
            if unique.is_empty() {
                return Ok(None);
            }
            if !field.allow_multiple && unique.len() > 1 {
                return Err(ApiError::invalid("This person field only allows one person."));
            }
            if unique.len() > MAX_PEOPLE_PER_VALUE {
                return Err(ApiError::invalid(format!("A person field can hold up to {MAX_PEOPLE_PER_VALUE} people.")));
            }
            Ok(Some(FieldValue::Person(unique)))
        }
        FieldValue::SingleChoice(option_id) => {
            if !field.options.iter().any(|opt| opt.id == option_id) {
                return Err(ApiError::invalid("That option doesn't belong to this field."));
            }
            Ok(Some(FieldValue::SingleChoice(option_id)))
        }
        FieldValue::MultiChoice(options) => {
            let mut seen = HashSet::with_capacity(options.len());
            let unique: Vec<OptionId> = options.into_iter().filter(|o| seen.insert(*o)).collect();
            if unique.is_empty() {
                return Ok(None);
            }
            if unique.len() > MAX_CHOICES_PER_VALUE {
                return Err(ApiError::invalid(format!("You can pick up to {MAX_CHOICES_PER_VALUE} options.")));
            }
            let valid: HashSet<OptionId> = field.options.iter().map(|opt| opt.id).collect();
            if unique.iter().any(|id| !valid.contains(id)) {
                return Err(ApiError::invalid("One of those options doesn't belong to this field."));
            }
            Ok(Some(FieldValue::MultiChoice(unique)))
        }
        FieldValue::Link(link) => {
            let url = check_url(&link.url)?.to_owned();
            let label = link.label.as_deref().map(check_link_label).transpose()?.flatten().map(str::to_owned);
            Ok(Some(FieldValue::Link(LinkValue { url, label })))
        }
        FieldValue::File(file_id) => Ok(Some(FieldValue::File(file_id))),
    }
}

// ---------------------------------------------------------------------------
// Fractional indexing for item ordering without renumbering siblings
// ---------------------------------------------------------------------------

/// Ordered 62-character ASCII alphabet (`0..=9`, `A..=Z`, `a..=z`) matching Postgres `COLLATE "C"`.
const RANK_ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Base of the fractional-index digit system.
const RANK_BASE: usize = 62;
/// Highest digit index (`'z'`).
const RANK_MAX_DIGIT: usize = RANK_BASE - 1;
/// Midpoint digit index (`'V'`), used for the first item in an empty group.
const RANK_MID_DIGIT: usize = RANK_BASE / 2;

/// Maps an ASCII byte in [`RANK_ALPHABET`] to its digit index `0..62`.
fn rank_digit(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some((byte - b'0') as usize),
        b'A'..=b'Z' => Some((byte - b'A') as usize + 10),
        b'a'..=b'z' => Some((byte - b'a') as usize + 36),
        _ => None,
    }
}

/// Returns whether `key` is a valid non-empty fractional-index rank that does not end in `'0'`.
#[must_use]
pub fn is_valid_rank(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty() && bytes.last() != Some(&b'0') && bytes.iter().all(|&b| rank_digit(b).is_some())
}

/// Computes an ASCII fractional-index rank strictly between `before` and `after` (`before < rank < after`).
///
/// Every returned string uses only ASCII alphanumeric bytes (`0..=9`, `A..=Z`, `a..=z`) and never ends with `'0'`, so ASCII
/// lexicographic order (`COLLATE "C"` in Postgres and `str::cmp` in Rust) matches the exact order
/// of base-62 fractions in `(0, 1)`. Moving one item updates only that row without renumbering
/// any sibling.
///
/// Returns `None` when either bound is invalid or `before >= after`.
#[must_use]
pub fn rank_between(before: Option<&str>, after: Option<&str>) -> Option<String> {
    if let Some(a) = before
        && !is_valid_rank(a)
    {
        return None;
    }
    if let Some(b) = after
        && !is_valid_rank(b)
    {
        return None;
    }
    match (before, after) {
        (None, None) => Some(char::from(RANK_ALPHABET[RANK_MID_DIGIT]).to_string()),
        (Some(a), None) => {
            // Appending at the end steps forward by one digit at the first non-'z' position so
            // sequential appends grow by only one character every 61 items.
            let bytes = a.as_bytes();
            let mut out = Vec::with_capacity(bytes.len() + 1);
            let mut idx = 0;
            loop {
                let d = bytes.get(idx).and_then(|&b| rank_digit(b)).unwrap_or(0);
                if d < RANK_MAX_DIGIT {
                    out.push(RANK_ALPHABET[d + 1]);
                    break;
                }
                out.push(RANK_ALPHABET[RANK_MAX_DIGIT]);
                idx += 1;
            }
            String::from_utf8(out).ok()
        }
        (None, Some(b)) => {
            // Prepending before the first item steps downward by one digit at the first non-'0'
            // position so sequential prepends also stay compact.
            let bytes = b.as_bytes();
            let mut out = Vec::with_capacity(bytes.len() + 2);
            let mut idx = 0;
            loop {
                let d = bytes.get(idx).and_then(|&b| rank_digit(b)).unwrap_or(0);
                if d > 1 {
                    out.push(RANK_ALPHABET[d - 1]);
                    break;
                }
                if d == 1 {
                    out.push(RANK_ALPHABET[0]);
                    out.push(RANK_ALPHABET[RANK_MAX_DIGIT]);
                    break;
                }
                out.push(RANK_ALPHABET[0]);
                idx += 1;
            }
            String::from_utf8(out).ok()
        }
        (Some(a), Some(b)) => {
            if a >= b {
                return None;
            }
            let ab = a.as_bytes();
            let bb = b.as_bytes();
            let mut out = Vec::with_capacity(ab.len().max(bb.len()) + 2);
            let mut idx = 0;
            loop {
                let da = ab.get(idx).and_then(|&ch| rank_digit(ch)).unwrap_or(0);
                let db = bb.get(idx).and_then(|&ch| rank_digit(ch)).unwrap_or(0);
                if da == db {
                    out.push(RANK_ALPHABET[da]);
                    idx += 1;
                    continue;
                }
                if db - da > 1 {
                    out.push(RANK_ALPHABET[(da + db) / 2]);
                    break;
                }
                // Adjacent digits (`db == da + 1`): emit `da`, then pick a suffix strictly greater
                // than the remainder of `a`; any such suffix is automatically `< b`.
                out.push(RANK_ALPHABET[da]);
                let mut tail = idx + 1;
                loop {
                    let dt = ab.get(tail).and_then(|&ch| rank_digit(ch)).unwrap_or(0);
                    if dt < RANK_MAX_DIGIT {
                        out.push(RANK_ALPHABET[(dt + RANK_BASE) / 2]);
                        break;
                    }
                    out.push(RANK_ALPHABET[RANK_MAX_DIGIT]);
                    tail += 1;
                }
                break;
            }
            String::from_utf8(out).ok()
        }
    }
}

/// Generates `count` evenly spaced fresh fractional-index keys in strictly ascending ASCII order,
/// used only in the rare fallback when one key exceeds [`MAX_RANK_LEN`].
#[must_use]
pub fn even_ranks(count: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(count);
    let mut prev: Option<String> = None;
    for _ in 0..count {
        let next = rank_between(prev.as_deref(), None).unwrap_or_else(|| "V".into());
        prev = Some(next.clone());
        out.push(next);
    }
    out
}

// ---------------------------------------------------------------------------
// API methods (all workspace-scoped and closed to bots by default)
// ---------------------------------------------------------------------------

/// Lists the built-in starter templates available when creating a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListTemplates {}
method!(ListTemplates, "lists.listTemplates" => ListTemplatesOutput);

/// Built-in templates returned by `lists.listTemplates`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTemplatesOutput {
    /// Starter templates in display order.
    pub templates: Vec<ListTemplate>,
}

/// Creates a new standalone or channel-owned list, optionally seeded from a built-in template.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Display name. When empty and `template` is set, the template's default name is used.
    #[serde(default)]
    pub name: String,
    /// Optional emoji short name without colons.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Optional description. When empty and `template` is set, the template's description is used.
    #[serde(default)]
    pub description: String,
    /// Channel to attach the list to, or `None` for a private standalone list.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Optional built-in starter template supplying initial fields and views.
    #[serde(default)]
    pub template: Option<ListTemplateKind>,
}
method!(Create, "lists.create" => ListDetail);

/// Fetches one list's metadata, caller access level, fields and saved views.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Get {
    /// The list to load.
    pub list: ListId,
}
method!(Get, "lists.get" => ListDetail);

/// Lists one page of work-tracking lists visible to the caller, newest first.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Optional channel filter. When set, returns only lists owned by or shared with that channel.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Whether to include archived lists. Defaults to `false`.
    #[serde(default)]
    pub include_archived: bool,
    /// Opaque cursor from the previous page's [`ListOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum lists to return, clamped to `1..=MAX_LIST_PAGE`.
    #[serde(default = "default_list_page")]
    pub limit: u32,
}
method!(List, "lists.list" => ListOutput);

/// One page of lists visible to the caller.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Lists matching the query, newest first.
    pub lists: Vec<ListSummary>,
    /// Pass as [`List::after`] for the next page. `None` at the end.
    pub next: Option<String>,
    /// Workspace event log position reflected by this snapshot.
    pub seq: EventSeq,
}

/// Updates a list's name, emoji or description. `None` leaves a field unchanged.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The list to change.
    pub list: ListId,
    /// New list name, up to [`MAX_LIST_NAME`] characters.
    #[serde(default)]
    pub name: Option<String>,
    /// New emoji short name; empty string clears it.
    #[serde(default)]
    pub emoji: Option<String>,
    /// New description, up to [`MAX_LIST_DESCRIPTION`] characters.
    #[serde(default)]
    pub description: Option<String>,
}
method!(Update, "lists.update" => WorkList);

/// Archives a list, making it read-only until unarchived.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Archive {
    /// The list to archive.
    pub list: ListId,
}
method!(Archive, "lists.archive" => WorkList);

/// Reopens an archived list for editing.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unarchive {
    /// The list to unarchive.
    pub list: ListId,
}
method!(Unarchive, "lists.unarchive" => WorkList);

/// Permanently deletes a list and all of its fields, views, items and comments.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The list to delete.
    pub list: ListId,
}
method!(Delete, "lists.delete" => Empty);

/// Duplicates a readable list's fields, options, views and optionally its items into a new list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Duplicate {
    /// Source list to copy from.
    pub list: ListId,
    /// Optional name for the new list; defaults to `"Copy of <source name>"`.
    #[serde(default)]
    pub name: Option<String>,
    /// Destination channel for the copy, or `None` for a private standalone copy.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Whether to copy items, subitems and their field values into the duplicate.
    #[serde(default)]
    pub include_items: bool,
}
method!(Duplicate, "lists.duplicate" => ListDetail);

/// Shares a standalone list with a workspace member or channel, or updates an existing share.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Share {
    /// Standalone list to share.
    pub list: ListId,
    /// Person or channel to grant access to.
    pub target: ShareTarget,
    /// View or edit access level.
    pub access: ShareAccess,
}
method!(Share, "lists.share" => ListShare);

/// Removes a member or channel share from a standalone list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unshare {
    /// Standalone list to unshare.
    pub list: ListId,
    /// Person or channel whose share should be removed.
    pub target: ShareTarget,
}
method!(Unshare, "lists.unshare" => Empty);

/// Lists every share currently configured on a standalone list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListShares {
    /// Standalone list to inspect.
    pub list: ListId,
}
method!(ListShares, "lists.listShares" => ListSharesOutput);

/// All shares configured on a standalone list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSharesOutput {
    /// Shares ordered by creation time.
    pub shares: Vec<ListShare>,
}

/// Adds a new typed field to a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddField {
    /// The list to add the field to.
    pub list: ListId,
    /// Column name, up to [`MAX_FIELD_NAME`] characters.
    pub name: String,
    /// Immutable field type.
    pub kind: FieldKind,
    /// For [`FieldKind::Person`], whether multiple people can be assigned. Must be `false` otherwise.
    #[serde(default)]
    pub allow_multiple: bool,
    /// Initial choices for [`FieldKind::SingleChoice`] or [`FieldKind::MultiChoice`]; must be empty otherwise.
    #[serde(default)]
    pub options: Vec<NewOption>,
}
method!(AddField, "lists.addField" => Field);

/// Renames an existing field on a list. A field's type never changes.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateField {
    /// The list owning the field.
    pub list: ListId,
    /// The field to rename.
    pub field: FieldId,
    /// New display name, up to [`MAX_FIELD_NAME`] characters.
    pub name: String,
}
method!(UpdateField, "lists.updateField" => Field);

/// Reorders every field on a list. `order` must contain every [`FieldId`] on the list exactly once.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReorderFields {
    /// The list whose fields are reordered.
    pub list: ListId,
    /// Complete permutation of all field IDs on the list.
    pub order: Vec<FieldId>,
}
method!(ReorderFields, "lists.reorderFields" => Vec<Field>);

/// Deletes a field, clearing its values from all items and stripping it from saved views.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteField {
    /// The list owning the field.
    pub list: ListId,
    /// The field to remove.
    pub field: FieldId,
}
method!(DeleteField, "lists.deleteField" => Empty);

/// Adds one choice option to a `single_choice` or `multi_choice` field.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddOption {
    /// The list owning the field.
    pub list: ListId,
    /// The choice field to append an option to.
    pub field: FieldId,
    /// Option label, up to [`MAX_OPTION_NAME`] characters.
    pub name: String,
    /// Named badge colour.
    #[serde(default)]
    pub color: OptionColor,
}
method!(AddOption, "lists.addOption" => ChoiceOption);

/// Renames or recolours one choice option without altering item values.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateOption {
    /// The list owning the field.
    pub list: ListId,
    /// The choice field owning the option.
    pub field: FieldId,
    /// The option to change.
    pub option: OptionId,
    /// Optional new name.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional new colour.
    #[serde(default)]
    pub color: Option<OptionColor>,
}
method!(UpdateOption, "lists.updateOption" => ChoiceOption);

/// Reorders every option of a choice field. `order` must contain every [`OptionId`] exactly once.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReorderOptions {
    /// The list owning the field.
    pub list: ListId,
    /// The choice field whose options are reordered.
    pub field: FieldId,
    /// Complete permutation of all option IDs on the field.
    pub order: Vec<OptionId>,
}
method!(ReorderOptions, "lists.reorderOptions" => Vec<ChoiceOption>);

/// Deletes a choice option, safely clearing or trimming item values and saved view filters.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteOption {
    /// The list owning the field.
    pub list: ListId,
    /// The choice field owning the option.
    pub field: FieldId,
    /// The option to remove.
    pub option: OptionId,
}
method!(DeleteOption, "lists.deleteOption" => Empty);

/// Creates a saved table or board view on a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateView {
    /// The list to add the view to.
    pub list: ListId,
    /// View tab name, up to [`MAX_VIEW_NAME`] characters.
    pub name: String,
    /// Table or board layout.
    #[serde(default)]
    pub kind: ViewKind,
    /// Required for [`ViewKind::Board`] (must be a `single_choice` or `person` field); forbidden for [`ViewKind::Table`].
    #[serde(default)]
    pub group_by: Option<FieldId>,
    /// Optional filter clauses, up to [`MAX_VIEW_FILTERS`].
    #[serde(default)]
    pub filters: Vec<ItemFilter>,
    /// Optional sort order.
    #[serde(default)]
    pub sort: Option<ItemSort>,
    /// Ordered field IDs visible in this view.
    #[serde(default)]
    pub visible_fields: Vec<FieldId>,
}
method!(CreateView, "lists.createView" => ListView);

/// Updates an existing saved view on a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateView {
    /// The list owning the view.
    pub list: ListId,
    /// The view to update.
    pub view: ListViewId,
    /// Optional new name.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional new layout kind.
    #[serde(default)]
    pub kind: Option<ViewKind>,
    /// Change to the board grouping field.
    #[serde(default)]
    pub group_by: OptionalChange<FieldId>,
    /// Optional replacement filter list.
    #[serde(default)]
    pub filters: Option<Vec<ItemFilter>>,
    /// Change to the sort order.
    #[serde(default)]
    pub sort: OptionalChange<ItemSort>,
    /// Optional replacement visible-field list.
    #[serde(default)]
    pub visible_fields: Option<Vec<FieldId>>,
}
method!(UpdateView, "lists.updateView" => ListView);

/// Deletes a saved view from a list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteView {
    /// The list owning the view.
    pub list: ListId,
    /// The view to delete.
    pub view: ListViewId,
}
method!(DeleteView, "lists.deleteView" => Empty);

/// Creates a new item or subitem (one level deep) with optional initial field values and placement.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateItem {
    /// The list to add the item to.
    pub list: ListId,
    /// Optional top-level parent item ID when creating a subitem.
    #[serde(default)]
    pub parent: Option<ListItemId>,
    /// Item title, up to [`MAX_ITEM_TITLE`] characters.
    pub title: String,
    /// Initial typed values keyed by [`FieldId`].
    #[serde(default)]
    pub values: BTreeMap<FieldId, FieldValue>,
    /// Optional sibling to insert immediately after.
    #[serde(default)]
    pub after: Option<ListItemId>,
    /// Optional sibling to insert immediately before.
    #[serde(default)]
    pub before: Option<ListItemId>,
}
method!(CreateItem, "lists.createItem" => ListItem);

/// Fetches one item with its field values and counts.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetItem {
    /// The list owning the item.
    pub list: ListId,
    /// The item to fetch.
    pub item: ListItemId,
}
method!(GetItem, "lists.getItem" => ListItem);

/// Partially updates an item's title, completion state and/or a subset of its typed field values.
///
/// Only fields present in [`Self::values`] are written (`Some(v)` sets the cell, `None` clears
/// it), so two people editing different fields of the same item both win while edits to the same
/// field take the last write.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateItem {
    /// The list owning the item.
    pub list: ListId,
    /// The item to update.
    pub item: ListItemId,
    /// Optional new title.
    #[serde(default)]
    pub title: Option<String>,
    /// Optional new completion state (`true` completes, `false` reopens).
    #[serde(default)]
    pub completed: Option<bool>,
    /// Partial map of field changes: absent fields stay untouched, `None` clears the cell.
    #[serde(default)]
    pub values: BTreeMap<FieldId, Option<FieldValue>>,
}
method!(UpdateItem, "lists.updateItem" => ListItem);

/// Moves an item to a new position (and optionally a new parent group) without renumbering siblings.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MoveItem {
    /// The list owning the item.
    pub list: ListId,
    /// The item to move.
    pub item: ListItemId,
    /// Whether to keep the item's parent, promote to top level, or nest under a top-level item.
    #[serde(default)]
    pub parent: ParentChange,
    /// Place immediately after this sibling in the target group.
    #[serde(default)]
    pub after: Option<ListItemId>,
    /// Place immediately before this sibling in the target group.
    #[serde(default)]
    pub before: Option<ListItemId>,
}
method!(MoveItem, "lists.moveItem" => ListItem);

/// Deletes an item and any of its subitems and comments.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteItem {
    /// The list owning the item.
    pub list: ListId,
    /// The item to delete.
    pub item: ListItemId,
}
method!(DeleteItem, "lists.deleteItem" => Empty);

/// Lists one keyset-paged slice of items in a list with server-side filtering and sorting.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListItems {
    /// The list to query.
    pub list: ListId,
    /// Optional parent item ID to list its subitems instead of top-level items.
    #[serde(default)]
    pub parent: Option<ListItemId>,
    /// Optional saved view whose filters, sort and board grouping apply by default.
    #[serde(default)]
    pub view: Option<ListViewId>,
    /// Additional or override filter clauses (when `Some`, overrides the view's filters).
    #[serde(default)]
    pub filters: Option<Vec<ItemFilter>>,
    /// Optional sort override (when `Some`, overrides the view's sort).
    #[serde(default)]
    pub sort: Option<ItemSort>,
    /// Optional board-column filter when paging a single column of a board view.
    #[serde(default)]
    pub group: Option<GroupFilter>,
    /// Opaque keyset cursor from the previous page's [`ListItemsOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum items to return, clamped to `1..=MAX_ITEM_PAGE`.
    #[serde(default = "default_item_page")]
    pub limit: u32,
}
method!(ListItems, "lists.listItems" => ListItemsOutput);

/// One page of filtered, sorted list items.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListItemsOutput {
    /// Items in the requested sort order.
    pub items: Vec<ListItem>,
    /// Pass as [`ListItems::after`] for the next page. `None` at the end.
    pub next: Option<String>,
    /// Workspace event log position reflected by this snapshot.
    pub seq: EventSeq,
}

/// Adds a comment to an item's discussion thread.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddComment {
    /// The list owning the item.
    pub list: ListId,
    /// The item to comment on.
    pub item: ListItemId,
    /// Comment text, up to [`MAX_COMMENT_TEXT`] characters.
    pub text: String,
}
method!(AddComment, "lists.addComment" => ListComment);

/// Edits the text of one of the caller's own item comments.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditComment {
    /// The list owning the item.
    pub list: ListId,
    /// The item owning the comment.
    pub item: ListItemId,
    /// The comment to edit.
    pub comment: ListCommentId,
    /// Updated comment text, up to [`MAX_COMMENT_TEXT`] characters.
    pub text: String,
}
method!(EditComment, "lists.editComment" => ListComment);

/// Deletes a comment from an item's discussion thread.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteComment {
    /// The list owning the item.
    pub list: ListId,
    /// The item owning the comment.
    pub item: ListItemId,
    /// The comment to delete.
    pub comment: ListCommentId,
}
method!(DeleteComment, "lists.deleteComment" => Empty);

/// Lists one keyset-paged slice of comments on an item, oldest first.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListComments {
    /// The list owning the item.
    pub list: ListId,
    /// The item whose comments to fetch.
    pub item: ListItemId,
    /// Opaque keyset cursor from the previous page's [`ListCommentsOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum comments to return, clamped to `1..=MAX_COMMENT_PAGE`.
    #[serde(default = "default_comment_page")]
    pub limit: u32,
}
method!(ListComments, "lists.listComments" => ListCommentsOutput);

/// One page of comments on an item.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListCommentsOutput {
    /// Comments ordered by creation sequence, oldest first.
    pub comments: Vec<ListComment>,
    /// Pass as [`ListComments::after`] for the next page. `None` at the end.
    pub next: Option<String>,
    /// Workspace event log position reflected by this snapshot.
    pub seq: EventSeq,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms fractional-index ranks stay strictly ordered across appends, prepends and many
    /// repeated midpoint insertions between the same two neighbors.
    #[test]
    fn rank_between_preserves_order_across_many_moves() {
        // Sequential appends stay strictly increasing and compact.
        let mut appended = Vec::new();
        for _ in 0..150 {
            let next = rank_between(appended.last().map(String::as_str), None).unwrap();
            assert!(is_valid_rank(&next), "invalid rank {next}");
            if let Some(prev) = appended.last() {
                assert!(prev < &next, "{prev} must be < {next}");
            }
            appended.push(next);
        }
        assert!(appended.last().unwrap().len() <= 5, "appends grew too fast: {}", appended.last().unwrap());

        // Sequential prepends stay strictly decreasing and compact.
        let mut prepended = Vec::new();
        for _ in 0..150 {
            let next = rank_between(None, prepended.last().map(String::as_str)).unwrap();
            assert!(is_valid_rank(&next), "invalid rank {next}");
            if let Some(prev) = prepended.last() {
                assert!(&next < prev, "{next} must be < {prev}");
            }
            prepended.push(next);
        }
        assert!(prepended.last().unwrap().len() <= 6, "prepends grew too fast: {}", prepended.last().unwrap());

        // Repeated midpoint insertions between the same tight gap always fit strictly in between.
        let mut lo = "1".to_owned();
        let hi = "2".to_owned();
        for i in 0..200 {
            let mid = rank_between(Some(&lo), Some(&hi)).unwrap();
            assert!(is_valid_rank(&mid), "step {i}: invalid rank {mid}");
            assert!(lo < mid && mid < hi, "step {i}: expected {lo} < {mid} < {hi}");
            lo = mid;
        }

        // Alternating left/right tightenings on the same gap also stay strictly ordered.
        let mut left = "A".to_owned();
        let mut right = "B".to_owned();
        for i in 0..120 {
            let mid = rank_between(Some(&left), Some(&right)).unwrap();
            assert!(left < mid && mid < right, "step {i}: expected {left} < {mid} < {right}");
            if i % 2 == 0 {
                left = mid;
            } else {
                right = mid;
            }
        }

        // Equal or reversed bounds are rejected.
        assert!(rank_between(Some("V"), Some("V")).is_none());
        assert!(rank_between(Some("W"), Some("V")).is_none());
        assert!(rank_between(Some("V0"), None).is_none());
    }

    /// Confirms validation helpers reject malformed values without echoing user input in errors.
    #[test]
    fn validators_reject_bad_input_without_echoing_it() {
        assert_eq!(check_list_name("  Sprint 12  ").unwrap(), "Sprint 12");
        assert_eq!(check_emoji("  rocket  ").unwrap(), Some("rocket"));
        assert_eq!(check_emoji("   ").unwrap(), None);
        assert_eq!(check_url("https://example.com/item/1").unwrap(), "https://example.com/item/1");

        let secret = "top-secret-value-123";
        let too_long = format!("{secret}{}", "a".repeat(MAX_LIST_NAME));
        assert!(!check_list_name(&too_long).unwrap_err().message.contains(secret));
        let bad_url = format!("javascript:{secret}");
        assert!(!check_url(&bad_url).unwrap_err().message.contains(secret));
        let multiline = format!("{secret}\nline2");
        assert!(!check_item_title(&multiline).unwrap_err().message.contains(secret));
    }

    /// Confirms built-in templates define valid board grouping indices and unique option sets.
    #[test]
    fn builtin_templates_have_valid_schemas() {
        let templates = builtin_templates();
        assert_eq!(templates.len(), 3);
        for tpl in templates {
            assert!(check_list_name(&tpl.name).is_ok());
            assert!(check_emoji(&tpl.emoji).unwrap().is_some());
            assert!(check_list_description(&tpl.description).is_ok());
            assert!(!tpl.fields.is_empty());
            for view in &tpl.views {
                assert!(check_view_name(&view.name).is_ok());
                if view.kind == ViewKind::Board {
                    let idx = view.group_by_field_index.expect("board template view must group by a field");
                    let field = &tpl.fields[idx];
                    assert!(matches!(field.kind, FieldKind::SingleChoice | FieldKind::Person));
                } else {
                    assert!(view.group_by_field_index.is_none());
                }
            }
        }
    }

    /// Confirms field value normalization enforces type, limits, deduplication and choice membership.
    #[test]
    fn normalize_field_value_checks_all_kinds() {
        let opt_a = OptionId::new();
        let opt_b = OptionId::new();
        let opt_other = OptionId::new();
        let choice_field = Field {
            id: FieldId::new(),
            list: ListId::new(),
            name: "Status".into(),
            kind: FieldKind::SingleChoice,
            allow_multiple: false,
            position: 0,
            options: vec![
                ChoiceOption { id: opt_a, name: "Open".into(), color: OptionColor::Blue, position: 0 },
                ChoiceOption { id: opt_b, name: "Done".into(), color: OptionColor::Green, position: 1 },
            ],
        };
        assert_eq!(normalize_field_value(&choice_field, FieldValue::SingleChoice(opt_a)).unwrap(), Some(FieldValue::SingleChoice(opt_a)));
        assert!(normalize_field_value(&choice_field, FieldValue::SingleChoice(opt_other)).is_err());
        assert!(normalize_field_value(&choice_field, FieldValue::Text("wrong".into())).is_err());

        let number_field = Field { kind: FieldKind::Number, options: Vec::new(), ..choice_field.clone() };
        assert_eq!(normalize_field_value(&number_field, FieldValue::Number(-0.0)).unwrap(), Some(FieldValue::Number(0.0)));
        assert!(normalize_field_value(&number_field, FieldValue::Number(f64::NAN)).is_err());
        assert!(normalize_field_value(&number_field, FieldValue::Number(f64::INFINITY)).is_err());

        let single_person = Field { kind: FieldKind::Person, allow_multiple: false, options: Vec::new(), ..choice_field };
        let m1 = MemberId::new();
        let m2 = MemberId::new();
        assert_eq!(normalize_field_value(&single_person, FieldValue::Person(vec![m1, m1])).unwrap(), Some(FieldValue::Person(vec![m1])));
        assert!(normalize_field_value(&single_person, FieldValue::Person(vec![m1, m2])).is_err());
        assert_eq!(normalize_field_value(&single_person, FieldValue::Person(vec![])).unwrap(), None);
    }
}
