//! Opt-in beta update channel.
//!
//! The checked-in updater endpoint is GitHub's "latest release" asset, which
//! never includes prereleases. With `[updates] channel = "beta"`, a standard
//! build checks the beta feed instead. That feed is republished on every
//! release tag, stable included, so a beta install keeps following betas and
//! is overtaken by the next stable release.
//!
//! Only a build whose configured endpoints are exactly the standard stable
//! feed can switch. Research builds (their own endpoint and signing key) and
//! secretless builds (no endpoints) keep their configuration whatever the
//! setting says, so they never see the beta feed.

use serde::{Deserialize, Serialize};
use tauri::Url;

/// The standard build's checked-in endpoint (`tauri.conf.json`).
pub const STABLE_ENDPOINT: &str =
    "https://github.com/ActivityWatch/activitywatch/releases/latest/download/latest.json";

/// Beta feed: the newest release of any kind, published from the bundle repo
/// like the research feed (`research-updates` branch).
pub const BETA_ENDPOINT: &str =
    "https://raw.githubusercontent.com/ActivityWatch/activitywatch/beta-updates/latest-beta.json";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// Stable releases only (the default).
    #[default]
    Stable,
    /// Prereleases as well as stable releases.
    Beta,
}

impl<'de> Deserialize<'de> for UpdateChannel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let channel = toml::Value::deserialize(deserializer)?;
        Ok(match channel.as_str() {
            Some("stable") => Self::Stable,
            Some("beta") => Self::Beta,
            _ => {
                log::warn!("Unknown update channel {channel:?}; using stable");
                Self::Stable
            }
        })
    }
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Beta => "beta",
        }
    }
}

/// Whether a build with these endpoints follows the standard stable feed and can
/// therefore switch to the beta feed.
pub fn can_switch(configured: &[Url]) -> bool {
    configured.len() == 1 && configured[0].as_str() == STABLE_ENDPOINT
}

/// Endpoints to override the configured ones with, or `None` to keep the
/// build's configuration.
pub fn endpoint_override(configured: &[Url], channel: UpdateChannel) -> Option<Vec<Url>> {
    if channel != UpdateChannel::Beta || !can_switch(configured) {
        return None;
    }
    Some(vec![Url::parse(BETA_ENDPOINT).expect("valid beta endpoint")])
}

/// Whether `remote` should replace `current`: strictly newer by SemVer
/// precedence, so `0.15.0-beta.2 < 0.15.0-beta.10 < 0.15.0`. Never downgrades,
/// so leaving the beta channel keeps a beta install until stable passes it.
pub fn is_newer(current: &semver::Version, remote: &semver::Version) -> bool {
    remote > current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn stable_channel_keeps_configured_endpoints() {
        assert_eq!(
            endpoint_override(&[url(STABLE_ENDPOINT)], UpdateChannel::Stable),
            None
        );
    }

    #[test]
    fn beta_channel_switches_standard_build_to_beta_feed() {
        assert_eq!(
            endpoint_override(&[url(STABLE_ENDPOINT)], UpdateChannel::Beta),
            Some(vec![url(BETA_ENDPOINT)])
        );
    }

    #[test]
    fn beta_channel_never_reaches_research_builds() {
        let research = url(
            "https://raw.githubusercontent.com/ActivityWatch/activitywatch/research-updates/latest-research.json",
        );
        assert_eq!(endpoint_override(&[research], UpdateChannel::Beta), None);
    }

    #[test]
    fn beta_channel_ignores_builds_without_or_with_extra_endpoints() {
        assert_eq!(endpoint_override(&[], UpdateChannel::Beta), None);
        assert_eq!(
            endpoint_override(
                &[url(STABLE_ENDPOINT), url("https://example.com/latest.json")],
                UpdateChannel::Beta
            ),
            None
        );
    }

    #[test]
    fn checked_in_endpoint_matches_constant() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let endpoints = &conf["plugins"]["updater"]["endpoints"];
        assert_eq!(endpoints, &serde_json::json!([STABLE_ENDPOINT]));
    }

    #[test]
    fn beta_install_follows_betas_then_stable() {
        // Release versions as generate_latest_json.py normalizes the tags
        // (v0.15.0b2 -> 0.15.0-beta.2).
        assert!(is_newer(&v("0.15.0-beta.2"), &v("0.15.0-beta.3")));
        assert!(is_newer(&v("0.15.0-beta.9"), &v("0.15.0-beta.10")));
        assert!(is_newer(&v("0.15.0-beta.3"), &v("0.15.0-rc.1")));
        assert!(is_newer(&v("0.15.0-beta.3"), &v("0.15.0")));
        assert!(is_newer(&v("0.14.4"), &v("0.15.0-beta.1")));
    }

    #[test]
    fn never_offers_same_or_older_version() {
        assert!(!is_newer(&v("0.15.0"), &v("0.15.0")));
        assert!(!is_newer(&v("0.15.0"), &v("0.15.0-beta.3")));
        // Leaving the channel: the stable feed's 0.14.4 doesn't downgrade a beta.
        assert!(!is_newer(&v("0.15.0-beta.2"), &v("0.14.4")));
    }

    #[test]
    fn channel_parses_from_config() {
        #[derive(Deserialize)]
        struct T {
            channel: UpdateChannel,
        }
        let t: T = toml::from_str("channel = \"beta\"").unwrap();
        assert_eq!(t.channel, UpdateChannel::Beta);
        let t: T = toml::from_str("channel = \"stable\"").unwrap();
        assert_eq!(t.channel, UpdateChannel::Stable);
    }
}
