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
const ICON: &str = "AppIcon";

/// The gorilla, and the hand and wrench that stand in for it where its face
/// would be a smudge.
const ICON_SVG: &str = include_str!("../assets/icon.svg");
const SMALL_ICON_SVG: &str = include_str!("../assets/icon-small.svg");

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

/// Adds the app's icon to the bundle.  It's drawn from the SVGs on every
/// build, since the tree holds no binaries (rule 19).
pub fn add_icon(app: &Path) -> io::Result<()> {
    let resources = app.join("Contents/Resources");
    let set = resources.join(format!("{ICON}.iconset"));
    fs::create_dir_all(&set)?;
    for (name, svg, px) in icon_images() {
        fs::write(set.join(name), render(svg, px)?)?;
    }
    let status = std::process::Command::new("iconutil")
        .args(["--convert", "icns", "--output"])
        .arg(resources.join(format!("{ICON}.icns")))
        .arg(&set)
        .status()?;
    fs::remove_dir_all(&set)?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("iconutil exited with {status}")))
    }
}

/// Every image `iconutil` wants: its file name, its drawing and its pixels.
fn icon_images() -> Vec<(String, &'static str, u32)> {
    let mut out = Vec::new();
    for points in [16, 32, 128, 256, 512] {
        let svg = if points == 16 {
            SMALL_ICON_SVG
        } else {
            ICON_SVG
        };
        out.push((format!("icon_{points}x{points}.png"), svg, points));
        out.push((format!("icon_{points}x{points}@2x.png"), svg, points * 2));
    }
    out
}

/// `svg` as a square PNG, `px` pixels a side.
fn render(svg: &str, px: u32) -> io::Result<Vec<u8>> {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default(), &usvg::Resolvers::default())
        .map_err(io::Error::other)?;
    let mut image =
        tiny_skia::Pixmap::new(px, px).ok_or_else(|| io::Error::other("an icon of no size"))?;
    let scale = px as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut image.as_mut(),
    );
    image.encode_png().map_err(io::Error::other)
}

/// Fraunces, the design's headline face, and the license it ships under,
/// as Google Fonts had them at one commit: each file's name, its path there
/// and its sha256 (rule 19).
const FONTS_AT: &str = "https://raw.githubusercontent.com/google/fonts/4024282d9b0cffcdb8e3024560862746178d741f/ofl/fraunces";
const FONTS: [(&str, &str, &str); 2] = [
    (
        "Fraunces.ttf",
        "Fraunces%5BSOFT,WONK,opsz,wght%5D.ttf",
        "177ff6c0f14e5550a3c624247cd1189611d4eb65d000b14944c63d967958abbb",
    ),
    (
        "Fraunces-OFL.txt",
        "OFL.txt",
        "bdf4c22802eaf804f998195871c6b8938aac2ac14b2d78a8bd66a6f1eced833b",
    ),
];

/// Adds the design's font to the bundle, fetching it into `cache` the first
/// time.
pub fn add_fonts(app: &Path, cache: &Path) -> io::Result<()> {
    fs::create_dir_all(cache)?;
    for (name, path, sha) in FONTS {
        let file = cache.join(name);
        if !file.is_file() || sha256(&file)? != sha {
            let status = std::process::Command::new("curl")
                .args(["-fsSL", "--retry", "2", "-o"])
                .arg(&file)
                .arg(format!("{FONTS_AT}/{path}"))
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("curl exited with {status}")));
            }
            let got = sha256(&file)?;
            if got != sha {
                fs::remove_file(&file)?;
                return Err(io::Error::other(format!("{name} came with sha256 {got}")));
            }
        }
        fs::copy(&file, app.join("Contents/Resources").join(name))?;
    }
    Ok(())
}

fn sha256(file: &Path) -> io::Result<String> {
    let out = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .arg(file)
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.split_whitespace().next().unwrap_or("").to_string())
}

/// Signs the bundle: as `identity`, a Developer ID Application certificate,
/// for release, or ad hoc.  The linker signs the bare binary, but that
/// signature doesn't cover a bundle, and an app whose seal doesn't verify can
/// be refused at launch on Apple silicon.
pub fn sign(app: &Path, extras: &[PathBuf], identity: Option<&str>) -> io::Result<()> {
    let Some(identity) = identity else {
        return codesign(&["--sign", "-"], app);
    };
    let release = ["--options", "runtime", "--timestamp", "--sign", identity];
    // The node first, since the app's seal covers it.  It's what opens the
    // keychain, which knows it by this identifier and the certificate's team.
    for extra in extras.iter().filter_map(|e| e.file_name()) {
        let id = format!("{BUNDLE_ID}.{}", extra.to_string_lossy());
        let args = [&["--identifier", id.as_str()], &release[..]].concat();
        codesign(&args, &app.join("Contents/MacOS").join(extra))?;
    }
    codesign(&release, app)
}

fn codesign(args: &[&str], path: &Path) -> io::Result<()> {
    let status = std::process::Command::new("codesign")
        .arg("--force")
        .args(args)
        .arg(path)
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
  <key>CFBundleDisplayName</key><string>thumbs</string>
  <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
  <key>CFBundleExecutable</key><string>{EXECUTABLE}</string>
  <key>CFBundleIconFile</key><string>{ICON}</string>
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
    fn the_icon_draws_at_every_size() {
        use resvg::tiny_skia::Pixmap;
        let images = icon_images();
        assert_eq!(images.len(), 10);
        for (name, svg, px) in images {
            let image = Pixmap::decode_png(&render(svg, px).unwrap()).unwrap();
            assert_eq!((image.width(), image.height()), (px, px), "{name}");
            // A clear corner, then the tile and both colors of the drawing.
            assert_eq!(image.pixel(0, 0).unwrap().alpha(), 0, "{name}");
            for rgb in [(0xF4, 0xF1, 0xE9), (0xF2, 0x8B, 0x54), (0x20, 0x27, 0x22)] {
                assert!(
                    image
                        .pixels()
                        .iter()
                        .any(|p| (p.red(), p.green(), p.blue()) == rgb),
                    "{name} has no {rgb:x?}"
                );
            }
        }
    }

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
        assert!(plist.contains("<key>CFBundleIconFile</key><string>AppIcon</string>"));
        assert!(plist.contains("<key>CFBundleExecutable</key><string>thumbs-mac</string>"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
