use download_core::{download, Source};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "Usage: auto-get [URL ...] [-i FILE] [-O FILE]";

struct DownloadJob {
    source: Source,
    destination: PathBuf,
}

enum CliError {
    Usage(String),
    InputFile(io::Error),
}

impl From<&str> for CliError {
    fn from(message: &str) -> Self {
        Self::Usage(message.to_owned())
    }
}

fn prepare_download(url: &str, destination: Option<&Path>) -> Result<DownloadJob, &'static str> {
    let source = Source::parse(url)?;
    let destination = match destination {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from(source.suggested_filename()?),
    };
    Ok(DownloadJob {
        source,
        destination,
    })
}

fn parse_args() -> Result<Option<Vec<DownloadJob>>, CliError> {
    let mut args = env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        args.next();
        return if args.next().is_none() {
            Ok(None)
        } else {
            Err("help must be requested by itself".into())
        };
    }

    let mut urls = Vec::new();
    let mut input_file = None;
    let mut destination = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some(option @ ("-i" | "-O")) => {
                let path = if option == "-i" {
                    &mut input_file
                } else {
                    &mut destination
                };
                if path.is_some() {
                    return Err(CliError::Usage(format!(
                        "{option} may be specified only once"
                    )));
                }
                let value = args
                    .next()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| CliError::Usage(format!("{option} requires a path")))?;
                *path = Some(PathBuf::from(value));
            }
            Some(url) if !url.starts_with('-') => urls.push(url.to_owned()),
            Some(_) => return Err("expected a URL, -i FILE or -O FILE".into()),
            None => return Err("expected an HTTP(S) URL".into()),
        }
    }

    let contents = match input_file {
        Some(path) => fs::read_to_string(path).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                "input file must be UTF-8".into()
            } else {
                CliError::InputFile(error)
            }
        })?,
        None => String::new(),
    };
    let file_urls = contents
        .strip_prefix('\u{feff}')
        .unwrap_or(&contents)
        .lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let url = line.trim();
            (!url.is_empty()).then_some((url, Some(index + 1)))
        });
    let inputs: Vec<_> = urls
        .iter()
        .map(|url| (url.as_str(), None))
        .chain(file_urls)
        .collect();
    if inputs.is_empty() {
        return Err("at least one URL is required".into());
    }
    if inputs.len() > 1 && destination.is_some() {
        return Err("-O requires exactly one URL".into());
    }

    let downloads = inputs
        .into_iter()
        .map(|(url, line)| {
            prepare_download(url, destination.as_deref()).map_err(|error| match line {
                Some(line) => CliError::Usage(format!("input file line {line}: {error}")),
                None => error.into(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(downloads))
}

fn main() -> ExitCode {
    let downloads = match parse_args() {
        Ok(Some(downloads)) => downloads,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(CliError::Usage(error)) => {
            eprintln!("auto-get: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
        Err(CliError::InputFile(error)) => {
            eprintln!("auto-get: could not read input file: {error}");
            return ExitCode::FAILURE;
        }
    };

    let is_batch = downloads.len() > 1;
    let mut exit_code = ExitCode::SUCCESS;
    for (index, job) in downloads.iter().enumerate() {
        match download(&job.source, &job.destination) {
            Ok(bytes) => println!("Saved {} ({bytes} bytes)", job.destination.display()),
            Err(error) => {
                if is_batch {
                    eprintln!(
                        "auto-get: download {} ({}): {error}",
                        index + 1,
                        job.destination.display()
                    );
                } else {
                    eprintln!("auto-get: {error}");
                }
                exit_code = ExitCode::FAILURE;
            }
        }
    }
    exit_code
}
