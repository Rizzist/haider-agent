//! Shared identity and human-facing labels for computer-use presence.

use serde::{Deserialize, Serialize};

/// What is being controlled. Each surface owns its indicator and acknowledgements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceSurface {
    Screen,
    Phone,
    Browser,
}

impl PresenceSurface {
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Screen => "Haider is controlling this screen",
            Self::Phone => "Haider is controlling your phone",
            Self::Browser => "Haider is controlling this browser",
        }
    }

    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Phone => "phone",
            Self::Browser => "browser",
        }
    }
}
