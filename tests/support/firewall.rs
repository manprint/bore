//! A server with a firewall directory that the tests write in, and visitors that
//! come from the many addresses of the loopback network.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use bore_cli::client::{Client, ProviderMeta};
use bore_cli::firewall::{Firewall, FirewallConfig};
use bore_cli::server::Server;
use bore_cli::vhost::{VhostConfig, VhostModeCfg};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::{self, Instant};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

#[path = "mmdb.rs"]
pub mod mmdb;
#[path = "web_transfer.rs"]
pub mod web;

pub use web::free_port;

/// Where each network is, in the database of these tests.
const PLACES: [(&str, u8, &str, &str); 3] = [
    ("127.1.0.0", 16, "IT", "EU"),
    ("127.2.0.0", 16, "FR", "EU"),
    ("127.3.0.0", 16, "US", "NA"),
];
pub const ITALY: &str = "127.1.0.1";
pub const FRANCE: &str = "127.2.0.1";
pub const AMERICA: &str = "127.3.0.1";
/// Nowhere. bore clients and the operator come from here.
pub const HOME: &str = "127.0.0.1";

pub const TOKEN: &str = "firewall-test-token";
pub const DOMAIN: &str = "bore.local";
/// Longer than anything here takes, also on a loaded machine.
pub const PATIENCE: Duration = Duration::from_secs(30);

pub trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}

/// How a visitor comes in.
#[derive(Clone, Copy, Debug)]
pub enum Door {
    Http,
    Https,
    /// The control port, which serves the vhosts too.
    Control,
}

pub const DOORS: [Door; 3] = [Door::Http, Door::Https, Door::Control];

pub struct Bench {
    files: tempfile::TempDir,
    certificate: String,
    pub control: u16,
    pub http: u16,
    pub https: u16,
    pub ssh: u16,
}

/// What a test may want different, before the server starts.
pub struct Setup {
    pub firewall: bool,
    pub vhost: Option<VhostConfig>,
    pub range: RangeInclusive<u16>,
    /// What bore clients must know.
    pub secret: Option<&'static str>,
    pub log: Option<PathBuf>,
    pub server: Box<dyn FnOnce(&mut Server) + Send>,
}

impl Bench {
    pub async fn start(files: &[(&str, &str)]) -> Result<Self> {
        Bench::start_with(files, |_| {}).await
    }

