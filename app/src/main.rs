fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => println!("jolla-kvm {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: jolla-kvm --version");
            std::process::exit(2);
        }
    }
}
