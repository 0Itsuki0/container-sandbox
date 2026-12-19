//! The proxy core: answers CONNECT, tunnels what no auth intercepts, runs its hooks on the rest.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result};
use bytes::Bytes;
use http::uri::Authority;
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::ca::Ca;
use super::keychain;
use super::service_auth::{Body, ServiceAuth, full};

/// A running proxy. Dropping it stops the proxy.
pub struct Egress {
    addr: SocketAddr,
    ca_pem: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

/// An IPv4 subnet, e.g. `192.168.65.0/24`.
#[derive(Clone, Copy, Debug)]
pub struct Subnet {
    pub network: Ipv4Addr,
    pub prefix: u8,
}

impl Subnet {
    fn contains(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip else { return false };
        let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
        u32::from(ip) & mask == u32::from(self.network) & mask
    }
}

struct State {
    auths: Vec<Arc<dyn ServiceAuth>>,
    allow: Subnet,
    ca: Ca,
    upstream_tls: TlsConnector,
    sandbox_id: String,
}

impl State {
    /// Keychain account for `auth`'s credential in this sandbox.
    fn account(&self, auth: &dyn ServiceAuth) -> String {
        format!("{}/{}", self.sandbox_id, auth.service())
    }
}

impl Egress {
    /// Start proxying for `auths` on `bind` in a background thread, for peers in `allow` only.
    /// An auth without a credential gets the one Keychain kept from its last launch in `sandbox_id`.
    pub fn start(
        auths: Vec<Arc<dyn ServiceAuth>>,
        bind: SocketAddr,
        allow: Subnet,
        sandbox_id: &str,
    ) -> Result<Self> {
        let ca = Ca::new()?;
        let ca_pem = ca.pem();

        let listener = std::net::TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;

        let state = Arc::new(State {
            auths,
            allow,
            ca,
            upstream_tls: upstream_tls()?,
            sandbox_id: sandbox_id.to_owned(),
        });
        for auth in &state.auths {
            if auth.credential().is_none()
                && let Some(cred) = keychain::load(&state.account(auth.as_ref()))?
            {
                auth.set_credential(cred);
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (shutdown, stop) = oneshot::channel();
        let thread = thread::spawn(move || runtime.block_on(serve(listener, state, stop)));

        Ok(Self {
            addr,
            ca_pem,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The CA certificate (PEM) the container must trust.
    pub fn ca_cert_pem(&self) -> &str {
        &self.ca_pem
    }
}

impl Drop for Egress {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn upstream_tls() -> Result<TlsConnector> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

fn status(code: StatusCode) -> Response<Body> {
    let mut res = Response::new(full(Bytes::new()));
    *res.status_mut() = code;
    res
}

async fn serve(
    listener: std::net::TcpListener,
    state: Arc<State>,
    mut stop: oneshot::Receiver<()>,
) {
    let Ok(listener) = TcpListener::from_std(listener) else {
        return;
    };
    loop {
        tokio::select! {
            _ = &mut stop => return,
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                if !state.allow.contains(peer.ip()) {
                    continue;
                }
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| handle(state.clone(), req));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        }
    }
}

/// Answer one proxy request: CONNECT opens a tunnel, anything else is plain HTTP.
async fn handle(
    state: Arc<State>,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    if req.method() != Method::CONNECT {
        let res = forward_plain(req).await;
        return Ok(res.unwrap_or_else(|_| status(StatusCode::BAD_GATEWAY)));
    }
    let Some(authority) = req.uri().authority().cloned() else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            return;
        };
        let client = TokioIo::new(upgraded);
        let host = authority.host().to_owned();
        let auth = state.auths.iter().find(|auth| auth.intercepts(&host)).cloned();
        let _ = match auth {
            Some(auth) if authority.port_u16() == Some(443) => {
                intercept(state, auth, client, host).await
            }
            _ => tunnel(client, &authority).await,
        };
    });
    Ok(status(StatusCode::OK))
}

/// Forward a plain `http://` request untouched. Credentials only travel over TLS, so no hooks.
async fn forward_plain(req: Request<Incoming>) -> Result<Response<Body>> {
    let (mut parts, body) = req.into_parts();
    let authority = parts.uri.authority().context("proxy request has no host")?.clone();
    let tcp = TcpStream::connect((authority.host(), authority.port_u16().unwrap_or(80))).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    tokio::spawn(connection);
    parts.uri = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .parse()?;
    let res = sender.send_request(Request::from_parts(parts, body)).await?;
    Ok(res.map(BodyExt::boxed))
}

/// Pass the encrypted bytes through untouched.
async fn tunnel(mut client: TokioIo<Upgraded>, authority: &Authority) -> Result<()> {
    let mut server = TcpStream::connect(authority.as_str()).await?;
    copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

/// Terminate TLS for `host` and send each request through `auth`'s hooks.
async fn intercept(
    state: Arc<State>,
    auth: Arc<dyn ServiceAuth>,
    client: TokioIo<Upgraded>,
    host: String,
) -> Result<()> {
    let tls = TlsAcceptor::from(state.ca.server_config(&host)?)
        .accept(client)
        .await?;
    // One upstream connection per client connection, reused across its requests.
    let upstream = Arc::new(Mutex::new(None));
    let service = service_fn(move |req| {
        let (state, auth) = (state.clone(), auth.clone());
        let (host, upstream) = (host.clone(), upstream.clone());
        async move {
            let res = forward(&state, auth.as_ref(), &host, &upstream, req).await;
            Ok::<_, Infallible>(res.unwrap_or_else(|_| status(StatusCode::BAD_GATEWAY)))
        }
    });
    http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await?;
    Ok(())
}

async fn forward(
    state: &State,
    auth: &dyn ServiceAuth,
    host: &str,
    upstream: &Mutex<Option<SendRequest<Body>>>,
    req: Request<Incoming>,
) -> Result<Response<Body>> {
    let (mut parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    parts.uri = Uri::builder()
        .scheme("https")
        .authority(host)
        .path_and_query(path)
        .build()?;

    let mut req = auth
        .on_request(Request::from_parts(parts, body.boxed()))
        .await?;
    let uri = req.uri().clone();
    // The upstream connection already targets `host`: send origin form.
    *req.uri_mut() = uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .parse()?;

    let mut upstream = upstream.lock().await;
    let sender = match upstream.take() {
        Some(sender) if !sender.is_closed() => upstream.insert(sender),
        _ => upstream.insert(connect_upstream(state, host).await?),
    };
    sender.ready().await?;
    let res = sender.send_request(req).await?.map(BodyExt::boxed);
    drop(upstream);

    let (res, issued) = auth.on_response(&uri, res).await?;
    // Kept for the next launch; this one already holds it in memory.
    if let Some(issued) = issued {
        keychain::save(&state.account(auth), &issued)?;
    }
    Ok(res)
}

async fn connect_upstream(state: &State, host: &str) -> Result<SendRequest<Body>> {
    let tcp = TcpStream::connect((host, 443)).await?;
    let tls = state
        .upstream_tls
        .connect(ServerName::try_from(host.to_owned())?, tcp)
        .await?;
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    Ok(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_contains_only_its_addresses() {
        let subnet = Subnet { network: Ipv4Addr::new(192, 168, 65, 0), prefix: 24 };
        assert!(subnet.contains(Ipv4Addr::new(192, 168, 65, 5).into()));
        assert!(!subnet.contains(Ipv4Addr::new(192, 168, 1, 5).into()));
        assert!(!subnet.contains("::1".parse().unwrap()));
        let all = Subnet { network: Ipv4Addr::UNSPECIFIED, prefix: 0 };
        assert!(all.contains(Ipv4Addr::new(10, 0, 0, 1).into()));
    }
}