    pub async fn start_with(
        files: &[(&str, &str)],
        change: impl FnOnce(&mut Setup),
    ) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let names = vec![format!("*.{DOMAIN}"), DOMAIN.to_string()];
        let key = rcgen::generate_simple_self_signed(names)?;
        let (cert_file, key_file) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert_file, key.cert.pem())?;
        std::fs::write(&key_file, key.signing_key.serialize_pem())?;
        let bench = Bench {
            certificate: key.cert.pem(),
            control: free_port().await?,
            http: free_port().await?,
            https: free_port().await?,
            ssh: free_port().await?,
            files: dir,
        };
        std::fs::create_dir(bench.rules())?;
        std::fs::write(
            bench.rules().join("country.mmdb"),
            mmdb::country_db(&PLACES),
        )?;
        for (name, text) in files {
            bench.write(name, text)?;
        }
        let mut setup = Setup {
            firewall: true,
            vhost: Some(VhostConfig {
                base_domain: DOMAIN.to_string(),
                mode: VhostModeCfg::Auto,
                http_port: bench.http,
                https_port: bench.https,
                cert_file: Some(cert_file),
                key_file: Some(key_file),
                default_headers: BTreeMap::new(),
                default_response_headers: BTreeMap::new(),
                reservations: Vec::new(),
                forwarded_headers: true,
                trusted_proxies: Vec::new(),
            }),
            range: 1024..=65535,
            secret: None,
            log: None,
            server: Box::new(|_| {}),
        };
        change(&mut setup);

        let mut server = Server::new(setup.range, setup.secret);
        server.set_control_port(bench.control);
        server.set_bind_addr(HOME.parse()?);
        server.set_bind_tunnels(HOME.parse()?);
        server.set_admin_token(Some(TOKEN.to_string()));
        let has_vhosts = setup.vhost.is_some();
        if let Some(config) = setup.vhost {
            server.set_vhost(config)?;
        }
        (setup.server)(&mut server);
        if setup.firewall {
            let firewall = Firewall::start(FirewallConfig {
                dir: bench.rules(),
                data: None,
                log: setup.log,
            });
            server.set_firewall(firewall.await?);
        }
        tokio::spawn(server.listen());
        web::wait_port(bench.control, true).await;
        if has_vhosts {
            web::wait_port(bench.http, true).await;
            web::wait_port(bench.https, true).await;
        }
        Ok(bench)
    }

    pub fn rules(&self) -> PathBuf {
        self.files.path().join("firewall")
    }

    /// A place for the other files of a test.
    pub fn scratch(&self, name: &str) -> PathBuf {
        self.files.path().join(name)
    }

    fn write(&self, name: &str, text: &str) -> Result<()> {
        let path = self.rules().join(name);
        std::fs::create_dir_all(path.parent().context("a directory")?)?;
        Ok(std::fs::write(path, text)?)
    }

    /// Change a file, and wait for the server to follow it.
    pub async fn edit(&self, name: &str, text: &str) -> Result<()> {
        let before = self.file(name).await?;
        self.write(name, text)?;
        self.wait_for(|| async { Ok(self.file(name).await? != before) })
            .await
            .with_context(|| format!("{name} was not read again"))
    }

    pub async fn remove(&self, name: &str) -> Result<()> {
        std::fs::remove_file(self.rules().join(name))?;
        self.wait_for(|| async { Ok(self.file(name).await?.is_null()) })
            .await
            .with_context(|| format!("{name} is still in force"))
    }

    /// A file as the dashboard shows it, without what changes by itself.
    pub async fn file(&self, name: &str) -> Result<Value> {
        let mut found = self.find_file(name).await?;
        if let Some(file) = found.as_object_mut() {
            file.retain(|key, _| ["state", "error", "rules", "loaded"].contains(&key.as_str()));
        }
        Ok(found)
    }

    pub async fn find_file(&self, name: &str) -> Result<Value> {
        let view = self.api("firewall").await?;
        let files = view["files"].as_array().context("files")?;
        let found = files.iter().find(|file| file["file"] == name);
        Ok(found.cloned().unwrap_or_default())
    }

    pub async fn wait_for<F: std::future::Future<Output = Result<bool>>>(
        &self,
        mut done: impl FnMut() -> F,
    ) -> Result<()> {
        let deadline = Instant::now() + PATIENCE;
        while !done().await? {
            ensure!(Instant::now() < deadline, "it never happened");
            time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// Ask the dashboard, which must answer with JSON.
    pub async fn api(&self, path: &str) -> Result<Value> {
        let answer = self.api_from(HOME, path).await?;
        ensure!(answer.status == 200, "{path}: {answer:?}");
        Ok(serde_json::from_str(&answer.body)?)
    }

    pub async fn api_from(&self, from: &str, path: &str) -> Result<Answer> {
        let mut stream = connect(from, self.control).await?;
        let request = format!(
            "GET /admin/api/v1/{path} HTTP/1.1\r\nHost: dashboard\r\n\
             Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        ask(&mut stream, &request).await
    }

    /// The events that match, newest first.
    pub async fn events(&self, filter: &str) -> Result<Vec<Value>> {
        let view = self.api(&format!("firewall/events?{filter}")).await?;
        Ok(view["rows"].as_array().context("rows")?.clone())
    }

    /// The only event that matches.
    pub async fn event(&self, filter: &str) -> Result<Value> {
        let rows = self.events(filter).await?;
        ensure!(rows.len() == 1, "events for {filter}: {rows:#?}");
        Ok(rows[0].clone())
    }

    /// Expose a site as `label`; returns the requests that reach it.
    pub async fn vhost(&self, label: &str) -> Result<Seen> {
        let (port, seen) = site().await?;
        self.vhost_to(label, port).await?;
        Ok(seen)
    }

    pub async fn vhost_to(&self, label: &str, port: u16) -> Result<()> {
        let server = format!("{HOME}:{}", self.control);
        let (meta, client) = (ProviderMeta::default(), "a client");
        let client = Client::new_vhost_provider(
            HOME, port, &server, label, client, None, false, 1, meta, None,
        );
        tokio::spawn(client.await?.listen());
        Ok(())
    }

    /// A bore client that exposes `target` on a public port.
    pub async fn client(&self, target: u16, port: u16) -> Result<Client> {
        let server = format!("{HOME}:{}", self.control);
        let options = Default::default();
        Client::new(HOME, target, &server, port, None, false, options, None).await
    }

    /// Expose a site on a public port; returns the requests that reach it.
    pub async fn site_on(&self, port: u16) -> Result<Seen> {
        let (service, seen) = site().await?;
        tokio::spawn(self.client(service, port).await?.listen());
        web::wait_port(port, true).await;
        Ok(seen)
    }

    /// Come in through `door`, from the address `from`, to see `host`.
    pub async fn knock(&self, from: &str, door: Door, host: &str) -> Result<Box<dyn Wire>> {
        let port = match door {
            Door::Http => self.http,
            Door::Https => self.https,
            Door::Control => self.control,
        };
        let stream = connect(from, port).await?;
        if matches!(door, Door::Https) {
            return self.tls(stream, host).await;
        }
        Ok(Box::new(stream))
    }

    /// Speak TLS on `stream` with who has the certificate of this server.
    pub async fn tls(&self, stream: TcpStream, host: &str) -> Result<Box<dyn Wire>> {
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(self.certificate.as_bytes()) {
            roots.add(certificate?)?;
        }
        let ring = Arc::new(bore_cli::transport::ring_provider());
        let config = ClientConfig::builder_with_provider(ring)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_string())?;
        let connector = TlsConnector::from(Arc::new(config));
        Ok(Box::new(connector.connect(name, stream).await?))
    }

    /// The status of one request to a vhost, on a connection of its own.
    pub async fn status(&self, from: &str, door: Door, label: &str, path: &str) -> Result<u16> {
        let host = format!("{label}.{DOMAIN}");
        let mut stream = self.knock(from, door, &host).await?;
        Ok(ask(&mut stream, &get(&host, path)).await?.status)
    }
}

/// Connect to a port of the server from one of the loopback addresses.
pub async fn connect(from: &str, port: u16) -> Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::new(from.parse()?, 0))?;
    let stream = socket.connect(SocketAddr::new(HOME.parse()?, port)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

pub fn get(host: &str, path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
}

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub head: String,
    pub body: String,
}

