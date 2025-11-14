use anyhow::Result;
use chromedriver_patcher::Patcher;
use log::{error, info};

fn main() -> Result<()> {
    env_logger::init();

    info!("Starting chromedriver-patcher...");
    let mut patcher = Patcher::new(None, true, Some(126))?;

    match patcher.auto(None, None) {
        Ok(true) => {
            info!("Executable path: {:?}", patcher.executable_path);
        }
        Ok(false) => {
            info!("Patcher ran but did not confirm patch.");
        }
        Err(e) => {
            error!("An error occurred: {}", e);
        }
    }

    Ok(())
}
