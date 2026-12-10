//! Encodes a local Jackstay CPU publication in VP9 and sends it over a link.
//!
//! ```text
//! jackstay-net-send --source <publication socket> (--listen | --connect) <address>
//!     [--token <t>] [--chroma prefer444|require444|any] [--offer-444]
//!     [--bitrate-kbps <n>] [--speed <n>] [--keyframe-interval <frames>]
//! ```
//!
//! An address is `unix:<path>` or `tcp:<host>:<port>`; a link is two
//! connections to it, control then media. With `--listen` the sender serves
//! one link at a time, attaching to the publication afresh for each, until
//! interrupted. With `--connect` it runs one link. Each run's report is
//! printed to stderr as JSON.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    match unix::main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jackstay-net-send: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("jackstay-net-send runs on Unix only for now");
    std::process::exit(1);
}

#[cfg(unix)]
mod unix {
    use std::{
        os::unix::net::UnixStream,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use jackstay_graph::ChromaPolicy;
    use jackstay_net::{
        link::{self, Address, LinkListener},
        sender::{self, SenderConfig},
    };

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }

    enum Mode {
        Listen(Address),
        Connect(Address),
    }

    fn parse() -> Result<(PathBuf, Mode, SenderConfig), String> {
        let mut source = None;
        let mut mode = None;
        let mut config = SenderConfig::default();
        let mut args = std::env::args().skip(1);
        let number = |v: Option<String>, name: &str| -> Result<u32, String> {
            v.ok_or(format!("{name} needs a value"))?
                .parse()
                .map_err(|e| format!("{name}: {e}"))
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--source" => source = args.next().map(PathBuf::from),
                "--listen" => mode = Some(Mode::Listen(args.next().ok_or("--listen needs an address")?.parse()?)),
                "--connect" => mode = Some(Mode::Connect(args.next().ok_or("--connect needs an address")?.parse()?)),
                "--token" => config.token = args.next().ok_or("--token needs a value")?,
                "--chroma" => {
                    config.chroma_policy = match args.next().as_deref() {
                        Some("prefer444") => ChromaPolicy::Prefer444,
                        Some("require444") => ChromaPolicy::Require444,
                        Some("any") => ChromaPolicy::Any,
                        other => return Err(format!("--chroma: {other:?}")),
                    }
                }
                "--offer-444" => config.encoder.offer_444 = true,
                "--bitrate-kbps" => config.encoder.bitrate_kbps = number(args.next(), "--bitrate-kbps")?,
                "--speed" => config.encoder.speed = number(args.next(), "--speed")? as i32,
                "--keyframe-interval" => config.encoder.keyframe_interval = number(args.next(), "--keyframe-interval")?,
                "-h" | "--help" => return Err("usage: see the module documentation".into()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok((
            source.ok_or("--source is required")?,
            mode.ok_or("--listen or --connect is required")?,
            config,
        ))
    }

    fn run_once(source: &PathBuf, control: link::Socket, media: link::Socket, config: &SenderConfig) {
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if INTERRUPTED.load(Ordering::Relaxed) {
                        stop.store(true, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
        };
        let result = UnixStream::connect(source)
            .map_err(sender::SenderError::from)
            .and_then(|stream| sender::run(stream, media, control, config.clone(), stop.clone()));
        stop.store(true, Ordering::Relaxed);
        let _ = watcher.join();
        match result {
            Ok(report) => eprintln!("{}", serde_json::to_string(&report).unwrap_or_default()),
            Err(e) => eprintln!("jackstay-net-send: link ended: {e}"),
        }
    }

    pub fn main() -> Result<(), String> {
        let (source, mode, config) = parse()?;
        // Without SA_RESTART, so an interrupt also ends a blocked accept.
        // SAFETY: the handler only stores to an atomic; the struct is zeroed
        // and then filled as sigaction(2) expects.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(libc::SIGINT, &raw const action, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut());
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        match mode {
            Mode::Connect(address) => {
                let (control, media) = link::connect(&address).map_err(|e| e.to_string())?;
                run_once(&source, control, media, &config);
            }
            Mode::Listen(address) => {
                let listener = LinkListener::bind(&address).map_err(|e| e.to_string())?;
                while !INTERRUPTED.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((control, media)) => run_once(&source, control, media, &config),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
            }
        }
        Ok(())
    }
}
