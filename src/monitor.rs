//! Optional, read-only mTLS health protocol for monitoring a SeaWorld process.
//!
//! This transport intentionally exposes no database documents or mutations.
//! Applications remain responsible for opening and owning the embedded engine.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Cursor, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    server::WebPkiClientVerifier,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Version of the bounded, framed monitoring protocol.
pub const MONITOR_PROTOCOL_VERSION: u8 = 1;
/// Maximum request or response frame body, excluding the four-byte length prefix.
pub const MAX_MONITOR_FRAME_BYTES: usize = 4096;
const MAX_PEM_BYTES: u64 = 1024 * 1024;
const MAX_CERTIFICATES: usize = 16;
const MAX_IDENTITIES: usize = 1024;
const MAX_WORKERS: usize = 64;
const MAX_QUEUE_CAPACITY: usize = 1024;
const MAX_REQUEST_ID_BYTES: usize = 128;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// Errors returned by the optional monitor transport.
#[derive(Debug)]
pub enum MonitorError {
    /// A caller-supplied setting or TLS file is invalid.
    InvalidConfiguration(&'static str),
    /// A network or file operation failed.
    Io(io::Error),
    /// A TLS configuration could not be built.
    Tls,
    /// The peer sent an unsupported or malformed monitor frame.
    InvalidProtocol,
    /// The monitor worker or readiness callback panicked or stopped.
    Unavailable,
}

impl std::fmt::Display for MonitorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfiguration(reason) => {
                write!(f, "invalid monitor configuration: {reason}")
            }
            Self::Io(_) => f.write_str("monitor transport I/O failed"),
            Self::Tls => f.write_str("monitor TLS setup failed"),
            Self::InvalidProtocol => f.write_str("invalid monitor protocol frame"),
            Self::Unavailable => f.write_str("monitor service is unavailable"),
        }
    }
}

impl std::error::Error for MonitorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for MonitorError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// TLS identity, listener, queue, and timeout settings for [`MonitorServer`].
///
/// Client identities are SHA-256 fingerprints of their leaf DER certificates,
/// represented as 64 hexadecimal characters. The listener defaults to loopback.
#[derive(Debug, Clone)]
pub struct MonitorServerConfig {
    /// Address to bind. The default is `127.0.0.1:8721`.
    pub listen_address: SocketAddr,
    /// Must be set to permit binding to a non-loopback address.
    pub allow_non_loopback: bool,
    /// PEM server certificate chain, leaf first.
    pub server_certificate_chain: PathBuf,
    /// PEM server private key. It is never included in diagnostics.
    pub server_private_key: PathBuf,
    /// PEM CA certificates trusted for client authentication.
    pub client_ca_bundle: PathBuf,
    /// Exact client leaf-certificate fingerprints authorized to query health.
    pub authorized_client_fingerprints: Vec<String>,
    /// Number of fixed request workers.
    pub worker_count: usize,
    /// Number of accepted sockets that may wait for a worker.
    pub queue_capacity: usize,
    /// Read and write timeout applied to every accepted connection.
    pub io_timeout: Duration,
    /// Maximum health/readiness requests accepted from one identity per minute.
    pub requests_per_minute: u32,
}

impl MonitorServerConfig {
    /// Creates a loopback-only configuration with conservative resource bounds.
    pub fn new(
        server_certificate_chain: impl Into<PathBuf>,
        server_private_key: impl Into<PathBuf>,
        client_ca_bundle: impl Into<PathBuf>,
        authorized_client_fingerprints: Vec<String>,
    ) -> Self {
        Self {
            listen_address: SocketAddr::from(([127, 0, 0, 1], 8721)),
            allow_non_loopback: false,
            server_certificate_chain: server_certificate_chain.into(),
            server_private_key: server_private_key.into(),
            client_ca_bundle: client_ca_bundle.into(),
            authorized_client_fingerprints,
            worker_count: 4,
            queue_capacity: 32,
            io_timeout: DEFAULT_TIMEOUT,
            requests_per_minute: 60,
        }
    }
}

/// The two read-only operations accepted by monitor protocol v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MonitorOperation {
    /// Confirms that the monitor endpoint can complete a request.
    Health = 1,
    /// Runs the configured host-provided engine-readiness probe.
    Ready = 2,
}

/// A safe, aggregate response. It contains no database path or application data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorResponse {
    /// Correlation identifier echoed from the request.
    pub request_id: String,
    /// Operation answered by the server.
    pub operation: MonitorOperation,
    /// Application-visible result of this request.
    pub status: MonitorStatus,
    /// `true` for a healthy monitor or ready engine.
    pub healthy: bool,
    /// Current transport-neutral API version.
    pub api_version: &'static str,
}

