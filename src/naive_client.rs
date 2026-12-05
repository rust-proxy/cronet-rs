//! NaiveClient - high-level Cronet-based HTTP/2 and QUIC client.
//!
//! Maps to cronet-go's naive_client.go. Manages the Cronet engine lifecycle,
//! DNS resolution, connection pooling, and provides a dialer interface.

use std::collections::HashMap;
use std::sync::Arc;

use portable_atomic::{AtomicU64, Ordering};

use crate::bidirectional::{BidirectionalConn, BidirectionalStream, BidirectionalStreamEngine};
use crate::engine::Engine;
use crate::engine_params::EngineParamsBuilder;
use crate::error::CronetError;
use crate::naive_conn::NaiveConn;

/// Congestion control algorithm for QUIC connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuicCongestionControl {
    Default,
    Bbr,
    BbrV2,
    Cubic,
    Reno,
}

impl QuicCongestionControl {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Bbr => "TBBR",
            Self::BbrV2 => "B2ON",
            Self::Cubic => "QBIC",
            Self::Reno => "RENO",
        }
    }
}

/// Configuration options for the NaiveClient.
#[derive(Clone, Debug)]
pub struct NaiveClientConfig {
    /// Server address (host:port).
    pub server_address: String,
    /// Server name (SNI), defaults to server_address's host.
    pub server_name: Option<String>,
    /// Username for basic auth.
    pub username: Option<String>,
    /// Password for basic auth.
    pub password: Option<String>,
    /// Number of concurrent connections (1 = no concurrency).
    pub concurrency: u32,
    /// Custom extra headers.
    pub extra_headers: HashMap<String, String>,
    /// Receive window size in bytes (0 = client default).
    /// For HTTP/2 this is the connection window, from 65,535 to 2,147,483,647
    /// bytes. Zero selects 128 MiB. Each stream starts with half that window.
    pub receive_window: u64,
    /// QUIC session receive window size.
    pub quic_session_receive_window: u64,
    /// PEM certificates to trust.
    pub trusted_root_certificates: Option<String>,
    /// Whether QUIC is enabled.
    pub quic_enabled: bool,
    /// QUIC congestion control.
    pub quic_congestion_control: QuicCongestionControl,
    /// Whether ECH is enabled.
    pub ech_enabled: bool,
    /// Pre-configured ECH config list.
    pub ech_config_list: Option<Vec<u8>>,
    /// Server name to query for ECH configs.
    pub ech_query_server_name: Option<String>,
    /// `HostResolverRules` override for the proxy server, e.g.
    /// `MAP proxy.example.com 1.2.3.4`.
    ///
    /// Pins the dial address while `server_name` keeps driving SNI and
    /// certificate verification.
    pub host_resolver_rules: Option<String>,
}

impl Default for NaiveClientConfig {
    fn default() -> Self {
        Self {
            server_address: String::new(),
            server_name: None,
            username: None,
            password: None,
            concurrency: 1,
            extra_headers: HashMap::new(),
            receive_window: 0,
            quic_session_receive_window: 0,
            trusted_root_certificates: None,
            quic_enabled: false,
            quic_congestion_control: QuicCongestionControl::Default,
            ech_enabled: false,
            ech_config_list: None,
            ech_query_server_name: None,
            host_resolver_rules: None,
        }
    }
}

/// State machine for the NaiveClient lifecycle.
enum ClientState {
    Created,
    Running {
        engine: Engine,
        streams: BidirectionalStreamEngine,
    },
    // Shutdown failed. Keep the engine to retry close while refusing new dials.
    Closing(Engine),
    Closed,
}

/// The NaiveClient - a high-level Cronet-based proxy client.
pub struct NaiveClient {
    #[cfg(feature = "tokio")]
    pub(crate) stream_cleanup: Arc<crate::bidirectional::StreamCleanup>,
    config: NaiveClientConfig,
    state: ClientState,
    counter: AtomicU64,
    server_url: String,
    authorization: String,
}

