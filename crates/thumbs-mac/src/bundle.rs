//! Wraps the release binary in a `.app` so Finder, the Dock and `open` treat
//! it as a Mac app rather than a terminal program.  Other executables, such
//! as the `thumbs` node the app starts when none is running, ride along in
//! `Contents/MacOS`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "OpposableThumbs";
pub const BUNDLE_ID: &str = "dev.opposablethumbs.mac";
const EXECUTABLE: &str = "thumbs-mac";

/// Writes `<out_dir>/OpposableThumbs.app` around `binary`, with each of
/// `extras` beside it under its own file name, replacing any bundle already
/// there, and returns the bundle's path.
pub fn bundle(binary: &Path, extras: &[PathBuf], out_dir: &Path) -> io::Result<PathBuf> {
    let app = out_dir.join(format!("{APP_NAME}.app"));
    if app.exists() {
        fs::remove_dir_all(&app)?;
    }
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    fs::create_dir_all(&macos)?;
    fs::create_dir_all(contents.join("Resources"))?;
    let exe = macos.join(EXECUTABLE);
    fs::copy(binary, &exe)?;
    make_executable(&exe)?;
    for extra in extras {
        let name = extra
            .file_name()
            .ok_or_else(|| io::Error::other(format!("{} has no file name", extra.display())))?;
        let to = macos.join(name);
        fs::copy(extra, &to)?;
        make_executable(&to)?;
    }
    fs::write(
        contents.join("Info.plist"),
        info_plist(env!("CARGO_PKG_VERSION")),
    )?;
    fs::write(contents.join("PkgInfo"), "APPL????")?;
    Ok(app)
}

/// Signs the bundle ad hoc.  The linker signs the bare binary, but that
/// signature doesn't cover a bundle, and an app whose seal doesn't verify can
/// be refused at launch on Apple silicon.
pub fn sign(app: &Path) -> io::Result<()> {
    let status = std::process::Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(app)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("codesign exited with {status}")))
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

pub fn info_plist(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>{APP_NAME}</string>
  <key>CFBundleDisplayName</key><string>Opposable Thumbs</string>
  <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
  <key>CFBundleExecutable</key><string>{EXECUTABLE}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_has_the_layout_launch_services_expects() {
        let dir = std::env::temp_dir().join(format!("thumbs-mac-bundle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("thumbs-mac");
        fs::write(&bin, b"#!/bin/sh\n").unwrap();
        let node = dir.join("thumbs");
        fs::write(&node, b"#!/bin/sh\n").unwrap();

        bundle(&bin, &[], &dir).unwrap();
        // A second run replaces the first instead of failing on what's there.
        let app = bundle(&bin, std::slice::from_ref(&node), &dir).unwrap();
        assert_eq!(app, dir.join("OpposableThumbs.app"));
        let exe = app.join("Contents/MacOS/thumbs-mac");
        assert!(exe.is_file());
        assert!(
            app.join("Contents/MacOS/thumbs").is_file(),
            "the node rides along"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&exe).unwrap().permissions().mode() & 0o111,
                0o111
            );
        }
        let plist = fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("<string>dev.opposablethumbs.mac</string>"));
        assert!(plist.contains("<key>NSHighResolutionCapable</key><true/>"));
        assert!(plist.contains("<key>CFBundleExecutable</key><string>thumbs-mac</string>"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
