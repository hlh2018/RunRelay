use crate::protocol::{Reply, Request};
use anyhow::{Context, Result, bail, ensure};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use tempfile::NamedTempFile;

const SERVICE: &str = "runrelay.internal";
const MAX_FRAME: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

// Keep the Windows build independent of CMake. ring provides conventional TLS 1.3.
#[expect(deprecated, reason = "ring does not offer post-quantum key exchange")]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub(crate) fn init(home: &Path, role: &str) -> Result<Value> {
    fs::create_dir_all(home)?;
    let key = home.join(format!("{role}.key"));
    let cert = home.join(format!("{role}.der"));
    ensure!(
        !key.try_exists()? && !cert.try_exists()?,
        "identity already exists"
    );
    let pair = rcgen::generate_simple_self_signed(vec![SERVICE.to_owned()])?;
    let mut secret = NamedTempFile::new_in(home)?;
    secret.write_all(&pair.signing_key.serialize_der())?;
    secret.persist_noclobber(&key)?;
    let der = pair.cert.der().as_ref();
    let mut public = NamedTempFile::new_in(home)?;
    public.write_all(der)?;
    public.persist_noclobber(&cert)?;
    Ok(json!({"certificate": cert, "sha256":format!("{:x}",Sha256::digest(der))}))
}

fn load(home: &Path, name: &str) -> Result<Vec<u8>> {
    let path = home.join(name);
    fs::read(&path).with_context(|| {
        format!(
            "read {} (check init and certificate pairing)",
            path.display()
        )
    })
}

fn key(home: &Path, name: &str) -> Result<PrivateKeyDer<'static>> {
    Ok(PrivatePkcs8KeyDer::from(load(home, name)?).into())
}

fn trust(home: &Path, name: &str) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(load(home, name)?))?;
    Ok(roots)
}

fn send(stream: &mut impl Write, msg: &impl Serialize) -> Result<()> {
    let buf = serde_json::to_vec(msg)?;
    ensure!(buf.len() <= MAX_FRAME, "frame too large");
    stream.write_all(&(buf.len() as u32).to_be_bytes())?;
    stream.write_all(&buf)?;
    stream.flush()?;
    Ok(())
}

fn receive<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    ensure!((1..=MAX_FRAME).contains(&length), "invalid frame length");
    let mut buf = vec![0; length];
    stream.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

fn configure(socket: &TcpStream) -> Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    Ok(())
}

pub(crate) struct Session {
    config: Arc<ClientConfig>,
    addr: String,
    retries: u8,
    connection: Option<Connection>,
}

pub(crate) struct Connection {
    stream: StreamOwned<ClientConnection, TcpStream>,
    disconnected: bool,
}

fn transient(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::TimedOut
                | ErrorKind::UnexpectedEof
                | ErrorKind::WouldBlock
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
        )
    })
}

impl Session {
    pub fn new(home: &Path, addr: &str, retries: u8) -> Result<Self> {
        let config = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(trust(home, "server.der")?)
            .with_client_auth_cert(
                vec![load(home, "client.der")?.into()],
                key(home, "client.key")?,
            )?;
        Ok(Self {
            config: config.into(),
            addr: addr.into(),
            retries,
            connection: None,
        })
    }

    pub fn call(&mut self, request: Request) -> Result<Reply> {
        self.with_retry(|conn| conn.call(&request))
    }

    // Replay a read, or the entire Begin/Put/Start sequence. A Put alone is not idempotent.
    pub fn with_retry<T>(
        &mut self,
        mut operation: impl FnMut(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        loop {
            let result = self.connection().and_then(&mut operation);
            let Err(error) = &result else { return result };
            // File I/O inside a submit may have the same error kind as a socket error.
            let lost = self
                .connection
                .as_ref()
                .is_none_or(|conn| conn.disconnected);
            if self.retries == 0 || !lost || !transient(error) {
                return result;
            }
            self.connection = None;
            self.retries -= 1;
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn connection(&mut self) -> Result<&mut Connection> {
        if let Some(ref mut connection) = self.connection {
            return Ok(connection);
        }
        let mut last = None;
        for candidate in self.addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&candidate, Duration::from_secs(10)) {
                Ok(mut socket) => {
                    configure(&socket)?;
                    let mut client =
                        ClientConnection::new(self.config.clone(), SERVICE.try_into()?)?;
                    client
                        .complete_io(&mut socket)
                        .context("TLS handshake failed")?;
                    return Ok(self.connection.insert(Connection {
                        stream: StreamOwned::new(client, socket),
                        disconnected: false,
                    }));
                }
                Err(error) => last = Some(error),
            }
        }
        Err(last.context("no socket addresses resolved")?)
            .with_context(|| format!("cannot connect to {}", self.addr))
    }
}

impl Connection {
    pub fn call(&mut self, request: &Request) -> Result<Reply> {
        let reply = send(&mut self.stream, request)
            .context("sending request")
            .and_then(|()| receive(&mut self.stream).context("reading agent response"));
        self.disconnected = reply.is_err();
        match reply? {
            Reply::Error { error } => bail!("{error}"),
            reply => Ok(reply),
        }
    }
}

pub(crate) fn server_config(home: &Path) -> Result<ServerConfig> {
    let provider = provider();
    let verifier = WebPkiClientVerifier::builder_with_provider(
        trust(home, "client.der")?.into(),
        provider.clone(),
    )
    .build()?;
    Ok(ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![load(home, "server.der")?.into()],
            key(home, "server.key")?,
        )?)
}

pub(crate) fn serve(
    home: &Path,
    listen: &str,
    stop: Option<&AtomicBool>,
    ready: impl FnOnce(SocketAddr) -> Result<()>,
    handle: impl Fn(Request) -> Result<Reply> + Send + Sync + 'static,
) -> Result<()> {
    let config = Arc::new(server_config(home)?);
    let listener = TcpListener::bind(listen)?;
    if stop.is_some() {
        listener.set_nonblocking(true)?;
    }
    ready(listener.local_addr()?)?;
    let handle = Arc::new(handle);
    while !stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        let socket = match listener.accept() {
            Ok((socket, _)) => socket,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        // One reference per active connection, plus the listener's own.
        if Arc::strong_count(&handle) > 32 {
            continue;
        }
        let handle = handle.clone();
        // Winsock inherits nonblocking mode from the listening socket.
        if stop.is_some() {
            socket.set_nonblocking(false)?;
        }
        configure(&socket)?;
        let mut stream = StreamOwned::new(ServerConnection::new(config.clone())?, socket);
        thread::Builder::new().spawn(move || {
            while let Ok(request) = receive(&mut stream) {
                let reply = handle(request).unwrap_or_else(|err| Reply::Error {
                    error: format!("{err:#}"),
                });
                if send(&mut stream, &reply).is_err() {
                    break;
                }
            }
        })?;
    }
    Ok(())
}
