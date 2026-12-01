use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{SystemTime, UNIX_EPOCH};

const REPOSITORY: &str = "https://github.com/Distrec/FastWord";
const LATEST_API: &str = "https://api.github.com/repos/Distrec/FastWord/releases/latest";
const MAX_ASSET: u64 = 100 * 1024 * 1024;

pub type UpdateResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone)]
pub struct Available {
    pub version: Version,
    asset: Option<Download>,
}

#[derive(Clone)]
struct Download {
    url: String,
    sha256: String,
    size: u64,
}

impl Available {
    pub fn page(&self) -> String {
        format!("{REPOSITORY}/releases/tag/v{}", self.version)
    }

    pub fn can_install(&self) -> bool {
        self.asset.is_some()
    }
}

fn platform_suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x64"),
        ("windows", "x86_64") => Some("windows-x64.exe"),
        _ => None,
    }
}

fn parse_release(
    json: &[u8],
    current: &Version,
    suffix: Option<&str>,
) -> UpdateResult<Option<Available>> {
    let release: Release = serde_json::from_slice(json)?;
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .ok_or("Некорректный тег релиза")?,
    )?;
    if !version.pre.is_empty() || version <= *current {
        return Ok(None);
    }
    let asset = suffix.and_then(|suffix| {
        let name = format!("FastWord-gui-{version}-{suffix}");
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == name && asset.state == "uploaded")?;
        let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?;
        if sha256.len() != 64
            || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || asset.size == 0
            || asset.size > MAX_ASSET
        {
            return None;
        }
        Some(Download {
            url: format!("{REPOSITORY}/releases/download/v{version}/{name}"),
            sha256: sha256.to_ascii_lowercase(),
            size: asset.size,
        })
    });
    Ok(Some(Available { version, asset }))
}

#[cfg(windows)]
fn system_command(relative_path: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let mut command = Command::new(root.join("System32").join(relative_path));
    command.creation_flags(0x08000000);
    command
}

fn curl(url: &str, max_size: u64, timeout: u32) -> Command {
    #[cfg(windows)]
    let mut command = system_command("curl.exe");
    #[cfg(not(windows))]
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--silent",
        "--show-error",
        "--fail",
        "--location",
        "--max-redirs",
        "5",
        "--connect-timeout",
        "5",
        "--user-agent",
        concat!("FastWord/", env!("CARGO_PKG_VERSION")),
        "--max-filesize",
        &max_size.to_string(),
        "--max-time",
        &timeout.to_string(),
        "--url",
        url,
    ]);
    command
}

fn check() -> UpdateResult<Option<Available>> {
    let response = curl(LATEST_API, 1024 * 1024, 10)
        .args(["--header", "Accept: application/vnd.github+json"])
        .output()?;
    if !response.status.success() {
        return Err("GitHub недоступен".into());
    }
    parse_release(
        &response.stdout,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        platform_suffix(),
    )
}

