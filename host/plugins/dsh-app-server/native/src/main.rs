#[cfg(windows)]
mod relay;

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    relay::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The DSH App Server pipe component requires Windows.");
    std::process::exit(1);
}
