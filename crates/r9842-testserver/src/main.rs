//! `r9842-testserver`: run the minimal wire-v3 test server.
//!
//! Flags (single dash, `flag=value` or `flag value`):
//!
//! - `-listen` (default `127.0.0.1:0`)
//! - `-cert`, `-key` PEM paths, required
//! - `-upstream` plain-HTTP base, required
//! - `-features` comma list, default `delta,resume,downlink`
//! - `-max-conns` default 64
//! - `-insecure` accepted for compatibility and ignored: this server always
//!   requires real TLS material
//!
//! The process prints the bound address on stdout once serving, then runs until
//! `SIGINT`/`SIGTERM`.

use std::net::SocketAddr;
use std::process::ExitCode;

use r9842_testserver::{ServerOptions, TestServer, parse_feature_list};

/// Default listen address: loopback with a kernel-assigned port.
const DEFAULT_LISTEN: &str = "127.0.0.1:0";

/// Default feature list.
const DEFAULT_FEATURES: &str = "delta,resume,downlink";

struct Args {
    listen: String,
    cert: String,
    key: String,
    upstream: String,
    features: String,
    max_conns: usize,
    insecure: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN.to_owned(),
            cert: String::new(),
            key: String::new(),
            upstream: String::new(),
            features: DEFAULT_FEATURES.to_owned(),
            max_conns: r9842_testserver::DEFAULT_MAX_CONNS,
            insecure: false,
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            if message.is_empty() {
                // `-h` / `--help`: usage goes to stdout with a zero exit.
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            eprintln!("r9842-testserver: {message}");
            eprintln!("{}", usage());
            return ExitCode::FAILURE;
        }
    };
    if args.insecure {
        eprintln!(
            "r9842-testserver: -insecure has no effect: this server always requires TLS material"
        );
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("r9842-testserver: cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        match serve(args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("r9842-testserver: {message}");
                ExitCode::FAILURE
            }
        }
    })
}

async fn serve(args: Args) -> Result<(), String> {
    let listen: SocketAddr = args
        .listen
        .parse()
        .map_err(|_| format!("invalid -listen address {:?}", args.listen))?;
    let cert_pem = std::fs::read(&args.cert)
        .map_err(|error| format!("cannot read -cert {}: {error}", args.cert))?;
    let key_pem = std::fs::read(&args.key)
        .map_err(|error| format!("cannot read -key {}: {error}", args.key))?;

    let features = parse_feature_list(&args.features).map_err(|error| error.to_string())?;
    let options = ServerOptions {
        features,
        max_conns: args.max_conns,
        ..ServerOptions::default()
    };

    let handle = TestServer::start(listen, &cert_pem, &key_pem, &args.upstream, options)
        .await
        .map_err(|error| error.to_string())?;
    println!("listening on {}", handle.local_addr());
    println!(
        "upstream {} features {:#010x} max-conns {}",
        args.upstream,
        features.bits(),
        args.max_conns
    );

    let _ = tokio::signal::ctrl_c().await;
    println!("shutting down");
    handle.shutdown().await.map_err(|error| error.to_string())
}

fn usage() -> String {
    "\
usage: r9842-testserver -cert cert.pem -key key.pem -upstream http://127.0.0.1:8080 [options]

  -listen 127.0.0.1:0   listen address (port 0 picks a free port)
  -cert path           PEM certificate chain (required)
  -key path            PEM private key (required)
  -upstream url        http://host[:port] base to forward requests to (required)
  -features list       delta,resume,downlink,replay (default delta,resume,downlink)
  -max-conns number    concurrent connections (default 64)
  -insecure            accepted for compatibility; TLS material is still required"
        .to_owned()
}

fn parse_args<I>(args: I) -> Result<Args, String>
where
    I: IntoIterator<Item = String>,
{
    let mut parsed = Args::default();
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (raw, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(value) => Ok(value.clone()),
                None => iter.next().ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match flag.as_str() {
            "-listen" => parsed.listen = value("-listen")?,
            "-cert" => parsed.cert = value("-cert")?,
            "-key" => parsed.key = value("-key")?,
            "-upstream" => parsed.upstream = value("-upstream")?,
            "-features" => parsed.features = value("-features")?,
            "-max-conns" => {
                let raw = value("-max-conns")?;
                parsed.max_conns = raw
                    .parse()
                    .map_err(|_| format!("invalid -max-conns value {raw:?}"))?;
            }
            "-insecure" => parsed.insecure = true,
            "-h" | "--help" | "-help" => return Err(String::new()),
            other => return Err(format!("unknown flag {other}")),
        }
        // Release the closure's borrow of `iter` before the next iteration.
        drop(value);
    }

    if parsed.cert.is_empty() || parsed.key.is_empty() || parsed.upstream.is_empty() {
        return Err("-cert, -key and -upstream are required".to_owned());
    }
    Ok(parsed)
}
