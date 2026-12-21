//! The proxy core: one proxy for all sandboxes. Each connection belongs to the sandbox whose subnet it
//! comes from; it refuses what that sandbox's network policy denies, tunnels what none of its auths
//! intercept, and runs their hooks on the rest.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::thread;

use anyhow::{Context, Result, bail};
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
use super::network_policy::{NetworkAction, NetworkPolicy};
use super::service_auth::{Body, ServiceAuth, full_body};

/// Asks the user, on this Mac, whether sandbox `sandbox_name` may connect to `host` (a policy's
/// `ask`). Blocks until answered.
pub(crate) type AskToConnect = fn(sandbox_name: &str, host: &str) -> bool;

/// A running proxy. Dropping it stops the proxy.
pub(crate) struct Egress {
    ca_pem: String,
    state: Arc<ProxyState>,
    shutdown: Option<oneshot::Sender<()>>,
    serving_thread: Option<thread::JoinHandle<()>>,
}

/// An IPv4 subnet, e.g. `192.168.65.0/24`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Subnet {
    pub(crate) network: Ipv4Addr,
    pub(crate) prefix: u8,
}

impl FromStr for Subnet {
    type Err = anyhow::Error;

    /// Parses `a.b.c.d/n`.
    fn from_str(text: &str) -> Result<Self> {
        let (network, prefix) = text.split_once('/').context("subnet has no `/`")?;
        let prefix: u8 = prefix.parse()?;
        if prefix > 32 {
            bail!("subnet prefix {prefix} is over 32");
        }
        Ok(Self { network: network.parse()?, prefix })
    }
}

impl Subnet {
    fn contains(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip else { return false };
        let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
        u32::from(ip) & mask == u32::from(self.network) & mask
    }
}

/// One sandbox the proxy serves.
struct SandboxRoute {
    sandbox_name: String,
    subnet: Subnet,
    auths: Vec<Arc<dyn ServiceAuth>>,
    network: NetworkPolicy,
}

impl SandboxRoute {
    /// Keychain account for `auth`'s credential in this sandbox.
    fn keychain_account(&self, auth: &dyn ServiceAuth) -> String {
        keychain::account(&self.sandbox_name, auth.service())
    }

    fn auth_intercepting(&self, host: &str) -> Option<Arc<dyn ServiceAuth>> {
        self.auths.iter().find(|auth| auth.intercepted_hosts().contains(&host)).cloned()
    }
}

/// What every proxied connection shares: the sandboxes' routes, the CA it intercepts with, the
/// connector for upstream TLS, the dialog for a policy's `ask`.
struct ProxyState {
    routes: RwLock<Vec<Arc<SandboxRoute>>>,
    ca: Ca,
    upstream_tls: TlsConnector,
    ask_to_connect: AskToConnect,
}

impl ProxyState {
    fn route_for(&self, ip: IpAddr) -> Option<Arc<SandboxRoute>> {
        let routes = self.routes.read().unwrap();
        routes.iter().find(|route| route.subnet.contains(ip)).cloned()
    }
}