/// Computes the lowercase SHA-256 identity string for a leaf certificate's DER bytes.
pub fn client_certificate_fingerprint(leaf_certificate_der: &[u8]) -> String {
    Sha256::digest(leaf_certificate_der)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Outcome reported by the bounded monitoring protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorStatus {
    /// The monitor answered, or the engine readiness probe succeeded.
    Healthy,
    /// The engine readiness probe reports not ready.
    Unhealthy,
    /// This client identity exceeded its configured request rate.
    RateLimited,
}

type IdentitySet = Arc<RwLock<BTreeSet<[u8; 32]>>>;

/// Shared, non-blocking readiness state supplied by the embedding application.
#[derive(Debug, Clone)]
pub struct MonitorReadiness(Arc<AtomicBool>);

impl MonitorReadiness {
    /// Creates a readiness state with the supplied initial value.
    pub fn new(ready: bool) -> Self {
        Self(Arc::new(AtomicBool::new(ready)))
    }

    /// Publishes the current readiness value without running application code
    /// on a network worker.
    pub fn set(&self, ready: bool) {
        self.0.store(ready, Ordering::Release);
    }

    fn is_ready(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Running, bounded, TLS-1.3-only health and readiness listener.
///
/// Every accepted connection serves one framed request and then closes. Client
/// certificate chains are checked against the configured CA, then the leaf
/// fingerprint is checked against the live identity allowlist. The allowlist
/// can be replaced atomically to rotate or revoke client identities.
pub struct MonitorServer {
    local_address: SocketAddr,
    stop: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
    worker_threads: Vec<JoinHandle<()>>,
    identities: IdentitySet,
    rate_limiter: Arc<RateLimiter>,
}

impl MonitorServer {
    /// Binds and starts the optional mTLS monitor.
    pub fn bind(
        config: MonitorServerConfig,
        readiness: MonitorReadiness,
    ) -> Result<Self, MonitorError> {
        validate_server_config(&config)?;
        let identities = Arc::new(RwLock::new(parse_fingerprints(
            &config.authorized_client_fingerprints,
        )?));
        let tls = Arc::new(build_server_tls(&config)?);
        let listener = TcpListener::bind(config.listen_address)?;
        listener.set_nonblocking(true)?;
        let local_address = listener.local_addr()?;
        let (sender, receiver) = mpsc::sync_channel::<TcpStream>(config.queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let stop = Arc::new(AtomicBool::new(false));
        let rate_limiter = Arc::new(RateLimiter::new(config.requests_per_minute));
        let mut worker_threads = Vec::with_capacity(config.worker_count);

        for index in 0..config.worker_count {
            let worker_receiver = Arc::clone(&receiver);
            let worker_tls = Arc::clone(&tls);
            let worker_identities = Arc::clone(&identities);
            let worker_readiness = readiness.clone();
            let worker_rate_limiter = Arc::clone(&rate_limiter);
            let worker_stop = Arc::clone(&stop);
            let timeout = config.io_timeout;
            match thread::Builder::new()
                .name(format!("seaworld-monitor-{index}"))
                .spawn(move || {
                    worker_loop(
                        worker_receiver,
                        worker_tls,
                        worker_identities,
                        worker_readiness,
                        worker_rate_limiter,
                        worker_stop,
                        timeout,
                    )
                }) {
                Ok(handle) => worker_threads.push(handle),
                Err(error) => {
                    drop(sender);
                    for handle in worker_threads {
                        let _ = handle.join();
                    }
                    return Err(MonitorError::Io(error));
                }
            }
        }

        let listener_stop = Arc::clone(&stop);
        let listener_thread = match thread::Builder::new()
            .name("seaworld-monitor-listener".into())
            .spawn(move || accept_loop(listener, sender, listener_stop))
        {
            Ok(handle) => handle,
            Err(error) => {
                drop(receiver);
                for handle in worker_threads {
                    let _ = handle.join();
                }
                return Err(MonitorError::Io(error));
            }
        };

        Ok(Self {
            local_address,
            stop,
            listener_thread: Some(listener_thread),
            worker_threads,
            identities,
            rate_limiter,
        })
    }

    /// Returns the actual listener address, including an assigned ephemeral port.
    pub const fn local_address(&self) -> SocketAddr {
        self.local_address
    }

    /// Atomically replaces allowed client fingerprints for rotation or revocation.
    ///
    /// The caller can allow both old and new fingerprints during a transition,
    /// then remove the old one after clients have reconnected with their new cert.
    pub fn replace_authorized_client_fingerprints(
        &self,
        fingerprints: Vec<String>,
    ) -> Result<(), MonitorError> {
        let parsed = parse_fingerprints(&fingerprints)?;
        {
            let mut current = self
                .identities
                .write()
                .map_err(|_| MonitorError::Unavailable)?;
            *current = parsed;
        }
        let current = self
            .identities
            .read()
            .map_err(|_| MonitorError::Unavailable)?;
        self.rate_limiter.retain_authorized(&current);
        Ok(())
    }

    /// Stops accepting requests, drains the bounded queue, and joins workers.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(listener) = self.listener_thread.take() {
            let _ = listener.join();
        }
        for worker in self.worker_threads.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for MonitorServer {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// A bounded client for health/readiness probes over mutual TLS.
#[derive(Debug, Clone)]
pub struct MonitorClientConfig {
    /// Listener address.
    pub address: SocketAddr,
    /// DNS name or IP SAN expected in the server certificate.
    pub server_name: String,
    /// PEM CA certificates trusted for server verification.
    pub server_ca_bundle: PathBuf,
    /// PEM client certificate chain, leaf first.
    pub client_certificate_chain: PathBuf,
    /// PEM client private key. It is never included in diagnostics.
    pub client_private_key: PathBuf,
    /// TCP connection deadline.
    pub connect_timeout: Duration,
    /// TLS and framed I/O deadline per connection.
    pub io_timeout: Duration,
    /// Total attempts for idempotent health/readiness operations, from 1 to 3.
    pub attempts: u8,
}

/// mTLS client that reconnects with bounded backoff for read-only monitor calls.
pub struct MonitorClient {
    config: MonitorClientConfig,
    tls: Arc<ClientConfig>,
    next_request_id: AtomicU64,
}

impl MonitorClient {
    /// Loads trusted TLS material and validates bounded retry settings.
    pub fn new(config: MonitorClientConfig) -> Result<Self, MonitorError> {
        validate_client_config(&config)?;
        let tls = Arc::new(build_client_tls(&config)?);
        Ok(Self {
            config,
            tls,
            next_request_id: AtomicU64::new(1),
        })
    }

    /// Requests process liveness. A healthy response proves this listener handled the call.
    pub fn health(&self) -> Result<MonitorResponse, MonitorError> {
        self.request(MonitorOperation::Health)
    }

    /// Requests the application-supplied engine readiness result.
    pub fn ready(&self) -> Result<MonitorResponse, MonitorError> {
        self.request(MonitorOperation::Ready)
    }

    fn request(&self, operation: MonitorOperation) -> Result<MonitorResponse, MonitorError> {
        let sequence = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("{}-{sequence}", std::process::id());
        let frame = encode_request(operation, &request_id)?;
        let attempts = self.config.attempts;
        let mut last_error = MonitorError::Unavailable;
        for attempt in 0..attempts {
            match self.request_once(&frame, operation, &request_id) {
                Ok(response) => return Ok(response),
                Err(error) => last_error = error,
            }
            if attempt + 1 < attempts {
                let backoff = Duration::from_millis(25_u64 << attempt.min(3));
                thread::sleep(backoff);
            }
        }
        Err(last_error)
    }

    fn request_once(
        &self,
        request_frame: &[u8],
        operation: MonitorOperation,
        request_id: &str,
    ) -> Result<MonitorResponse, MonitorError> {
        let socket = TcpStream::connect_timeout(&self.config.address, self.config.connect_timeout)?;
        socket.set_read_timeout(Some(self.config.io_timeout))?;
        socket.set_write_timeout(Some(self.config.io_timeout))?;
        let server_name = ServerName::try_from(self.config.server_name.clone())
            .map_err(|_| MonitorError::InvalidConfiguration("server name is invalid"))?;
        let connection = ClientConnection::new(Arc::clone(&self.tls), server_name)
            .map_err(|_| MonitorError::Tls)?;
        let mut stream = StreamOwned::new(connection, socket);
        while stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock)?;
        }
        if stream.conn.alpn_protocol() != Some(b"swdb-monitor/1") {
            #[cfg(test)]
            eprintln!(
                "client negotiated unexpected monitor ALPN: {:?}",
                stream.conn.alpn_protocol()
            );
            return Err(MonitorError::InvalidProtocol);
        }
        stream.write_all(request_frame)?;
        stream.flush()?;
        let response = read_frame(&mut stream)?;
        let decoded = decode_response(&response, operation, request_id);
        #[cfg(test)]
        if decoded.is_err() {
            eprintln!("client received invalid monitor response bytes: {response:?}");
        }
        decoded
    }
}

fn validate_server_config(config: &MonitorServerConfig) -> Result<(), MonitorError> {
    if config.worker_count == 0 || config.worker_count > MAX_WORKERS {
        return Err(MonitorError::InvalidConfiguration(
            "worker count is outside 1..=64",
        ));
    }
    if config.queue_capacity == 0 || config.queue_capacity > MAX_QUEUE_CAPACITY {
        return Err(MonitorError::InvalidConfiguration(
            "queue capacity is outside 1..=1024",
        ));
    }
    if config.io_timeout < Duration::from_millis(50) || config.io_timeout > Duration::from_secs(30)
    {
        return Err(MonitorError::InvalidConfiguration(
            "I/O timeout is outside 50ms..=30s",
        ));
    }
    if config.requests_per_minute == 0 || config.requests_per_minute > 10_000 {
        return Err(MonitorError::InvalidConfiguration(
            "request rate is outside 1..=10000 per minute",
        ));
    }
    if !config.listen_address.ip().is_loopback() && !config.allow_non_loopback {
        return Err(MonitorError::InvalidConfiguration(
            "non-loopback binding requires explicit opt-in",
        ));
    }
    if config.authorized_client_fingerprints.is_empty()
        || config.authorized_client_fingerprints.len() > MAX_IDENTITIES
    {
        return Err(MonitorError::InvalidConfiguration(
            "authorized identity count is outside 1..=1024",
        ));
    }
    parse_fingerprints(&config.authorized_client_fingerprints)?;
    Ok(())
}

fn validate_client_config(config: &MonitorClientConfig) -> Result<(), MonitorError> {
    if config.server_name.is_empty() || config.server_name.len() > 253 {
        return Err(MonitorError::InvalidConfiguration(
            "server name length is invalid",
        ));
    }
    if config.connect_timeout < Duration::from_millis(50)
        || config.connect_timeout > Duration::from_secs(30)
        || config.io_timeout < Duration::from_millis(50)
        || config.io_timeout > Duration::from_secs(30)
    {
        return Err(MonitorError::InvalidConfiguration(
            "client timeout is outside 50ms..=30s",
        ));
    }
    if !(1..=3).contains(&config.attempts) {
        return Err(MonitorError::InvalidConfiguration(
            "attempt count is outside 1..=3",
        ));
    }
    Ok(())
}

fn build_server_tls(config: &MonitorServerConfig) -> Result<ServerConfig, MonitorError> {
    let certificates = load_certificates(&config.server_certificate_chain)?;
    if certificates.is_empty() || certificates.len() > MAX_CERTIFICATES {
        return Err(MonitorError::InvalidConfiguration(
            "server certificate chain size is invalid",
        ));
    }
    let key = load_private_key(&config.server_private_key)?;
    let roots = load_roots(&config.client_ca_bundle)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
            .build()
            .map_err(|_| MonitorError::Tls)?;
    let builder = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| MonitorError::Tls)?;
    let mut tls = builder
        .with_client_cert_verifier(verifier)
        .with_single_cert(certificates, key)
        .map_err(|_| MonitorError::Tls)?;
    tls.alpn_protocols = vec![b"swdb-monitor/1".to_vec()];
    Ok(tls)
}

fn build_client_tls(config: &MonitorClientConfig) -> Result<ClientConfig, MonitorError> {
    let certificates = load_certificates(&config.client_certificate_chain)?;
    if certificates.is_empty() || certificates.len() > MAX_CERTIFICATES {
        return Err(MonitorError::InvalidConfiguration(
            "client certificate chain size is invalid",
        ));
    }
    let key = load_private_key(&config.client_private_key)?;
    let roots = load_roots(&config.server_ca_bundle)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| MonitorError::Tls)?;
    let mut tls = builder
        .with_root_certificates(roots)
        .with_client_auth_cert(certificates, key)
        .map_err(|_| MonitorError::Tls)?;
    tls.alpn_protocols = vec![b"swdb-monitor/1".to_vec()];
    Ok(tls)
}

fn load_roots(path: &Path) -> Result<RootCertStore, MonitorError> {
    let certificates = load_certificates(path)?;
    if certificates.is_empty() || certificates.len() > MAX_CERTIFICATES {
        return Err(MonitorError::InvalidConfiguration(
            "CA bundle size is invalid",
        ));
    }
    let mut roots = RootCertStore::empty();
    for certificate in certificates {
        roots.add(certificate).map_err(|_| MonitorError::Tls)?;
    }
    Ok(roots)
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, MonitorError> {
    let input = read_tls_file(path, false)?;
    let mut input = Cursor::new(input.as_slice());
    let certificates = rustls_pemfile::certs(&mut input)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| MonitorError::InvalidConfiguration("certificate PEM is invalid"))?;
    Ok(certificates)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, MonitorError> {
    let input = Zeroizing::new(read_tls_file(path, true)?);
    let mut input = Cursor::new(input.as_slice());
    rustls_pemfile::private_key(&mut input)
        .map_err(|_| MonitorError::InvalidConfiguration("private key PEM is invalid"))?
        .ok_or(MonitorError::InvalidConfiguration(
            "private key PEM has no supported key",
        ))
}

fn read_tls_file(path: &Path, _private_key: bool) -> Result<Vec<u8>, MonitorError> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(MonitorError::InvalidConfiguration(
            "TLS material must be a regular file",
        ));
    }
    #[cfg(unix)]
    if _private_key && metadata.permissions().mode() & 0o077 != 0 {
        return Err(MonitorError::InvalidConfiguration(
            "private key file permissions expose it to group or other users",
        ));
    }
    let length = metadata.len();
    if length == 0 || length > MAX_PEM_BYTES {
        return Err(MonitorError::InvalidConfiguration(
            "TLS PEM file size is outside 1..=1048576 bytes",
        ));
    }
    read_exact_bounded(file, length)
}

