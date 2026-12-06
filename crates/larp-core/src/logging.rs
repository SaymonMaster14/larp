//! One tracing setup for every binary.
//!
//! Filter with `LARP_LOG` (falls back to `RUST_LOG`), e.g.
//! `LARP_LOG=larp_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing. A few dozen lines at the start,
//!   then a few lines each report.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `LARP_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary: no "as before", run names, or why the
//!   code is as it is. That is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `LARP_LOG`: info, and in a diagnostics build the
/// debug lines of the layer's own crates (every target starting `larp`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,larp=debug"
} else {
    "info"
};

/// The writer the layer logs to: `LARP_LOG_FILE`'s file when set (appended,
/// created), else stderr.
///
/// A reader that goes away closes a pipe, and `eprintln` inside a pipeline
/// worker then panics ("failed printing to stderr: The pipe is being closed",
/// os error 232): the worker dies holding the pipeline it was making, and
/// every draw waiting for it waits forever. With a file named here the layer
/// always has somewhere to write.
struct FileMakeWriter(std::path::PathBuf);

struct FileWriter(std::fs::File);

impl std::io::Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileMakeWriter {
    type Writer = FileWriter;

    fn make_writer(&'a self) -> Self::Writer {
        // Uma abertura por linha: nada fica preso se o arquivo for trocado, e
        // um erro não envenena o subscriber (cai em stderr pelo `fmt`).
        match std::fs::OpenOptions::new().create(true).append(true).open(&self.0) {
            Ok(file) => FileWriter(file),
            // Sem arquivo: um writer que engole, para não falhar em laço.
            Err(_) => FileWriter(std::fs::File::open(std::path::Path::new("NUL")).unwrap_or_else(|_| {
                std::fs::File::create(std::path::Path::new("NUL")).expect("NUL exists")
            })),
        }
    }
}

pub fn init() {
    let filter = std::env::var("LARP_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT));
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_writer(writer()),
        )
        .try_init();
}

/// The layer's writer: a file when `LARP_LOG_FILE` names one, else stderr.
enum Writer {
    File(FileMakeWriter),
    Stderr,
}

fn writer() -> Writer {
    match std::env::var_os("LARP_LOG_FILE").filter(|p| !p.is_empty()) {
        Some(path) => Writer::File(FileMakeWriter(std::path::PathBuf::from(path))),
        None => Writer::Stderr,
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Writer {
    type Writer = Box<dyn std::io::Write + 'a>;

    fn make_writer(&'a self) -> Self::Writer {
        match self {
            Writer::File(file) => Box::new(file.make_writer()),
            Writer::Stderr => Box::new(std::io::stderr()),
        }
    }
}
