//! In-process TLS for the MCP listener: certificate loading, live certificate
//! replacement, and a listener `axum::serve` can take whose handshakes run off
//! the accept loop.

use crate::{config::TlsFiles, error::Error};
use arc_swap::ArcSwap;
use axum::serve::Listener;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{
    rustls::{
        crypto::{ring, CryptoProvider},
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        server::{ClientHello, ResolvesServerCert},
        sign::CertifiedKey,
        ServerConfig,
    },
    server::TlsStream,
    TlsAcceptor,
};
use tracing::{debug, info, warn};

/// How long a client may take to complete its handshake before being dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Completed handshakes waiting for the server to pick them up.
const ACCEPT_BACKLOG: usize = 64;

/// The certificate the server presents, replaceable while connections are live.
/// Only handshakes that start after a `reload` see the new one.
#[derive(Debug)]
pub struct ServerCertificate(ArcSwap<CertifiedKey>);

impl ServerCertificate {
    pub fn load(files: &TlsFiles) -> Result<Arc<Self>, Error> {
        Ok(Arc::new(Self(ArcSwap::from_pointee(read_certified_key(
            files,
        )?))))
    }

    /// Re-read the files. On error the running certificate is kept.
    pub fn reload(&self, files: &TlsFiles) -> Result<(), Error> {
        self.0.store(Arc::new(read_certified_key(files)?));
        Ok(())
    }
}

impl ResolvesServerCert for ServerCertificate {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.load_full())
    }
}

#[allow(deprecated)] // `ring` lacks post-quantum key exchange; kept because aws-lc-rs needs a heavier C build.
fn provider() -> CryptoProvider {
    ring::default_provider()
}

/// Read and validate the PEM pair, including that the key belongs to the
/// certificate. Every error names the offending setting and path.
fn read_certified_key(files: &TlsFiles) -> Result<CertifiedKey, Error> {
    let cert_error = |e: &dyn std::fmt::Display| {
        Error::Config(format!("tls_cert '{}': {e}", files.cert.display()))
    };
    let key_error = |e: &dyn std::fmt::Display| {
        Error::Config(format!("tls_key '{}': {e}", files.key.display()))
    };

    let chain = CertificateDer::pem_file_iter(&files.cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| cert_error(&e))?;
    if chain.is_empty() {
        return Err(cert_error(&"no PEM certificate found"));
    }
    let key = PrivateKeyDer::from_pem_file(&files.key).map_err(|e| key_error(&e))?;

    CertifiedKey::from_der(chain, key, &provider()).map_err(|e| {
        Error::Config(format!(
            "tls_cert '{}' and tls_key '{}' are unusable together: {e}",
            files.cert.display(),
            files.key.display()
        ))
    })
}

fn server_config(certificate: Arc<ServerCertificate>) -> Result<ServerConfig, Error> {
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Config(format!("TLS setup failed: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(certificate);
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// A TCP listener that yields only connections that completed a TLS handshake.
/// Plaintext and failed handshakes are dropped.
pub struct TlsListener {
    local_addr: SocketAddr,
    established: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, certificate: Arc<ServerCertificate>) -> Result<Self, Error> {
        let local_addr = tcp.local_addr()?;
        let acceptor = TlsAcceptor::from(Arc::new(server_config(certificate)?));
        let (tx, established) = mpsc::channel(ACCEPT_BACKLOG);
        tokio::spawn(accept_loop(tcp, acceptor, tx));
        Ok(Self {
            local_addr,
            established,
        })
    }
}

/// Accept TCP connections and hand each handshake to its own task, so a stalled
/// client delays nobody else. Ends when the `TlsListener` is dropped.
async fn accept_loop(
    mut tcp: TcpListener,
    acceptor: TlsAcceptor,
    tx: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>,
) {
    loop {
        // axum's `Listener` impl for TcpListener retries accept errors itself.
        let (stream, peer) = tokio::select! {
            accepted = Listener::accept(&mut tcp) => accepted,
            _ = tx.closed() => break,
        };
        let acceptor = acceptor.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => {
                    if tx.send((tls, peer)).await.is_err() {
                        debug!(%peer, "server stopped accepting; dropping TLS connection");
                    }
                }
                Ok(Err(e)) => warn!(%peer, error = %e, "TLS handshake failed"),
                Err(_) => warn!(
                    %peer,
                    timeout_secs = HANDSHAKE_TIMEOUT.as_secs(),
                    "TLS handshake timed out"
                ),
            }
        });
    }
    info!("TLS accept loop stopped");
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.established.recv().await {
            Some(connection) => connection,
            // The accept loop only ends once this receiver is gone.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}