impl Egress {
    /// Start proxying on `bind` in a background thread. Serves no sandbox until [`Self::add`].
    /// `ask_to_connect`: for a policy's `ask`.
    pub(crate) fn start(bind: SocketAddr, ask_to_connect: AskToConnect) -> Result<Self> {
        let ca = Ca::new()?;
        let ca_pem = ca.pem();
        let listener = std::net::TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;

        let state = Arc::new(ProxyState {
            routes: RwLock::default(),
            ca,
            upstream_tls: upstream_tls_connector()?,
            ask_to_connect,
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (shutdown, shutdown_signal) = oneshot::channel();
        let serving_thread = {
            let state = state.clone();
            thread::spawn(move || runtime.block_on(serve(listener, state, shutdown_signal)))
        };
        Ok(Self {
            ca_pem,
            state,
            shutdown: Some(shutdown),
            serving_thread: Some(serving_thread),
        })
    }

    /// Serve connections from `subnet` as `sandbox_name`, with `auths`, as `network` allows.
    /// An auth without a credential gets the one Keychain kept from its last launch.
    pub(crate) fn add(
        &self,
        sandbox_name: &str,
        subnet: Subnet,
        auths: Vec<Arc<dyn ServiceAuth>>,
        network: NetworkPolicy,
    ) -> Result<()> {
        let route = SandboxRoute {
            sandbox_name: sandbox_name.to_owned(),
            subnet,
            auths,
            network,
        };
        for auth in &route.auths {
            if auth.credential().is_none()
                && let Some(cred) = keychain::load(&route.keychain_account(auth.as_ref()))
                    .context("reading the sandbox's credential from Keychain (access denied?)")?
            {
                auth.set_credential(cred);
            }
        }
        self.state.routes.write().unwrap().push(Arc::new(route));
        Ok(())
    }

    /// Stop serving `sandbox_name`.
    pub(crate) fn remove(&self, sandbox_name: &str) {
        let mut routes = self.state.routes.write().unwrap();
        routes.retain(|route| route.sandbox_name != sandbox_name);
    }

    /// Delete `auth`'s credential kept for `sandbox_name`.
    pub(crate) fn delete_credential(sandbox_name: &str, auth: &dyn ServiceAuth) -> Result<()> {
        keychain::delete(&keychain::account(sandbox_name, auth.service()))
    }

    /// The sandbox whose subnet `ip` is in.
    pub(crate) fn sandbox_of(&self, ip: IpAddr) -> Option<String> {
        self.state.route_for(ip).map(|route| route.sandbox_name.clone())
    }

    /// The CA certificate (PEM) the container must trust.
    pub(crate) fn ca_cert_pem(&self) -> &str {
        &self.ca_pem
    }
}

impl Drop for Egress {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.serving_thread.take() {
            let _ = thread.join();
        }
    }
}

fn upstream_tls_connector() -> Result<TlsConnector> {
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

fn empty_response(code: StatusCode) -> Response<Body> {
    let mut res = Response::new(full_body(Bytes::new()));
    *res.status_mut() = code;
    res
}

async fn serve(
    listener: std::net::TcpListener,
    state: Arc<ProxyState>,
    mut shutdown_signal: oneshot::Receiver<()>,
) {
    let Ok(listener) = TcpListener::from_std(listener) else {
        return;
    };
    loop {
        tokio::select! {
            _ = &mut shutdown_signal => return,
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                // Only registered sandboxes; anything else (LAN, other networks) is dropped.
                let Some(route) = state.route_for(peer.ip()) else { continue };
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| handle_proxy_request(state.clone(), route.clone(), req));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        }
    }
}

/// Answer one proxy request, if the sandbox may reach its host: CONNECT opens a tunnel, anything
/// else is plain HTTP.
async fn handle_proxy_request(
    state: Arc<ProxyState>,
    route: Arc<SandboxRoute>,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    let Some(authority) = req.uri().authority().cloned() else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let host = authority.host().to_owned();
    if !may_connect(&state, &route, &host).await {
        return Ok(empty_response(StatusCode::FORBIDDEN));
    }
    if req.method() != Method::CONNECT {
        let res = forward_plain(req).await;
        return Ok(res.unwrap_or_else(|_| empty_response(StatusCode::BAD_GATEWAY)));
    }
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            return;
        };
        let client = TokioIo::new(upgraded);
        let _ = match route.auth_intercepting(&host) {
            Some(auth) if authority.port_u16() == Some(443) => {
                intercept(state, route, auth, client, host).await
            }
            _ => tunnel(client, &authority).await,
        };
    });
    Ok(empty_response(StatusCode::OK))
}

/// Whether `route`'s sandbox may connect to `host`: its agent's credential hosts always; any other as
/// its network policy says, asking the user for `ask`.
async fn may_connect(state: &ProxyState, route: &SandboxRoute, host: &str) -> bool {
    if route.auth_intercepting(host).is_some() {
        return true;
    }
    match route.network.action_for(host) {
        NetworkAction::Allow => true,
        NetworkAction::Deny => false,
        NetworkAction::Ask => {
            let (ask_to_connect, sandbox_name, host) = (state.ask_to_connect, route.sandbox_name.clone(), host.to_owned());
            // The dialog blocks: off the proxy's thread.
            tokio::task::spawn_blocking(move || ask_to_connect(&sandbox_name, &host)).await.unwrap_or(false)
        }
    }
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
    state: Arc<ProxyState>,
    route: Arc<SandboxRoute>,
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
        let (state, route, auth) = (state.clone(), route.clone(), auth.clone());
        let (host, upstream) = (host.clone(), upstream.clone());
        async move {
            let res = forward_intercepted(&state, &route, auth.as_ref(), &host, &upstream, req).await;
            Ok::<_, Infallible>(res.unwrap_or_else(|_| empty_response(StatusCode::BAD_GATEWAY)))
        }
    });
    http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await?;
    Ok(())
}

async fn forward_intercepted(
    state: &ProxyState,
    route: &SandboxRoute,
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
        keychain::save(&route.keychain_account(auth), &issued)?;
    }
    Ok(res)
}

async fn connect_upstream(state: &ProxyState, host: &str) -> Result<SendRequest<Body>> {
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

    #[test]
    fn parses_subnet() {
        let subnet: Subnet = "192.168.128.0/24".parse().unwrap();
        assert_eq!(subnet.network, Ipv4Addr::new(192, 168, 128, 0));
        assert_eq!(subnet.prefix, 24);
        assert!("192.168.128.0".parse::<Subnet>().is_err());
        assert!("192.168.128.0/33".parse::<Subnet>().is_err());
    }
}
