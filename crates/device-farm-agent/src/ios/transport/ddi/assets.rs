//! Only these files may be read or downloaded. Never trust manifest paths.
use anyhow::{Context, Result, ensure};
use idevice::{services::cryptexd::Cryptex1Assets, tss::select_cryptex_build_identity};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

const SOURCE: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/d35005adb77a9912fcacda65873cd7f08fb72f7f/PersonalizedImages/Xcode_iOS_DDI_Cryptex";
const BUILD: &str = "27C47";
pub(super) const VERSION: &str = "27.3.47.0";

struct FileSpec {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

impl FileSpec {
    fn read(&self, reader: impl Read) -> Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(self.size as usize);
        reader.take(self.size + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == self.size && hex::encode(Sha256::digest(&bytes)) == self.sha256,
            "DDI verification failed for {}",
            self.name
        );
        Ok(bytes)
    }

    fn load(&self, cache: Option<&Path>, agent: &ureq::Agent) -> Result<Vec<u8>> {
        let path = cache.map(|dir| dir.join(self.name));
        if let Some(path) = &path
            && let Ok(file) = fs::File::open(path)
            && let Ok(bytes) = self.read(file)
        {
            return Ok(bytes);
        }
        let response = agent.get(&format!("{SOURCE}/{}", self.name)).call()?;
        ensure!(response.status() == 200, "unexpected DDI download status");
        let bytes = self.read(response.into_reader())?;
        if let Some(path) = path
            && let Err(error) = save(&path, &bytes)
        {
            tracing::warn!(%error, "could not cache verified DDI file");
        }
        Ok(bytes)
    }
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().context("missing cache directory")?)?;
    let temp = path.with_extension(uuid::Uuid::new_v4().to_string());
    let mut file = fs::File::create_new(&temp)?;
    let result = file.write_all(bytes);
    drop(file);
    if let Err(error) = result.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(error.into());
    }
    Ok(())
}

// SHA-256 pins for the normalized manifest and Apple's four Cryptex1 payloads.
const FILES: [FileSpec; 5] = [
    FileSpec {
        name: "BuildManifest.plist",
        size: 804097,
        sha256: "82dfaea6380c3c4e4c9f2d367b0f8524d3ccf3669ad5ce7d4a4f84b9daed61cb",
    },
    FileSpec {
        name: "Image.dmg",
        size: 19717632,
        sha256: "e4b0de4bdf85edaacd01da60813e19aace08c727acb4ceb0e5309c7a3d2d8cea",
    },
    FileSpec {
        name: "Image.dmg.trustcache",
        size: 1983,
        sha256: "d679b8aba65c3b38a0effb50c6e64865bcf83501bf614e212bd1343731b540ba",
    },
    FileSpec {
        name: "Image.dmg.cryptex_info",
        size: 428,
        sha256: "d4cc2a0ac05e7df055e508a121188f046e0c811fb51df3196b47fa6d27631dfc",
    },
    FileSpec {
        name: "Image.dmg.root_hash",
        size: 229,
        sha256: "757685da3dbc0d572682359ae9fb6ddcc53bf46f9af178359d55a03c6d40f500",
    },
];

pub(super) fn https() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .https_only(true)
        .redirects(0)
        .timeout_connect(Duration::from_secs(8))
        .timeout(Duration::from_secs(40))
}

fn load(cache: Option<&Path>) -> Result<Cryptex1Assets> {
    let agent = https().build();
    let manifest: plist::Dictionary = plist::from_bytes(&FILES[0].load(cache, &agent)?)?;
    ensure!(
        manifest
            .get("ProductBuildVersion")
            .and_then(plist::Value::as_string)
            == Some(BUILD),
        "unexpected DDI build"
    );
    let identity = select_cryptex_build_identity(&manifest)?.clone();
    let info = FILES[3].load(cache, &agent)?;
    let metadata: plist::Dictionary = plist::from_bytes(&info)?;
    ensure!(
        metadata
            .get("CFBundleIdentifier")
            .and_then(plist::Value::as_string)
            == Some(super::IDENTIFIER)
            && metadata
                .get("CFBundleVersion")
                .and_then(plist::Value::as_string)
                == Some(VERSION),
        "unexpected DDI metadata"
    );
    Ok(Cryptex1Assets::from_parts(
        FILES[1].load(cache, &agent)?,
        FILES[2].load(cache, &agent)?,
        info,
        FILES[4].load(cache, &agent)?,
        identity,
    ))
}

pub(super) async fn obtain() -> Result<Cryptex1Assets> {
    // Multiple phones may need the same download at startup.
    static DOWNLOAD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    tokio::task::spawn_blocking(|| {
        let _guard = DOWNLOAD.lock().unwrap_or_else(|e| e.into_inner());
        let cache = crate::config::user_app_data_dir().map(|p| p.join("ddi").join(BUILD));
        load(cache.as_deref())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_modified_or_oversize_downloads() {
        let spec = FileSpec {
            name: "test",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        assert_eq!(spec.read(&b"abc"[..]).unwrap(), b"abc");
        for invalid in ["abd", "abcd", "ab"] {
            assert!(spec.read(invalid.as_bytes()).is_err());
        }
    }
}
