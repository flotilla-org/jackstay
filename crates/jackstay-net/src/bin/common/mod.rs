//! What jackstay-net-send and jackstay-net-recv share: the main wrapper,
//! link options, the listen guard and the listen/connect loop.

use std::sync::{Arc, atomic::AtomicBool};

use jackstay::local::{Endpoint, Scope, Transport};
use jackstay_graph::ChromaPolicy;
use jackstay_net::{
    link::{self, Address, LinkListener, Socket},
    scope::{INTERRUPTED, catch_interrupts},
};

/// Shared help for the link options.
pub const LINK_USAGE: &str = "\
  <address> is unix:<path> or tcp:<host>:<port>; a link is two connections to it.
  --token is a shared secret for links that already run inside a tunnel
  (SSH, Tender): it is sent before the peer is checked, so it is not
  authentication. JACKSTAY_NET_TOKEN sets it off the command line.";

/// Runs `run`, printing `usage` on `-h` (an empty error) or after an error.
pub fn main(name: &str, usage: &str, run: impl FnOnce() -> Result<(), String>) -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) if e.is_empty() => {
            println!("{usage}\n{LINK_USAGE}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{name}: {e}\n{usage}\n{LINK_USAGE}");
            std::process::ExitCode::FAILURE
        }
    }
}

pub enum Mode {
    Listen(Address),
    Connect(Address),
}

/// The options both halves take.
pub struct Link {
    pub mode: Option<Mode>,
    pub token: String,
    pub chroma_policy: ChromaPolicy,
}

impl Link {
    pub fn new() -> Self {
        Self {
            mode: None,
            token: std::env::var("JACKSTAY_NET_TOKEN").unwrap_or_default(),
            chroma_policy: ChromaPolicy::Prefer444,
        }
    }

    /// Takes `arg` (and its value) if it is a link option; `Ok(false)` if not.
    pub fn parse(&mut self, arg: &str, args: &mut impl Iterator<Item = String>) -> Result<bool, String> {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg {
            "--listen" => self.mode = Some(Mode::Listen(value()?.parse()?)),
            "--connect" => self.mode = Some(Mode::Connect(value()?.parse()?)),
            "--token" => self.token = value()?,
            "--chroma" => {
                self.chroma_policy = match value()?.as_str() {
                    "prefer444" => ChromaPolicy::Prefer444,
                    "require444" => ChromaPolicy::Require444,
                    "any" => ChromaPolicy::Any,
                    other => return Err(format!("--chroma: {other:?}")),
                }
            }
            // An empty error asks main for the usage on stdout.
            "-h" | "--help" => return Err(String::new()),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Runs `half` on one link with `--connect`, or on each accepted link
    /// with `--listen` until interrupted. Listening on TCP beyond loopback
    /// needs a token.
    pub fn serve(self, mut half: impl FnMut(Socket, Socket, Arc<AtomicBool>)) -> Result<(), String> {
        let mode = self.mode.ok_or("--listen or --connect is required")?;
        if let Mode::Listen(address) = &mode
            && !address.is_local()
            && self.token.is_empty()
        {
            return Err("listening beyond loopback needs a token (--token or JACKSTAY_NET_TOKEN)".into());
        }
        catch_interrupts();
        let stop = || Arc::new(AtomicBool::new(false));
        match mode {
            Mode::Connect(address) => {
                let (control, media) = link::connect(&address).map_err(|e| e.to_string())?;
                half(control, media, stop());
            }
            Mode::Listen(address) => {
                let listener = LinkListener::bind(&address).map_err(|e| e.to_string())?;
                while let Some((control, media)) = listener.accept(&INTERRUPTED).map_err(|e| e.to_string())? {
                    half(control, media, stop());
                }
            }
        }
        Ok(())
    }
}

/// A Jackstay endpoint for this user by name.
pub fn endpoint(name: &str) -> Result<Endpoint, String> {
    Endpoint::new(Scope::User, name, Transport::LocalStream).map_err(|e| format!("endpoint {name:?}: {e}"))
}

/// Prints a run's report as JSON, or why it failed.
pub fn report<T: serde::Serialize>(name: &str, result: Result<T, link::Error>) {
    match result {
        Ok(report) => eprintln!("{}", serde_json::to_string(&report).unwrap_or_default()),
        Err(e) => eprintln!("{name}: link ended: {e}"),
    }
}
