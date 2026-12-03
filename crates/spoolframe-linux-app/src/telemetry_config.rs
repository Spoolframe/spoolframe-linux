//! What telemetry export is set to (Settings › This computer ›
//! Telemetry): off, or on with a collector and what it is sent. Kept in
//! `settings.ini`, except the collector's headers, which can carry a token
//! and are kept in the keyring ([`encode_headers`] is what is kept).
//!
//! A configuration is checked before it is used or kept ([`Config::check`]);
//! one read back that does not pass is off, never sent somewhere else.

use gtk::glib;

/// Off, sending traces and metrics, logs not, one trace in ten.
pub(crate) const DEFAULT_SAMPLE_RATIO: f64 = 0.1;

/// Telemetry export's settings, as kept.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Config {
    pub enabled: bool,
    /// The collector's OTLP/HTTP URL: a base (`https://otlp.example`, or
    /// with a path prefix) or one signal's (`…/v1/traces`).
    pub endpoint: String,
    pub traces: bool,
    pub metrics: bool,
    /// The app's own log lines; separately opted in, off by default.
    pub logs: bool,
    /// The share of traces sent, 0 to 1. Metrics are not sampled.
    pub sample_ratio: f64,
    /// `http://`, unencrypted, is allowed only when asked for: meant for
    /// a collector on this computer or a trusted network.
    pub allow_plaintext: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            traces: true,
            metrics: true,
            logs: false,
            sample_ratio: DEFAULT_SAMPLE_RATIO,
            allow_plaintext: false,
        }
    }
}

/// Why a configuration cannot be used; said to the user as it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Invalid {
    #[error("Enter the collector's address")]
    NoEndpoint,
    #[error("The collector's address is not a URL")]
    NotUrl,
    #[error("The collector's address must start with https://")]
    Scheme,
    #[error("Plain http:// sends telemetry unencrypted; allow it to use this address")]
    Plaintext,
    #[error("The collector's address has no host")]
    NoHost,
    #[error("Put credentials in a header, not in the address")]
    Credentials,
    #[error("The collector's address cannot have a query or a fragment")]
    QueryOrFragment,
    #[error("The share of traces sent must be between 0 and 100%")]
    Ratio,
    #[error("Turn on traces, metrics or logs to send")]
    NothingSent,
    #[error("“{0}” is not a header name")]
    HeaderName(String),
    #[error("The value of header “{0}” cannot hold line breaks or control characters")]
    HeaderValue(String),
}

impl Config {
    /// Whether this configuration can be used, with `headers`. Off, only
    /// the headers are checked: an address being typed is not yet wrong.
    pub(crate) fn check(&self, headers: &[(String, String)]) -> Result<(), Invalid> {
        check_headers(headers)?;
        if !self.enabled {
            return Ok(());
        }
        if !(0.0..=1.0).contains(&self.sample_ratio) {
            return Err(Invalid::Ratio);
        }
        if !(self.traces || self.metrics || self.logs) {
            return Err(Invalid::NothingSent);
        }
        self.check_endpoint()
    }

    fn check_endpoint(&self) -> Result<(), Invalid> {
        let endpoint = self.endpoint.trim();
        if endpoint.is_empty() {
            return Err(Invalid::NoEndpoint);
        }
        let uri = glib::Uri::parse(endpoint, glib::UriFlags::NONE).map_err(|_| Invalid::NotUrl)?;
        match uri.scheme().as_str() {
            "https" => {}
            "http" if self.allow_plaintext => {}
            "http" => return Err(Invalid::Plaintext),
            _ => return Err(Invalid::Scheme),
        }
        if uri.host().is_none_or(|h| h.is_empty()) {
            return Err(Invalid::NoHost);
        }
        if uri.userinfo().is_some() {
            return Err(Invalid::Credentials);
        }
        if uri.query().is_some() || uri.fragment().is_some() {
            return Err(Invalid::QueryOrFragment);
        }
        Ok(())
    }
}

/// An HTTP header name's characters (RFC 9110's `tchar`).
fn token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// A header value's characters: visible ASCII, spaces and tabs; never a
/// line break, which would start another header.
fn field_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b' ' || b == b'\t' || (0x21..=0x7e).contains(&b))
}

fn check_headers(headers: &[(String, String)]) -> Result<(), Invalid> {
    for (name, value) in headers {
        if !token(name) {
            return Err(Invalid::HeaderName(name.clone()));
        }
        if !field_value(value) {
            return Err(Invalid::HeaderValue(name.clone()));
        }
    }
    Ok(())
}

