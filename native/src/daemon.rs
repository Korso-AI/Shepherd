use crate::ipc::{self, platform};
use std::{
    io,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(60);
struct State {
    clients: u32,
    last: Instant,
}
impl State {
    fn idle(&self) -> bool {
        self.clients == 0 && self.last.elapsed() >= IDLE
    }
}
struct Connection(Arc<Mutex<State>>);
impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.clients -= 1;
        state.last = Instant::now();
    }
}

pub fn serve(generation: u16) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut listener = platform::Listener::bind(generation)?;
    let state = Arc::new(Mutex::new(State {
        clients: 0,
        last: Instant::now(),
    }));
    let monitor = state.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(200));
            if monitor.lock().unwrap().idle()
                && let Ok(_guard) = platform::lock(generation)
                && monitor.lock().unwrap().idle()
            {
                // Keep the startup lock until the OS tears down the blocking listener.
                std::process::exit(0)
            }
        }
    });
    loop {
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let other_clients = {
            let mut s = state.lock().unwrap();
            s.clients += 1;
            s.clients - 1
        };
        let handle = runtime.handle().clone();
        let lease = Connection(state.clone());
        thread::Builder::new().spawn(move || {
            let _lease = lease;
            if let Ok(channel) = ipc::accept(stream, generation, other_clients) {
                let _ = crate::mcp::connection::run(channel, handle);
            }
        })?;
    }
}
