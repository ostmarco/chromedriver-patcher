//! This module is a Rust translation of the patcher from
//! `undetected_chromedriver`.
//!
//! It provides functionality to automatically download, patch, and manage
//! the chromedriver executable to avoid detection.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};
use memchr::memmem;
use once_cell::sync::Lazy;
use regex::bytes::Regex as BytesRegex;
use semver::Version;
use serde::Deserialize;
use zip::ZipArchive;

static LOCK: Mutex<()> = Mutex::new(());

static REGEX: Lazy<BytesRegex> = Lazy::new(|| BytesRegex::new(r"\{window\.cdc.*?;\}").unwrap());

const IS_POSIX: bool = cfg!(unix);

#[derive(Debug, Deserialize)]
struct GoodVersions {
    channels: Channels,
}

#[derive(Debug, Deserialize)]
struct Channels {
    #[serde(rename = "Stable")]
    stable: ChannelInfo,
}

#[derive(Debug, Deserialize)]
struct ChannelInfo {
    version: String,
}

#[derive(Debug, Deserialize)]
struct MilestoneVersions {
    milestones: HashMap<String, MilestoneInfo>,
}

#[derive(Debug, Deserialize)]
struct MilestoneInfo {
    version: String,
}

/// Manages the downloading, patching, and lifecycle of the chromedriver executable.
#[derive(Debug)]
pub struct Patcher {
    force: bool,
    custom_exe_path: bool,

    /// The absolute path to the patched chromedriver executable.
    pub executable_path: PathBuf,
    data_dir: PathBuf,
    zip_path: PathBuf,
    executable_name: String,
    platform_name: String,

    url_repo: String,
    /// The major version of chromedriver to target (e.g., 114, 126).
    pub major_version: Option<u32>,
    /// The full semantic version of the downloaded chromedriver.
    pub version: Option<Version>,
}

impl Patcher {
    /// Creates a new `Patcher` instance.
    ///
    /// # Arguments
    ///
    /// * `executable_path`:
    ///     - `None`: Automatically manage the executable in a local data directory.
    ///     - `Some(path)`: Use the specified path for the executable.
    /// * `force`: Terminate processes which are holding a lock on the executable.
    /// * `major_version`: Specify a main chrome version (e.g., 114). `None` for auto-detection.
    pub fn new(
        executable_path: Option<PathBuf>,
        force: bool,
        major_version: Option<u32>,
    ) -> Result<Self> {
        let is_old_chromedriver = major_version.map_or(false, |v| v <= 114);

        let (platform_name, executable_name) = Self::get_platform_details(is_old_chromedriver)?;

        let data_dir = Self::get_data_dir()?;
        std::fs::create_dir_all(&data_dir).context("Failed to create data directory")?;

        let prefix = "patched";

        let (executable_path, custom_exe_path) = if let Some(mut path) = executable_path {
            if cfg!(windows) && path.extension().is_none() {
                path.set_extension("exe");
            }
            (path, true)
        } else {
            let path = data_dir.join(format!("{}_{}", prefix, executable_name));
            (path, false)
        };

        let executable_path = if !custom_exe_path {
            std::fs::canonicalize(&executable_path).unwrap_or(executable_path)
        } else {
            executable_path
        };

        let zip_path = data_dir.join(prefix);

        let url_repo = if is_old_chromedriver {
            "https://chromedriver.storage.googleapis.com".to_string()
        } else {
            "https://googlechromelabs.github.io/chrome-for-testing".to_string()
        };

        Ok(Self {
            force,
            custom_exe_path,
            executable_path,
            data_dir,
            zip_path,
            executable_name,
            platform_name,
            url_repo,
            major_version,
            version: None,
        })
    }

    /// Checks if the chromedriver version is considered "old" (<= 114).
    fn is_old_chromedriver(&self) -> bool {
        self.major_version.map_or(false, |v| v <= 114)
    }

