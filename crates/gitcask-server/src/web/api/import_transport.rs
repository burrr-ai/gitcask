//! External Git speaks HTTPS to the source itself, end to end. This module only
//! decides where it may connect and how much it may transfer: a loopback CONNECT
//! tunnel that dials pinned public addresses and copies opaque bytes. It never
//! reads or rebuilds a Git HTTP request.
use crate::error::{ApiError, ImportFailure};
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONNECT_HEAD: usize = 8 * 1024;
/// Git needs one connection, two when it reconnects; this only bounds misuse.
const MAX_CONNECTIONS: usize = 8;
const STDERR_TAIL: usize = 1024;

pub(super) fn validate_url(source: &str) -> Result<reqwest::Url, ApiError> {
    let url = reqwest::Url::parse(source)
        .map_err(|_| ApiError::BadRequest("invalid source URL".into()))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default() != Some(443)
        || url.path() == "/"
        || source.len() > 2048
        || source.bytes().any(|b| b.is_ascii_control())
    {
        return Err(ApiError::BadRequest(
            "source must be credential-free HTTPS on port 443, without query or fragment".into(),
        ));
    }
    Ok(url)
}

pub(super) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, d] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 168 && b == 63 && c == 129 && d == 16) // Azure platform virtual IP
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && (b == 168 || (b == 88 && c == 99) || (b == 0 && (c == 0 || c == 2))))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            // Only native global unicast; reject transition/tunnel, special
            // purpose and documentation ranges as well as mapped IPv4.
            (first & 0xe000) == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (second < 0x200 || second == 0xdb8))
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

struct TunnelState {
    /// The only CONNECT target, `host:port`, compared without a trailing dot.
    authority: String,
    addresses: Vec<SocketAddr>,
    /// Both directions, TLS included.
    bytes: AtomicU64,
    max_bytes: u64,
    dial_failed: AtomicBool,
    exhausted: CancellationToken,
}

