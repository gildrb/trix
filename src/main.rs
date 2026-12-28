use std::path::Path;
use trix::{Platform, start};

fn main() -> std::process::ExitCode {
    let platform = if cfg!(target_os = "macos") {
        Platform::Darwin
    } else {
        Platform::Linux
    };
    start(Path::new("/"), platform).into()
}
