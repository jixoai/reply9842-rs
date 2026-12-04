//! The `r9842-server` binary.
//!
//! Phase 1 wires up the dictionary only; the listener, spool and upstream
//! forwarding land next. Until they do, this binary is intentionally inert: it
//! validates the arguments it accepts, opens the dictionary so a wrong
//! directory or budget fails loudly at startup, and exits.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match r9842_server::cli::run(&args) {
        Ok(()) => {}
        Err(message) => {
            eprintln!("r9842-server: {message}");
            std::process::exit(2);
        }
    }
}
