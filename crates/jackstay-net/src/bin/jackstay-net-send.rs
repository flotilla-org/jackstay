//! Encodes a local Jackstay CPU publication in VP9 and sends it over a link.
//!
//! An address is `unix:<path>` or `tcp:<host>:<port>`; a link is two
//! connections to it, control then media. With `--listen` the sender serves
//! one link at a time, attaching to the publication afresh for each, until
//! interrupted. With `--connect` it runs one link. Each run's report is
//! printed to stderr as JSON.
//!
//! The link carries the screen unencrypted, and the token is a shared secret,
//! not transport authentication: use a forwarded Unix socket, or TCP on
//! loopback or a trusted network. Listening on TCP beyond loopback needs a
//! token. `JACKSTAY_NET_TOKEN` supplies it without putting it on the command
//! line.

const USAGE: &str = "\
usage: jackstay-net-send --source <publication socket> (--listen | --connect) <address>
           [--token <t>] [--chroma prefer444|require444|any] [--offer-444]
           [--bitrate-kbps <n>] [--speed <n>] [--keyframe-interval <frames>]
  <address> is unix:<path> or tcp:<host>:<port>; JACKSTAY_NET_TOKEN sets the token.";

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    match unix::main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) if e.is_empty() => {
            println!("{USAGE}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("jackstay-net-send: {e}\n{USAGE}");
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
        let mut config = SenderConfig {
            token: std::env::var("JACKSTAY_NET_TOKEN").unwrap_or_default(),
            ..SenderConfig::default()
        };
        let mut args = std::env::args().skip(1);
        let number = |v: Option<String>, name: &str| -> Result<u32, String> {
            v.ok_or(format!("{name} needs a value"))?
                .parse()
                .map_err(|e| format!("{name}: {e}"))
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--source" => source = Some(PathBuf::from(args.next().ok_or("--source needs a path")?)),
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
                "--speed" => {
                    let v = args.next().ok_or("--speed needs a number")?;
                    config.encoder.speed = v.parse().map_err(|_| format!("--speed: {v:?} is not a number"))?;
                }
                "--keyframe-interval" => config.encoder.keyframe_interval = number(args.next(), "--keyframe-interval")?,
                // An empty error asks main for the usage on stdout.
                "-h" | "--help" => return Err(String::new()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let mode = mode.ok_or("--listen or --connect is required")?;
        if let Mode::Listen(address) = &mode
            && !address.is_local()
            && config.token.is_empty()
        {
            return Err("listening beyond loopback needs a token (--token or JACKSTAY_NET_TOKEN)".into());
        }
        config.encoder.validate().map_err(|e| e.to_string())?;
        Ok((source.ok_or("--source is required")?, mode, config))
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
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        match mode {
            Mode::Connect(address) => {
                let (control, media) = link::connect(&address).map_err(|e| e.to_string())?;
                run_once(&source, control, media, &config);
            }
            Mode::Listen(address) => {
                let listener = LinkListener::bind(&address).map_err(|e| e.to_string())?;
                while let Some((control, media)) = listener.accept(&INTERRUPTED).map_err(|e| e.to_string())? {
                    run_once(&source, control, media, &config);
                }
            }
        }
        Ok(())
    }
}
