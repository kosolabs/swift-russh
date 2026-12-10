use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::{PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{Channel, Disconnect, Preferred, cipher};
use tokio::net::TcpStream;
use tokio::sync::RwLock;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::{ConnectionFailureKind, Result, RusshError};
use crate::keys::PrivateKey;
use crate::runtime::{Cancellation, run, run_until_cancelled};

static CIPHERS: &[cipher::Name] = &[
    cipher::AES_128_GCM,
    cipher::AES_256_GCM,
    cipher::CHACHA20_POLY1305,
    cipher::AES_256_CTR,
    cipher::AES_192_CTR,
    cipher::AES_128_CTR,
];

const KEEPALIVE_MAX: usize = 3;

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostKey {
    pub key_type: String,
    pub blob: Vec<u8>,
}

impl HostKey {
    fn from(key: &PublicKey) -> Option<Self> {
        Some(Self { key_type: key.algorithm().as_str().to_owned(), blob: key.to_bytes().ok()? })
    }
}

pub(crate) struct ClientHandler {
    host_key: Arc<Mutex<Option<HostKey>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let key = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => HostKey::from(key),
            PublicKeyOrCertificate::Certificate(certificate) => {
                HostKey::from(&PublicKey::from(certificate.public_key().clone()))
            }
        };
        *self.host_key.lock().unwrap() = key;
        Ok(true)
    }
}

pub(crate) struct SessionInner {
    handle: RwLock<Option<Handle<ClientHandler>>>,
    closed: AtomicBool,
    host_key: Arc<Mutex<Option<HostKey>>>,
    cancellation: CancellationToken,
    pub(crate) timeout: Duration,
}

impl SessionInner {
    pub(crate) fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(RusshError::closed("SSH session is closed"));
        }
        Ok(())
    }

    pub(crate) async fn open_channel(&self) -> Result<Channel<Msg>> {
        self.check_open()?;
        let guard = self.handle.read().await;
        let handle = guard.as_ref().ok_or_else(|| RusshError::closed("SSH session is closed"))?;
        if handle.is_closed() {
            return Err(RusshError::connection_failed(ConnectionFailureKind::Lost, "Connection lost"));
        }
        Ok(handle.channel_open_session().await?)
    }

    async fn is_connected(&self) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        self.handle.read().await.as_ref().is_some_and(|handle| !handle.is_closed())
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let handle = self.handle.write().await.take();
        if let Some(handle) = handle {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        }
    }

    async fn authenticate(&self, auth: Auth) -> Result<()> {
        self.check_open()?;
        let mut guard = self.handle.write().await;
        let handle = guard.as_mut().ok_or_else(|| RusshError::closed("SSH session is closed"))?;
        let result = match auth {
            Auth::None { user } => handle.authenticate_none(user).await?,
            Auth::Password { user, password } => {
                handle.authenticate_password(user, password).await?
            }
            Auth::PublicKey { user, key } => {
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                handle.authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash)).await?
            }
        };
        if !result.success() {
            return Err(RusshError::AuthenticationFailed {
                message: "Access denied: authentication failed".into(),
            });
        }
        Ok(())
    }
}

enum Auth {
    None { user: String },
    Password { user: String, password: String },
    PublicKey { user: String, key: Arc<russh::keys::PrivateKey> },
}

#[derive(uniffi::Object)]
pub struct Session {
    pub(crate) inner: Arc<SessionInner>,
}

/// Cancelling `cancellation` stops the connection attempt, and later any login
/// still waiting for the server.
#[uniffi::export]
pub async fn connect(
    host: String,
    port: u16,
    timeout_secs: u64,
    cancellation: Arc<Cancellation>,
) -> Result<Arc<Session>> {
    let token = cancellation.token.clone();
    run_until_cancelled(token.clone(), async move {
        let timeout_duration = Duration::from_secs(timeout_secs.max(1));
        let stream = connect_tcp(&host, port, timeout_duration).await?;
        let host_key = Arc::new(Mutex::new(None));
        let handler = ClientHandler { host_key: host_key.clone() };
        let handle = timeout(
            timeout_duration,
            client::connect_stream(Arc::new(config(timeout_duration)), stream, handler),
        )
        .await
        .map_err(|_| {
            RusshError::connection_failed(
                ConnectionFailureKind::TimedOut,
                format!("Timed out connecting to {host}"),
            )
        })??;
        Ok(Arc::new(Session {
            inner: Arc::new(SessionInner {
                handle: RwLock::new(Some(handle)),
                closed: AtomicBool::new(false),
                host_key,
                cancellation: token,
                timeout: timeout_duration,
            }),
        }))
    })
    .await
}