/// Send a request and read its whole answer; the connection stays open.
pub async fn ask(stream: &mut (impl Wire + ?Sized), request: &str) -> Result<Answer> {
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    time::timeout(PATIENCE, answer(stream))
        .await
        .context("no answer")?
}

pub async fn answer(stream: &mut (impl Wire + ?Sized)) -> Result<Answer> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        ensure!(
            stream.read(&mut byte).await? > 0,
            "closed after {:?}",
            String::from_utf8_lossy(&head)
        );
        head.push(byte[0]);
    }
    let head = String::from_utf8(head)?;
    let status = head.split(' ').nth(1).context("status")?.parse()?;
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>())
    });
    let mut body = Vec::new();
    match length {
        _ if status == 101 => {}
        Some(length) => {
            body.resize(length?, 0);
            stream.read_exact(&mut body).await?;
        }
        None => drop(stream.read_to_end(&mut body).await?),
    }
    Ok(Answer {
        status,
        head,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Whether the other end closes `stream`, whatever it says before.
pub async fn closes(stream: &mut (impl Wire + ?Sized)) -> bool {
    let end = async {
        let mut buf = [0; 4096];
        while !matches!(stream.read(&mut buf).await, Ok(0) | Err(_)) {}
    };
    time::timeout(PATIENCE, end).await.is_ok()
}

/// Whether what is sent comes back: something like that is at the other end,
/// and nothing between them has closed.
pub async fn echoes(stream: &mut (impl Wire + ?Sized)) -> bool {
    let word = b"are you there?";
    let mut back = [0; 14];
    if stream.write_all(word).await.is_err() || stream.flush().await.is_err() {
        return false;
    }
    let read = time::timeout(PATIENCE, stream.read_exact(&mut back));
    matches!(read.await, Ok(Ok(_))) && back == *word
}

/// The request lines a site has received.
pub type Seen = Arc<Mutex<Vec<String>>>;

pub fn taken(seen: &Seen) -> Vec<String> {
    std::mem::take(&mut *seen.lock().unwrap())
}

/// The header a site answers with, to tell what body it got.
pub fn got(body: &[u8]) -> String {
    format!("X-Got: {}\r\n", blake3::hash(body))
}

/// The content of a chunked body.
async fn chunks(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            line.push(stream.read_u8().await?);
        }
        let line = String::from_utf8(line)?;
        let size = line.split(';').next().unwrap_or("").trim();
        let mut chunk = vec![0; usize::from_str_radix(size, 16)? + 2];
        stream.read_exact(&mut chunk).await?;
        if chunk.len() == 2 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..chunk.len() - 2]);
    }
}