/// One external source for one acquisition: its pinned addresses, the tunnel
/// Git must use to reach them and the discovery probe that explains a failure.
pub(super) struct Source {
    url: reqwest::Url,
    state: Arc<TunnelState>,
    probe: reqwest::Client,
    proxy: String,
    #[cfg(test)]
    test_ca: Option<std::path::PathBuf>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Source {
    fn drop(&mut self) {
        // Drops the JoinSet too, closing every tunnelled connection.
        self.task.abort();
    }
}

impl Source {
    /// Resolve once, require every address to be public and pin exactly those.
    pub async fn open(source: &str, max_bytes: u64) -> Result<Self, ApiError> {
        let url = validate_url(source)?;
        let host = url
            .host_str()
            .ok_or_else(|| ApiError::BadRequest("missing URL host".into()))?
            .trim_matches(['[', ']'])
            .to_string();
        let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 443))
            .await
            .map_err(|_| ApiError::Import(ImportFailure::SourceUnavailable))?
            .collect();
        if addresses.is_empty() {
            return Err(ApiError::Import(ImportFailure::SourceUnavailable));
        }
        if addresses.len() > 32 || addresses.iter().any(|a| !public_ip(a.ip())) {
            return Err(ApiError::BadRequest(
                "source DNS must contain only public IP addresses".into(),
            ));
        }
        let probe = probe_client(&host, &addresses)
            .build()
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        Self::with_addresses(url, addresses, probe, max_bytes).await
    }

    async fn with_addresses(
        url: reqwest::Url,
        addresses: Vec<SocketAddr>,
        probe: reqwest::Client,
        max_bytes: u64,
    ) -> Result<Self, ApiError> {
        let internal = |e: std::io::Error| ApiError::Internal(e.to_string());
        let authority = format!(
            "{}:{}",
            url.host_str().unwrap_or_default().trim_end_matches('.'),
            url.port_or_known_default().unwrap_or(443)
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(internal)?;
        let proxy = format!("http://{}", listener.local_addr().map_err(internal)?);
        let state = Arc::new(TunnelState {
            authority,
            addresses,
            bytes: AtomicU64::new(0),
            max_bytes,
            dial_failed: AtomicBool::new(false),
            exhausted: CancellationToken::new(),
        });
        let task = tokio::spawn(serve_tunnel(listener, state.clone()));
        Ok(Self {
            url,
            state,
            probe,
            proxy,
            #[cfg(test)]
            test_ca: None,
            task,
        })
    }

    /// Isolated Git that can reach nothing except this source over HTTPS.
    fn git(&self, path: &Path) -> tokio::process::Command {
        let mut command = git(path);
        command.args([
            "-c",
            "protocol.https.allow=always",
            "-c",
            &format!("http.proxy={}", self.proxy),
        ]);
        #[cfg(test)]
        if let Some(ca) = &self.test_ca {
            command
                .arg("-c")
                .arg(format!("http.sslCAInfo={}", ca.display()));
        }
        command
    }

    /// Advertised HEAD, branches and tags, in `ls-remote --symref` format.
    pub async fn list(&self, scratch: &Path, limit: usize) -> Result<Vec<u8>, ApiError> {
        let mut command = self.git(scratch);
        command.args([
            "ls-remote",
            "--exit-code",
            "--symref",
            self.url.as_str(),
            "HEAD",
            "refs/heads/*",
            "refs/tags/*",
        ]);
        self.acquire(command, limit, None, "resolve", 0).await
    }

    /// Fetch exactly the pinned object IDs and their history into `repo`.
    pub async fn fetch(&self, repo: &Path, tips: &[String]) -> Result<(), ApiError> {
        use std::fmt::Write as _;

        let mut command = self.git(repo);
        command.args([
            "fetch",
            "--stdin",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            self.url.as_str(),
        ]);
        let mut refspecs = String::new();
        for (i, tip) in tips.iter().enumerate() {
            writeln!(refspecs, "{tip}:refs/import/{i}")
                .map_err(|error| ApiError::Internal(error.to_string()))?;
        }
        self.acquire(
            command,
            65536,
            Some(refspecs.as_bytes()),
            "fetch",
            tips.len(),
        )
        .await?;
        Ok(())
    }

    async fn acquire(
        &self,
        command: tokio::process::Command,
        limit: usize,
        input: Option<&[u8]>,
        phase: &str,
        tips: usize,
    ) -> Result<Vec<u8>, ApiError> {
        match run(command, limit, input).await {
            Ok(out) if !self.state.exhausted.is_cancelled() => Ok(out),
            Ok(_) => Err(self
                .explain(ApiError::PayloadTooLarge.into(), phase, tips)
                .await),
            Err(failure) => Err(self.explain(failure, phase, tips).await),
        }
    }

    /// Name the reason Git failed. The tunnel knows about its own limits; for
    /// anything else one discovery request asks the source directly. Git's text
    /// is logged for operators and never decides the class. A successful
    /// discovery leaves an unexplained Git failure retryable.
    async fn explain(&self, failure: RunError, phase: &str, tips: usize) -> ApiError {
        let mut upstream_status = None;
        let error = match failure.error {
            _ if self.state.exhausted.is_cancelled() => ApiError::Import(ImportFailure::TooLarge),
            ApiError::PayloadTooLarge => ApiError::Import(ImportFailure::TooLarge),
            ApiError::Internal(message) => ApiError::Internal(message),
            _ if self.state.dial_failed.load(Ordering::Relaxed) => {
                ApiError::Import(ImportFailure::SourceUnavailable)
            }
            _ => {
                let (status, class) = self.discover().await;
                upstream_status = status;
                // ls-remote --exit-code returns 2 for no matching refs. Git
                // can also return an empty listing for HTML, so check discovery.
                let class = if class == ImportFailure::SourceFetchFailed
                    && phase == "resolve"
                    && failure.exit == Some(2)
                {
                    ImportFailure::SourceEmpty
                } else {
                    class
                };
                ApiError::Import(class)
            }
        };
        tracing::warn!(
            source_host = self.url.host_str().unwrap_or_default(),
            phase,
            tips,
            bytes = self.state.bytes.load(Ordering::Relaxed),
            discovery_status = upstream_status,
            git_exit = failure.exit,
            git_stderr = %failure.stderr.escape_debug(),
            error = %error.message(),
            "external import source failed"
        );
        error
    }

    async fn discover(&self) -> (Option<u16>, ImportFailure) {
        let mut url = self.url.clone();
        url.set_path(&format!(
            "{}/info/refs",
            self.url.path().trim_end_matches('/')
        ));
        url.set_query(Some("service=git-upload-pack"));
        let Ok(response) = self
            .probe
            .get(url)
            .header("Git-Protocol", "version=2")
            .send()
            .await
        else {
            return (None, ImportFailure::SourceUnavailable);
        };
        let status = response.status();
        let smart = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|media_type| {
                media_type
                    .trim()
                    .eq_ignore_ascii_case("application/x-git-upload-pack-advertisement")
            });
        let class = if status.is_redirection() {
            ImportFailure::SourceRedirected
        } else if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
            ImportFailure::SourceUnavailable
        } else if matches!(status.as_u16(), 401 | 403 | 404 | 410) {
            ImportFailure::SourceNotAccessible
        } else if !status.is_success() || !smart {
            ImportFailure::SourceNotSmartHttp
        } else {
            ImportFailure::SourceFetchFailed
        };
        (Some(status.as_u16()), class)
    }
}

/// Classification only: same pinned addresses, no redirects, no credentials.
fn probe_client(host: &str, addresses: &[SocketAddr]) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, addresses)
        // Some hosts serve HTML at this URL to anything that is not Git.
        .user_agent("git/gitcask")
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
}

async fn serve_tunnel(listener: TcpListener, state: Arc<TunnelState>) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = state.exhausted.cancelled() => break,
            Some(_) = connections.join_next() => {}
            accepted = listener.accept() => {
                let Ok((client, _)) = accepted else {
                    // Resource exhaustion must not turn into a busy loop.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if connections.len() < MAX_CONNECTIONS {
                    connections.spawn(tunnel(client, state.clone()));
                }
            }
        }
    }
}

