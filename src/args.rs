//! Command-line arguments: `--port`/`-p`, `--config`, `--show_content`.

use std::env;
use std::path::PathBuf;

/// Default path of the config file.
pub const DEFAULT_CONFIG: &str = "config.json";

/// Command-line arguments.
pub struct Args {
    /// Port override (`--port`/`-p`); wins over the `PORT` env var.
    pub port: Option<u16>,
    /// Path of the config file.
    pub config: PathBuf,
    /// Show full `messages[].content` in the debug request log
    /// (`--show_content`); debug builds only — release builds reject the
    /// flag as unknown.
    #[cfg(debug_assertions)]
    pub show_content: bool,
}

impl Args {
    /// Parses `env::args`; the first argument is the program name.
    pub fn parse() -> Result<Self, String> {
        let mut port = None;
        let mut config = PathBuf::from(DEFAULT_CONFIG);
        #[cfg(debug_assertions)]
        let mut show_content = false;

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
                // Debug builds only; in release the flag falls through to
                // the unknown-argument error below.
                #[cfg(debug_assertions)]
                "--show_content" => {
                    show_content = true;
                }
                other => return Err(format!("unknown argument: '{other}'")),
            }
        }

        Ok(Self {
            port,
            config,
            #[cfg(debug_assertions)]
            show_content,
        })
    }
}