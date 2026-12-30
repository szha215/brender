#![forbid(unsafe_code)]

use std::env;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use brender_capture::{RingTail, relay_streams};

fn arguments() -> Result<(PathBuf, RingTail), String> {
    let usage = "usage: brender-capture --control-socket <path> [kept-bytes]";
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some("--control-socket".as_ref()) {
        return Err(usage.into());
    }
    let path = args.next().filter(|path| !path.is_empty()).ok_or(usage)?;
    let tail = match args.next() {
        Some(value) => {
            let limit = value.to_str().ok_or(usage)?.parse().map_err(|_| usage)?;
            RingTail::new(limit).map_err(|e| e.to_string())?
        }
        None => RingTail::default(),
    };
    if args.next().is_some() {
        return Err(usage.into());
    }
    Ok((path.into(), tail))
}

fn main() -> ExitCode {
    let (path, tail) = match arguments() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let result = UnixStream::connect(path)
        .and_then(|link| relay_streams(io::stdin(), io::stdout(), link, tail));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("brender-capture: {error}");
            ExitCode::FAILURE
        }
    }
}
