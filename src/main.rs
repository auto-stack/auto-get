use download_core::{download, Source};
use std::{env, path::PathBuf, process::ExitCode};

const USAGE: &str = "Usage: auto-get URL [-O FILE]";

struct Args {
    source: Source,
    destination: PathBuf,
}

fn parse_args() -> Result<Option<Args>, &'static str> {
    let mut args = env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        args.next();
        return if args.next().is_none() {
            Ok(None)
        } else {
            Err("help must be requested by itself")
        };
    }

    let mut url = None;
    let mut destination = None;
    while let Some(arg) = args.next() {
        if arg == "-O" {
            if destination.is_some() {
                return Err("-O may be specified only once");
            }
            destination = Some(PathBuf::from(
                args.next()
                    .filter(|path| !path.is_empty())
                    .ok_or("-O requires a path")?,
            ));
        } else {
            let arg = arg.into_string().map_err(|_| "expected an HTTP(S) URL")?;
            if arg.starts_with('-') || url.is_some() {
                return Err("expected one URL and an optional -O FILE");
            }
            url = Some(arg);
        }
    }

    let source = Source::parse(&url.ok_or("URL is required")?)?;
    let destination = match destination {
        Some(path) => path,
        None => PathBuf::from(source.suggested_filename()?),
    };
    Ok(Some(Args {
        source,
        destination,
    }))
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("auto-get: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match download(&args.source, &args.destination) {
        Ok(bytes) => {
            println!("Saved {} ({bytes} bytes)", args.destination.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("auto-get: {error}");
            ExitCode::FAILURE
        }
    }
}