fn config(timeout: Duration) -> client::Config {
    let keepalive = (timeout / (KEEPALIVE_MAX as u32 + 1)).max(Duration::from_secs(1));
    client::Config {
        preferred: Preferred { cipher: Cow::Borrowed(CIPHERS), ..Default::default() },
        keepalive_interval: Some(keepalive),
        keepalive_max: KEEPALIVE_MAX,
        nodelay: true,
        ..Default::default()
    }
}

async fn connect_tcp(host: &str, port: u16, timeout_duration: Duration) -> Result<TcpStream> {
    let addresses = timeout(timeout_duration, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| {
            RusshError::connection_failed(
                ConnectionFailureKind::TimedOut,
                format!("Timed out resolving {host}"),
            )
        })?
        .map_err(|error| {
            RusshError::connection_failed(
                ConnectionFailureKind::UnknownHost,
                format!("Failed to resolve hostname {host}: {error}"),
            )
        })?;

    let mut failures = Vec::new();
    for address in addresses {
        let (kind, reason) = match timeout(timeout_duration, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => (ConnectionFailureKind::of(&error), error.to_string()),
            Err(_) => (ConnectionFailureKind::TimedOut, "Timed out".to_owned()),
        };
        failures.push(ConnectFailure { address, kind, reason });
    }
    Err(connect_error(host, port, &failures))
}

struct ConnectFailure {
    address: SocketAddr,
    kind: ConnectionFailureKind,
    reason: String,
}

fn connect_error(host: &str, port: u16, failures: &[ConnectFailure]) -> RusshError {
    let Some(kind) = failures.iter().map(|failure| failure.kind).max_by_key(|kind| kind.progress())
    else {
        return RusshError::connection_failed(
            ConnectionFailureKind::UnknownHost,
            format!("No addresses found for {host}"),
        );
    };
    let attempts: Vec<String> =
        failures.iter().map(|failure| format!("{}: {}", failure.address, failure.reason)).collect();
    RusshError::connection_failed(
        kind,
        format!("Failed to connect to {host}:{port}: {}", attempts.join("; ")),
    )
}

#[uniffi::export]
impl Session {
    pub fn host_key(&self) -> Result<HostKey> {
        self.inner.check_open()?;
        self.inner
            .host_key
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| RusshError::invalid_state("Server did not provide a host key"))
    }

    pub async fn is_connected(&self) -> bool {
        let inner = self.inner.clone();
        run(async move { inner.is_connected().await }).await
    }

    pub async fn close(&self) {
        let inner = self.inner.clone();
        run(async move { inner.close().await }).await
    }

    pub async fn authenticate_none(&self, user: String) -> Result<()> {
        self.authenticate(Auth::None { user }).await
    }

    pub async fn authenticate_password(&self, user: String, password: String) -> Result<()> {
        self.authenticate(Auth::Password { user, password }).await
    }

    pub async fn authenticate_key(&self, user: String, key: Arc<PrivateKey>) -> Result<()> {
        self.authenticate(Auth::PublicKey { user, key: key.key.clone() }).await
    }
}

