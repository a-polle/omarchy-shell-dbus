mod input_method;
mod screensaver;

use std::env;
use std::process;

fn usage() {
    eprintln!(
        "Usage: omarchy-shell-dbus <subcommand>\n\
         \n\
         Subcommands:\n\
         \x20 screensaver   Own org.freedesktop.ScreenSaver and emit JSON inhibitor updates\n\
         \x20 input-method  Watch Fcitx5 input method state and handle cycle commands on stdin"
    );
}

fn main() {
    let mut args = env::args().skip(1);
    let code = match args.next().as_deref() {
        Some("screensaver") => screensaver::run(),
        Some("input-method") => input_method::run(),
        Some("--version" | "-V") => {
            println!("omarchy-shell-dbus {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("--help" | "-h") => {
            usage();
            0
        }
        _ => {
            usage();
            2
        }
    };
    process::exit(code);
}
