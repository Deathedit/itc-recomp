//! Logging: `tracing` to itc.log (everything), files.log (target "files")
//! and stderr (info and up, not files). Each line: seconds since start and
//! the guest thread id (or the host thread's name).

use std::fmt;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, filter};

static START: OnceLock<Instant> = OnceLock::new();
static FILES: Mutex<Vec<Arc<Mutex<File>>>> = Mutex::new(Vec::new());

pub fn start_time() -> Instant {
    *START.get_or_init(Instant::now)
}

struct LineFormat;

impl<S, N> FormatEvent<S, N> for LineFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut w: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        let t = start_time().elapsed().as_secs_f64();
        let who = match crate::kernel::thread::current_id_if_any() {
            Some(id) => format!("t{id:<3}"),
            None => std::thread::current().name().unwrap_or("?").chars().take(8).collect(),
        };
        let lvl = match *event.metadata().level() {
            Level::ERROR => "E ",
            Level::WARN => "W ",
            Level::INFO => "",
            Level::DEBUG => "D ",
            Level::TRACE => "T ",
        };
        write!(w, "{t:10.4} [{who:>8}] {lvl}")?;
        ctx.field_format().format_fields(w.by_ref(), event)?;
        writeln!(w)
    }
}

#[derive(Clone)]
struct FileWriter(Arc<Mutex<File>>);

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

/// Opens itc.log and files.log in `dir` and installs the subscriber.
pub fn init(dir: &Path, quiet: bool) -> anyhow::Result<()> {
    start_time();
    let main = Arc::new(Mutex::new(File::create(dir.join("itc.log"))?));
    let files = Arc::new(Mutex::new(File::create(dir.join("files.log"))?));
    FILES.lock().unwrap().extend([main.clone(), files.clone()]);
    let mw = FileWriter(main);
    let fw = FileWriter(files);
    let main_layer = tracing_subscriber::fmt::layer()
        .event_format(LineFormat)
        .with_ansi(false)
        .with_writer(move || mw.clone())
        .with_filter(filter::LevelFilter::DEBUG);
    let files_layer = tracing_subscriber::fmt::layer()
        .event_format(LineFormat)
        .with_ansi(false)
        .with_writer(move || fw.clone())
        .with_filter(filter::filter_fn(|m| m.target() == "files"));
    let stderr_level = if quiet { Level::WARN } else { Level::INFO };
    let stderr_layer = tracing_subscriber::fmt::layer()
        .event_format(LineFormat)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_filter(filter::filter_fn(move |m| m.target() != "files" && *m.level() <= stderr_level));
    let sub = tracing_subscriber::registry().with(main_layer).with(files_layer).with(stderr_layer);
    tracing::subscriber::set_global_default(sub)?;
    Ok(())
}

pub fn flush() {
    if let Ok(files) = FILES.try_lock() {
        for f in files.iter() {
            if let Ok(mut f) = f.try_lock() {
                let _ = f.flush();
            }
        }
    }
}