fn read_exact_bounded(reader: impl Read, expected_length: u64) -> Result<Vec<u8>, MonitorError> {
    if expected_length == 0 || expected_length > MAX_PEM_BYTES {
        return Err(MonitorError::InvalidConfiguration(
            "TLS PEM file size is outside 1..=1048576 bytes",
        ));
    }
    let mut contents = Vec::with_capacity(expected_length as usize);
    reader.take(MAX_PEM_BYTES + 1).read_to_end(&mut contents)?;
    if contents.is_empty()
        || contents.len() as u64 != expected_length
        || contents.len() as u64 > MAX_PEM_BYTES
    {
        return Err(MonitorError::InvalidConfiguration(
            "TLS PEM file changed or exceeded its configured size while being read",
        ));
    }
    Ok(contents)
}

fn parse_fingerprints(values: &[String]) -> Result<BTreeSet<[u8; 32]>, MonitorError> {
    if values.is_empty() || values.len() > MAX_IDENTITIES {
        return Err(MonitorError::InvalidConfiguration(
            "authorized identity count is outside 1..=1024",
        ));
    }
    let mut result = BTreeSet::new();
    for value in values {
        let compact: String = value
            .chars()
            .filter(|character| *character != ':')
            .collect();
        if compact.len() != 64 || !compact.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(MonitorError::InvalidConfiguration(
                "certificate fingerprint must be 64 hexadecimal characters",
            ));
        }
        let mut fingerprint = [0_u8; 32];
        for (index, byte) in fingerprint.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&compact[index * 2..index * 2 + 2], 16).map_err(|_| {
                MonitorError::InvalidConfiguration("certificate fingerprint is invalid")
            })?;
        }
        if !result.insert(fingerprint) {
            return Err(MonitorError::InvalidConfiguration(
                "duplicate client certificate fingerprint",
            ));
        }
    }
    Ok(result)
}

