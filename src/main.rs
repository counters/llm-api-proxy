//! llm-api-proxy: OpenAI-compatible proxy server (smol + hyper).

mod args;
mod config;
mod health;
mod proxy;
mod router;
mod server;
mod upstream;

use std::process;

fn main() {
    let args = match args::Args::parse() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(2);
        }
    };

    // Runtime CLI flag, never read from the file (see `Config::show_content`);
    // the flag only exists in debug builds, so the mutation below is the only
    // writer — hence the release-mode `unused_mut` allowance.
    #[cfg_attr(not(debug_assertions), allow(unused_mut))]
    let mut config = config::Config::load(&args.config);
    #[cfg(debug_assertions)]
    {
        config.show_content = args.show_content;
    }
    let config = std::sync::Arc::new(config);

    let addr = match server::resolve_listen(args.port, &config) {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(2);
        }
    };

    if let Err(err) = smol::block_on(server::run(addr, config)) {
        eprintln!("server error: {err}");
        process::exit(1);
    }
}