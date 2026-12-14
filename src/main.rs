use clap::Parser;

fn main() {
    if let Err(error) = ffrp::cli::run(ffrp::cli::Cli::parse()) {
        eprintln!("✖ {error:#}");
        std::process::exit(1);
    }
}
