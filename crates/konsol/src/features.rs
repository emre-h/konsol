//! Convenience features the user can switch off in Settings. All default on.

use serde::{Deserialize, Serialize};

macro_rules! features {
    ($($variant:ident $field:ident $label:literal $on:literal $off:literal,)*) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(default)]
        pub struct FeaturesConfig { $(pub $field: bool,)* }

        impl Default for FeaturesConfig {
            fn default() -> Self { Self { $($field: true,)* } }
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Feature { $($variant,)* }

        impl Feature {
            pub const ALL: &'static [Feature] = &[$(Feature::$variant,)*];

            pub fn label(self) -> &'static str {
                match self { $(Feature::$variant => $label,)* }
            }

            pub fn describe(self, on: bool) -> &'static str {
                match self { $(Feature::$variant => if on { $on } else { $off },)* }
            }
        }

        impl FeaturesConfig {
            pub fn get(&self, feature: Feature) -> bool {
                match feature { $(Feature::$variant => self.$field,)* }
            }

            pub fn toggle(&mut self, feature: Feature) -> bool {
                let value = match feature { $(Feature::$variant => &mut self.$field,)* };
                *value = !*value;
                *value
            }
        }
    };
}

features! {
    Notifications notifications "Notifications"
        "tell me when an agent waits and I am elsewhere"
        "only mark waiting agents inside Konsol",
    KeepAwake keep_awake "Keep awake"
        "no automatic sleep while agents work"
        "the computer may sleep while agents work",
    EnvFiles env_files "Copy .env files"
        "ignored .env files go into new worktrees"
        "new worktrees start without .env files",
    WorktreeSetup worktree_setup "Worktree setup"
        "run the project's saved setup command first"
        "never run setup commands",
    Checkpoints checkpoints "Turn checkpoints"
        "record files around each turn, so it can be undone"
        "turns cannot be undone",
    RestoreTabs restore_tabs "Restore tabs"
        "reopen tabs and agent sessions at start"
        "start with one empty shell",
    KeepTerminals keep_terminals "Keep terminals"
        "new terminals survive a crash or a closed window"
        "terminals end together with Konsol",
    FileManager file_manager "File manager"
        "projects have a Files list in the navigation"
        "projects have no Files list",
    ShellTools shell_tools "Tools in shells"
        "claude, opencode, codex and agy typed in a shell know Konsol"
        "only agents that Konsol starts know it",
    Schedules schedules "Schedules"
        "run scheduled tasks while Konsol is open"
        "scheduled tasks are paused",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_on_unless_switched_off() {
        let mut cfg: FeaturesConfig = toml::from_str("keep_awake = false").unwrap();
        for feature in Feature::ALL {
            assert_eq!(cfg.get(*feature), *feature != Feature::KeepAwake);
        }
        assert!(cfg.toggle(Feature::KeepAwake) && cfg.keep_awake);
    }
}
