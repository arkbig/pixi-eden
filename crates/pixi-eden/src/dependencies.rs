use eden_core::state::sha256_bytes;
use eden_core::{AppError, AppResult, ErrorKind};
use flate2::read::GzDecoder;
use std::fmt::Display;
use std::io::Read;
use std::path::{Component, Path};
use std::time::Duration;
use tar::EntryType;
use ureq::tls::{RootCerts, TlsConfig};

pub const PIXI_VERSION: &str = "0.87.0";
pub const DIRENV_VERSION: &str = "2.38.2";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DOWNLOAD_LIMIT: u64 = 50 * 1024 * 1024;

pub trait Downloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>>;
}

pub struct HttpDownloader;

impl Downloader for HttpDownloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
        // A proxy may re-sign TLS with a private CA that only the system certificates include.
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        // Other hosts wait while this one downloads, so a dead connection must not hold them.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(DOWNLOAD_TIMEOUT))
            .tls_config(tls)
            .build()
            .into();
        agent
            .get(url)
            .call()
            .and_then(|mut response| {
                response
                    .body_mut()
                    .with_config()
                    .limit(DOWNLOAD_LIMIT)
                    .read_to_vec()
            })
            .map_err(|error| external(format!("could not download {url}"), error))
    }
}

#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub sha256: String,
}

/// The external tools that one PixiEden version provisions.
#[derive(Debug, Clone)]
pub struct Dependencies {
    pub pixi_archive: Download,
    pub direnv: Download,
}

impl Dependencies {
    pub fn pinned() -> Self {
        Self {
            pixi_archive: Download {
                url: format!(
                    "https://github.com/prefix-dev/pixi/releases/download/v{PIXI_VERSION}/pixi-x86_64-unknown-linux-musl.tar.gz"
                ),
                sha256: "8b101f60fcd7a3792e5788f92477f9e5d77ab7aa57f30ab25e244fbf7bac6aa7"
                    .to_owned(),
            },
            direnv: Download {
                url: format!(
                    "https://github.com/direnv/direnv/releases/download/v{DIRENV_VERSION}/direnv.linux-amd64"
                ),
                sha256: "148820a187930d36ca6a204504e5cdb30d8396cd1a97e64c3b3f10d793c11247"
                    .to_owned(),
            },
        }
    }

    /// Download and verify the Pixi and direnv executables.
    pub fn fetch(&self, downloader: &impl Downloader) -> AppResult<(Vec<u8>, Vec<u8>)> {
        let pixi = extract_pixi(&self.pixi_archive.fetch(downloader)?)?;
        let direnv = self.direnv.fetch(downloader)?;
        Ok((pixi, direnv))
    }
}

impl Download {
    fn fetch(&self, downloader: &impl Downloader) -> AppResult<Vec<u8>> {
        let contents = downloader.fetch(&self.url)?;
        let actual = sha256_bytes(&contents);
        if actual != self.sha256 {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "checksum mismatch for {}: expected {}, found {actual}",
                    self.url, self.sha256
                ),
            ));
        }
        Ok(contents)
    }
}

/// Extract the only member that a Pixi release archive may contain.
fn extract_pixi(archive: &[u8]) -> AppResult<Vec<u8>> {
    let unreadable = |error| external("could not read the Pixi archive", error);
    let unexpected = |path: &Path| {
        AppError::new(
            ErrorKind::External,
            format!("unexpected Pixi archive member: {}", path.display()),
        )
    };
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    let mut pixi = None;
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let path = entry.path().map_err(unreadable)?.into_owned();
        let is_pixi = path
            .components()
            .filter(|component| *component != Component::CurDir)
            .eq([Component::Normal("pixi".as_ref())]);
        if !is_pixi || entry.header().entry_type() != EntryType::Regular || pixi.is_some() {
            return Err(unexpected(&path));
        }
        let mut contents = Vec::new();
        entry.read_to_end(&mut contents).map_err(unreadable)?;
        pixi = Some(contents);
    }
    pixi.ok_or_else(|| unexpected(Path::new("(empty archive)")))
}

fn external(action: impl Display, error: impl Display) -> AppError {
    AppError::new(ErrorKind::External, format!("{action}: {error}"))
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::cell::Cell;
    use std::collections::HashMap;
    use tar::{Builder, Header};

    pub struct FakeDownloader {
        responses: HashMap<String, Vec<u8>>,
        pub fetched: Cell<usize>,
    }

    impl Downloader for FakeDownloader {
        fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
            self.fetched.set(self.fetched.get() + 1);
            self.responses
                .get(url)
                .cloned()
                .ok_or_else(|| AppError::new(ErrorKind::External, format!("offline: {url}")))
        }
    }

    pub fn offline() -> FakeDownloader {
        FakeDownloader {
            responses: HashMap::new(),
            fetched: Cell::new(0),
        }
    }

    /// Dependencies together with a downloader that serves them.
    pub fn dependencies(pixi: &str, direnv: &str) -> (Dependencies, FakeDownloader) {
        serve(archive(&[("pixi", EntryType::Regular, pixi)]), direnv)
    }

    pub fn serve(pixi_archive: Vec<u8>, direnv: &str) -> (Dependencies, FakeDownloader) {
        let download = |url: &str, contents: &[u8]| Download {
            url: url.to_owned(),
            sha256: sha256_bytes(contents),
        };
        let dependencies = Dependencies {
            pixi_archive: download("test://pixi", &pixi_archive),
            direnv: download("test://direnv", direnv.as_bytes()),
        };
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi".to_owned(), pixi_archive),
                ("test://direnv".to_owned(), direnv.as_bytes().to_vec()),
            ]),
            fetched: Cell::new(0),
        };
        (dependencies, downloader)
    }

    pub fn archive(members: &[(&str, EntryType, &str)]) -> Vec<u8> {
        let mut archive = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, kind, contents) in members {
            let mut header = Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(*kind);
            // The safe setter refuses the traversal names that the extractor must reject.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            archive.append(&header, contents.as_bytes()).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{archive, dependencies, serve};
    use super::*;

    #[test]
    fn fetches_verified_executables() {
        let (dependencies, downloader) = dependencies("pixi-binary", "direnv-binary");
        let (pixi, direnv) = dependencies.fetch(&downloader).unwrap();
        assert_eq!(pixi, b"pixi-binary");
        assert_eq!(direnv, b"direnv-binary");
    }

    #[test]
    fn a_changed_download_is_rejected() {
        let (mut dependencies, downloader) = dependencies("pixi-binary", "direnv-binary");
        dependencies.direnv.sha256 = sha256_bytes(b"other");
        let error = dependencies.fetch(&downloader).unwrap_err();
        assert!(error.message().contains("checksum mismatch"));
    }

    #[test]
    fn only_a_single_regular_pixi_member_is_accepted() {
        let regular = EntryType::Regular;
        for members in [
            &[("../pixi", regular, "x")][..],
            &[("/pixi", regular, "x")],
            &[("bin/pixi", regular, "x")],
            &[("pixi", EntryType::Symlink, "")],
            &[("pixi", regular, "x"), ("pixi", regular, "y")],
            &[],
        ] {
            let (dependencies, downloader) = serve(archive(members), "direnv");
            assert!(dependencies.fetch(&downloader).is_err(), "{members:?}");
        }
    }
}
