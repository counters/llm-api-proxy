//! llm-api-proxy: OpenAI-compatible proxy server (smol + hyper).

mod config;
mod health;
mod proxy;
mod upstream;

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use smol::net::TcpListener;
use smol_hyper::rt::{FuturesIo, SmolTimer};

const DEFAULT_CONFIG: &str = "config.json";

/// Command-line arguments.
struct Args {
    port: Option<u16>,
    config: PathBuf,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut port = None;
        let mut config = PathBuf::from(DEFAULT_CONFIG);

        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--port" | "-p" => {
                    let value = args
                        .next()
                        .ok_or_else(|| format!("'{arg}' requires a port value"))?;
                    port = Some(
                        value
                            .parse::<u16>()
                            .map_err(|_| format!("invalid port: '{value}'"))?,
                    );
                }
                "--config" => {
                    let value = args
                        .next()
                        .ok_or_else(|| format!("'{arg}' requires a path value"))?;
                    config = PathBuf::from(value);
                }
                other => return Err(format!("unknown argument: '{other}'")),
            }
        }

        Ok(Self { port, config })
    }
}

fn main() {
    let args = match Args::parse() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(2);
        }
    };

    let config = config::Config::load(&args.config);

    let addr = match resolve_listen(args.port, &config) {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(2);
        }
    };

    if let Err(err) = smol::block_on(run(addr, config)) {
        eprintln!("server error: {err}");
        process::exit(1);
    }
}

/// Resolves the listen address: `listen` from the config, overridden by the
/// `PORT` env var, then by the `--port` argument.
fn resolve_listen(
    cli_port: Option<u16>,
    config: &config::Config,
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
    Conn(smol::net::TcpStream, SocketAddr),
    Shutdown,
}

async fn run(addr: SocketAddr, config: config::Config) -> std::io::Result<()> {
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

/// Routes a request to the matching handler.
async fn route<B>(
    req: hyper::Request<B>,
    config: &config::Config,
) -> hyper::Response<proxy::ResBody>
where
    B: hyper::body::Body<Data = hyper::body::Bytes>,
{
    // Own method/path so `req` can be moved into a handler below.
    let (method, path) = (req.method().clone(), req.uri().path().to_string());

    match (method, path.as_str()) {
        (hyper::Method::GET, "/health") | (hyper::Method::GET, "/healthz") => {
            health::handle(req).await.map(proxy::boxed)
        }
        (hyper::Method::GET, "/v1/models") => proxy::models(config, req.uri().query()),
        // Everything after the prefix is the model id, so ids containing
        // slashes work too.
        (hyper::Method::GET, path)
            if path.starts_with("/v1/models/") && path.len() > "/v1/models/".len() =>
        {
            let model_id = &path["/v1/models/".len()..];
            proxy::model(config, model_id)
        }
        (hyper::Method::POST, "/v1/chat/completions") => proxy::chat(req, config).await,
        _ => proxy::not_found(),
    }
}

/// Serves a single connection over HTTP/1.1.
async fn serve(stream: smol::net::TcpStream, peer: SocketAddr, config: config::Config) {
    let io = FuturesIo::new(stream);
    let service = service_fn(move |req| {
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