fn main() {
    if let Err(e) = amlburn::run() {
        eprintln!("amlburn: {e:#}");
        std::process::exit(1);
    }
}