impl Session {
    async fn authenticate(&self, auth: Auth) -> Result<()> {
        let inner = self.inner.clone();
        run_until_cancelled(self.inner.cancellation.clone(), async move {
            inner.authenticate(auth).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use russh::server;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    use super::*;
    use ConnectionFailureKind::*;

    fn failures(kinds: &[ConnectionFailureKind]) -> Vec<ConnectFailure> {
        kinds
            .iter()
            .enumerate()
            .map(|(index, &kind)| ConnectFailure {
                address: SocketAddr::from(([192, 168, 1, index as u8], 22)),
                kind,
                reason: format!("{kind:?}"),
            })
            .collect()
    }

    fn kind_and_message(error: RusshError) -> (ConnectionFailureKind, String) {
        match error {
            RusshError::ConnectionFailed { kind, message } => (kind, message),
            other => panic!("Expected ConnectionFailed, got {other:?}"),
        }
    }

    // A dual-stack host whose IPv6 route is broken must still report what its IPv4
    // address said, whichever order the resolver returned them in.
    #[test]
    fn reports_the_address_that_got_furthest() {
        let cases: [(&[ConnectionFailureKind], ConnectionFailureKind); 6] = [
            (&[Unreachable, Refused], Refused),
            (&[Refused, Unreachable], Refused),
            (&[Unreachable, TimedOut], TimedOut),
            (&[TimedOut, Refused], Refused),
            (&[Unreachable, Other], Other),
            (&[Unreachable, Unreachable], Unreachable),
        ];
        for (kinds, expected) in cases {
            let (kind, _) = kind_and_message(connect_error("host", 22, &failures(kinds)));
            assert_eq!(kind, expected, "{kinds:?}");
        }
    }

    #[test]
    fn message_names_every_address_tried() {
        let failures = [
            ConnectFailure {
                address: "[fd00::1]:22".parse().unwrap(),
                kind: Unreachable,
                reason: "No route to host".into(),
            },
            ConnectFailure {
                address: "192.168.1.2:22".parse().unwrap(),
                kind: Unreachable,
                reason: "No route to host".into(),
            },
        ];
        let (_, message) = kind_and_message(connect_error("avocado.local", 22, &failures));
        assert!(message.contains("[fd00::1]:22: No route to host"), "{message}");
        assert!(message.contains("192.168.1.2:22: No route to host"), "{message}");
    }

    #[test]
    fn no_addresses_is_an_unknown_host() {
        let (kind, _) = kind_and_message(connect_error("host", 22, &[]));
        assert_eq!(kind, UnknownHost);
    }

    struct NeverAnswersLogin {
        asked: Arc<Notify>,
    }

    impl server::Handler for NeverAnswersLogin {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> std::result::Result<server::Auth, Self::Error> {
            self.asked.notify_one();
            std::future::pending().await
        }
    }

    /// Serves one client. The returned task ends when the client hangs up.
    async fn serve_without_answering_login(asked: Arc<Notify>) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = include_str!("../../Tests/Data/id_ed25519");
        let config = server::Config {
            keys: vec![russh::keys::decode_secret_key(key, None).unwrap()],
            ..Default::default()
        };
        let until_hang_up = tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let (mut from_client, mut to_client) = client.into_split();
            let (near, far) = tokio::io::duplex(64 * 1024);
            let (mut from_server, mut to_server) = tokio::io::split(near);
            tokio::spawn(async move { tokio::io::copy(&mut from_server, &mut to_client).await });
            tokio::spawn(server::run_stream(Arc::new(config), far, NeverAnswersLogin { asked }));
            let _ = tokio::io::copy(&mut from_client, &mut to_server).await;
        });
        (port, until_hang_up)
    }

    #[tokio::test]
    async fn cancelling_a_login_the_server_never_answers_lets_the_session_close() {
        let asked = Arc::new(Notify::new());
        let (port, until_hang_up) = serve_without_answering_login(asked.clone()).await;
        let cancellation = Cancellation::new();
        let session = connect("127.0.0.1".into(), port, 60, cancellation.clone()).await.unwrap();

        let login = {
            let session = session.clone();
            tokio::spawn(async move { session.authenticate_none("user".into()).await })
        };
        asked.notified().await;
        cancellation.cancel();

        timeout(Duration::from_secs(5), async {
            let result = login.await.unwrap();
            assert!(matches!(result, Err(RusshError::Closed { .. })), "{result:?}");
            session.close().await;
            until_hang_up.await.unwrap();
        })
        .await
        .expect("cancelling should end the login and free the connection");
    }
}
