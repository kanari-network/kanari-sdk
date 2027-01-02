// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Optional TLS transport for the RPC server (env-driven, fail-closed).

use anyhow::Result;
use std::net::SocketAddr;
use tracing::info;

// --- Optional TLS transport (env-driven, fail-closed) ---------------------
//
// `KANARI_RPC_TLS_CERT` + `KANARI_RPC_TLS_KEY` enable TLS termination;
// `KANARI_RPC_TLS_CLIENT_CA` additionally requires client certificates
// (mTLS). Setting only one of cert/key (or a client CA without them) is a
// hard startup error, as is enabling TLS env vars without the `tls` feature.

#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub(crate) struct RpcTlsPaths {
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    client_ca: Option<std::path::PathBuf>,
}

pub(crate) fn rpc_tls_paths_from_env() -> Result<Option<RpcTlsPaths>> {
    // Present-but-empty is a misconfiguration: bail rather than silently
    // serving plaintext (no fallback).
    let env = |name: &str| -> Result<Option<std::path::PathBuf>> {
        match std::env::var(name) {
            Ok(v) if v.trim().is_empty() => {
                anyhow::bail!("{name} is set but empty")
            }
            Ok(v) => Ok(Some(std::path::PathBuf::from(v))),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let cert = env("KANARI_RPC_TLS_CERT")?;
    let key = env("KANARI_RPC_TLS_KEY")?;
    let client_ca = env("KANARI_RPC_TLS_CLIENT_CA")?;
    match (cert, key, client_ca) {
        (Some(cert), Some(key), client_ca) => Ok(Some(RpcTlsPaths { cert, key, client_ca })),
        (None, None, None) => Ok(None),
        (None, None, Some(_)) => {
            anyhow::bail!(
                "KANARI_RPC_TLS_CLIENT_CA requires KANARI_RPC_TLS_CERT and KANARI_RPC_TLS_KEY"
            )
        }
        _ => anyhow::bail!("KANARI_RPC_TLS_CERT and KANARI_RPC_TLS_KEY must be set together"),
    }
}

pub(crate) async fn serve_rpc_app(
    listener: tokio::net::TcpListener,
    app: axum::Router,
) -> Result<()> {
    match rpc_tls_paths_from_env()? {
        None => {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
        }
        Some(paths) => {
            #[cfg(feature = "tls")]
            {
                let acceptor = build_tls_acceptor(&paths)?;
                let mut reload_paths = vec![paths.cert.clone(), paths.key.clone()];
                if let Some(ca) = &paths.client_ca {
                    reload_paths.push(ca.clone());
                }
                let tls_listener = RpcsTlsListener {
                    inner: listener,
                    acceptor,
                    paths,
                    reload_paths: reload_paths.clone(),
                    last_mtime: metrics::newest_mtime(&reload_paths),
                };
                info!("RPC server starting with TLS termination");
                axum::serve(tls_listener, app.into_make_service_with_connect_info::<RpcPeerAddr>())
                    .await?;
            }
            #[cfg(not(feature = "tls"))]
            {
                let _ = paths;
                anyhow::bail!(
                    "KANARI_RPC_TLS_* is set but the `tls` feature of \
                     kanari-rpc-server is not enabled"
                );
            }
        }
    }
    Ok(())
}

#[cfg(feature = "tls")]
struct RpcsTlsListener {
    inner: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    paths: RpcTlsPaths,
    reload_paths: Vec<std::path::PathBuf>,
    last_mtime: Option<std::time::SystemTime>,
}

#[cfg(feature = "tls")]
impl axum::serve::Listener for RpcsTlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = RpcPeerAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Hot-reload cert/key/CA on file change (same mechanism as the
        // metrics server): a failed reload keeps serving the old acceptor.
        if metrics::acceptor_needs_reload(&self.reload_paths, self.last_mtime) {
            match build_tls_acceptor(&self.paths) {
                Ok(acceptor) => {
                    self.acceptor = acceptor;
                    self.last_mtime = metrics::newest_mtime(&self.reload_paths);
                    info!("reloaded RPC TLS certificate/key");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "RPC TLS reload failed; keeping previous certificate");
                }
            }
        }
        loop {
            let (stream, addr) = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "RPC TLS listener accept error");
                    continue;
                }
            };
            match self.acceptor.accept(stream).await {
                Ok(tls) => return (tls, RpcPeerAddr(addr)),
                Err(e) => {
                    tracing::warn!(error = %e, client_ip = %addr.ip(), "RPC TLS handshake failed");
                    continue;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr().map(RpcPeerAddr)
    }
}

