fn main() {
    std::process::exit(wye_cli::main_entry(std::env::args().skip(1).collect()));
}
