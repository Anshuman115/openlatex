fn main() {
    if let Err(error) = openlatex_desktop::run() {
        eprintln!("OpenLaTeX could not start: {error}");
        std::process::exit(1);
    }
}
