//! Checking GitHub for a newer release, and (where the platform allows) downloading, verifying
//! and installing it.
//!
//! Every download is verified against the release's SHA256SUMS.txt before anything is replaced.
//! Downloads use the system `curl` (included with Linux distributions, macOS and Windows 10/11).

use std::path::{Path, PathBuf};
use std::process::Command;

pub const REPO: &str = "sblandford/meshcore-rust-client";
pub const RELEASES_PAGE: &str = "https://github.com/sblandford/meshcore-rust-client/releases/latest";
const BIN: &str = "meshcore-rust-client";

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub version: (u32, u32, u32),
    pub notes: String,
    pub page: String,
    /// (file name, download URL)
    pub assets: Vec<(String, String)>,
}

/// How this copy of the app was installed, which decides how it can be updated.
#[derive(Clone, Debug, PartialEq)]
pub enum Install {
    /// Inside a Flatpak sandbox: notify only.
    Flatpak,
    /// Linux portable binary in a writable folder.
    LinuxPortable(PathBuf),
    /// Installed by the Windows MSI.
    WindowsMsi,
    /// Windows portable zip.
    WindowsPortable(PathBuf),
    /// macOS app bundle.
    MacApp(PathBuf),
    /// Built from source, or somewhere we can't write: notify only.
    NotifyOnly(String),
}

impl Install {
    pub fn can_install(&self) -> bool {
        !matches!(self, Install::Flatpak | Install::NotifyOnly(_))
    }
    pub fn describe(&self) -> String {
        match self {
            Install::Flatpak => "Flatpak".into(),
            Install::LinuxPortable(p) | Install::WindowsPortable(p) => format!("portable copy at {}", p.display()),
            Install::WindowsMsi => "installed with the Windows installer".into(),
            Install::MacApp(p) => format!("app at {}", p.display()),
            Install::NotifyOnly(why) => why.clone(),
        }
    }
}

pub fn current_version() -> (u32, u32, u32) {
    parse_version(env!("CARGO_PKG_VERSION")).unwrap_or((0, 0, 0))
}

/// "v1.2.3" or "1.2.3" -> (1, 2, 3)
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.trim().trim_start_matches('v').split(['.', '-']).map(|p| p.parse::<u32>());
    Some((it.next()?.ok()?, it.next()?.ok()?, it.next().and_then(|r| r.ok()).unwrap_or(0)))
}

pub fn detect() -> Install {
    if std::env::var_os("FLATPAK_ID").is_some() || Path::new("/.flatpak-info").exists() {
        return Install::Flatpak;
    }
    let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize().or(Ok::<_, std::io::Error>(p))) else {
        return Install::NotifyOnly("couldn't find the running program".into());
    };
    let s = exe.to_string_lossy().replace('\\', "/");
    if s.contains("/target/release/") || s.contains("/target/debug/") {
        return Install::NotifyOnly("built from source".into());
    }
    if cfg!(target_os = "macos") {
        // .../Name.app/Contents/MacOS/binary
        if let Some(bundle) = exe.ancestors().nth(3).filter(|p| p.extension().map(|e| e == "app").unwrap_or(false)) {
            return if writable(bundle.parent().unwrap_or(bundle)) { Install::MacApp(bundle.to_path_buf()) } else { Install::NotifyOnly("the app's folder isn't writable".into()) };
        }
        return Install::NotifyOnly("not running from an app bundle".into());
    }
    if cfg!(windows) {
        let pf: Vec<String> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"].iter().filter_map(|v| std::env::var(v).ok()).map(|p| p.replace('\\', "/").to_lowercase()).collect();
        if pf.iter().any(|p| s.to_lowercase().starts_with(p)) {
            return Install::WindowsMsi;
        }
        return if writable(exe.parent().unwrap_or(&exe)) { Install::WindowsPortable(exe) } else { Install::NotifyOnly("the program's folder isn't writable".into()) };
    }
    if writable(exe.parent().unwrap_or(&exe)) {
        Install::LinuxPortable(exe)
    } else {
        Install::NotifyOnly("installed in a folder you can't write to (e.g. by a package manager)".into())
    }
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".{BIN}-write-test"));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let ua = format!("{BIN}/{}", env!("CARGO_PKG_VERSION"));
    let out = Command::new("curl")
        .args(["-sSfL", "--max-time", "300", "-A", &ua])
        .args(args)
        .output()
        .map_err(|e| format!("could not run curl ({e})"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().lines().last().unwrap_or("download failed").to_string());
    }
    Ok(out.stdout)
}

/// The latest published release. Blocking.
pub fn latest() -> Result<Release, String> {
    let body = curl(&["-H", "Accept: application/vnd.github+json", &format!("https://api.github.com/repos/{REPO}/releases/latest")])?;
    parse_release(&body)
}