    /// Determines the appropriate data directory based on the OS.
    fn get_data_dir() -> Result<PathBuf> {
        if cfg!(windows) {
            Ok(dirs::data_dir()
                .context("Could not find data directory")?
                .join("patched_chromedriver"))
        } else if cfg!(target_os = "linux") {
            Ok(dirs::data_dir()
                .context("Could not find data directory")?
                .join("patched_chromedriver"))
        } else if cfg!(target_os = "macos") {
            Ok(dirs::data_dir()
                .context("Could not find Application Support directory")?
                .join("patched_chromedriver"))
        } else {
            Ok(dirs::home_dir()
                .context("Could not find home directory")?
                .join(".patched_chromedriver"))
        }
    }

    /// Helper to get platform-specific names for downloads.
    fn get_platform_details(is_old_chromedriver: bool) -> Result<(String, String)> {
        let (platform_name, exe_suffix) = if cfg!(windows) {
            ("win32", ".exe")
        } else if cfg!(target_os = "linux") {
            ("linux64", "")
        } else if cfg!(target_os = "macos") {
            (
                if is_old_chromedriver {
                    "mac64"
                } else {
                    "mac-x64"
                },
                "",
            )
        } else {
            return Err(anyhow!("Unsupported platform"));
        };
        let exe_name = format!("chromedriver{}", exe_suffix);
        Ok((platform_name.to_string(), exe_name))
    }

    /// Automatically downloads and patches chromedriver.
    ///
    /// This is the main entry point method. It will:
    /// 1. Check if a valid, patched binary already exists.
    /// 2. If a custom executable path is given, patch it in-place.
    /// 3. If no valid binary is found, it will fetch the release number,
    ///    download the zip, unzip it, and patch the binary.
    pub fn auto(&mut self, executable_path: Option<PathBuf>, force: Option<bool>) -> Result<bool> {
        let _guard = LOCK
            .lock()
            .map_err(|e| anyhow!("Mutex lock failed: {}", e))?;

        let files: Vec<_> = walkdir::WalkDir::new(&self.data_dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name().to_string_lossy().contains("chromedriver") && e.file_type().is_file()
            })
            .collect();

        if let Some(newest_executable) = files.iter().max_by_key(|f| {
            f.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        }) {
            for file in files
                .iter()
                .filter(|f| f.path() != newest_executable.path())
            {
                let _ = std::fs::remove_file(file.path()); // Ignore errors
            }

            if self.is_driver_patched(Some(newest_executable.path()))? {
                self.executable_path = newest_executable.path().to_path_buf();
                return Ok(true);
            }
        }

        if let Some(mut path) = executable_path {
            if cfg!(windows) && path.extension().is_none() {
                path.set_extension("exe");
            }

            self.executable_path = path;
            self.custom_exe_path = true;
        }

        if self.custom_exe_path {
            if !self.is_driver_patched(None)? {
                self.patch_exe()?;
            }

            return Ok(true);
        }

        if let Some(f) = force {
            self.force = f;
        }

