//! llm-api-proxy: minimal HTTP server entry point (smol + hyper).

mod health;

use std::env;
use std::net::SocketAddr;
use std::process;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use smol::net::TcpListener;
use smol_hyper::rt::{FuturesIo, SmolTimer};

const DEFAULT_PORT: u16 = 8080;

fn main() {
    let port = match resolve_port() {
        Ok(port) => port,
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(2);
        }
    };

    if let Err(err) = smol::block_on(run(port)) {
        eprintln!("server error: {err}");
        process::exit(1);
    }
}

/// Resolves the listen port: `--port`/`-p` argument, then `PORT` env var,
/// then the default.
fn resolve_port() -> Result<u16, String> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--port" || arg == "-p" {
            let value = args
                .next()
                .ok_or_else(|| format!("'{arg}' requires a port value"))?;
            return value
                .parse::<u16>()
                .map_err(|_| format!("invalid port: '{value}'"));
        }
    }
    if let Ok(value) = env::var("PORT") {
        return value
            .parse::<u16>()
            .map_err(|_| format!("invalid PORT env var: '{value}'"));
    }
    Ok(DEFAULT_PORT)
}

/// Events the main loop reacts to, funnelled through one channel so it only
/// ever awaits a single future (`futures_lite::or` requires homogeneous
/// outputs and is unusable for `accept` vs. shutdown).
enum Event {
    Conn(smol::net::TcpStream, SocketAddr),
    Shutdown,
}

async fn run(port: u16) -> std::io::Result<()> {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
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
                smol::spawn(serve(stream, peer)).detach();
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
async fn serve(stream: smol::net::TcpStream, peer: SocketAddr) {
    let io = FuturesIo::new(stream);
    // hyper 1.x services resolve to `Result<Response, E>`; the handler itself
    // is infallible, so wrap its output once here.
    let service = service_fn(|req| async move {
        Ok::<_, std::convert::Infallible>(health::handle(req).await)
    });

    if let Err(err) = http1::Builder::new()
        .timer(SmolTimer::new())
        .serve_connection(io, service)
        .await
    {
        eprintln!("connection error from {peer}: {err}");
    }
}