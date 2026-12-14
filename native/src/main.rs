use shepherd::{daemon, relay};
use std::{env, io};

fn generation(value: &str) -> io::Result<u16> {
    value
        .parse::<u16>()
        .ok()
        .filter(|g| *g != 0)
        .ok_or(io::ErrorKind::InvalidInput.into())
}
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [mode, tail @ ..] if mode == "login" || mode == "logout" => {
            shepherd::login::run(mode, tail)
        }
        [mode, args @ ..] if mode == "install" => shepherd::install::run(args),
        [mode] if mode == "mcp" => relay::run(generation(
            &env::var("SHEPHERD_GENERATION").unwrap_or_else(|_| "1".into()),
        )?),
        [mode, args @ ..] if mode == "inbox-hook" => {
            shepherd::hook::run(args);
            Ok(())
        }
        [mode, g] if mode == "daemon" => daemon::serve(generation(g)?),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}