/// A site that answers everything, and echoes once it is asked to switch
/// protocol.
pub async fn site() -> Result<(u16, Seen)> {
    let seen = Seen::default();
    let requests = seen.clone();
    let port = serve(move |mut stream| {
        let seen = requests.clone();
        async move {
            loop {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await?);
                }
                let head = String::from_utf8(head)?;
                let line = head.lines().next().context("a request")?;
                seen.lock().unwrap().push(line.to_string());
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let switched = "HTTP/1.1 101 Switching Protocols\r\n\
                                    Upgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
                    stream.write_all(switched.as_bytes()).await?;
                    return echo(stream).await;
                }
                let length = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    let is_length = name.eq_ignore_ascii_case("content-length");
                    is_length.then(|| value.trim().parse::<usize>().ok())?
                });
                let lower = head.to_ascii_lowercase();
                if lower.contains("expect: 100-continue") {
                    stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
                }
                let body = if lower.contains("transfer-encoding: chunked") {
                    chunks(&mut stream).await?
                } else {
                    let mut body = vec![0; length.unwrap_or(0)];
                    stream.read_exact(&mut body).await?;
                    body
                };
                let got = got(&body);
                let answer = format!("HTTP/1.1 200 OK\r\n{got}Content-Length: 2\r\n\r\nok");
                stream.write_all(answer.as_bytes()).await?;
            }
        }
    });
    Ok((port.await?, seen))
}

async fn echo(mut stream: TcpStream) -> Result<()> {
    let (mut read, mut write) = stream.split();
    tokio::io::copy(&mut read, &mut write).await?;
    Ok(())
}

pub async fn echo_service() -> Result<u16> {
    serve(echo).await
}

async fn serve<F>(handle: impl Fn(TcpStream) -> F + Send + 'static) -> Result<u16>
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    let listener = TcpListener::bind((HOME, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle(stream));
        }
    });
    Ok(port)
}

pub fn upgrade(host: &str, path: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGVzdC1ib3JlLXdzLWtleQ==\r\n\r\n"
    )
}

/// The error of something that must not work.
pub fn failure<T>(result: Result<T>) -> Result<String> {
    match result {
        Ok(_) => bail!("it worked"),
        Err(err) => Ok(format!("{err:#}")),
    }
}
