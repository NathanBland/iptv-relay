//! HTTP values that all provider requests share.

use std::sync::OnceLock;

/// The environment variable that overrides the provider User-Agent.
pub const PROVIDER_USER_AGENT_ENV: &str = "IPTV_PROVIDER_USER_AGENT";

/// The User-Agent that provider requests send when no override is set.
///
/// Some Xtream panels refuse stream requests that do not look like a media
/// player. A request with no User-Agent can receive 401 Unauthorized.
pub const DEFAULT_PROVIDER_USER_AGENT: &str = "VLC/3.0.21 LibVLC/3.0.21";

/// Returns the User-Agent for provider requests.
///
/// The value comes from `IPTV_PROVIDER_USER_AGENT` when that variable has
/// visible ASCII text. Otherwise the value is [`DEFAULT_PROVIDER_USER_AGENT`].
/// The process reads the variable one time.
#[must_use]
pub fn provider_user_agent() -> &'static str {
    static VALUE: OnceLock<String> = OnceLock::new();
    VALUE.get_or_init(|| select_user_agent(std::env::var(PROVIDER_USER_AGENT_ENV).ok()))
}

fn select_user_agent(value: Option<String>) -> String {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte == b' ' || byte.is_ascii_graphic())
        })
        .unwrap_or_else(|| DEFAULT_PROVIDER_USER_AGENT.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_uses_default_without_valid_override() {
        assert_eq!(select_user_agent(None), DEFAULT_PROVIDER_USER_AGENT);
        assert_eq!(
            select_user_agent(Some("   ".into())),
            DEFAULT_PROVIDER_USER_AGENT
        );
        assert_eq!(
            select_user_agent(Some("bad\nvalue".into())),
            DEFAULT_PROVIDER_USER_AGENT
        );
        assert_eq!(select_user_agent(Some(" Kodi/21.0 ".into())), "Kodi/21.0");
    }
}
