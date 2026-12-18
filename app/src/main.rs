fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => println!("floe {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: floe --version");
            std::process::exit(2);
        }
    }
}