        match std::fs::remove_file(&self.executable_path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if self.force {
                    Self::force_kill_instances(&self.executable_name);

                    return self.auto(None, Some(false));
                }

                if self.is_driver_patched(None)? {
                    return Ok(true);
                }
            }

            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // File not found, which is fine.
            Err(e) => return Err(e.into()),
        }

        let release = self.fetch_release_number()?;
        self.version = Some(release);

        let package_path = self.fetch_package()?;
        self.unzip_package(&package_path)?;

        self.patch()
    }

    /// Naive test to check if a chromedriver binary is currently in use.
    ///
    /// Tries to open the file for appending and reading, then seeks.
    /// `PermissionDenied` errors are interpreted as "in use".
    pub fn is_driver_executable_in_use(&self, path: Option<&Path>) -> Result<bool> {
        let path = path.unwrap_or(&self.executable_path);

        if !path.exists() {
            return Err(anyhow!("File does not exist: {:?}", path));
        }

        // On Windows, this will fail with PermissionDenied if the file is running.
        let mut fs = match OpenOptions::new().append(true).read(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(true),
            Err(e) => return Err(e.into()),
        };

        // On POSIX, the open might succeed, so we also test seek/read.
        let mut errors = vec![];

        if let Err(e) = fs.seek(SeekFrom::Start(0)) {
            errors.push(e);
        }

        let mut reader = BufReader::new(&mut fs);
        let mut buf = Vec::new();
        if let Err(e) = reader.read_until(b'\n', &mut buf) {
            errors.push(e);
        }

        // If any operation failed with PermissionDenied, assume it's in use.
        Ok(errors
            .iter()
            .any(|e| e.kind() == std::io::ErrorKind::PermissionDenied))
    }

    /// Patches the executable and checks if it was successful.
    pub fn patch(&self) -> Result<bool> {
        self.patch_exe()?;
        self.is_driver_patched(None)
    }

    /// Fetches the appropriate release version from the JSON endpoints.
    pub fn fetch_release_number(&mut self) -> Result<Version> {
        let client = reqwest::blocking::Client::new();

        let version = if self.is_old_chromedriver() {
            let major_version = self
                .major_version
                .context("'major_version' must be set for old chromedriver")?;

            let path = format!("/latest_release_{}", major_version);
            let url = format!("{}{}", self.url_repo, path.to_uppercase());

            info!("Fetching release from {}", url);
            client.get(url).send()?.text()?
        } else {
            if self.major_version.is_none() {
                let url = format!(
                    "{}/last-known-good-versions-with-downloads.json",
                    self.url_repo
                );

                info!("Fetching release from {}", url);

                let response = client.get(url).send()?.json::<GoodVersions>()?;

                response.channels.stable.version
            } else {
                let url = format!(
                    "{}/latest-versions-per-milestone-with-downloads.json",
                    self.url_repo
                );

                info!("Fetching release from {}", url);

                let response = client.get(url).send()?.json::<MilestoneVersions>()?;

                response
                    .milestones
                    .get(&self.major_version.unwrap().to_string())
                    .context("Could not find version for specified milestone")?
                    .version
                    .clone()
            }
        };

        let version = if version.matches('.').count() >= 3 {
            let mut parts: Vec<&str> = version.split(".").collect();

            let metadata = parts.pop().expect("It must exist");
            let mut version = parts.join(".");

            version.push('-');
            version.push_str(metadata);

            version
        } else {
            version
        };

        Version::parse(&version).context(format!("Failed to parse version string: {}", version))
    }

    /// Downloads the ChromeDriver zip package from source.
    pub fn fetch_package(&self) -> Result<PathBuf> {
        let version_str = self
            .version
            .as_ref()
            .context("version not set")?
            .to_string()
            .replace("-", ".");

        let (zip_name, download_url) = if self.is_old_chromedriver() {
            let zip_name = format!("chromedriver_{}.zip", self.platform_name);
            let url = format!("{}/{}/{}", self.url_repo, version_str, zip_name);

            (zip_name, url)
        } else {
            let zip_name = format!("chromedriver-{}.zip", self.platform_name);
            let url = format!(
                "https://storage.googleapis.com/chrome-for-testing-public/{}/{}/{}",
                version_str, self.platform_name, zip_name
            );

            (zip_name, url)
        };

        info!("Downloading chromedriver from {}", download_url);

        let response = reqwest::blocking::get(&download_url)
            .context(format!("Failed to GET package from {}", download_url))?
            .error_for_status()
            .context("Server returned error status")?;

        let tmp_path = std::env::temp_dir().join(&zip_name);
        let mut dest =
            File::create(&tmp_path).context("Failed to create temp file for download")?;

        let mut content = std::io::Cursor::new(response.bytes()?);
        std::io::copy(&mut content, &mut dest).context("Failed to write download to temp file")?;

        Ok(tmp_path)
    }

    /// Unzips the package and moves the executable to its final destination.
    pub fn unzip_package(&self, path: &Path) -> Result<PathBuf> {
        let chromedriver_executable_path = if self.is_old_chromedriver() {
            PathBuf::from(&self.executable_name)
        } else {
            PathBuf::from(format!("chromedriver-{}", self.platform_name))
                .join(&self.executable_name)
        };

        info!("Unzipping {:?}", path);

        let _ = std::fs::remove_dir_all(&self.zip_path);
        std::fs::create_dir_all(&self.zip_path)
            .context("Failed to create zip extraction directory")?;

        let file = File::open(path).context("Failed to open zip file")?;
        let mut archive = ZipArchive::new(file).context("Failed to read zip archive")?;

        archive
            .extract(&self.zip_path)
            .context("Failed to extract zip archive")?;

        let extracted_exe_path = self.zip_path.join(chromedriver_executable_path);
        std::fs::rename(&extracted_exe_path, &self.executable_path).context(format!(
            "Failed to move extracted exe from {:?} to {:?}",
            extracted_exe_path, self.executable_path
        ))?;

        std::fs::remove_file(path).context("Failed to remove temporary zip file")?;
        std::fs::remove_dir_all(&self.zip_path)
            .context("Failed to remove temporary zip directory")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(
                &self.executable_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .context("Failed to set executable permissions")?;
        }

        Ok(self.executable_path.clone())
    }

    /// Kills running instances of the executable (static method).
    pub fn force_kill_instances(executable_name: &str) -> bool {
        let executable_name = Path::new(executable_name)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();

        if executable_name.is_empty() {
            return false;
        }

        let result = if IS_POSIX {
            let pidof_output = Command::new("pidof").arg(executable_name.as_ref()).output();
            match pidof_output {
                Ok(output) if output.status.success() => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let pids: Vec<&str> = stdout.split_whitespace().collect();

                    if pids.is_empty() {
                        Ok(false)
                    } else {
                        Command::new("kill")
                            .arg("-9")
                            .args(&pids)
                            .output()
                            .map(|output| output.status.success())
                    }
                }
                _ => Ok(false),
            }
        } else if cfg!(windows) {
            Command::new("taskkill")
                .args(&["/f", "/im", executable_name.as_ref()])
                .output()
                .map(|output| output.status.success())
        } else {
            Ok(false)
        };

        match result {
            Ok(success) => success,
            Err(e) => {
                debug!("Error killing process: {}", e);
                false
            }
        }
    }

    /// Checks if the binary file is patched by searching for a marker string.
    pub fn is_driver_patched(&self, executable_path: Option<&Path>) -> Result<bool> {
        let path = executable_path.unwrap_or(&self.executable_path);

        match std::fs::read(path) {
            Ok(content) => Ok(memmem::find(&content, b"ChromeDriver patched").is_some()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Performs the in-place binary patch.
    ///
    /// It searches for the `window.cdc` code block and replaces it
    /// with a console log, padding with spaces to maintain file size.
    pub fn patch_exe(&self) -> Result<()> {
        info!("Patching driver executable {:?}", self.executable_path);
        let start = Instant::now();

        let mut content = std::fs::read(&self.executable_path)
            .context("Failed to read executable for patching")?;

        if let Some(m) = REGEX.find(&content) {
            let target_bytes = m.as_bytes();
            let mut new_target_bytes = b"{console.log(\"ChromeDriver patched\");}".to_vec();

            // Pad with spaces to match original length
            new_target_bytes.resize(target_bytes.len(), b' ');

            let format = |bytes: &[u8]| {
                bytes
                    .iter()
                    .map(|b| format!("{:02X}", b))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .collect::<Vec<_>>()
                    .chunks(8 * 3 * 3)
                    .map(|c| c.iter().collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n")
            };

            let offset = m.start();
            let size = target_bytes.len();

            info!(
                "Block found at offset {:#X}\n{}",
                offset,
                format(target_bytes)
            );

            info!("Replacing {size} bytes\n{}", format(&new_target_bytes));

            content.splice(m.range(), new_target_bytes);

            std::fs::write(&self.executable_path, content)
                .context("Failed to write patched executable")?;
        } else {
            warn!(
                "Something went wrong with patching the driver binary. Could not find injection code block"
            );
        }

        info!("Patching took {:.2} seconds", start.elapsed().as_secs_f64());

        Ok(())
    }
}

impl Drop for Patcher {
    fn drop(&mut self) {
        if self.custom_exe_path {
            // If using a custom executable path, do not delete the file.
            return;
        }

        let start = Instant::now();
        let timeout = Duration::from_secs(3);

        while start.elapsed() < timeout {
            match std::fs::remove_file(&self.executable_path) {
                Ok(_) => {
                    debug!("Successfully unlinked {:?}", self.executable_path);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Already gone
                    break;
                }
                Err(_) => {
                    // PermissionError or other OS error, wait and retry
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}
