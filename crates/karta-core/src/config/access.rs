use serde::{Deserialize, Serialize};

/// Access control mode for the plugin
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    /// Blacklist mode - listed IDs are denied (default)
    #[default]
    Blacklist,
    /// Whitelist mode - only listed IDs are allowed
    Whitelist,
}

/// Who may use the bot.
///
/// A message is *listed* when its sender is in `users` or its group is in
/// `groups`. A blacklist refuses listed messages, a whitelist accepts nothing
/// else. So a whitelisted user is served in every group, and a whitelisted
/// group serves all of its members.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccessControlConfig {
    /// Whether access control is enabled
    #[serde(default)]
    pub enabled: bool,

    /// Mode: "blacklist" or "whitelist" (default: blacklist)
    #[serde(default)]
    pub mode: AccessMode,

    /// User IDs in the access list
    #[serde(default)]
    pub users: Vec<i64>,

    /// Group IDs in the access list
    #[serde(default)]
    pub groups: Vec<i64>,
}

impl AccessControlConfig {
    /// Whether to serve a message by `user`, sent in `group` or privately.
    pub fn allows(&self, user: i64, group: Option<i64>) -> bool {
        if !self.enabled {
            return true;
        }
        let listed =
            self.users.contains(&user) || group.is_some_and(|group| self.groups.contains(&group));
        match self.mode {
            AccessMode::Blacklist => !listed,
            AccessMode::Whitelist => listed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_and_groups_count_in_both_modes() {
        let mut access = AccessControlConfig {
            enabled: true,
            mode: AccessMode::Blacklist,
            users: vec![1],
            groups: vec![10],
        };
        // (user, group, listed)
        let cases = [
            (1, None, true),
            (1, Some(20), true),
            (2, Some(10), true),
            (2, None, false),
            (2, Some(20), false),
            // A user ID is not a group ID.
            (10, Some(1), false),
        ];
        for (user, group, listed) in cases {
            assert_eq!(access.allows(user, group), !listed, "{user} {group:?}");
        }
        access.mode = AccessMode::Whitelist;
        for (user, group, listed) in cases {
            assert_eq!(access.allows(user, group), listed, "{user} {group:?}");
        }
        access.enabled = false;
        assert!(access.allows(2, None));

        // Forgetting to fill the whitelist lets nobody in.
        let empty = AccessControlConfig {
            enabled: true,
            mode: AccessMode::Whitelist,
            ..AccessControlConfig::default()
        };
        assert!(!empty.allows(1, Some(10)));
    }
}
