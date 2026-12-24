//! The log filter: which crates may log at which level.

use tracing_subscriber::{
    filter::{LevelFilter, ParseError},
    EnvFilter,
};

/// Resolve the active filter: `rust_log` wins if it parses, otherwise the config's
/// `log_level`.
pub fn resolve(rust_log: Option<&str>, log_level: &str) -> EnvFilter {
    rust_log
        .and_then(|directives| parse(directives).ok())
        .unwrap_or_else(|| parse(log_level).unwrap_or_default())
}

/// Parse filter directives, holding `rmcp` at `info`.
///
/// `rmcp` logs every request whole at debug level, which would put muffins, session
/// tokens and message bodies in the log. A directive that names `rmcp` lifts the cap.
fn parse(directives: &str) -> Result<EnvFilter, ParseError> {
    if needs_rmcp_cap(directives) {
        format!("{directives},rmcp=info").parse()
    } else {
        directives.parse()
    }
}

/// True when a level given for every crate would let `rmcp` log above `info`. A quieter
/// level is left alone, because the cap would make `rmcp` louder.
fn needs_rmcp_cap(directives: &str) -> bool {
    let directives = || directives.split(',').map(str::trim);
    let names_rmcp = directives().any(|d| d.starts_with("rmcp"));
    let everywhere = directives()
        .filter_map(|d| d.parse::<LevelFilter>().ok())
        .next_back();
    !names_rmcp && everywhere.is_some_and(|level| level > LevelFilter::INFO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    /// Which of (`rmcp` info, `rmcp` debug, ToasterTalk debug) the filter lets through.
    fn enabled(rust_log: Option<&str>, log_level: &str) -> (bool, bool, bool) {
        let subscriber = tracing_subscriber::registry().with(resolve(rust_log, log_level));
        tracing::subscriber::with_default(subscriber, || {
            (
                tracing::enabled!(target: "rmcp::service", tracing::Level::INFO),
                tracing::enabled!(target: "rmcp::service", tracing::Level::DEBUG),
                tracing::enabled!(target: "toaster_talk_server::mgmt", tracing::Level::DEBUG),
            )
        })
    }

    #[test]
    fn verbose_levels_do_not_reach_rmcp() {
        for level in ["debug", "trace", "DEBUG"] {
            assert_eq!(enabled(None, level), (true, false, true), "{level}");
            assert_eq!(enabled(Some(level), "info"), (true, false, true), "{level}");
        }
    }

    #[test]
    fn naming_rmcp_lifts_the_cap() {
        assert_eq!(enabled(None, "debug,rmcp=debug"), (true, true, true));
        assert_eq!(
            enabled(Some("trace,rmcp=trace"), "info"),
            (true, true, true)
        );
    }

    #[test]
    fn quieter_filters_are_not_made_louder() {
        assert_eq!(enabled(None, "info"), (true, false, false));
        assert_eq!(enabled(None, "warn"), (false, false, false));
        assert_eq!(
            enabled(Some("toaster_talk_server=debug"), "info"),
            (false, false, true)
        );
    }

    #[test]
    fn unparseable_rust_log_falls_back_to_log_level() {
        assert_eq!(enabled(Some("a=b=c"), "debug"), (true, false, true));
    }
}
