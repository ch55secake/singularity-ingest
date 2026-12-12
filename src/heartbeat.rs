use crate::utils;
use core::time::Duration;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use tracing::{info, warn};

#[derive(Serialize)]
struct Heartbeat {
    instance: u32,
}

fn endpoint(url: &str) -> Option<String> {
    let root = url.trim_end_matches('/').strip_suffix("/ingest/salts")?;
    Some(format!("{root}/ingest/heartbeat"))
}

fn installation_id(dir: &Path) -> io::Result<u32> {
    std::fs::create_dir_all(dir)?;
    // The Steam launch wrapper and autostart watcher can start together.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("collector-id"))?;
    file.lock()?;
    let mut bytes = [0; 4];
    if file.metadata()?.len() == 4 {
        file.read_exact(&mut bytes)?;
    } else {
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        file.set_len(0)?;
        file.write_all(&bytes)?;
    }
    Ok(u32::from_le_bytes(bytes))
}

pub(crate) fn watch() {
    let Some(url) = utils::ingest_url().ok().and_then(endpoint) else {
        return;
    };
    let Some(dir) = dirs::data_dir() else {
        warn!("No data directory for collector heartbeats");
        return;
    };
    let instance = match installation_id(&dir.join("deadlock-api-ingest")) {
        Ok(id) => id,
        Err(error) => {
            warn!(%error, "Could not initialise collector heartbeats");
            return;
        }
    };
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .max_redirects(0)
        .build()
        .new_agent();
    let mut failed = false;
    loop {
        let result = utils::post_with(&agent, &url, &Heartbeat { instance });
        match &result {
            Err(error) if !failed => {
                warn!(%error, "Collector heartbeat failed; retrying next minute");
            }
            Ok(()) if failed => info!("Collector heartbeat recovered"),
            _ => {}
        }
        failed = result.is_err();
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_only_targets_the_configured_singularity_server() {
        assert_eq!(
            endpoint("https://example.org/base/ingest/salts/").as_deref(),
            Some("https://example.org/base/ingest/heartbeat")
        );
        assert_eq!(endpoint("https://example.org/other"), None);
    }

    #[test]
    fn concurrent_watchers_and_restarts_share_an_installation() {
        let dir = std::env::temp_dir().join(format!("heartbeat-test-{}", std::process::id()));
        let id = std::thread::scope(|scope| {
            let other = scope.spawn(|| installation_id(&dir).unwrap());
            let id = installation_id(&dir).unwrap();
            assert_eq!(other.join().unwrap(), id);
            id
        });
        assert_eq!(installation_id(&dir).unwrap(), id);
        std::fs::remove_file(dir.join("collector-id")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
