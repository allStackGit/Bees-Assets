#![recursion_limit = "512"]

#[path = "../launch.rs"]
mod launch;
#[path = "../private_file.rs"]
mod private_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "client")]
    bees_clipboard::initialize();
    launch::run()
}
