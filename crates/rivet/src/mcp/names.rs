//! Lets an agent name a conversation, a person or a group, where an action takes an ID.
//!
//! People say "#general", not an ID. The schema of each action says which fields hold which ID, so a
//! new action takes names without a line here.

use schemars::Schema;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{absent, missing, visible};
use crate::actions::{ActionError, ActionErrorCode};
use crate::app::App;

/// What an ID stands for.
#[derive(Clone, Copy)]
enum Kind {
    /// A channel that the person is in.
    Channel,
    /// A member of the open workspace.
    Member,
    /// A group of members.
    Group,
}

/// The name of each ID type in a schema, and what agents read about it.
const KINDS: [(&str, Kind, &str); 3] = [
    ("ChannelId", Kind::Channel, "The ID of a conversation, or the name of a channel that the person is in, such as \"#general\"."),
    ("MemberId", Kind::Member, "The ID of a member, or a name that only one member has, such as \"@Ada Lovelace\"."),
    ("GroupId", Kind::Group, "The ID of a group, or its handle, such as \"@design\"."),
];

/// Tells agents in the input schema of an action where a name can stand for an ID.
pub(super) fn schemas(input: &mut Schema) {
    let Some(types) = input.get_mut("$defs").and_then(Value::as_object_mut) else { return };
    for (name, _, description) in KINDS {
        if let Some(definition) = types.get_mut(name) {
            // The format "uuid" would let a client refuse a name before it sends the call.
            *definition = json!({"type":"string", "description":description});
        }
    }
}

/// Puts the ID in place of each name in `arguments`. `schema` is the input schema of the action.
///
/// # Errors
/// Returns an error for a name that nothing has, and for one that fits more than one item. A hidden
/// conversation counts as absent in both cases.
pub(super) fn resolve(app: &App, schema: &Value, arguments: &mut Value) -> Result<(), ActionError> {
    replace(app, schema, schema, arguments)
}

/// Walks `value` next to the part of the schema that describes it. `root` holds the shared types.
///
/// # Errors
/// See [`resolve`].
fn replace(app: &App, root: &Value, schema: &Value, value: &mut Value) -> Result<(), ActionError> {
    if let Some(name) = schema["$ref"].as_str().and_then(|path| path.strip_prefix("#/$defs/")) {
        if let Some((_, kind, _)) = KINDS.iter().find(|(known, ..)| *known == name) {
            if let Value::String(text) = value
                && Uuid::parse_str(text).is_err()
            {
                *text = kind.find(app, text)?.to_string();
            }
            return Ok(());
        }
        replace(app, root, &root["$defs"][name], value)?;
    }
    // An optional field is "this type or null". An enum is one of several objects.
    for options in ["anyOf", "oneOf", "allOf"] {
        for option in schema[options].as_array().into_iter().flatten() {
            if fits(option, value) {
                replace(app, root, option, value)?;
            }
        }
    }
    match value {
        Value::Object(fields) => fields.iter_mut().try_for_each(|(key, value)| {
            // A map, such as the cells of a list item, describes all its values in one place.
            let schema = schema["properties"].get(key).unwrap_or(&schema["additionalProperties"]);
            replace(app, root, schema, value)
        }),
        Value::Array(items) => items.iter_mut().try_for_each(|item| replace(app, root, &schema["items"], item)),
        _ => Ok(()),
    }
}

/// Whether `value` can be this variant of an enum. A variant fixes the text of its tag, such as
/// `"kind": "channel"`, and the same field of another variant holds another type of ID.
fn fits(option: &Value, value: &Value) -> bool {
    let mut fields = option["properties"].as_object().into_iter().flatten();
    fields.all(|(key, schema)| schema.get("const").is_none_or(|tag| value.get(key) == Some(tag)))
}

impl Kind {
    /// Finds the only item with this name. Case and a `#` or `@` in front don't matter.
    ///
    /// # Errors
    /// Returns an error if no item has the name, or if several items have it.
    fn find(self, app: &App, name: &str) -> Result<Uuid, ActionError> {
        let home = app.home.as_ref().ok_or_else(missing)?;
        let workspace = Some(home.store.workspace().id);
        if !visible(app, workspace, None) {
            return Err(absent(app));
        }
        let sign = if matches!(self, Self::Channel) { '#' } else { '@' };
        let name = name.trim();
        let wanted = name.strip_prefix(sign).unwrap_or(name).to_lowercase();
        if wanted.is_empty() {
            return Err(missing());
        }
        let same = |text: &str| text.to_lowercase() == wanted;
        let mut found: Vec<Uuid> = match self {
            Self::Channel => home
                .store
                .channels()
                .map(|entry| &entry.channel)
                // Nobody may learn from an error that a hidden channel has this name too.
                .filter(|channel| same(&channel.name) && visible(app, workspace, Some(channel.id)))
                .map(|channel| channel.id.0)
                .collect(),
            Self::Member => home
                .store
                .members()
                .filter(|member| same(&member.display_name) || same(&member.full_name))
                .map(|member| member.id.0)
                .collect(),
            Self::Group => home.store.groups().filter(|group| same(&group.handle)).map(|group| group.id.0).collect(),
        };
        match (found.pop(), found.is_empty()) {
            (Some(id), true) => Ok(id),
            (Some(_), false) => Err(ActionError::new(
                ActionErrorCode::SeveralMatches,
                "More than one item has that name. Ask the person which one they mean, then use its ID.",
            )),
            (None, _) => Err(missing()),
        }
    }
}
