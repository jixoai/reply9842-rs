//! Argument parsing for the `r9842-server` binary.
//!
//! Uses the same `-flag value` / `-flag=value` shape as the other binaries in
//! this workspace so a deployment script does not need a second style. Parsing
//! is pure so it is testable without touching the filesystem or the network.

use std::collections::HashMap;
use std::path::PathBuf;

/// Default dictionary budget, matching the Go server's `-cache-mb`.
pub const DEFAULT_DICT_MB: u64 = 256;

/// The validated startup configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Directory holding the dictionary bodies.
    pub dict_dir: PathBuf,
    /// Dictionary budget in bytes.
    pub dict_bytes: u64,
}

/// Parses `args` (including `argv[0]`) into [`Options`].
///
/// # Errors
///
/// Returns a human-readable message for an unknown flag, a missing value, or an
/// unparsable number.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut flags: HashMap<String, String> = HashMap::new();
    let mut index = 1;
    while index < args.len() {
        let token = &args[index];
        index += 1;
        if token == "-h" || token == "--help" {
            return Err(usage());
        }
        let Some(name) = token.strip_prefix('-') else {
            return Err(format!("unexpected positional argument: {token}"));
        };
        let (name, inline) = match name.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (name, None),
        };
        let value = match inline {
            Some(value) => value,
            None => {
                let Some(value) = args.get(index) else {
                    return Err(format!("-{name} needs a value"));
                };
                index += 1;
                value.clone()
            }
        };
        flags.insert(name.to_owned(), value);
    }

    let dict_dir = flags
        .remove("dict-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/reply9842/dicts"));
    let dict_mb = match flags.remove("dict-mb") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("-dict-mb must be a number: {error}"))?,
        None => DEFAULT_DICT_MB,
    };
    if let Some((name, _)) = flags.iter().next() {
        return Err(format!("unknown flag -{name}\n{}", usage()));
    }
    if dict_mb == 0 {
        return Err("-dict-mb must be greater than zero".to_owned());
    }

    Ok(Options {
        dict_dir,
        dict_bytes: dict_mb.saturating_mul(1024 * 1024),
    })
}

fn usage() -> String {
    let mut out = String::from("usage: r9842-server [options]\n");
    out.push_str("  -dict-dir DIR    dictionary bodies root (default /var/lib/reply9842/dicts)\n");
    out.push_str("  -dict-mb N       dictionary budget in MB (default 256)\n");
    out
}

/// Parses the arguments and opens the dictionary.
///
/// Opening here means a bad directory or budget fails at startup instead of on
/// the first delta request.
///
/// # Errors
///
/// Returns a message for bad arguments or a dictionary that cannot be opened.
pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;
    let dictionary = crate::Dictionary::open(options.dict_dir.clone(), options.dict_bytes)
        .map_err(|error| {
            format!(
                "cannot open dictionary at {}: {error}",
                options.dict_dir.display()
            )
        })?;
    println!(
        "dictionary ready: {} bodies, {} bytes at {}",
        dictionary.len(),
        dictionary.bytes(),
        options.dict_dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        std::iter::once("r9842-server")
            .chain(list.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let options = parse(&args(&[])).expect("defaults");
        assert_eq!(options.dict_bytes, DEFAULT_DICT_MB * 1024 * 1024);
        assert_eq!(
            options.dict_dir,
            PathBuf::from("/var/lib/reply9842/dicts")
        );
    }

    #[test]
    fn both_flag_shapes_are_accepted() {
        let spaced = parse(&args(&["-dict-dir", "/tmp/d", "-dict-mb", "64"])).expect("spaced");
        let inline = parse(&args(&["-dict-dir=/tmp/d", "-dict-mb=64"])).expect("inline");
        assert_eq!(spaced, inline);
        assert_eq!(spaced.dict_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn a_bad_number_is_rejected() {
        let error = parse(&args(&["-dict-mb", "lots"])).expect_err("bad number");
        assert!(error.contains("-dict-mb must be a number"), "{error}");
    }

    #[test]
    fn a_missing_value_is_rejected() {
        let error = parse(&args(&["-dict-dir"])).expect_err("missing value");
        assert!(error.contains("needs a value"), "{error}");
    }

    #[test]
    fn an_unknown_flag_is_rejected_with_usage() {
        let error = parse(&args(&["-nope", "x"])).expect_err("unknown");
        assert!(error.contains("unknown flag -nope"), "{error}");
        assert!(error.contains("usage:"), "usage must be shown: {error}");
    }

    #[test]
    fn a_zero_budget_is_rejected() {
        let error = parse(&args(&["-dict-mb", "0"])).expect_err("zero budget");
        assert!(error.contains("greater than zero"), "{error}");
    }

    #[test]
    fn help_returns_usage() {
        let error = parse(&args(&["-h"])).expect_err("help");
        assert!(error.starts_with("usage:"), "{error}");
    }
}