impl NaiveClient {
    /// Create a new NaiveClient with the given configuration.
    pub fn new(config: NaiveClientConfig) -> std::result::Result<Self, CronetError> {
        if config.server_address.is_empty() {
            return Err(CronetError::Config("server_address is required".into()));
        }
        // HTTP/2 connections start with 65,535 bytes and can only grow via
        // WINDOW_UPDATE. Cronet reads the configured size as a signed int.
        if !config.quic_enabled
            && config.receive_window != 0
            && !(65_535..=i32::MAX as u64).contains(&config.receive_window)
        {
            return Err(CronetError::Config(
                "HTTP/2 receive_window must be 0 or between 65535 and 2147483647 bytes".into(),
            ));
        }
        if let Some(rules) = &config.host_resolver_rules {
            if rules.trim().is_empty() {
                return Err(CronetError::Config(
                    "host_resolver_rules must not be empty".into(),
                ));
            }
            if rules.contains('\0') {
                return Err(CronetError::Config(
                    "host_resolver_rules must not contain NUL".into(),
                ));
            }
        }

        let server_name = config.server_name.clone().unwrap_or_else(|| {
            config
                .server_address
                .split(':')
                .next()
                .unwrap_or("")
                .to_string()
        });

        let server_url = format!("https://{}", server_name);

        let authorization = if let (Some(user), Some(pass)) = (&config.username, &config.password) {
            format!("Basic {}", base64_encode(&format!("{}:{}", user, pass)))
        } else {
            String::new()
        };

        Ok(Self {
            #[cfg(feature = "tokio")]
            stream_cleanup: Arc::default(),
            config,
            state: ClientState::Created,
            counter: AtomicU64::new(0),
            server_url,
            authorization,
        })
    }

    /// Start the Cronet engine and prepare for connections.
    pub fn start(&mut self) -> std::result::Result<(), CronetError> {
        self.start_inner(|_| {})
    }

    /// Start using a single socket policy for all physical connections in this engine.
    ///
    /// The dialer is invoked on Cronet's network thread and must return
    /// connected sockets. Cronet assumes ownership of each returned handle.
    pub fn start_with_dialer(
        &mut self,
        dialer: Arc<dyn crate::socket_dialer::SocketDialer>,
    ) -> Result<(), CronetError> {
        self.start_inner(|engine| engine.install_socket_dialer(dialer))
    }

    fn start_inner(&mut self, configure: impl FnOnce(&mut Engine)) -> Result<(), CronetError> {
        match self.state {
            ClientState::Created => {}
            ClientState::Running { .. } => {
                return Err(CronetError::Config("already started".into()));
            }
            ClientState::Closing(_) | ClientState::Closed => {
                return Err(CronetError::Config("client is closed".into()));
            }
        }

        let mut engine = Engine::new();
        configure(&mut engine);

        // Set trusted root certificates if provided
        if let Some(ref pem) = self.config.trusted_root_certificates {
            if !engine.set_trusted_root_certificates(pem) {
                return Err(CronetError::Config(
                    "failed to set trusted CA certificates".into(),
                ));
            }
        }

        // Build engine params
        let mut params_builder = EngineParamsBuilder::new();

        if self.config.quic_enabled {
            params_builder = params_builder.quic(true);
        } else {
            params_builder = params_builder.http2(true);
        }

        // Experimental options carry the QUIC/H2 tuning and, when set, the
        // host resolver rules that pin the proxy server address.
        let json = experimental_options_json(&self.config);
        params_builder = params_builder.experimental_options(json);

        let mut params = params_builder.build()?;

        engine.start_with_params(&params)?;
        params.destroy();

        let streams = engine.stream_engine();
        self.state = ClientState::Running { engine, streams };
        Ok(())
    }

    /// Dial a connection to the given destination.
    pub fn dial(&self, destination: &str) -> std::result::Result<NaiveConn, CronetError> {
        self.dial_stream(destination)
            .map(BidirectionalConn::from_stream)
            .map(NaiveConn::new)
    }