async fn tunnel(mut client: TcpStream, state: Arc<TunnelState>) {
    let allowed = matches!(
        tokio::time::timeout(CONNECT_TIMEOUT, connect_target(&mut client)).await,
        Ok(Some(target)) if state.permits(&target)
    );
    if !allowed {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }
    let Some(upstream) = state.dial().await else {
        state.dial_failed.store(true, Ordering::Relaxed);
        let _ = client
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    let (client_read, client_write) = client.into_split();
    let (upstream_read, upstream_write) = upstream.into_split();
    // An error (including the byte limit) drops both directions at once.
    let _ = tokio::try_join!(
        copy_counted(client_read, upstream_write, &state),
        copy_counted(upstream_read, client_write, &state),
    );
}

/// The CONNECT target, or `None` for any other or malformed request.
async fn connect_target(client: &mut TcpStream) -> Option<String> {
    let mut client = client.take(MAX_CONNECT_HEAD as u64);
    let mut head = Vec::with_capacity(1024);
    loop {
        let search_from = head.len().saturating_sub(3);
        if client.read_buf(&mut head).await.ok()? == 0 {
            return None;
        }
        if let Some(end) = head
            .get(search_from..)?
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            // Git waits for 200 before sending TLS bytes. Any trailing data
            // already in the read buffer makes the CONNECT invalid.
            if search_from + end + 4 != head.len() {
                return None;
            }
            return parse_connect_head(&head).map(str::to_owned);
        }
    }
}

fn parse_connect_head(head: &[u8]) -> Option<&str> {
    let mut lines = std::str::from_utf8(head)
        .ok()?
        .strip_suffix("\r\n\r\n")?
        .split("\r\n");
    let line = lines.next()?;
    let (target, version) = line.strip_prefix("CONNECT ")?.split_once(' ')?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return None;
    }
    let mut host_seen = false;
    for header in lines {
        let (name, value) = header.split_once(':')?;
        let name = http::HeaderName::from_bytes(name.as_bytes()).ok()?;
        http::HeaderValue::from_str(value).ok()?;
        // CONNECT carries no request body.
        if name == http::header::CONTENT_LENGTH || name == http::header::TRANSFER_ENCODING {
            return None;
        }
        if name == http::header::HOST {
            if host_seen || !value.trim().eq_ignore_ascii_case(target) {
                return None;
            }
            host_seen = true;
        }
    }
    (host_seen || version == "HTTP/1.0").then_some(target)
}

impl TunnelState {
    fn permits(&self, target: &str) -> bool {
        target.rsplit_once(':').is_some_and(|(host, port)| {
            format!("{}:{port}", host.trim_end_matches('.')).eq_ignore_ascii_case(&self.authority)
        })
    }
    async fn dial(&self) -> Option<TcpStream> {
        for address in &self.addresses {
            if let Ok(Ok(stream)) =
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await
            {
                let _ = stream.set_nodelay(true);
                return Some(stream);
            }
        }
        None
    }
}

async fn copy_counted(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    state: &TunnelState,
) -> std::io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        if state
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(read as u64)
                    .filter(|&total| total <= state.max_bytes)
            })
            .is_err()
        {
            state.exhausted.cancel();
            return Err(std::io::Error::other("import transfer byte limit exceeded"));
        }
        let chunk = buffer.get(..read).unwrap_or_default();
        to.write_all(chunk).await?;
    }
}

pub(super) fn git(path: &Path) -> tokio::process::Command {
    let mut command = gitcask_git::isolated_command(path);
    command.stderr(std::process::Stdio::piped());
    command
}

pub(super) async fn output(
    command: tokio::process::Command,
    limit: usize,
) -> Result<Vec<u8>, ApiError> {
    output_input(command, limit, None).await
}
pub(super) async fn output_input(
    command: tokio::process::Command,
    limit: usize,
    input: Option<&[u8]>,
) -> Result<Vec<u8>, ApiError> {
    run(command, limit, input)
        .await
        .map_err(|failure| failure.error)
}

/// `stderr` is for operator logs only: public errors never disclose upstream
/// content or scratch paths, and no text decides an error class.
struct RunError {
    error: ApiError,
    exit: Option<i32>,
    stderr: String,
}
impl From<ApiError> for RunError {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            exit: None,
            stderr: String::new(),
        }
    }
}

