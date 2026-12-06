//! Agent instructions embedded into every Claude session (`--append-system-prompt`).

use std::path::Path;

const GUIDE: &str = include_str!("../CLAUDE.md");
const DEV_MARKER: &str = "<!-- dev-only -->";

/// The agent-facing part of CLAUDE.md with `pipclaw --action` replaced by `"<exe>" --action`.
pub fn agent_prompt(exe: &Path) -> String {
    let agent_part = GUIDE.split(DEV_MARKER).next().unwrap_or(GUIDE);
    agent_part.replace("pipclaw --action", &format!("\"{}\" --action", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, SecurityConfig};

    #[test]
    fn strips_dev_section() {
        assert!(!agent_prompt(Path::new("x.exe")).contains("cargo test"));
    }

    #[test]
    fn substitutes_exe() {
        let exe = r"C:\작업\pipclaw.exe";
        let p = agent_prompt(Path::new(exe));
        assert!(p.contains(&format!("\"{exe}\" --action type")));
        assert!(!p.contains("
pipclaw --action"));
    }

    #[test]
    fn has_three_rules() {
        let p = agent_prompt(Path::new("x"));
        for k in ["--action", "stt", "safer way"] {
            assert!(p.contains(k));
        }
    }

    #[test]
    fn example_config_is_valid() {
        let c: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        c.validate().unwrap();
    }

    #[test]
    fn example_config_equals_defaults() {
        let text = include_str!("../config.example.toml");
        let raw: toml::Value = toml::from_str(text).unwrap();
        for k in ["block", "ask", "allow", "deny_message", "approval_timeout_secs"] {
            assert!(raw["security"].get(k).is_some(), "example must spell out security.{k}");
        }
        let c: Config = toml::from_str(text).unwrap();
        let d = SecurityConfig::default();
        assert_eq!(c.security.block, d.block);
        assert_eq!(c.security.ask, d.ask);
        assert_eq!(c.security.allow, d.allow);
        assert_eq!(c.security.deny_message, d.deny_message);
        assert_eq!(c.security.approval_timeout_secs, d.approval_timeout_secs);
        assert_eq!(c.ui.hotkey, Config::default().ui.hotkey);
        assert_eq!(c.stt.record_seconds, Config::default().stt.record_seconds);
    }
}