fn parse_release(body: &[u8]) -> Result<Release, String> {
    let v = crate::json::parse(body).map_err(|e| format!("unexpected reply from GitHub: {e}"))?;
    let tag = v.get("tag_name").and_then(|t| t.as_str()).ok_or("no release found")?.to_string();
    let version = parse_version(&tag).ok_or_else(|| format!("unrecognised version {tag}"))?;
    let assets = v
        .get("assets")
        .map(|a| a.as_arr())
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| Some((a.get("name")?.as_str()?.to_string(), a.get("browser_download_url")?.as_str()?.to_string())))
        .collect();
    Ok(Release {
        tag,
        version,
        notes: v.get("body").and_then(|b| b.as_str()).unwrap_or("").to_string(),
        page: v.get("html_url").and_then(|b| b.as_str()).unwrap_or(RELEASES_PAGE).to_string(),
        assets,
    })
}

/// The release file this installation needs.
pub fn asset_name(install: &Install, rel: &Release) -> Option<String> {
    let t = &rel.tag;
    match install {
        Install::LinuxPortable(_) => Some(format!("{BIN}-{t}-linux-x86_64.tar.gz")),
        Install::WindowsMsi => Some(format!("{BIN}-{t}-windows-x86_64.msi")),
        Install::WindowsPortable(_) => Some(format!("{BIN}-{t}-windows-x86_64.zip")),
        Install::MacApp(_) => Some(format!("{BIN}-{t}-macos-universal.dmg")),
        _ => None,
    }
}

/// What to do once the update is in place.
pub enum Finish {
    /// Start this program (the new version) and quit.
    Restart(PathBuf),
    /// The Windows installer has been started: quit so it can replace the files.
    Quit,
}

