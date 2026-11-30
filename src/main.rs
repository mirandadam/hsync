use clap::Parser;
use hsync::{run, Args};

fn main() {
    let args = match Args::try_parse() {
        Ok(args) => args,
        // Usage errors exit with 1, as the specification requires; --help and --version with 0
        Err(e) if e.use_stderr() => {
            let _ = e.print();
            std::process::exit(1);
        }
        Err(e) => e.exit(),
    };
    match run(args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("Error: {:#}", e);
            std::process::exit(1);
        }
    }
}
