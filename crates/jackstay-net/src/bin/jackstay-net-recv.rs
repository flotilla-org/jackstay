//! Receives a VP9 link from jackstay-net-send and republishes it as a local
//! Jackstay CPU source.
//!
//! An address is `unix:<path>` or `tcp:<host>:<port>`; a link is two
//! connections to it, control then media. The source at `--publish` is bound
//! when the first codec configuration arrives and unlinked when the link
//! ends. With `--listen` the receiver serves one link at a time until
//! interrupted; with `--connect` it runs one link. Each run's report is
//! printed to stderr as JSON.
//!
//! The link is unencrypted and the token is a shared secret, not transport
//! authentication: use a forwarded Unix socket, or TCP on loopback or a
//! trusted network. Listening on TCP beyond loopback needs a token.
//! `JACKSTAY_NET_TOKEN` supplies it without putting it on the command line.

const USAGE: &str = "\
usage: jackstay-net-recv --publish <socket path> (--listen | --connect) <address>
           [--label <source label>] [--token <t>] [--chroma prefer444|require444|any] [--no-444]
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
            eprintln!("jackstay-net-recv: {e}\n{USAGE}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("jackstay-net-recv runs on Unix only for now");
    std::process::exit(1);
}

#[cfg(unix)]
mod unix {
    use std::{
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
        receiver::{self, ReceiverConfig},
    };

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }

    enum Mode {
        Listen(Address),
        Connect(Address),
    }

    fn parse() -> Result<(Mode, ReceiverConfig), String> {
        let mut publish = None;
        let mut label = None;
        let mut mode = None;
        let mut config = ReceiverConfig::new(PathBuf::new());
        config.token = std::env::var("JACKSTAY_NET_TOKEN").unwrap_or_default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--publish" => publish = Some(PathBuf::from(args.next().ok_or("--publish needs a path")?)),
                "--label" => label = Some(args.next().ok_or("--label needs a value")?),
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
                "--no-444" => config.accept_444 = false,
                // An empty error asks main for the usage on stdout.
                "-h" | "--help" => return Err(String::new()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let publish = publish.ok_or("--publish is required")?;
        config.label = label.unwrap_or_else(|| publish.display().to_string());
        config.publish = publish;
        let mode = mode.ok_or("--listen or --connect is required")?;
        if let Mode::Listen(address) = &mode
            && !address.is_local()
            && config.token.is_empty()
        {
            return Err("listening beyond loopback needs a token (--token or JACKSTAY_NET_TOKEN)".into());
        }
        Ok((mode, config))
    }

    fn run_once(control: link::Socket, media: link::Socket, config: &ReceiverConfig) {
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
        let result = receiver::run(
            media,
            control,
            config.clone(),
            stop.clone(),
            Box::new(|path| eprintln!("jackstay-net-recv: publishing at {}", path.display())),
        );
        stop.store(true, Ordering::Relaxed);
        let _ = watcher.join();
        match result {
            Ok(report) => eprintln!("{}", serde_json::to_string(&report).unwrap_or_default()),
            Err(e) => eprintln!("jackstay-net-recv: link ended: {e}"),
        }
    }

    pub fn main() -> Result<(), String> {
        let (mode, config) = parse()?;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        match mode {
            Mode::Connect(address) => {
                let (control, media) = link::connect(&address).map_err(|e| e.to_string())?;
                run_once(control, media, &config);
            }
            Mode::Listen(address) => {
                let listener = LinkListener::bind(&address).map_err(|e| e.to_string())?;
                while let Some((control, media)) = listener.accept(&INTERRUPTED).map_err(|e| e.to_string())? {
                    run_once(control, media, &config);
                }
            }
        }
        Ok(())
    }
}
