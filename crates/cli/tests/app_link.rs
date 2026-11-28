//! Installing the app links `clast-browser` for the agents' MCP entry: the
//! link runs the installed copy, so it reports that copy's build. The
//! install script copies with `ditto`, a macOS tool.
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Install {
    _dir: tempfile::TempDir,
    app: PathBuf,
    applications: PathBuf,
    link_dir: PathBuf,
}

/// A stand-in `Clast Browser.app` holding this build's `clast-browser`.
fn install() -> Install {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Clast Browser.app");
    let macos = app.join("Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_clast-browser"),
        macos.join("clast-browser"),
    )
    .unwrap();
    let applications = dir.path().join("Applications");
    fs::create_dir(&applications).unwrap();
    Install {
        app,
        applications,
        link_dir: dir.path().join("home/.local/bin"),
        _dir: dir,
    }
}

impl Install {
    fn run(&self) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/mac-app-install.sh");
        Command::new(script)
            .arg("--yes")
            .arg(&self.app)
            .arg(&self.applications)
            .env("CLAST_BROWSER_LINK_DIR", &self.link_dir)
            .output()
            .unwrap()
    }

    fn link(&self) -> PathBuf {
        self.link_dir.join("clast-browser")
    }
}

#[test]
fn the_link_runs_the_installed_apps_build() {
    let install = install();
    let out = install.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let link = install.link();
    assert_eq!(
        fs::read_link(&link).unwrap(),
        install
            .applications
            .join("Clast Browser.app/Contents/MacOS/clast-browser")
    );
    let version = Command::new(&link).arg("--version").output().unwrap();
    let build = option_env!("CLAST_BROWSER_BUILD").unwrap_or(env!("CARGO_PKG_VERSION"));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!("{build}\n")
    );
}

#[test]
fn reinstalling_replaces_an_older_link() {
    let install = install();
    fs::create_dir_all(&install.link_dir).unwrap();
    std::os::unix::fs::symlink("/nonexistent/clast-browser", install.link()).unwrap();
    assert!(install.run().status.success());
    assert!(
        Command::new(install.link())
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn a_relative_install_directory_links_absolutely() {
    let install = install();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/mac-app-install.sh");
    let out = Command::new(script)
        .current_dir(install.applications.parent().unwrap())
        .arg("--yes")
        .arg(&install.app)
        .arg("Applications")
        .env("CLAST_BROWSER_LINK_DIR", &install.link_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fs::read_link(install.link()).unwrap().is_absolute());
    assert!(
        Command::new(install.link())
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn a_regular_file_is_never_replaced() {
    let install = install();
    fs::create_dir_all(&install.link_dir).unwrap();
    fs::write(install.link(), "mine").unwrap();
    let out = install.run();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a link"));
    assert_eq!(fs::read_to_string(install.link()).unwrap(), "mine");
    assert!(!install.applications.join("Clast Browser.app").exists());
}