async fn run(
    mut command: tokio::process::Command,
    limit: usize,
    input: Option<&[u8]>,
) -> Result<Vec<u8>, RunError> {
    if input.is_some() {
        command.stdin(std::process::Stdio::piped());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Cancel Git's helpers and index-pack along with the parent process.
        command.as_std_mut().process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut group = gitcask_git::ImportProcess::new(child.id());
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ApiError::Internal("git stdout".into()))?
        .take(limit as u64 + 1);
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ApiError::Internal("git stderr".into()))?;
    let mut out = Vec::new();
    let feed = async {
        if let Some(input) = input {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("Git stdin unavailable"))?;
            let result = async {
                stdin.write_all(input).await?;
                stdin.shutdown().await
            }
            .await;
            // Git may exit before consuming all refspecs. Keep its exit and
            // stderr when the process closes the pipe.
            if let Err(error) = result
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
        }
        Ok::<_, std::io::Error>(())
    };
    let read_stdout = async {
        stdout.read_to_end(&mut out).await?;
        if out.len() > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "Git output limit exceeded",
            ));
        }
        Ok::<_, std::io::Error>(())
    };
    // Drain diagnostics completely, keeping a bounded tail. Stopping a pipe
    // reader at a cap can deadlock a child writing further diagnostics or refs.
    let mut tail = Vec::new();
    let drain = async {
        let mut chunk = [0; 4096];
        loop {
            let read = stderr.read(&mut chunk).await?;
            if read == 0 {
                return Ok::<_, std::io::Error>(());
            }
            tail.extend_from_slice(chunk.get(..read).unwrap_or_default());
            let excess = tail.len().saturating_sub(STDERR_TAIL);
            tail.drain(..excess);
        }
    };
    let io = tokio::try_join!(feed, read_stdout, drain);
    let stderr = String::from_utf8_lossy(&tail).into_owned();
    if let Err(e) = io {
        return Err(RunError {
            error: if e.kind() == std::io::ErrorKind::FileTooLarge {
                ApiError::PayloadTooLarge
            } else {
                ApiError::ImportUnavailable("Git acquisition I/O failed".into())
            },
            exit: None,
            stderr,
        });
    }
    let status = child
        .wait()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !status.success() {
        return Err(RunError {
            error: ApiError::ImportUnavailable(
                "Git acquisition failed; retry the fixed snapshot".into(),
            ),
            exit: status.code(),
            stderr,
        });
    }
    group.finished();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_addresses_only() -> anyhow::Result<()> {
        for ip in [
            "127.0.0.1",
            "10.1.1.1",
            "169.254.169.254",
            "168.63.129.16",
            "192.88.99.1",
            "100.100.100.200",
            "192.168.1.1",
            "0.0.0.0",
            "198.18.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:8.8.8.8",
            "2002:0808:0808::1",
            "2001:db8::1",
        ] {
            assert!(!public_ip(ip.parse()?), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_ip(ip.parse()?), "{ip}");
        }
        for url in [
            "http://example.com/a",
            "https://user@example.com/a",
            "https://example.com:8443/a",
            "https://example.com/a?token=x",
            "https://example.com/a#x",
            "file:///tmp/repo",
        ] {
            assert!(validate_url(url).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tls_tests {
    use super::*;
    use anyhow::{Context, Result, ensure};
    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, StatusCode, header},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use base64::Engine;
    use hyper_util::{rt::TokioIo, service::TowerToHyperService};
    use std::{collections::BTreeMap, fmt::Write, path::PathBuf};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            self,
            pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        },
    };

    const CERT: &[u8] = include_bytes!("../../../tests/fixtures/import-tls/cert.der");
    const KEY: &[u8] = include_bytes!("../../../tests/fixtures/import-tls/key.der");
    const HOST: &str = "import-origin.test";
    const ADVERTISEMENT: &str = "application/x-git-upload-pack-advertisement";
    const TEST_LIMIT: u64 = 4 * 1024 * 1024;

    struct Origin {
        address: SocketAddr,
        cert: tempfile::NamedTempFile,
        connections: Arc<AtomicU64>,
        credentials_seen: Arc<AtomicBool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Origin {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Origin {
        fn url(&self, host: &str, path: &str) -> Result<reqwest::Url> {
            Ok(reqwest::Url::parse(&format!(
                "https://{host}:{}{path}",
                self.address.port()
            ))?)
        }

        async fn source(&self, host: &str, limit: u64) -> Result<Source> {
            let addresses = vec![self.address];
            let probe = probe_client(host, &addresses)
                .add_root_certificate(reqwest::Certificate::from_der(CERT)?)
                .build()?;
            let mut source =
                Source::with_addresses(self.url(host, "/source")?, addresses, probe, limit)
                    .await
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            source.test_ca = Some(self.cert.path().to_path_buf());
            Ok(source)
        }
    }

    async fn origin(router: Router) -> Result<Origin> {
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(CERT)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
        )?;
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let connections = Arc::new(AtomicU64::new(0));
        let credentials_seen = Arc::new(AtomicBool::new(false));
        let counted_connections = connections.clone();
        let observed_headers = credentials_seen.clone();
        let router = router.layer(axum::middleware::from_fn(
            move |request: Request<Body>, next: axum::middleware::Next| {
                let observed_headers = observed_headers.clone();
                async move {
                    if request.headers().contains_key(header::AUTHORIZATION)
                        || request.headers().contains_key(header::COOKIE)
                    {
                        observed_headers.store(true, Ordering::Relaxed);
                    }
                    next.run(request).await
                }
            },
        ));
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = clients.join_next() => {}
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        counted_connections.fetch_add(1, Ordering::Relaxed);
                        let acceptor = acceptor.clone();
                        let service = TowerToHyperService::new(router.clone());
                        clients.spawn(async move {
                            if let Ok(tls) = acceptor.accept(stream).await {
                                let _ = hyper::server::conn::http1::Builder::new()
                                    .serve_connection(TokioIo::new(tls), service)
                                    .await;
                            }
                        });
                    }
                }
            }
        });
        let cert = tempfile::NamedTempFile::new()?;
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode(CERT);
        for line in encoded.as_bytes().chunks(64) {
            writeln!(pem, "{}", std::str::from_utf8(line)?)?;
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        std::fs::write(cert.path(), pem)?;
        Ok(Origin {
            address,
            cert,
            connections,
            credentials_seen,
            task,
        })
    }

    #[derive(Clone)]
    struct Smart {
        path: PathBuf,
        gzip_requests: Arc<AtomicU64>,
        rejected_fetches: Option<Arc<AtomicU64>>,
    }

    impl Smart {
        fn new(path: &Path) -> Self {
            Self {
                path: path.into(),
                gzip_requests: Arc::new(AtomicU64::new(0)),
                rejected_fetches: None,
            }
        }

        fn router(&self) -> Router {
            Router::new()
                .route("/source/info/refs", get(advertise))
                .route("/source/git-upload-pack", post(upload_pack))
                .with_state(self.clone())
        }
    }

    fn upload_command(state: &Smart, headers: &http::HeaderMap) -> tokio::process::Command {
        let mut command = git(&state.path);
        command.args(["upload-pack", "--stateless-rpc"]);
        if let Some(protocol) = headers.get("git-protocol").and_then(|p| p.to_str().ok()) {
            command.env("GIT_PROTOCOL", protocol);
        }
        command
    }

    async fn advertise(State(state): State<Smart>, headers: http::HeaderMap) -> Response {
        let mut command = upload_command(&state, &headers);
        command.arg("--advertise-refs").arg(&state.path);
        match output(command, 1024 * 1024).await {
            Ok(advertised) => {
                let mut bytes = Vec::new();
                gitcask_git::pkt::encode_data(&mut bytes, b"# service=git-upload-pack\n");
                gitcask_git::pkt::encode_flush(&mut bytes);
                bytes.extend(advertised);
                ([(header::CONTENT_TYPE, ADVERTISEMENT)], bytes).into_response()
            }
            Err(error) => error.into_response(),
        }
    }

    async fn upload_pack(State(state): State<Smart>, request: Request<Body>) -> Response {
        let mut command = upload_command(&state, request.headers());
        command.arg(&state.path);
        let gzip = request
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v == "gzip");
        let Ok(mut body) = to_bytes(request.into_body(), 1024 * 1024)
            .await
            .map(|b| b.to_vec())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if gzip {
            let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(body.as_slice());
            let mut decoded = Vec::new();
            if decoder.read_to_end(&mut decoded).await.is_err() {
                return StatusCode::BAD_REQUEST.into_response();
            }
            body = decoded;
            state.gzip_requests.fetch_add(1, Ordering::Relaxed);
        } else if body.starts_with(&[0x1f, 0x8b]) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if let Some(rejected) = &state.rejected_fetches
            && body.windows(b"want ".len()).any(|part| part == b"want ")
        {
            rejected.fetch_add(1, Ordering::Relaxed);
            return StatusCode::BAD_REQUEST.into_response();
        }
        match output_input(command, 4 * 1024 * 1024, Some(&body)).await {
            Ok(pack) => (
                [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
                pack,
            )
                .into_response(),
            Err(error) => error.into_response(),
        }
    }

    async fn git_output(path: &Path, args: &[&str], input: Option<&[u8]>) -> Result<String> {
        let mut command = git(path);
        command.args(args);
        match run(command, 1024 * 1024, input).await {
            Ok(out) => Ok(String::from_utf8(out)?),
            Err(error) => {
                anyhow::bail!("git {args:?}: {} ({})", error.error.message(), error.stderr)
            }
        }
    }

    async fn repo() -> Result<TempDir> {
        let repo = tempfile::tempdir()?;
        git_output(
            repo.path(),
            &[
                "init",
                "--bare",
                "--initial-branch=tip-0",
                "--object-format=sha1",
            ],
            None,
        )
        .await?;
        Ok(repo)
    }

    async fn populate(path: &Path, tips: usize, tags: usize) -> Result<()> {
        let mut commands = String::from("feature done\n");
        for i in 0..tips {
            let message = format!("tip {i}\n");
            write!(
                commands,
                "commit refs/heads/tip-{i}\nmark :{}\ncommitter Synthetic <git@example.test> 1234567890 +0000\ndata {}\n{message}\n",
                i + 1,
                message.len()
            )?;
        }
        for i in 0..tags {
            let message = format!("tag {i}\n");
            write!(
                commands,
                "tag annotated-{i}\nfrom :1\ntagger Synthetic <git@example.test> 1234567890 +0000\ndata {}\n{message}\n",
                message.len()
            )?;
        }
        commands.push_str("done\n");
        git_output(path, &["fast-import", "--quiet"], Some(commands.as_bytes())).await?;
        Ok(())
    }

    fn lines_to_refs(text: &str) -> BTreeMap<&str, &str> {
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(oid, name)| name.starts_with("refs/").then_some((name, oid)))
            .collect()
    }

    async fn list(source: &Source, target: &Path) -> Result<String> {
        Ok(String::from_utf8(
            source
                .list(target, 1024 * 1024)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?,
        )?)
    }

    async fn verify_fetch(
        source: &Source,
        target: &Path,
        expected: &BTreeMap<&str, &str>,
    ) -> Result<()> {
        let tips: Vec<_> = expected
            .iter()
            .filter(|(name, _)| !name.ends_with("^{}"))
            .map(|(_, oid)| (*oid).to_owned())
            .collect();
        source
            .fetch(target, &tips)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let imported = git_output(target, &["show-ref", "--dereference"], None).await?;
        let imported = imported.replace(' ', "\t");
        let refs = lines_to_refs(&imported);
        ensure!(refs.len() == expected.len());
        for (i, (name, oid)) in expected
            .iter()
            .filter(|(name, _)| !name.ends_with("^{}"))
            .enumerate()
        {
            let imported_name = format!("refs/import/{i}");
            ensure!(refs.get(imported_name.as_str()) == Some(oid), "{name}");
            if let Some(peeled) = expected.get(format!("{name}^{{}}").as_str()) {
                ensure!(
                    refs.get(format!("{imported_name}^{{}}").as_str()) == Some(peeled),
                    "{name}"
                );
            }
        }
        git_output(target, &["fsck", "--full", "--no-dangling"], None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn real_git_fetch_preserves_refs_across_the_gzip_boundary() -> Result<()> {
        for (tips, tags) in [(1, 0), (18, 0), (19, 0), (1024, 0), (1, 64)] {
            let upstream = repo().await?;
            populate(upstream.path(), tips, tags).await?;
            let smart = Smart::new(upstream.path());
            let origin = origin(smart.router()).await?;
            let source = origin.source(HOST, TEST_LIMIT).await?;
            let target = repo().await?;
            let listing = list(&source, target.path()).await?;
            ensure!(listing.contains("ref: refs/heads/tip-0\tHEAD"));
            let expected = git_output(upstream.path(), &["show-ref", "--dereference"], None)
                .await?
                .replace(' ', "\t");
            let expected = lines_to_refs(&expected);
            ensure!(
                lines_to_refs(&listing) == expected,
                "{tips} tips, {tags} tags"
            );
            let head = expected
                .get("refs/heads/tip-0")
                .context("source HEAD branch")?;
            ensure!(listing.lines().any(|line| line == format!("{head}\tHEAD")));
            let before_fetch = smart.gzip_requests.load(Ordering::Relaxed);
            verify_fetch(&source, target.path(), &expected).await?;
            if tips >= 19 || tags >= 64 {
                ensure!(
                    smart.gzip_requests.load(Ordering::Relaxed) > before_fetch,
                    "git fetch with {tips} tips and {tags} tags must send gzip"
                );
            }
            ensure!(!origin.credentials_seen.load(Ordering::Relaxed));
        }
        Ok(())
    }

    #[tokio::test]
    async fn fetch_keeps_pinned_oids_after_source_branch_moves() -> Result<()> {
        let upstream = repo().await?;
        populate(upstream.path(), 1, 0).await?;
        git_output(upstream.path(), &[
            "fast-import", "--quiet",
        ], Some(b"commit refs/heads/tip-0\ncommitter Synthetic <git@example.test> 1234567890 +0000\ndata 7\npinned\nfrom refs/heads/tip-0^0\n\n")).await?;
        let pin = git_output(upstream.path(), &["rev-parse", "refs/heads/tip-0"], None).await?;
        git_output(
            upstream.path(),
            &[
                "-c",
                "user.name=Synthetic",
                "-c",
                "user.email=git@example.test",
                "tag",
                "-a",
                "pinned",
                "-m",
                "annotated",
            ],
            None,
        )
        .await?;
        let origin = origin(Smart::new(upstream.path()).router()).await?;
        let target = repo().await?;
        let source = origin.source(HOST, TEST_LIMIT).await?;
        let listing = list(&source, target.path()).await?;
        let expected = lines_to_refs(&listing);
        ensure!(expected.get("refs/heads/tip-0") == Some(&pin.trim()));
        ensure!(expected.get("refs/tags/pinned^{}") == Some(&pin.trim()));
        git_output(upstream.path(), &[
            "fast-import", "--quiet",
        ], Some(b"commit refs/heads/tip-0\ncommitter Synthetic <git@example.test> 1234567890 +0000\ndata 6\nnewer\nfrom refs/heads/tip-0^0\n\n")).await?;
        ensure!(
            git_output(upstream.path(), &["rev-parse", "refs/heads/tip-0"], None).await? != pin
        );
        let source = origin.source(HOST, TEST_LIMIT).await?;
        verify_fetch(&source, target.path(), &expected).await?;
        ensure!(
            git_output(
                target.path(),
                &["rev-list", "--count", "refs/import/0"],
                None
            )
            .await?
            .trim()
                == "2"
        );
        Ok(())
    }

    fn import_failure<T>(result: Result<T, ApiError>, expected: ImportFailure) -> Result<Response> {
        match result {
            Err(error @ ApiError::Import(actual)) if actual == expected => {
                Ok(error.into_response())
            }
            Err(error) => anyhow::bail!("expected {}, got {}", expected.code(), error.message()),
            Ok(_) => anyhow::bail!("expected {}, got success", expected.code()),
        }
    }

    #[tokio::test]
    async fn tls_limits_and_certificate_hostname_are_enforced() -> Result<()> {
        let upstream = repo().await?;
        populate(upstream.path(), 1, 0).await?;
        let origin = origin(Smart::new(upstream.path()).router()).await?;
        let limited = origin.source(HOST, 8).await?;
        let response = import_failure(
            limited.list(upstream.path(), 65536).await,
            ImportFailure::TooLarge,
        )?;
        ensure!(response.status() == StatusCode::PAYLOAD_TOO_LARGE);
        let wrong_host = origin.source("wrong-host.test", TEST_LIMIT).await?;
        import_failure(
            wrong_host.list(upstream.path(), 65536).await,
            ImportFailure::SourceUnavailable,
        )?;
        ensure!(origin.connections.load(Ordering::Relaxed) >= 3);
        ensure!(!origin.credentials_seen.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn discovery_classifies_source_failures_without_following_redirects() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let redirect_target = origin(Router::new()).await?;
        let location = redirect_target.url(HOST, "/redirect-target")?.to_string();
        for (status, expected) in [
            (StatusCode::FOUND, ImportFailure::SourceRedirected),
            (StatusCode::UNAUTHORIZED, ImportFailure::SourceNotAccessible),
            (StatusCode::FORBIDDEN, ImportFailure::SourceNotAccessible),
            (StatusCode::NOT_FOUND, ImportFailure::SourceNotAccessible),
            (StatusCode::OK, ImportFailure::SourceNotSmartHttp),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ImportFailure::SourceUnavailable,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                ImportFailure::SourceUnavailable,
            ),
        ] {
            let location = location.clone();
            let router = Router::new().route(
                "/source/info/refs",
                get(move || async move {
                    (
                        status,
                        [
                            (header::LOCATION, location),
                            (header::CONTENT_TYPE, "text/html".into()),
                        ],
                        "<html>synthetic source</html>",
                    )
                }),
            );
            let origin = origin(router).await?;
            let source = origin.source(HOST, TEST_LIMIT).await?;
            import_failure(source.list(scratch.path(), 65536).await, expected)?;
            ensure!(origin.connections.load(Ordering::Relaxed) == 2, "{status}");
            ensure!(!origin.credentials_seen.load(Ordering::Relaxed), "{status}");
        }
        ensure!(redirect_target.connections.load(Ordering::Relaxed) == 0);

        let closed = TcpListener::bind("127.0.0.1:0").await?;
        let address = closed.local_addr()?;
        drop(closed);
        let source = Source::with_addresses(
            redirect_target.url(HOST, "/source")?,
            vec![address],
            probe_client(HOST, &[address]).build()?,
            TEST_LIMIT,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        import_failure(
            source.list(scratch.path(), 65536).await,
            ImportFailure::SourceUnavailable,
        )?;

        let empty = repo().await?;
        let empty_origin = origin(Smart::new(empty.path()).router()).await?;
        let source = empty_origin.source(HOST, TEST_LIMIT).await?;
        import_failure(
            source.list(scratch.path(), 65536).await,
            ImportFailure::SourceEmpty,
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn smart_discovery_then_upload_pack_400_is_retryable() -> Result<()> {
        let upstream = repo().await?;
        populate(upstream.path(), 19, 0).await?;
        let attempts = Arc::new(AtomicU64::new(0));
        let smart = Smart {
            rejected_fetches: Some(attempts.clone()),
            ..Smart::new(upstream.path())
        };
        let origin = origin(smart.router()).await?;
        let source = origin.source(HOST, TEST_LIMIT).await?;
        let target = repo().await?;
        let advertised = list(&source, target.path()).await?;
        let tips: Vec<_> = lines_to_refs(&advertised)
            .values()
            .map(|oid| (*oid).to_owned())
            .collect();
        ensure!(tips.len() == 19);
        let before_fetch = smart.gzip_requests.load(Ordering::Relaxed);
        let response = import_failure(
            source.fetch(target.path(), &tips).await,
            ImportFailure::SourceFetchFailed,
        )?;
        ensure!(response.status() == StatusCode::SERVICE_UNAVAILABLE);
        ensure!(response.headers().contains_key(header::RETRY_AFTER));
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
        ensure!(body["retryable"] == true);
        ensure!(attempts.load(Ordering::Relaxed) > 0);
        ensure!(smart.gzip_requests.load(Ordering::Relaxed) > before_fetch);
        ensure!(!origin.credentials_seen.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn damaged_advertisement_can_be_retried() -> Result<()> {
        let upstream = repo().await?;
        populate(upstream.path(), 1, 0).await?;
        let attempts = Arc::new(AtomicU64::new(0));
        let get_count = attempts.clone();
        let router = Router::new()
            .route(
                "/source/info/refs",
                get(move |State(state): State<Smart>, headers| async move {
                    if get_count.fetch_add(1, Ordering::Relaxed) == 0 {
                        return (
                            [(header::CONTENT_TYPE, ADVERTISEMENT)],
                            "damaged advertisement",
                        )
                            .into_response();
                    }
                    advertise(State(state), headers).await
                }),
            )
            .route("/source/git-upload-pack", post(upload_pack))
            .with_state(Smart::new(upstream.path()));
        let origin = origin(router).await?;
        let source = origin.source(HOST, TEST_LIMIT).await?;
        let scratch = tempfile::tempdir()?;
        import_failure(
            source.list(scratch.path(), 65536).await,
            ImportFailure::SourceFetchFailed,
        )?;
        ensure!(!list(&source, scratch.path()).await?.is_empty());
        ensure!(attempts.load(Ordering::Relaxed) == 3);
        Ok(())
    }

    async fn proxy_request(
        source: &Source,
        head: &[u8],
        status: &str,
    ) -> Result<BufReader<TcpStream>> {
        let address = source
            .proxy
            .strip_prefix("http://")
            .context("loopback proxy URL")?;
        let mut stream = TcpStream::connect(address).await?;
        stream.write_all(head).await?;
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_line(&mut line)).await??;
        ensure!(line.starts_with(status), "{line:?}");
        while line != "\r\n" {
            line.clear();
            let len =
                tokio::time::timeout(Duration::from_secs(2), stream.read_line(&mut line)).await??;
            ensure!(len > 0, "incomplete proxy response");
        }
        Ok(stream)
    }

    #[tokio::test]
    async fn tunnel_rejects_other_targets_and_malformed_requests_before_dial() -> Result<()> {
        let upstream = TcpListener::bind("127.0.0.1:0").await?;
        let source = raw_source(&upstream, TEST_LIMIT).await?;
        let oversized = format!(
            "CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nX-Test: {}\r\n\r\n",
            "x".repeat(MAX_CONNECT_HEAD)
        );
        for head in [
            "CONNECT different.test:443 HTTP/1.1\r\nHost: different.test:443\r\n\r\n",
            "CONNECT import-origin.test:8443 HTTP/1.1\r\nHost: import-origin.test:8443\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: import-origin.test\r\n\r\n",
            "CONNECT import-origin.test:443 HTTP/1.1\r\nHost: import-origin.test:443\r\nInvalid header\r\n\r\n",
            "CONNECT import-origin.test:443 HTTP/1.1\r\n\r\n",
            "CONNECT import-origin.test:443 HTTP/1.1\r\nHost: import-origin.test:443\r\nHost: import-origin.test:443\r\n\r\n",
            oversized.as_str(),
        ] {
            proxy_request(&source, head.as_bytes(), "HTTP/1.1 403").await?;
        }
        ensure!(
            tokio::time::timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    async fn raw_source(upstream: &TcpListener, limit: u64) -> Result<Source> {
        let address = upstream.local_addr()?;
        Source::with_addresses(
            validate_url(&format!("https://{HOST}/source"))
                .map_err(|error| anyhow::anyhow!("{error:?}"))?,
            vec![address],
            probe_client(HOST, &[address]).build()?,
            limit,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))
    }

    async fn connect(source: &Source) -> Result<BufReader<TcpStream>> {
        proxy_request(
            source,
            format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n").as_bytes(),
            "HTTP/1.1 200",
        )
        .await
    }

    #[tokio::test]
    async fn tunnel_dials_the_pinned_address_and_propagates_half_close() -> Result<()> {
        let upstream = TcpListener::bind("127.0.0.1:0").await?;
        let source = raw_source(&upstream, TEST_LIMIT).await?;
        let mut client = connect(&source).await?;
        let (mut server, _) = upstream.accept().await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            client.write_all(b"request").await?;
            client.shutdown().await?;
            let mut request = Vec::new();
            server.read_to_end(&mut request).await?;
            ensure!(request == b"request");
            server.write_all(b"response").await?;
            server.shutdown().await?;
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await?;
            ensure!(reply == b"response");
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn byte_budget_is_shared_across_connections_and_both_directions() -> Result<()> {
        let upstream = TcpListener::bind("127.0.0.1:0").await?;
        let source = raw_source(&upstream, 8).await?;
        let mut client = connect(&source).await?;
        let (mut server, _) = upstream.accept().await?;
        let mut other_client = connect(&source).await?;
        let (mut other_server, _) = upstream.accept().await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut buf = [0; 4];
            client.write_all(b"ping").await?;
            server.read_exact(&mut buf).await?;
            ensure!(&buf == b"ping");
            other_server.write_all(b"pong").await?;
            other_client.read_exact(&mut buf).await?;
            ensure!(&buf == b"pong");
            other_server.write_all(b"x").await?;
            ensure!(other_client.read(&mut buf).await? == 0);
            ensure!(client.read(&mut buf).await? == 0);
            ensure!(server.read(&mut buf).await? == 0);
            ensure!(source.state.bytes.load(Ordering::Relaxed) == 8);
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn dropping_source_closes_active_connections() -> Result<()> {
        let upstream = TcpListener::bind("127.0.0.1:0").await?;
        let source = raw_source(&upstream, TEST_LIMIT).await?;
        let mut client = connect(&source).await?;
        let (mut server, _) = upstream.accept().await?;
        let mut other_client = connect(&source).await?;
        let (mut other_server, _) = upstream.accept().await?;
        drop(source);
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut buf = [0; 1];
            ensure!(client.read(&mut buf).await? == 0);
            ensure!(server.read(&mut buf).await? == 0);
            ensure!(other_client.read(&mut buf).await? == 0);
            ensure!(other_server.read(&mut buf).await? == 0);
            Ok(())
        })
        .await?
    }
}

#[cfg(all(test, unix))]
mod pipe_tests {
    use super::*;
    #[tokio::test]
    async fn output_overflow_interrupts_a_producer_without_waiting_for_eof() -> anyhow::Result<()> {
        let mut producer = tokio::process::Command::new("/usr/bin/yes");
        producer
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(1), output(producer, 128)).await?;
        assert!(matches!(result, Err(ApiError::PayloadTooLarge)));
        Ok(())
    }
}