/// Download, verify and install the update. Blocking; `progress` receives status lines.
pub fn install(install: &Install, rel: &Release, progress: &dyn Fn(&str)) -> Result<Finish, String> {
    let name = asset_name(install, rel).ok_or("this installation can't be updated automatically")?;
    let url = rel.assets.iter().find(|(n, _)| *n == name).map(|(_, u)| u.clone()).ok_or_else(|| format!("{name} isn't in the release"))?;
    let sums_url = rel.assets.iter().find(|(n, _)| n == "SHA256SUMS.txt").map(|(_, u)| u.clone()).ok_or("the release has no checksums")?;
    let work = std::env::temp_dir().join(format!("{BIN}-update-{}", rel.tag));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    progress(&format!("Downloading {name}…"));
    let file = work.join(&name);
    curl(&["-o", &file.to_string_lossy(), &url])?;
    progress("Verifying…");
    let sums = String::from_utf8_lossy(&curl(&[&sums_url])?).into_owned();
    let want = sums.lines().find_map(|l| l.split_once(char::is_whitespace).filter(|(_, n)| n.trim().trim_start_matches('*') == name).map(|(h, _)| h.to_lowercase()));
    let data = std::fs::read(&file).map_err(|e| e.to_string())?;
    if want.as_deref() != Some(crate::util::hex(&crate::util::sha256(&data)).as_str()) {
        return Err("the download doesn't match the release checksum; nothing was changed".into());
    }
    drop(data);
    progress("Installing…");
    match install {
        Install::LinuxPortable(exe) | Install::WindowsPortable(exe) => {
            // Both archives contain <dir>/<binary>; `tar` reads .zip too on Windows 10/11.
            let out = work.join("x");
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            run(Command::new("tar").arg("-xf").arg(&file).arg("-C").arg(&out))?;
            let exe_name = exe.file_name().ok_or("bad program path")?;
            let new = find_file(&out, &exe_name.to_string_lossy()).ok_or("the program wasn't in the download")?;
            replace_file(exe, &new)?;
            Ok(Finish::Restart(exe.clone()))
        }
        Install::WindowsMsi => {
            Command::new("msiexec").arg("/i").arg(&file).spawn().map_err(|e| format!("couldn't start the installer: {e}"))?;
            Ok(Finish::Quit)
        }
        Install::MacApp(bundle) => {
            let mnt = work.join("mnt");
            std::fs::create_dir_all(&mnt).map_err(|e| e.to_string())?;
            run(Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-mountpoint"]).arg(&mnt).arg(&file))?;
            let result = (|| {
                let app = std::fs::read_dir(&mnt).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).find(|p| p.extension().map(|e| e == "app").unwrap_or(false)).ok_or("no app in the disk image")?;
                let staged = bundle.with_extension("app-new");
                let _ = std::fs::remove_dir_all(&staged);
                run(Command::new("ditto").arg(&app).arg(&staged))?;
                let old = bundle.with_extension("app-old");
                let _ = std::fs::remove_dir_all(&old);
                std::fs::rename(bundle, &old).map_err(|e| format!("couldn't move the old app aside: {e}"))?;
                if let Err(e) = std::fs::rename(&staged, bundle) {
                    let _ = std::fs::rename(&old, bundle); // put it back
                    return Err(format!("couldn't put the new app in place: {e}"));
                }
                let _ = std::fs::remove_dir_all(&old);
                Ok(())
            })();
            let _ = Command::new("hdiutil").arg("detach").arg(&mnt).status();
            result?;
            Ok(Finish::Restart(bundle.clone()))
        }
        _ => Err("this installation can't be updated automatically".into()),
    }
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().map(|n| n == name).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

/// Swap in a new executable. The running one is renamed aside first (allowed even on Windows),
/// and restored if anything goes wrong.
fn replace_file(target: &Path, new: &Path) -> Result<(), String> {
    let staged = target.with_extension("new");
    std::fs::copy(new, &staged).map_err(|e| format!("couldn't copy the new program: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }
    let old = target.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(target, &old).map_err(|e| format!("couldn't move the old program aside: {e}"))?;
    if let Err(e) = std::fs::rename(&staged, target) {
        let _ = std::fs::rename(&old, target);
        return Err(format!("couldn't put the new program in place: {e}"));
    }
    Ok(())
}

/// Remove the previous version left beside the program after an update (it may still have been
/// running at the time).
pub fn clean_up_after_update() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old"));
    }
}

/// Start the newly installed version.
pub fn restart(target: &Path) -> Result<(), String> {
    let r = if cfg!(target_os = "macos") { Command::new("open").arg("-n").arg(target).spawn() } else { Command::new(target).spawn() };
    r.map(|_| ()).map_err(|e| format!("couldn't start the new version: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_version("1.12"), Some((1, 12, 0)));
        assert!(parse_version("v0.10.0").unwrap() > parse_version("v0.9.9").unwrap());
        assert_eq!(parse_version("nightly"), None);
    }

    #[test]
    fn parses_github_release_json() {
        let j = br#"{"tag_name":"v0.4.1","html_url":"https://github.com/x/y/releases/tag/v0.4.1","body":"Fixes \u2013 things","draft":false,
          "assets":[{"name":"meshcore-rust-client-v0.4.1-windows-x86_64.msi","browser_download_url":"https://example/msi","size":1},
                    {"name":"SHA256SUMS.txt","browser_download_url":"https://example/sums"}]}"#;
        let r = parse_release(j).unwrap();
        assert_eq!((r.tag.as_str(), r.version, r.notes.as_str()), ("v0.4.1", (0, 4, 1), "Fixes – things"));
        assert_eq!(asset_name(&Install::WindowsMsi, &r).as_deref(), Some("meshcore-rust-client-v0.4.1-windows-x86_64.msi"));
        assert_eq!(asset_name(&Install::Flatpak, &r), None);
        assert_eq!(r.assets.len(), 2);
    }

    /// Network test against the real latest release: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn installs_latest_release_as_linux_portable() {
        let d = std::env::temp_dir().join(format!("mc-upd-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let target = d.join(BIN);
        std::fs::write(&target, b"pretend old version").unwrap();
        let rel = latest().expect("GitHub reachable");
        let steps = std::sync::Mutex::new(Vec::new());
        let r = install(&Install::LinuxPortable(target.clone()), &rel, &|s| steps.lock().unwrap().push(s.to_string()));
        assert!(matches!(r, Ok(Finish::Restart(_))), "{:?}", r.err());
        let head = std::fs::read(&target).unwrap();
        assert_eq!(&head[..4], b"\x7fELF", "the real program is in place");
        assert_eq!(std::fs::read(target.with_extension("old")).unwrap(), b"pretend old version");
        let out = Command::new(&target).args(["--check-fonts", "x"]).output().unwrap();
        assert!(out.status.success(), "the new program runs");
        eprintln!("steps: {:?}", steps.lock().unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_a_download_that_fails_the_checksum() {
        let d = std::env::temp_dir().join(format!("mc-upd-sum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let name = format!("{BIN}-v9.9.9-linux-x86_64.tar.gz");
        std::fs::write(d.join(&name), b"tampered archive").unwrap();
        std::fs::write(d.join("SHA256SUMS.txt"), format!("{}  {name}\n", "0".repeat(64))).unwrap();
        let url = |f: &str| format!("file://{}", d.join(f).display());
        let rel = Release { tag: "v9.9.9".into(), version: (9, 9, 9), notes: String::new(), page: String::new(), assets: vec![(name.clone(), url(&name)), ("SHA256SUMS.txt".into(), url("SHA256SUMS.txt"))] };
        let target = d.join("prog");
        std::fs::write(&target, b"installed version").unwrap();
        let r = install(&Install::LinuxPortable(target.clone()), &rel, &|_| {});
        assert!(r.as_ref().err().map(|e| e.contains("checksum")).unwrap_or(false), "{:?}", r.err());
        assert_eq!(std::fs::read(&target).unwrap(), b"installed version", "nothing replaced");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn flatpak_copies_only_notify() {
        unsafe { std::env::set_var("FLATPAK_ID", "io.github.sblandford.MeshCoreClient") };
        let i = detect();
        unsafe { std::env::remove_var("FLATPAK_ID") };
        assert_eq!(i, Install::Flatpak);
        assert!(!i.can_install());
    }

    #[test]
    fn replace_file_swaps_and_keeps_old() {
        let d = std::env::temp_dir().join(format!("mc-upd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (target, new) = (d.join("prog"), d.join("prog-new-download"));
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        replace_file(&target, &new).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read(target.with_extension("old")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
    }
}