fn digest(path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verify_download(path: &Path, asset: &Download) -> UpdateResult<()> {
    if fs::metadata(path)?.len() != asset.size || digest(path)? != asset.sha256 {
        return Err("Файл обновления не прошёл проверку SHA-256".into());
    }
    Ok(())
}

pub struct Staged {
    directory: PathBuf,
    target: PathBuf,
    original_sha256: String,
    cleanup: bool,
}

impl Staged {
    fn new(target: PathBuf) -> UpdateResult<Self> {
        let parent = target.parent().ok_or("Не найдена папка приложения")?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = parent.join(format!(
            ".fastword-update-{}-{timestamp}",
            std::process::id()
        ));
        let original_sha256 = digest(&target)?;
        fs::create_dir(&directory)?;
        Ok(Self {
            directory,
            target,
            original_sha256,
            cleanup: true,
        })
    }

    fn executable(&self) -> PathBuf {
        self.directory.join(if cfg!(windows) {
            "update.exe"
        } else {
            "update"
        })
    }

    fn download(release: &Available) -> UpdateResult<Self> {
        let asset = release
            .asset
            .as_ref()
            .ok_or("В релизе отсутствует проверяемая сборка")?;
        let stage = Self::new(std::env::current_exe()?)?;
        let executable = stage.executable();
        let response = curl(&asset.url, asset.size, 180)
            .arg("--output")
            .arg(&executable)
            .output()?;
        if !response.status.success() {
            return Err("Загрузка обновления прервалась".into());
        }
        verify_download(&executable, asset)?;
        fs::set_permissions(&executable, fs::metadata(&stage.target)?.permissions())?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(executable)?
            .sync_all()?;
        Ok(stage)
    }

    #[cfg(not(windows))]
    pub fn install(&mut self) -> UpdateResult<()> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.target.with_file_name(".fastword-update.lock"))?;
        lock.lock()?;
        if digest(&self.target)? != self.original_sha256 {
            return Err("Исполняемый файл уже изменился. Перезапустите FastWord".into());
        }
        let backup = self.directory.join("previous");
        fs::hard_link(&self.target, &backup)?;
        if let Err(error) = fs::rename(self.executable(), &self.target) {
            let _ = fs::remove_file(&backup);
            return Err(error.into());
        }
        if let Err(error) = Command::new(&self.target).spawn() {
            if let Err(rollback_error) = fs::rename(&backup, &self.target) {
                self.cleanup = false;
                return Err(format!("Не удалось запустить обновление и восстановить предыдущий файл: {rollback_error}. Копия: {}", backup.display()).into());
            }
            return Err(error.into());
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn install(&mut self) -> UpdateResult<()> {
        const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$target = $env:FASTWORD_UPDATE_TARGET
$staged = $env:FASTWORD_UPDATE_FILE
$folder = [IO.Path]::GetDirectoryName($staged)
$backup = [IO.Path]::Combine($folder, 'previous.exe')
$replaced = $false
$cleanup = $true
$lock = $null
try {
    $running = Get-Process -Id ([int]$env:FASTWORD_UPDATE_PID) -ErrorAction SilentlyContinue
    if ($running -and -not $running.WaitForExit(20000)) { throw 'FastWord всё ещё запущен.' }
    $lockPath = [IO.Path]::Combine([IO.Path]::GetDirectoryName($target), '.fastword-update.lock')
    $lock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $target).Hash -ne $env:FASTWORD_UPDATE_SHA256) {
        throw 'Файл FastWord уже изменился.'
    }
    [IO.File]::Replace($staged, $target, $backup)
    $replaced = $true
    [Diagnostics.Process]::Start($target) | Out-Null
} catch {
    if ($replaced) {
        try { [IO.File]::Replace($backup, $target, $null) } catch { $cleanup = $false }
    }
    $shell = New-Object -ComObject WScript.Shell
    $shell.Popup("Не удалось обновить FastWord. $($_.Exception.Message)", 0, 'FastWord', 16) | Out-Null
    if (Test-Path -LiteralPath $target) { [Diagnostics.Process]::Start($target) | Out-Null }
} finally {
    if ($lock) { $lock.Dispose() }
    if ($cleanup -and [IO.File]::Exists($target)) {
        Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue
    }
}
"#;
        system_command(r"WindowsPowerShell\v1.0\powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("FASTWORD_UPDATE_TARGET", &self.target)
            .env("FASTWORD_UPDATE_FILE", self.executable())
            .env("FASTWORD_UPDATE_PID", std::process::id().to_string())
            .env("FASTWORD_UPDATE_SHA256", &self.original_sha256)
            .spawn()?;
        self.cleanup = false;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

pub enum Event {
    Checked(UpdateResult<Option<Available>>),
    Downloaded(UpdateResult<Staged>),
}

#[derive(Default)]
pub struct Updates {
    channel: Option<Receiver<Event>>,
}

impl Updates {
    fn run(&mut self, ctx: &eframe::egui::Context, work: impl FnOnce() -> Event + Send + 'static) {
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(work());
            ctx.request_repaint();
        });
        self.channel = Some(receiver);
    }

    pub fn check(&mut self, ctx: &eframe::egui::Context) {
        self.run(ctx, || Event::Checked(check()));
    }

    pub fn download(&mut self, ctx: &eframe::egui::Context, release: Available) {
        self.run(ctx, move || Event::Downloaded(Staged::download(&release)));
    }

    pub fn poll(&mut self) -> Option<Event> {
        let result = self.channel.as_ref()?.try_recv();
        match result {
            Ok(event) => {
                self.channel = None;
                Some(event)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.channel = None;
                Some(Event::Downloaded(Err(
                    "Проверка обновления прервалась".into()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_new_stable_releases_and_verified_platform_assets() {
        let json = |tag: &str, digest: Option<String>| {
            serde_json::to_vec(&serde_json::json!({
                "tag_name": tag,
                "assets": [{
                    "name": "FastWord-gui-0.10.0-linux-x64",
                    "state": "uploaded",
                    "size": 12,
                    "digest": digest
                }]
            }))
            .unwrap()
        };
        let current = Version::new(0, 9, 2);
        let sha256 = format!("sha256:{}", "a".repeat(64));
        for tag in ["v0.9.2", "v0.9.1", "v1.0.0-beta.1"] {
            assert!(parse_release(
                &json(tag, Some(sha256.clone())),
                &current,
                Some("linux-x64")
            )
            .unwrap()
            .is_none());
        }
        let release = json("v0.10.0", Some(sha256));
        let available = parse_release(&release, &current, Some("linux-x64"))
            .unwrap()
            .unwrap();
        assert_eq!(available.version, Version::new(0, 10, 0));
        assert_eq!(available.asset.unwrap().url, "https://github.com/Distrec/FastWord/releases/download/v0.10.0/FastWord-gui-0.10.0-linux-x64");
        assert!(!parse_release(&release, &current, Some("windows-x64.exe"))
            .unwrap()
            .unwrap()
            .can_install());
        assert!(
            !parse_release(&json("v0.10.0", None), &current, Some("linux-x64"))
                .unwrap()
                .unwrap()
                .can_install()
        );
    }

    #[cfg(unix)]
    #[test]
    fn verifies_and_replaces_executable_without_touching_results() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("fastword-update-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let target = root.join("fastword");
        let history = root.join("history.tsv");
        let best = root.join("results");
        let old = b"#!/bin/sh\nexit 0\n";
        let new = b"#!/bin/sh\n: > \"$0.started\"\n";
        let history_data = b"Urok\tRU\t50\t90\t10\n";
        let best_data = b"ru 0 50 10 90\n";
        fs::write(&target, old).unwrap();
        fs::write(&history, history_data).unwrap();
        fs::write(&best, best_data).unwrap();

        let stage = Staged::new(target.clone()).unwrap();
        let asset = Download {
            url: String::new(),
            sha256: format!("{:x}", Sha256::digest(new)),
            size: new.len() as u64,
        };
        fs::write(stage.executable(), old).unwrap();
        assert!(verify_download(&stage.executable(), &asset).is_err());
        fs::write(stage.executable(), new).unwrap();
        fs::set_permissions(stage.executable(), fs::Permissions::from_mode(0o700)).unwrap();
        verify_download(&stage.executable(), &asset).unwrap();
        let ctx = eframe::egui::Context::default();
        let dots = ctx.load_texture(
            "update-test-dots",
            crate::dots_image(),
            eframe::egui::TextureOptions::NEAREST,
        );
        let mut startup = crate::Startup {
            screen: crate::StartupScreen::Welcome {
                dots,
                shown: None,
                flicker: crate::LogoFlicker::new(fastword::Rng(1)),
            },
            updates: Updates::default(),
            notice: crate::UpdateNotice::Downloading(Available {
                version: Version::new(0, 9, 3),
                asset: Some(asset),
            }),
        };
        let mut event = Some(Event::Downloaded(Ok(stage)));
        let mut output = ctx.run_ui(Default::default(), |_| {
            if let Some(event) = event.take() {
                startup.update_event(&ctx, event);
            }
        });
        output.textures_delta.clear();
        assert!(matches!(startup.notice, crate::UpdateNotice::Hidden));
        assert!(output.viewport_output[&eframe::egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|command| matches!(command, eframe::egui::ViewportCommand::Close)));
        assert_eq!(fs::read(&target).unwrap(), new);
        let started = root.join("fastword.started");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !started.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(started.exists());

        let mut stage = Staged::new(target.clone()).unwrap();
        fs::write(
            stage.executable(),
            b"#!/fastword-test-missing-interpreter\n",
        )
        .unwrap();
        fs::set_permissions(stage.executable(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(stage.install().is_err());
        assert_eq!(fs::read(&target).unwrap(), new);
        assert_eq!(fs::read(history).unwrap(), history_data);
        assert_eq!(fs::read(best).unwrap(), best_data);
        drop(stage);
        fs::remove_dir_all(root).unwrap();
    }
}
