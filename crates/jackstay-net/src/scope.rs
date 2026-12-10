//! A half's thread scope over its two link streams.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::link::LinkStream;

/// Owns a half's threads: setting `stop`, or dropping the scope, shuts the
/// link streams so blocked reads return, then joins.
pub(crate) struct Scope<S: LinkStream> {
    stop: Arc<AtomicBool>,
    streams: Vec<S>,
    threads: Vec<JoinHandle<()>>,
}

impl<S: LinkStream> Scope<S> {
    pub(crate) fn new(stop: Arc<AtomicBool>, media: &S, control: &S) -> io::Result<Self> {
        let wake = [media.try_clone_link()?, control.try_clone_link()?];
        let flag = stop.clone();
        let watcher = thread::Builder::new().name("jackstay-net-stop".into()).spawn(move || {
            while !flag.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            for stream in &wake {
                stream.shutdown_link();
            }
        })?;
        Ok(Self {
            stop,
            streams: vec![media.try_clone_link()?, control.try_clone_link()?],
            threads: vec![watcher],
        })
    }

    pub(crate) fn spawn(&mut self, name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
        self.threads.push(thread::Builder::new().name(name.into()).spawn(run)?);
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        self.stop.store(true, Ordering::Release);
        for stream in &self.streams {
            stream.shutdown_link();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl<S: LinkStream> Drop for Scope<S> {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, os::unix::net::UnixStream, sync::mpsc};

    use super::*;

    #[test]
    fn dropping_the_scope_wakes_blocked_reads_and_joins_them() {
        let (media, _media_peer) = UnixStream::pair().unwrap();
        let (control, _control_peer) = UnixStream::pair().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut scope = Scope::new(stop.clone(), &media, &control).unwrap();
        let (done, finished) = mpsc::channel();
        let mut reader = media.try_clone().unwrap();
        scope
            .spawn("blocked-reader", move || {
                let _ = reader.read(&mut [0]);
                done.send(()).unwrap();
            })
            .unwrap();
        drop(scope);
        assert!(stop.load(Ordering::Acquire));
        finished.try_recv().unwrap();
    }
}
