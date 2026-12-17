//! `itc [GAME_DIR] [options]`: runs the recompiled game.
//!
//!   --headless             no window (the GPU front end still runs)
//!   --seconds N            stop after N seconds and dump every guest thread
//!   --trace-imports        log every import call and result
//!   --break-import NAME    log a back chain (and stop in a debugger) at NAME (repeatable)
//!   --dump-imports         list the import bindings and exit
//!   --log-dir DIR          where itc.log and files.log go (default .)
//!   --user DIR             writable storage for cache:/hdd: (default ./user)
//!   --symbols FILE         guest symbol names (default generated/symbols.tsv)
//!   --quiet                only warnings on stderr
//!   --autopress            press START / A on port 0 every 3 s (test runs past the title)
//!   --record FILE          record port 0 (per presented frame) to FILE
//!   --replay FILE          play FILE back on port 0
//!
//! On Windows a release build opens no console window; started from a
//! terminal it prints there. The log is in `itc.log` (--log-dir).

// Windows, release: a Windows program, not a console one (platform::attach_console).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use itc_runtime::kernel::thread;
use itc_runtime::{debug, imports, loader, log, memory, platform, runtime};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

struct Args {
    game: PathBuf,
    /// No GAME_DIR given (the default, `game`).
    default_game: bool,
    headless: bool,
    seconds: Option<f64>,
    trace_imports: bool,
    breaks: Vec<String>,
    dump_imports: bool,
    log_dir: PathBuf,
    user: PathBuf,
    symbols: PathBuf,
    quiet: bool,
    autopress: bool,
    record: Option<PathBuf>,
    replay: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        game: PathBuf::from("game"),
        default_game: true,
        headless: false,
        seconds: None,
        trace_imports: false,
        breaks: Vec::new(),
        dump_imports: false,
        log_dir: PathBuf::from("."),
        user: PathBuf::from("user"),
        symbols: PathBuf::from("generated/symbols.tsv"),
        quiet: false,
        autopress: false,
        record: None,
        replay: None,
    };
    let mut it = std::env::args().skip(1);
    let mut positional = false;
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--headless" => a.headless = true,
            "--seconds" => a.seconds = Some(value("--seconds")?.parse().map_err(|e| format!("--seconds: {e}"))?),
            "--trace-imports" => a.trace_imports = true,
            "--break-import" => a.breaks.push(value("--break-import")?),
            "--dump-imports" => a.dump_imports = true,
            "--log-dir" => a.log_dir = value("--log-dir")?.into(),
            "--user" => a.user = value("--user")?.into(),
            "--symbols" => a.symbols = value("--symbols")?.into(),
            "--quiet" => a.quiet = true,
            "--autopress" => a.autopress = true,
            "--record" => a.record = Some(value("--record")?.into()),
            "--replay" => a.replay = Some(value("--replay")?.into()),
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if !positional => {
                a.game = s.into();
                a.default_game = false;
                positional = true;
            }
            s => return Err(format!("unexpected argument {s}")),
        }
    }
    Ok(a)
}

/// Without a GAME_DIR and no `game` here (itc.exe started from Explorer or a
/// shortcut, in its own folder): runs from the nearest folder above the
/// program that has `game/default.xex`, such as the repository for
/// `target/release/itc`. The relative defaults (`user`, the logs) follow.
fn find_game_dir() {
    if std::path::Path::new("game/default.xex").exists() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    if let Some(dir) = exe.ancestors().skip(1).find(|d| d.join("game/default.xex").is_file()) {
        let _ = std::env::set_current_dir(dir);
    }
}

/// Ends the program for an error found before or while starting the game.
fn fail(text: &str) -> ! {
    platform::show_error(text);
    log::flush();
    std::process::exit(1);
}

