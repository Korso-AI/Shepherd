use crate::ipc::{self, MAX_FRAME};
use std::{
    io::{self, BufRead, Read, Write},
    thread,
};

pub fn run(generation: u16) -> io::Result<()> {
    let mut tx = ipc::connect(generation)?;
    tx.send(&serde_json::to_vec(&crate::context::Launch::capture()?)?)?;
    let mut rx = tx.try_clone()?;
    thread::Builder::new().spawn(move || {
        let mut stdout = io::stdout().lock();
        while let Ok(reply) = rx.receive() {
            if stdout
                .write_all(&reply)
                .and_then(|_| stdout.write_all(b"\n"))
                .and_then(|_| stdout.flush())
                .is_err()
            {
                break;
            }
        }
        // A lost peer must wake a relay blocked on stdin.
        std::process::exit(1)
    })?;
    let mut stdin = io::stdin().lock();
    let mut line = vec![];
    loop {
        line.clear();
        if stdin
            .by_ref()
            .take(MAX_FRAME as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        tx.send(&line)?;
    }
}
