//! CLI entry point for the payments engine.

use std::env;
use std::error::Error;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::path::PathBuf;
use std::process::ExitCode;

use payments_engine::BatchError;

#[derive(Debug)]
enum CliError {
    InvalidArguments,
    OpenInput { path: PathBuf, source: io::Error },
    Batch(BatchError),
}

impl Display for CliError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArguments => f.write_str("expected exactly one input CSV path"),
            Self::OpenInput { path, .. } => write!(f, "failed to open '{}'", path.display()),
            Self::Batch(error) => error.fmt(f),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidArguments => None,
            Self::OpenInput { source, .. } => Some(source),
            Self::Batch(error) => error.source(),
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_chain(&error);
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), CliError> {
    let path = parse_single_path()?;
    let file = File::open(&path).map_err(|source| CliError::OpenInput { path, source })?;

    let stdout = BufWriter::new(io::stdout().lock());
    let stderr = BufWriter::new(io::stderr().lock());

    payments_engine::process(file, stdout, stderr).map_err(CliError::Batch)?;
    Ok(())
}

fn parse_single_path() -> Result<PathBuf, CliError> {
    let mut args = env::args_os();
    let _program = args.next();
    match (args.next(), args.next()) {
        (Some(path), None) => Ok(PathBuf::from(path)),
        _ => Err(CliError::InvalidArguments),
    }
}

fn write_error_chain(error: &dyn Error) {
    use std::io::Write;

    let mut stderr = io::stderr().lock();
    let _ = write!(stderr, "error: {error}");
    let mut source = error.source();
    while let Some(cause) = source {
        let _ = write!(stderr, ": {cause}");
        source = cause.source();
    }
    let _ = writeln!(stderr);
}