fn main() {
    platform::attach_console();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("itc: {e}");
                platform::show_error(&format!("itc: {e}"));
            }
            eprintln!("{}", include_str!("main.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//! ").trim_start_matches("//!")).collect::<Vec<_>>().join("\n"));
            std::process::exit(2);
        }
    };
    if args.default_game {
        find_game_dir();
    }
    let _ = std::fs::create_dir_all(&args.log_dir);
    if let Err(e) = log::init(&args.log_dir, args.quiet) {
        let text = format!("itc: can't open the logs in {}: {e:#}", args.log_dir.display());
        eprintln!("{text}");
        platform::show_error(&text);
        std::process::exit(1);
    }
    tracing::info!(
        "[itc] Import Tuner Challenge runtime, git {}; command line: {}",
        env!("ITC_GIT_HASH"),
        std::env::args().collect::<Vec<_>>().join(" ")
    );
    tracing::info!("[itc] started at {} (FILETIME), pid {}", platform::system_time(), std::process::id());

    if let Err(e) = memory::init() {
        tracing::error!("[memory] {e:#}");
        fail(&format!("Can't set up the game's memory: {e:#}"));
    }
    imports::TRACE_ALL.store(args.trace_imports, Ordering::Relaxed);
    imports::set_breaks(&args.breaks);
    runtime::init_function_table();
    itc_runtime::game::install();
    debug::init_symbols(args.symbols.exists().then_some(args.symbols.as_path()));
    debug::install_watches();
    debug::start_sampler();
    debug::start_peeks();

    let xex = args.game.join("default.xex");
    let loaded = match loader::load(&xex) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("[loader] {e:#}");
            let dir = std::env::current_dir().map(|d| d.join(&args.game)).unwrap_or_else(|_| args.game.clone());
            fail(&format!("Can't load {}: {e:#}\n\nThe game's files go in {}.", xex.display(), dir.display()));
        }
    };
    if args.dump_imports {
        print!("{}", loader::format_bindings(loaded));
        let stubs: Vec<&str> =
            loaded.bindings.iter().filter(|b| !b.implemented).map(|b| b.name.as_str()).collect();
        println!("{} imports, {} stubs: {}", loaded.bindings.len(), stubs.len(), stubs.join(" "));
        return;
    }
    platform::install_fault_handler(debug::report_fault);
    thread::FATAL_PANICS.store(true, Ordering::Relaxed);
    if loaded.entry != guest::ENTRY_POINT {
        tracing::warn!("[loader] the XEX entry {:08X} isn't the guest crate's {:08X}", loaded.entry, guest::ENTRY_POINT);
    }
    itc_runtime::input::set_autopress(args.autopress);
    if let Some(f) = &args.record {
        itc_runtime::input::set_record_file(f);
    }
    if let Some(f) = &args.replay {
        itc_runtime::input::set_replay_file(f);
    }
    itc_runtime::startup(&args.game, &args.user, args.headless);

    let (tx, rx) = std::sync::mpsc::channel::<u32>();
    let entry = guest::ENTRY_POINT;
    let stack = loaded.stack_size;
    std::thread::Builder::new()
        .name("guest-main".into())
        .stack_size(thread::HOST_STACK_SIZE)
        .spawn(move || {
            let code = thread::run_as_guest("main", entry, 0, 0, stack);
            let _ = tx.send(code);
        })
        .expect("can't start the main guest thread");

    let deadline = args.seconds.map(|s| std::time::Instant::now() + Duration::from_secs_f64(s));
    let outcome = itc_runtime::main_loop(&rx, deadline, args.headless);
    match outcome {
        itc_runtime::Outcome::EntryReturned(code) => {
            tracing::info!("[itc] entry returned with r3 = {code:#x}");
        }
        itc_runtime::Outcome::TimeUp => {
            tracing::info!("[itc] --seconds elapsed");
            debug::dump_threads("--seconds");
        }
        itc_runtime::Outcome::WindowClosed => {
            tracing::info!("[itc] window closed");
            debug::dump_threads("window closed");
        }
    }
    itc_runtime::gpu::log_totals();
    log::flush();
    platform::exit_now(0);
}
