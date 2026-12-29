//! TCP server: listen address resolution, event loop, connection serving.

use std::env;
use std::net::SocketAddr;
use std::sync::Arc;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use smol::net::{TcpListener, TcpStream};
use smol_hyper::rt::{FuturesIo, SmolTimer};

use crate::config::Config;
use crate::router::route;

/// Resolves the listen address: `listen` from the config, overridden by the
/// `PORT` env var, then by the `--port` argument.
pub fn resolve_listen(
    cli_port: Option<u16>,
    config: &Config,
) -> Result<SocketAddr, String> {
    let mut addr: SocketAddr = config
        .listen
        .parse()
        .map_err(|_| format!("invalid listen address: '{}'", config.listen))?;

    if let Ok(value) = env::var("PORT") {
        let port: u16 = value
            .parse()
            .map_err(|_| format!("invalid PORT env var: '{value}'"))?;
        addr.set_port(port);
    }
    if let Some(port) = cli_port {
        addr.set_port(port);
    }

    Ok(addr)
}

/// Events the main loop reacts to, funnelled through one channel so it only
/// ever awaits a single future (`futures_lite::or` requires homogeneous
/// outputs and is unusable for `accept` vs. shutdown).
enum Event {
    Conn(TcpStream, SocketAddr),
    Shutdown,
}

/// Binds `addr`, accepts connections until Ctrl+C, and serves each connection
/// on its own task. The config is shared as an `Arc`, so every clone is just
/// a refcount bump.
pub async fn run(addr: SocketAddr, config: Arc<Config>) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!(
        "{} v{} listening on {addr}",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION")
    );

    let (tx, rx) = smol::channel::unbounded::<Event>();

    // Forward accepted connections into the event channel.
    let accept_tx = tx.clone();
    smol::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    if accept_tx.send(Event::Conn(stream, peer)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    eprintln!("accept error: {err}");
                    break;
                }
            }
        }
    })
    .detach();

    // Wake the loop on Ctrl+C so shutdown is graceful.
    ctrlc::set_handler(move || {
        // Best effort: the executor may already be gone.
        let _ = tx.try_send(Event::Shutdown);
    })
    .map_err(std::io::Error::other)?;

    while let Ok(event) = rx.recv().await {
        match event {
            Event::Conn(stream, peer) => {
                smol::spawn(serve(stream, peer, config.clone())).detach();
            }
            Event::Shutdown => {
                println!("shutting down");
                break;
            }
        }
    }

    Ok(())
}

/// Serves a single connection over HTTP/1.1.
async fn serve(stream: TcpStream, peer: SocketAddr, config: Arc<Config>) {
    let io = FuturesIo::new(stream);
    let service = service_fn(move |req| {
        // Arc clone: a refcount bump, no per-request heap allocation.
        let config = config.clone();
        async move {
            // hyper 1.x services resolve to `Result<Response, E>`; routing
            // itself is infallible, so wrap its output once here.
            Ok::<_, std::convert::Infallible>(route(req, &config).await)
        }
    });

    if let Err(err) = http1::Builder::new()
        .timer(SmolTimer::new())
        .serve_connection(io, service)
        .await
    {
        eprintln!("connection error from {peer}: {err}");
    }
}