/// The headers as the keyring keeps them.
pub(crate) fn encode_headers(headers: &[(String, String)]) -> Vec<u8> {
    serde_json::to_vec(headers).expect("pairs of strings always serialize")
}

/// The headers the keyring kept; none (logged) when they cannot be read,
/// so a damaged secret turns into no headers, never into an error loop.
pub(crate) fn decode_headers(bytes: &[u8]) -> Vec<(String, String)> {
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "the collector's saved headers cannot be read");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(endpoint: &str) -> Config {
        Config {
            enabled: true,
            endpoint: endpoint.into(),
            ..Config::default()
        }
    }

    fn header(name: &str, value: &str) -> Vec<(String, String)> {
        vec![(name.into(), value.into())]
    }

    #[test]
    fn telemetry_is_off_by_default() {
        assert!(!Config::default().enabled);
    }

    #[test]
    fn an_https_collector_is_accepted() {
        assert_eq!(on("https://otlp.example:4318/").check(&[]), Ok(()));
    }

    #[test]
    fn a_path_prefix_or_a_signal_path_is_accepted() {
        assert_eq!(
            (
                on("https://example/otel").check(&[]),
                on("https://example/v1/traces").check(&[])
            ),
            (Ok(()), Ok(()))
        );
    }

    #[test]
    fn plain_http_needs_asking_for() {
        let mut config = on("http://localhost:4318");
        let refused = config.check(&[]);
        config.allow_plaintext = true;
        assert_eq!(
            (refused, config.check(&[])),
            (Err(Invalid::Plaintext), Ok(()))
        );
    }

    #[test]
    fn another_scheme_is_refused() {
        assert_eq!(on("grpc://example:4317").check(&[]), Err(Invalid::Scheme));
    }

    #[test]
    fn an_address_that_is_not_a_url_is_refused() {
        assert_eq!(on("otlp.example").check(&[]), Err(Invalid::NotUrl));
    }

    #[test]
    fn credentials_in_the_address_are_refused() {
        assert_eq!(
            on("https://user:pass@otlp.example").check(&[]),
            Err(Invalid::Credentials)
        );
    }

    #[test]
    fn a_query_is_refused() {
        assert_eq!(
            on("https://otlp.example/?token=x").check(&[]),
            Err(Invalid::QueryOrFragment)
        );
    }

    #[test]
    fn on_needs_an_address() {
        assert_eq!(on("  ").check(&[]), Err(Invalid::NoEndpoint));
    }

    #[test]
    fn off_an_unfinished_address_is_not_yet_wrong() {
        let config = Config {
            enabled: false,
            ..on("https://")
        };
        assert_eq!(config.check(&[]), Ok(()));
    }

    #[test]
    fn a_share_past_one_is_refused() {
        let config = Config {
            sample_ratio: 1.5,
            ..on("https://otlp.example")
        };
        assert_eq!(config.check(&[]), Err(Invalid::Ratio));
    }

    #[test]
    fn a_share_that_is_not_a_number_is_refused() {
        let config = Config {
            sample_ratio: f64::NAN,
            ..on("https://otlp.example")
        };
        assert_eq!(config.check(&[]), Err(Invalid::Ratio));
    }

    #[test]
    fn on_with_nothing_to_send_is_refused() {
        let config = Config {
            traces: false,
            metrics: false,
            logs: false,
            ..on("https://otlp.example")
        };
        assert_eq!(config.check(&[]), Err(Invalid::NothingSent));
    }

    #[test]
    fn a_header_name_with_a_space_is_refused() {
        assert_eq!(
            on("https://otlp.example").check(&header("X Token", "a")),
            Err(Invalid::HeaderName("X Token".into()))
        );
    }

    /// A line break would smuggle in a header of its own.
    #[test]
    fn a_header_value_with_a_line_break_is_refused() {
        assert_eq!(
            on("https://otlp.example").check(&header("Authorization", "Bearer a\r\nX-Evil: 1")),
            Err(Invalid::HeaderValue("Authorization".into()))
        );
    }

    #[test]
    fn a_bearer_token_header_is_accepted() {
        assert_eq!(
            on("https://otlp.example").check(&header("Authorization", "Bearer abc.def-123")),
            Ok(())
        );
    }

    #[test]
    fn headers_come_back_as_kept() {
        let headers = vec![
            ("Authorization".to_owned(), "Bearer t".to_owned()),
            ("X-Scope-OrgID".to_owned(), "home".to_owned()),
        ];
        assert_eq!(decode_headers(&encode_headers(&headers)), headers);
    }

    #[test]
    fn damaged_headers_read_as_none() {
        assert!(decode_headers(b"{not json").is_empty());
    }
}