fn certificate_fingerprint(certificate: &CertificateDer<'_>) -> [u8; 32] {
    Sha256::digest(certificate.as_ref()).into()
}

fn accept_loop(listener: TcpListener, sender: SyncSender<TcpStream>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((socket, _)) => match sender.try_send(socket) {
                Ok(()) => {}
                Err(TrySendError::Full(socket) | TrySendError::Disconnected(socket)) => {
                    drop(socket)
                }
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
}

fn worker_loop(
    receiver: Arc<Mutex<Receiver<TcpStream>>>,
    tls: Arc<ServerConfig>,
    identities: IdentitySet,
    readiness: MonitorReadiness,
    rate_limiter: Arc<RateLimiter>,
    stop: Arc<AtomicBool>,
    timeout: Duration,
) {
    loop {
        let socket = {
            let Ok(receiver) = receiver.lock() else {
                return;
            };
            match receiver.recv() {
                Ok(socket) => socket,
                Err(_) => return,
            }
        };
        if stop.load(Ordering::Acquire) {
            drop(socket);
            continue;
        }
        serve_connection(
            socket,
            &tls,
            &identities,
            &readiness,
            &rate_limiter,
            timeout,
        );
    }
}

fn serve_connection(
    socket: TcpStream,
    tls: &Arc<ServerConfig>,
    identities: &IdentitySet,
    readiness: &MonitorReadiness,
    rate_limiter: &RateLimiter,
    timeout: Duration,
) {
    if socket.set_read_timeout(Some(timeout)).is_err()
        || socket.set_write_timeout(Some(timeout)).is_err()
    {
        return;
    }
    let Ok(connection) = ServerConnection::new(Arc::clone(tls)) else {
        return;
    };
    let mut stream = StreamOwned::new(connection, socket);
    let Ok(request_frame) = read_frame(&mut stream) else {
        return;
    };
    if stream.conn.alpn_protocol() != Some(b"swdb-monitor/1") {
        #[cfg(test)]
        eprintln!(
            "server negotiated unexpected monitor ALPN: {:?}",
            stream.conn.alpn_protocol()
        );
        return;
    }
    let Some(certificate) = stream
        .conn
        .peer_certificates()
        .and_then(|chain| chain.first())
    else {
        return;
    };
    let fingerprint = certificate_fingerprint(certificate);
    let authorized = identities
        .read()
        .map(|current| current.contains(&fingerprint))
        .unwrap_or(false);
    if !authorized {
        return;
    }

    let response_frame = match decode_request(&request_frame) {
        Ok((operation, request_id)) => {
            let allowed = rate_limiter.allow(fingerprint);
            let healthy = if operation == MonitorOperation::Health {
                true
            } else if allowed {
                readiness.is_ready()
            } else {
                false
            };
            let status = if !allowed {
                ResponseStatus::RateLimited
            } else if healthy {
                ResponseStatus::Healthy
            } else {
                ResponseStatus::Unhealthy
            };
            encode_response(operation, status, &request_id)
        }
        Err(_) => encode_response_raw(0, ResponseStatus::InvalidRequest, ""),
    };
    if let Ok(frame) = response_frame {
        let _ = write_frame(&mut stream, &frame);
        let _ = stream.flush();
    }
}

struct RateLimiter {
    limit: u32,
    windows: Mutex<std::collections::BTreeMap<[u8; 32], (Instant, u32)>>,
}

impl RateLimiter {
    fn new(limit: u32) -> Self {
        Self {
            limit,
            windows: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    fn allow(&self, identity: [u8; 32]) -> bool {
        let Ok(mut windows) = self.windows.lock() else {
            return false;
        };
        let now = Instant::now();
        let entry = windows.entry(identity).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(60) {
            *entry = (now, 0);
        }
        if entry.1 >= self.limit {
            return false;
        }
        entry.1 += 1;
        true
    }

    fn retain_authorized(&self, identities: &BTreeSet<[u8; 32]>) {
        if let Ok(mut windows) = self.windows.lock() {
            windows.retain(|identity, _| identities.contains(identity));
        }
    }
}

fn encode_request(operation: MonitorOperation, request_id: &str) -> Result<Vec<u8>, MonitorError> {
    validate_request_id(request_id)?;
    let mut body = Vec::with_capacity(3 + request_id.len());
    body.push(MONITOR_PROTOCOL_VERSION);
    body.push(operation as u8);
    body.push(request_id.len() as u8);
    body.extend_from_slice(request_id.as_bytes());
    frame(body)
}

fn decode_request(body: &[u8]) -> Result<(MonitorOperation, String), MonitorError> {
    if body.len() < 3 || body[0] != MONITOR_PROTOCOL_VERSION {
        return Err(MonitorError::InvalidProtocol);
    }
    let operation = match body[1] {
        1 => MonitorOperation::Health,
        2 => MonitorOperation::Ready,
        _ => return Err(MonitorError::InvalidProtocol),
    };
    let id_length = usize::from(body[2]);
    if id_length == 0 || id_length > MAX_REQUEST_ID_BYTES || body.len() != 3 + id_length {
        return Err(MonitorError::InvalidProtocol);
    }
    let request_id = std::str::from_utf8(&body[3..])
        .map_err(|_| MonitorError::InvalidProtocol)?
        .to_owned();
    validate_request_id(&request_id)?;
    Ok((operation, request_id))
}

fn encode_response(
    operation: MonitorOperation,
    status: ResponseStatus,
    request_id: &str,
) -> Result<Vec<u8>, MonitorError> {
    validate_request_id(request_id)?;
    encode_response_raw(operation as u8, status, request_id)
}

fn encode_response_raw(
    operation: u8,
    status: ResponseStatus,
    request_id: &str,
) -> Result<Vec<u8>, MonitorError> {
    let api_version = crate::API_VERSION.as_bytes();
    if request_id.len() > MAX_REQUEST_ID_BYTES || api_version.len() > u8::MAX as usize {
        return Err(MonitorError::InvalidProtocol);
    }
    let mut body = Vec::with_capacity(5 + request_id.len() + api_version.len());
    body.push(MONITOR_PROTOCOL_VERSION);
    body.push(operation);
    body.push(status as u8);
    body.push(request_id.len() as u8);
    body.extend_from_slice(request_id.as_bytes());
    body.push(api_version.len() as u8);
    body.extend_from_slice(api_version);
    frame(body)
}

fn decode_response(
    body: &[u8],
    expected_operation: MonitorOperation,
    expected_id: &str,
) -> Result<MonitorResponse, MonitorError> {
    if body.len() < 5 || body[0] != MONITOR_PROTOCOL_VERSION || body[1] != expected_operation as u8
    {
        return Err(MonitorError::InvalidProtocol);
    }
    let status = match body[2] {
        0 => MonitorStatus::Healthy,
        1 | 2 => MonitorStatus::Unhealthy,
        3 => MonitorStatus::RateLimited,
        _ => return Err(MonitorError::InvalidProtocol),
    };
    let id_length = usize::from(body[3]);
    let api_length_index = 4_usize
        .checked_add(id_length)
        .ok_or(MonitorError::InvalidProtocol)?;
    if id_length != expected_id.len() || api_length_index >= body.len() {
        return Err(MonitorError::InvalidProtocol);
    }
    let request_id = std::str::from_utf8(&body[4..api_length_index])
        .map_err(|_| MonitorError::InvalidProtocol)?;
    let api_length = usize::from(body[api_length_index]);
    if request_id != expected_id || body.len() != api_length_index + 1 + api_length {
        return Err(MonitorError::InvalidProtocol);
    }
    let api_version = std::str::from_utf8(&body[api_length_index + 1..])
        .map_err(|_| MonitorError::InvalidProtocol)?;
    if api_version != crate::API_VERSION {
        return Err(MonitorError::InvalidProtocol);
    }
    Ok(MonitorResponse {
        request_id: request_id.to_owned(),
        operation: expected_operation,
        healthy: status == MonitorStatus::Healthy,
        status,
        api_version: crate::API_VERSION,
    })
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum ResponseStatus {
    Healthy = 0,
    Unhealthy = 1,
    InvalidRequest = 2,
    RateLimited = 3,
}

fn validate_request_id(value: &str) -> Result<(), MonitorError> {
    if value.is_empty()
        || value.len() > MAX_REQUEST_ID_BYTES
        || !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(MonitorError::InvalidProtocol);
    }
    Ok(())
}

fn frame(body: Vec<u8>) -> Result<Vec<u8>, MonitorError> {
    if body.is_empty() || body.len() > MAX_MONITOR_FRAME_BYTES {
        return Err(MonitorError::InvalidProtocol);
    }
    let length = u32::try_from(body.len()).map_err(|_| MonitorError::InvalidProtocol)?;
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

fn read_frame(reader: &mut impl Read) -> Result<Vec<u8>, MonitorError> {
    let mut prefix = [0_u8; 4];
    reader.read_exact(&mut prefix)?;
    let length =
        usize::try_from(u32::from_be_bytes(prefix)).map_err(|_| MonitorError::InvalidProtocol)?;
    if length == 0 || length > MAX_MONITOR_FRAME_BYTES {
        return Err(MonitorError::InvalidProtocol);
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    Ok(body)
}

fn write_frame(writer: &mut impl Write, body: &[u8]) -> Result<(), MonitorError> {
    if body.is_empty() || body.len() > MAX_MONITOR_FRAME_BYTES {
        return Err(MonitorError::InvalidProtocol);
    }
    let length = u32::try_from(body.len()).map_err(|_| MonitorError::InvalidProtocol)?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose,
        IsCa, KeyPair,
    };
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::{
        fs,
        net::SocketAddr,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestFiles(PathBuf);

    impl TestFiles {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "seaworld-monitor-test-{}-{unique}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("create isolated TLS test directory");
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn write_private_key(&self, name: &str, contents: impl AsRef<[u8]>) {
            let path = self.path(name);
            fs::write(&path, contents).expect("write synthetic private key");
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .expect("restrict synthetic private key permissions");
        }
    }

    impl Drop for TestFiles {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestIdentity {
        cert: Certificate,
        key: KeyPair,
        fingerprint: String,
    }

    fn identity(ca: &CertifiedIssuer<'_, KeyPair>, server: bool) -> TestIdentity {
        let key = KeyPair::generate().expect("generate synthetic test key");
        let mut params = CertificateParams::new(if server {
            vec!["localhost".to_owned()]
        } else {
            vec!["client.test".to_owned()]
        })
        .expect("create test certificate parameters");
        params.extended_key_usages = vec![if server {
            ExtendedKeyUsagePurpose::ServerAuth
        } else {
            ExtendedKeyUsagePurpose::ClientAuth
        }];
        let cert = params
            .signed_by(&key, ca)
            .expect("sign synthetic test certificate");
        let der = cert.der();
        let fingerprint = client_certificate_fingerprint(der.as_ref());
        TestIdentity {
            cert,
            key,
            fingerprint,
        }
    }

    fn material(files: &TestFiles) -> (TestIdentity, TestIdentity, TestIdentity, TestIdentity) {
        let ca_key = KeyPair::generate().expect("generate synthetic CA key");
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, ca_key).expect("create synthetic CA");
        let server = identity(&ca, true);
        let client = identity(&ca, false);
        let other_client = identity(&ca, false);
        let rogue_ca_key = KeyPair::generate().expect("generate separate test CA key");
        let mut rogue_ca_params = CertificateParams::default();
        rogue_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let rogue_ca = CertifiedIssuer::self_signed(rogue_ca_params, rogue_ca_key)
            .expect("create separate test CA");
        let rogue_client = identity(&rogue_ca, false);
        fs::write(files.path("ca.pem"), ca.pem()).expect("write synthetic CA");
        fs::write(files.path("server.pem"), server.cert.pem()).expect("write server certificate");
        files.write_private_key("server-key.pem", server.key.serialize_pem());
        fs::write(files.path("client.pem"), client.cert.pem()).expect("write client certificate");
        files.write_private_key("client-key.pem", client.key.serialize_pem());
        fs::write(files.path("other-client.pem"), other_client.cert.pem())
            .expect("write other client");
        files.write_private_key("other-client-key.pem", other_client.key.serialize_pem());
        fs::write(files.path("rogue-client.pem"), rogue_client.cert.pem())
            .expect("write untrusted client certificate");
        files.write_private_key("rogue-client-key.pem", rogue_client.key.serialize_pem());
        (server, client, other_client, rogue_client)
    }

    fn server_config(
        files: &TestFiles,
        client_fingerprint: &str,
        address: SocketAddr,
    ) -> MonitorServerConfig {
        let mut config = MonitorServerConfig::new(
            files.path("server.pem"),
            files.path("server-key.pem"),
            files.path("ca.pem"),
            vec![client_fingerprint.to_owned()],
        );
        config.listen_address = address;
        config.io_timeout = Duration::from_millis(500);
        config
    }

    fn client_config(
        files: &TestFiles,
        identity_prefix: &str,
        address: SocketAddr,
    ) -> MonitorClientConfig {
        MonitorClientConfig {
            address,
            server_name: "localhost".into(),
            server_ca_bundle: files.path("ca.pem"),
            client_certificate_chain: files.path(&format!("{identity_prefix}.pem")),
            client_private_key: files.path(&format!("{identity_prefix}-key.pem")),
            connect_timeout: Duration::from_millis(500),
            io_timeout: Duration::from_millis(500),
            attempts: 1,
        }
    }

    #[test]
    fn mtls_health_and_readiness_use_loopback_and_live_identity_rotation() {
        let files = TestFiles::new();
        let (_server_cert, client, other_client, _rogue_client) = material(&files);
        let readiness = MonitorReadiness::new(false);
        let server = MonitorServer::bind(
            server_config(&files, &client.fingerprint, "127.0.0.1:0".parse().unwrap()),
            readiness.clone(),
        )
        .expect("bind local mTLS monitor");
        assert!(server.local_address().ip().is_loopback());

        let client_a = MonitorClient::new(client_config(&files, "client", server.local_address()))
            .expect("configure authorized monitor client");
        assert!(client_a.health().expect("health request").healthy);
        assert!(!client_a.ready().expect("not-ready request").healthy);
        readiness.set(true);
        assert!(client_a.ready().expect("ready request").healthy);

        let client_b = MonitorClient::new(client_config(
            &files,
            "other-client",
            server.local_address(),
        ))
        .expect("configure second client");
        assert!(
            client_b.health().is_err(),
            "valid CA alone must not grant an identity"
        );
        server
            .replace_authorized_client_fingerprints(vec![other_client.fingerprint.clone()])
            .expect("rotate identity allowlist");
        assert!(
            client_a.health().is_err(),
            "revoked fingerprint must stop being accepted"
        );
        assert!(client_b.health().expect("rotated client health").healthy);
        server.shutdown();
        assert!(
            client_b.health().is_err(),
            "shutdown must close the listener"
        );
    }

    #[test]
    fn shutdown_drops_queued_connections_and_waits_only_for_active_timeout() {
        let files = TestFiles::new();
        let (_server_cert, client, _other_client, _rogue_client) = material(&files);
        let mut config = server_config(&files, &client.fingerprint, "127.0.0.1:0".parse().unwrap());
        config.worker_count = 1;
        config.queue_capacity = 8;
        config.io_timeout = Duration::from_millis(500);
        let server = MonitorServer::bind(config, MonitorReadiness::new(true))
            .expect("bind local mTLS monitor");
        let mut stalled = Vec::new();
        for _ in 0..8 {
            stalled.push(
                TcpStream::connect_timeout(&server.local_address(), Duration::from_millis(500))
                    .expect("connect stalled synthetic client"),
            );
        }
        thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        server.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown must not wait for each queued socket timeout"
        );
        drop(stalled);
    }

    #[test]
    fn rejects_untrusted_client_certificates_and_wrong_server_names() {
        let files = TestFiles::new();
        let (_server_cert, client, _other_client, rogue_client) = material(&files);
        let server = MonitorServer::bind(
            server_config(&files, &client.fingerprint, "127.0.0.1:0".parse().unwrap()),
            MonitorReadiness::new(true),
        )
        .expect("bind local mTLS monitor");

        let rogue = MonitorClient::new(client_config(
            &files,
            "rogue-client",
            server.local_address(),
        ))
        .expect("configure CA-untrusted client");
        assert!(
            rogue.health().is_err(),
            "client certificate outside the server CA must fail"
        );
        assert_ne!(client.fingerprint, rogue_client.fingerprint);

        let mut wrong_name_config = client_config(&files, "client", server.local_address());
        wrong_name_config.server_name = "wrong.example.test".into();
        let wrong_name =
            MonitorClient::new(wrong_name_config).expect("configure wrong server name");
        assert!(
            wrong_name.health().is_err(),
            "server SAN mismatch must fail closed"
        );
        server.shutdown();
    }

    #[test]
    fn refuses_clients_without_a_certificate_and_applies_identity_rate_limit() {
        let files = TestFiles::new();
        let (_server_cert, client, _other_client, _rogue_client) = material(&files);
        let mut config = server_config(&files, &client.fingerprint, "127.0.0.1:0".parse().unwrap());
        config.requests_per_minute = 1;
        let server = MonitorServer::bind(config, MonitorReadiness::new(true))
            .expect("bind rate-limited monitor");

        let roots = load_roots(&files.path("ca.pem")).expect("load test CA");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let anonymous_tls = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("configure TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let socket =
            TcpStream::connect_timeout(&server.local_address(), Duration::from_millis(500))
                .expect("connect anonymous test socket");
        socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set anonymous read timeout");
        socket
            .set_write_timeout(Some(Duration::from_millis(500)))
            .expect("set anonymous write timeout");
        let server_name = ServerName::try_from("localhost".to_owned()).expect("valid test SAN");
        let connection = ClientConnection::new(Arc::new(anonymous_tls), server_name)
            .expect("construct anonymous TLS client");
        let mut stream = StreamOwned::new(connection, socket);
        let request = encode_request(MonitorOperation::Health, "anonymous-test").unwrap();
        let _ = stream.write_all(&request);
        assert!(
            read_frame(&mut stream).is_err(),
            "missing client certificate must be rejected"
        );

        let client = MonitorClient::new(client_config(&files, "client", server.local_address()))
            .expect("configure rate-limit client");
        assert_eq!(client.health().unwrap().status, MonitorStatus::Healthy);
        assert_eq!(client.health().unwrap().status, MonitorStatus::RateLimited);
        server.shutdown();
    }

    #[test]
    fn rejects_invalid_bounds_fingerprints_and_frames() {
        let mut config = MonitorServerConfig::new("server", "key", "ca", vec!["00".into()]);
        assert!(matches!(
            validate_server_config(&config),
            Err(MonitorError::InvalidConfiguration(_))
        ));
        config.authorized_client_fingerprints = vec!["00".repeat(32)];
        config.worker_count = MAX_WORKERS + 1;
        assert!(matches!(
            validate_server_config(&config),
            Err(MonitorError::InvalidConfiguration(_))
        ));
        config.worker_count = 1;
        config.listen_address = "0.0.0.0:8721".parse().unwrap();
        assert!(matches!(
            validate_server_config(&config),
            Err(MonitorError::InvalidConfiguration(_))
        ));
        config.allow_non_loopback = true;
        assert!(validate_server_config(&config).is_ok());
        assert!(parse_fingerprints(&["z0".repeat(32)]).is_err());
        assert!(parse_fingerprints(&["00".repeat(32), "00".repeat(32)]).is_err());
        assert!(decode_request(&[MONITOR_PROTOCOL_VERSION, 3, 1, b'x']).is_err());
        assert!(decode_request(&[MONITOR_PROTOCOL_VERSION, 1, 0]).is_err());
        assert!(
            encode_request(
                MonitorOperation::Ready,
                &"x".repeat(MAX_REQUEST_ID_BYTES + 1)
            )
            .is_err()
        );
        let mut reader = &u32::try_from(MAX_MONITOR_FRAME_BYTES + 1)
            .unwrap()
            .to_be_bytes()[..];
        assert!(matches!(
            read_frame(&mut reader),
            Err(MonitorError::InvalidProtocol)
        ));
        assert!(decode_response(&[1, 1, 9, 0, 0], MonitorOperation::Health, "id").is_err());
    }

    #[test]
    fn bounded_pem_reader_rejects_files_that_change_size_during_read() {
        let contents = vec![b'x'; MAX_PEM_BYTES as usize + 1];
        assert!(read_exact_bounded(Cursor::new(contents.as_slice()), MAX_PEM_BYTES).is_err());

        let small = Cursor::new(b"shortened".as_slice());
        assert!(read_exact_bounded(small, 100).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_private_key_files_readable_by_group_or_others() {
        let files = TestFiles::new();
        let path = files.path("private-key.pem");
        fs::write(&path, b"synthetic-key").expect("write synthetic private key");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("restrict test key permissions");
        assert!(read_tls_file(&path, true).is_ok());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .expect("relax test key permissions");
        assert!(matches!(
            read_tls_file(&path, true),
            Err(MonitorError::InvalidConfiguration(_))
        ));
    }
}
