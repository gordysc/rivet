//! How the API is described: one type for each method.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::apps::BotScope;

/// One method of the API. The type implementing it is the request's body.
///
/// A client sends it as `POST /api/<NAME>` with a JSON body, and gets [`Method::Output`] or an
/// [`ApiError`](crate::ApiError) back as JSON.
pub trait Method: Serialize + DeserializeOwned + Send + 'static {
    /// The method's name, such as `channels.create`.
    const NAME: &'static str;
    /// Who may call it, which decides the headers it needs.
    const SCOPE: Scope = Scope::Workspace;
    /// The [`BotScope`] a bot token must hold to call this method, or `None` when bots are
    /// refused. Denied by default so new methods are never open to bots by accident.
    const BOT_SCOPE: Option<BotScope> = None;
    /// What the caller gets back.
    type Output: Serialize + DeserializeOwned + Send + 'static;
}

/// Whom a method is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Anyone, signed in or not.
    Public,
    /// A signed-in account: `Authorization: Bearer <token>`.
    Account,
    /// A member of the workspace named in the [`WORKSPACE_HEADER`], as well as signed in.
    Workspace,
}

/// The header that says which workspace a call is about.
pub const WORKSPACE_HEADER: &str = "rivet-workspace";

/// The output of a method with nothing to say.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// Implements [`Method`]: `method!(Create, "channels.create" => Channel)`, with a scope after the
/// name when it isn't [`Scope::Workspace`], or `bot: <BotScope>` when bot tokens with that scope
/// may call it.
///
/// Methods without `bot: <BotScope>` default to [`Method::BOT_SCOPE`] `= None` (denied to bots).
#[macro_export]
macro_rules! method {
    ($request:ty, $name:literal => $output:ty) => {
        impl $crate::Method for $request {
            const NAME: &'static str = $name;
            type Output = $output;
        }
    };
    ($request:ty, $name:literal, bot: $bot:ident => $output:ty) => {
        impl $crate::Method for $request {
            const NAME: &'static str = $name;
            const BOT_SCOPE: Option<$crate::apps::BotScope> = Some($crate::apps::BotScope::$bot);
            type Output = $output;
        }
    };
    ($request:ty, $name:literal, $scope:ident => $output:ty) => {
        impl $crate::Method for $request {
            const NAME: &'static str = $name;
            const SCOPE: $crate::method::Scope = $crate::method::Scope::$scope;
            type Output = $output;
        }
    };
}
