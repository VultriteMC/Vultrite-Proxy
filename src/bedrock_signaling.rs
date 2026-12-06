use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{ACCEPT, CONTENT_TYPE, HOST, USER_AGENT};
use hyper::http::uri::{Authority, PathAndQuery};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;
use tracing::{debug, warn};

const MAX_SIGNALING_BODY: usize = 1 << 20;
const SIGNALING_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) async fn relay(client: TcpStream, backend: Arc<Authority>, udp_port: u16) {
    let Ok(local_ip) = client.local_addr().map(|addr| addr.ip().to_canonical()) else {
        return;
    };
    let _ = client.set_nodelay(true);
    let service = service_fn(|request| {
        let backend = Arc::clone(&backend);
        async move {
            let response = match timeout(
                SIGNALING_TIMEOUT,
                forward(request, &backend, local_ip, udp_port),
            )
            .await
            {
                Ok(Ok(response)) => response,
                Ok(Err((status, reason))) => {
                    warn!(%backend, %status, "NetherNet signaling relay failed: {reason}");
                    Response::builder()
                        .status(status)
                        .body(Full::new(Bytes::new()))
                        .expect("valid error response")
                }
                Err(_) => {
                    warn!(%backend, "NetherNet signaling relay timed out");
                    Response::builder()
                        .status(StatusCode::GATEWAY_TIMEOUT)
                        .body(Full::new(Bytes::new()))
                        .expect("valid timeout response")
                }
            };
            Ok::<_, Infallible>(response)
        }
    });
    if let Err(error) = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(SIGNALING_TIMEOUT)
        .serve_connection(TokioIo::new(client), service)
        .await
    {
        debug!(%error, "NetherNet signaling connection closed");
    }
}

async fn forward(
    request: Request<Incoming>,
    backend: &Authority,
    local_ip: IpAddr,
    udp_port: u16,
) -> Result<Response<Full<Bytes>>, (StatusCode, String)> {
    let (parts, body) = request.into_parts();
    let authority = parts.uri.authority().cloned().or_else(|| {
        parts
            .headers
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .and_then(|host| host.parse().ok())
    });
    let path = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    let body = Limited::new(body, MAX_SIGNALING_BODY)
        .collect()
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?
        .to_bytes();
    let mut upstream = Request::builder()
        .method(parts.method)
        .uri(path.as_str())
        .header(HOST, backend.as_str());
    for name in [CONTENT_TYPE, ACCEPT, USER_AGENT] {
        if let Some(value) = parts.headers.get(&name) {
            upstream = upstream.header(name, value);
        }
    }
    let upstream = upstream.body(Full::new(body)).map_err(bad_gateway)?;

    let socket = TcpStream::connect(backend.as_str())
        .await
        .map_err(bad_gateway)?;
    let _ = socket.set_nodelay(true);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(bad_gateway)?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            debug!(%error, "NetherNet backend signaling connection closed");
        }
    });
    let response = sender.send_request(upstream).await.map_err(bad_gateway)?;
    let (parts, body) = response.into_parts();
    let mut body = Limited::new(body, MAX_SIGNALING_BODY)
        .collect()
        .await
        .map_err(bad_gateway)?
        .to_bytes();
    let content_type = parts.headers.get(CONTENT_TYPE);
    if parts.status.is_success()
        && content_type
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/sdp"))
    {
        let endpoint = advertised_endpoint(authority.as_ref(), local_ip, udp_port).await;
        let sdp = std::str::from_utf8(&body).map_err(bad_gateway)?;
        body = rewrite_candidates(sdp, endpoint)
            .ok_or_else(|| bad_gateway("Backend SDP answer has no UDP ICE candidate"))?
            .into();
        debug!(%endpoint, "Advertised the proxy for NetherNet UDP");
    }

    let mut response = Response::builder().status(parts.status);
    if let Some(value) = content_type {
        response = response.header(CONTENT_TYPE, value);
    }
    response.body(Full::new(body)).map_err(bad_gateway)
}

fn bad_gateway(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::BAD_GATEWAY, error.to_string())
}

async fn advertised_endpoint(
    authority: Option<&Authority>,
    local_ip: IpAddr,
    udp_port: u16,
) -> SocketAddr {
    let Some(authority) = authority else {
        return SocketAddr::new(local_ip, udp_port);
    };
    let host = authority.host().trim_matches(['[', ']']);
    let port = authority
        .port_u16()
        .filter(|port| *port != 0)
        .unwrap_or(udp_port);
    let ip = if let Ok(ip) = host.parse::<IpAddr>() {
        let ip = ip.to_canonical();
        (ip.is_ipv4() == local_ip.is_ipv4() && !ip.is_unspecified()).then_some(ip)
    } else if let Ok(Ok(addresses)) =
        timeout(Duration::from_secs(2), lookup_host((host, port))).await
    {
        let addresses = addresses
            .map(|addr| addr.ip().to_canonical())
            .collect::<Vec<_>>();
        if addresses.contains(&local_ip) {
            Some(local_ip)
        } else {
            addresses
                .into_iter()
                .find(|ip| ip.is_ipv4() == local_ip.is_ipv4() && !ip.is_unspecified())
        }
    } else {
        debug!(host, %local_ip, "Using the local NetherNet address because DNS resolution failed");
        None
    };
    SocketAddr::new(ip.unwrap_or(local_ip), port)
}

fn rewrite_candidates(sdp: &str, endpoint: SocketAddr) -> Option<String> {
    let mut answer = String::with_capacity(sdp.len());
    let mut advertised = false;
    for line in sdp.lines() {
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            let fields: Vec<_> = candidate.split_ascii_whitespace().collect();
            // Expose one UDP candidate. Preserve ICE credentials, identity and DTLS fingerprints.
            if advertised
                || fields.len() < 8
                || fields[1] != "1"
                || !fields[2].eq_ignore_ascii_case("udp")
            {
                continue;
            }
            use std::fmt::Write as _;
            write!(
                answer,
                "a=candidate:{} 1 udp {} {} {} typ host",
                fields[0],
                fields[3],
                endpoint.ip(),
                endpoint.port(),
            )
            .expect("writing to a String");
            advertised = true;
        } else {
            answer.push_str(line);
        }
        answer.push_str("\r\n");
    }
    advertised.then_some(answer)
}
