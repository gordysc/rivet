//! Whether people are here or away.

use serde::{Deserialize, Serialize};

use crate::{Empty, method};

/// Sets whether the caller appears away on every device, until turned back off.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Set {
    /// Appear away even while a device is open.
    pub away: bool,
}
method!(Set, "presence.set" => Empty);
