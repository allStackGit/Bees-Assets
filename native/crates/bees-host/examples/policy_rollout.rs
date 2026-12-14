#![recursion_limit = "1024"]

#[path = "../src/launch.rs"]
mod launch;
#[path = "../src/private_file.rs"]
mod private_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    launch::run()
}