    /// Open an authenticated tunnel driven by Cronet callbacks. The client must
    /// already be started. Apply a runtime timeout here if a handshake deadline is needed.
    ///
    /// ```no_run
    /// # async fn forward(client: &libcronet::NaiveClient) -> Result<(), Box<dyn std::error::Error>> {
    /// use tokio::io::{AsyncReadExt, AsyncWriteExt};
    ///
    /// let mut tunnel = client.dial_async("example.com:80").await?;
    /// tunnel.write_all(b"GET / HTTP/1.0\r\nHost: example.com\r\n\r\n").await?;
    /// tunnel.shutdown().await?;
    /// let mut response = Vec::new();
    /// tunnel.read_to_end(&mut response).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "tokio")]
    pub async fn dial_async(
        &self,
        destination: &str,
    ) -> Result<crate::AsyncNaiveConn<'_>, CronetError> {
        crate::AsyncNaiveConn::connect(self, self.dial_stream(destination)?).await
    }

    fn dial_stream(&self, destination: &str) -> Result<BidirectionalStream, CronetError> {
        let stream_engine = match &self.state {
            ClientState::Running { streams, .. } => streams,
            ClientState::Created => return Err(CronetError::Config("client not started".into())),
            ClientState::Closing(_) | ClientState::Closed => {
                return Err(CronetError::ConnectionClosed);
            }
        };

        let mut conn = BidirectionalStream::for_connection(stream_engine);

        // Build headers
        let mut headers = HashMap::new();
        headers.insert("-connect-authority".to_string(), destination.to_string());
        headers.insert(
            "Padding".to_string(),
            String::from_utf8_lossy(&NaiveConn::generate_padding_header()).to_string(),
        );
        if !self.authorization.is_empty() {
            headers.insert(
                "proxy-authorization".to_string(),
                self.authorization.clone(),
            );
        }
        if self.config.quic_enabled {
            headers.insert("-force-quic".to_string(), "true".to_string());
        }
        for (key, value) in &self.config.extra_headers {
            headers.insert(key.clone(), value.clone());
        }

        // Multi-connection support
        if self.config.concurrency > 1 {
            let idx = self.counter.fetch_add(1, Ordering::Relaxed) % self.config.concurrency as u64;
            headers.insert(
                "-network-isolation-key".to_string(),
                format!("https://pool-{}:443", idx),
            );
        }

        conn.start("CONNECT", &self.server_url, &headers, 0, false)?;

        Ok(conn)
    }

    /// Dial and handshake in one step.
    pub fn dial_and_handshake(
        &self,
        destination: &str,
    ) -> std::result::Result<NaiveConn, CronetError> {
        let mut conn = self.dial(destination)?;
        conn.handshake()?;
        Ok(conn)
    }

    /// Close the client and shutdown the engine.
    pub fn close(&mut self) -> std::result::Result<(), CronetError> {
        #[cfg(feature = "tokio")]
        self.stream_cleanup.wait();
        let mut engine = match std::mem::replace(&mut self.state, ClientState::Closed) {
            ClientState::Created | ClientState::Closed => return Ok(()),
            ClientState::Running { engine, .. } => {
                engine.close_all_connections();
                engine
            }
            ClientState::Closing(engine) => engine,
        };
        if let Err(error) = engine.shutdown() {
            self.state = ClientState::Closing(engine);
            return Err(error);
        }
        Ok(())
    }

    /// Get the underlying Cronet Engine (if running).
    pub fn engine(&self) -> Option<&Engine> {
        match &self.state {
            ClientState::Running { engine, .. } | ClientState::Closing(engine) => Some(engine),
            ClientState::Created | ClientState::Closed => None,
        }
    }
}

