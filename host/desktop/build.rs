use std::path::Path;

fn main() {
    // A clean checkout compiles the Rust shell before the Svelte bundle exists.
    // Seed a minimal entry point so the Tauri context builder never fails; a
    // real package build replaces it with the built UI.
    let dist = Path::new("ui/dist");
    if !dist.join("index.html").exists() {
        let _ = std::fs::create_dir_all(dist);
        let _ = std::fs::write(
            dist.join("index.html"),
            "<!doctype html><meta charset=\"utf-8\"><title>WhaleRein Hub</title>\
             <p>Build the Hub UI with pnpm --dir ui build.</p>",
        );
    }
    tauri_build::build()
}
