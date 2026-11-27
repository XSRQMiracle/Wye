//! `wye` debugging CLI: constructs the platform adapter of this OS and hands over to
//! [`wye_cli::run`].

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let platform = match wye_cli::native_platform() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("wye: cannot initialize the audio platform: {e}");
            std::process::exit(1);
        }
    };
    std::process::exit(wye_cli::run(args, platform));
}