impl Drop for NaiveClient {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Build Cronet's experimental options for the selected transport and optional host resolver rules.
fn experimental_options_json(config: &NaiveClientConfig) -> String {
    let mut exp_opts = Vec::new();
    if config.quic_enabled {
        let stream_win = if config.receive_window > 0 {
            config.receive_window
        } else {
            8 * 1024 * 1024
        };
        let session_win = if config.quic_session_receive_window > 0 {
            config.quic_session_receive_window
        } else {
            20 * 1024 * 1024
        };
        exp_opts.push(format!(
            r#""QUIC":{{"connection_options":"{}","receive_stream_window_size":{},"session_max_reads":{}}}"#,
            config.quic_congestion_control.as_str(),
            stream_win,
            session_win,
        ));
    } else {
        let session_window = if config.receive_window > 0 {
            config.receive_window
        } else {
            128 * 1024 * 1024
        };
        let stream_window = session_window / 2;
        exp_opts.push(format!(
            r#""HTTP2Options":{{"session_max_recv_window_size":{session_window},"initial_window_size":{stream_window}}}"#,
        ));
    }

    if let Some(rules) = config.host_resolver_rules.as_deref() {
        exp_opts.push(format!(
            r#""HostResolverRules":{{"host_resolver_rules":{}}}"#,
            json_quote(rules),
        ));
    }

    format!("{{{}}}", exp_opts.join(","))
}

/// Quote a string as a JSON string literal.
fn json_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c <= '\u{1f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Simple base64 encoding without external dependencies.
fn base64_encode(input: &str) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut result = String::new();

    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triplet = (b0 << 16) | (b1 << 8) | b2;

        result.push(CHARS[((triplet >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triplet >> 12) & 0x3F) as usize] as char);

        if chunk.len() > 1 {
            result.push(CHARS[((triplet >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }

        if chunk.len() > 2 {
            result.push(CHARS[(triplet & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64() {
        assert_eq!(base64_encode("user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_encode("hello"), "aGVsbG8=");
    }

    #[test]
    fn test_create_client() {
        let config = NaiveClientConfig {
            server_address: "example.com:443".into(),
            ..Default::default()
        };
        let client = NaiveClient::new(config).unwrap();
        assert_eq!(client.authorization, "");
    }

    #[test]
    fn test_create_client_with_auth() {
        let config = NaiveClientConfig {
            server_address: "example.com:443".into(),
            username: Some("user".into()),
            password: Some("pass".into()),
            ..Default::default()
        };
        let client = NaiveClient::new(config).unwrap();
        assert_eq!(client.authorization, "Basic dXNlcjpwYXNz");
    }

    #[test]
    fn test_host_resolver_rules_json() {
        let config = NaiveClientConfig {
            server_address: "proxy.example.com:443".into(),
            host_resolver_rules: Some("MAP proxy.example.com 1.2.3.4".into()),
            ..Default::default()
        };
        let json = experimental_options_json(&config);
        assert!(
            json.contains(
                r#""HostResolverRules":{"host_resolver_rules":"MAP proxy.example.com 1.2.3.4"}"#
            ),
            "{json}"
        );
        // The JSON tuning block must survive the extra option.
        assert!(json.contains(r#""HTTP2Options":"#), "{json}");
        assert!(!json.contains("dns_config"), "{json}");
    }

    #[test]
    fn test_host_resolver_rules_json_escapes() {
        let config = NaiveClientConfig {
            server_address: "proxy.example.com:443".into(),
            host_resolver_rules: Some("MAP \"quoted\" \\ host\n".into()),
            ..Default::default()
        };
        let json = experimental_options_json(&config);
        assert!(
            json.contains(r#""host_resolver_rules":"MAP \"quoted\" \\ host\n""#),
            "{json}"
        );
    }

    #[test]
    fn test_host_resolver_rules_validation() {
        for rules in ["", "   ", "MAP host\0 1.2.3.4"] {
            let config = NaiveClientConfig {
                server_address: "proxy.example.com:443".into(),
                host_resolver_rules: Some(rules.into()),
                ..Default::default()
            };
            assert!(NaiveClient::new(config).is_err(), "{rules:?}");
        }
    }

    #[test]
    fn http2_receive_window_bounds() {
        for (window, valid) in [
            (0, true),
            (65_534, false),
            (65_535, true),
            (i32::MAX as u64, true),
            (i32::MAX as u64 + 1, false),
        ] {
            let config = NaiveClientConfig {
                server_address: "localhost:443".into(),
                receive_window: window,
                ..Default::default()
            };
            assert_eq!(NaiveClient::new(config).is_ok(), valid, "window {window}");
        }
    }
}