/// Peer address carried through `ConnectInfo` on TLS connections. A local
/// newtype (foreign `SocketAddr` cannot implement axum's `Connected` trait
/// for our listener under the orphan rule). Plain HTTP keeps using
/// `ConnectInfo<SocketAddr>`; rate limiting reads both forms.
#[cfg(feature = "tls")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RpcPeerAddr(pub SocketAddr);

#[cfg(feature = "tls")]
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, RpcsTlsListener>>
    for RpcPeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, RpcsTlsListener>) -> Self {
        *stream.remote_addr()
    }
}

#[cfg(feature = "tls")]
fn build_tls_acceptor(paths: &RpcTlsPaths) -> Result<tokio_rustls::TlsAcceptor> {
    metrics::build_tls_acceptor(&paths.cert, &paths.key, paths.client_ca.as_deref(), None)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(all(test, feature = "tls"))]
mod tls_tests {
    use super::*;

    #[tokio::test]
    async fn tls_listener_serves_https_with_connect_info() {
        use std::sync::Arc as StdArc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixtures = manifest.join("../metrics/tests/fixtures");
        let paths = RpcTlsPaths {
            cert: fixtures.join("tls_server_cert.pem"),
            key: fixtures.join("tls_server_key.pem"),
            client_ca: None,
        };
        let acceptor = build_tls_acceptor(&paths).expect("fixture acceptor builds");
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = tcp.local_addr().expect("local addr");
        let reload_paths = vec![paths.cert.clone(), paths.key.clone()];
        let last_mtime = metrics::newest_mtime(&reload_paths);
        let listener = RpcsTlsListener { inner: tcp, acceptor, paths, reload_paths, last_mtime };
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(
                |axum::extract::ConnectInfo(
                     peer,
                 ): axum::extract::ConnectInfo<RpcPeerAddr>| async move {
                    peer.0.to_string()
                },
            ),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<RpcPeerAddr>())
                .await;
        });

        #[allow(deprecated)]
        let provider = StdArc::new(rustls::crypto::ring::default_provider());
        let ca_pem = std::fs::read_to_string(fixtures.join("tls_ca_cert.pem")).expect("ca");
        let mut roots = rustls::RootCertStore::empty();
        for (label, der) in metrics::parse_pem_blocks(&ca_pem).expect("ca pem") {
            if label == "CERTIFICATE" {
                roots.add(rustls::pki_types::CertificateDer::from(der)).expect("ca cert");
            }
        }
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(StdArc::new(client_config));
        let server_name =
            rustls::pki_types::ServerName::try_from("localhost").expect("server name");
        let stream = tokio::net::TcpStream::connect(addr).await.expect("tcp connect");
        let mut tls = connector.connect(server_name, stream).await.expect("tls handshake");
        tls.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .expect("write request");
        let mut response = String::new();
        tls.read_to_string(&mut response).await.expect("read response");
        server.abort();
        assert!(response.contains("200"), "unexpected response: {response}");
        assert!(
            response.contains("127.0.0.1"),
            "ConnectInfo must carry the peer addr over TLS: {response}"
        );
    }

    #[test]
    fn tls_acceptor_missing_files_fail_closed() {
        let paths = RpcTlsPaths {
            cert: std::path::PathBuf::from("does-not-exist-cert.pem"),
            key: std::path::PathBuf::from("does-not-exist-key.pem"),
            client_ca: None,
        };
        assert!(build_tls_acceptor(&paths).is_err());
    }
}
