// Exercise the real entry point without exposing a profile override in the installed binary.
use anyhow::{Result, bail, ensure};
use std::{env, path::Path, process::Command};
use trix::{Platform, start};

fn main() -> Result<()> {
    if let Some(root) = env::var_os("TRIX_TEST_ROOT") {
        let platform = match env::var("TRIX_TEST_OS")?.as_str() {
            "darwin" => Platform::Darwin,
            "linux" => Platform::Linux,
            other => bail!("invalid platform {other}"),
        };
        std::process::exit(i32::from(start(Path::new(&root), platform)));
    }
    for suite in ["tests/darwin.py", "tests/nixos.py"] {
        let status = Command::new("python3")
            .arg(suite)
            .arg(env::current_exe()?)
            .status()?;
        ensure!(status.success(), "{suite}: {status}");
    }
    Ok(())
}
