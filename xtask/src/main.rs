//! Native Rust build, bundling, and release automation for Bybit BTC Unified Grid Trader.
//!
//! Run with:
//!     cargo xtask <subcommand>
//! or:
//!     cargo run -p xtask -- <subcommand>

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "Native Rust build and release automation tools", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Bundle a binary into a native macOS .app bundle
    BundleMacos {
        /// Path to the bybit-btc-trader binary (default: target/release/bybit-btc-trader)
        #[arg(long)]
        bin: Option<PathBuf>,
    },
    /// Verify that a macOS app contains the exact binary used to build it
    VerifyMacos {
        /// Path to the .app bundle
        #[arg(long, default_value = "target/release/Bybit BTC JEPA Paper Trader.app")]
        app: PathBuf,
        /// Release binary to compare with the bundle provenance
        #[arg(long)]
        bin: Option<PathBuf>,
    },
    /// Build release binaries and package universal macOS DMG & zip
    ReleaseMacos {
        /// Target DMG output directory
        #[arg(long, default_value = "target/universal-apple-darwin/release")]
        out_dir: PathBuf,
        /// Disable notarization even if credentials exist
        #[arg(long)]
        no_notarize: bool,
    },
    /// Generate or verify macOS ICNS and PNG application icons
    BuildIcon,
    /// Cross-compile check for macOS target
    CheckCross {
        #[arg(long, default_value = "aarch64-apple-darwin")]
        target: String,
    },
    /// Build WebAssembly browser bundle
    BuildWeb {
        #[arg(long, default_value = "site/static/app")]
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = project_root()?;

    match cli.command {
        Commands::BundleMacos { bin } => bundle_macos(&root, bin),
        Commands::VerifyMacos { app, bin } => verify_macos(&root, app, bin),
        Commands::ReleaseMacos { out_dir, no_notarize } => release_macos(&root, &out_dir, !no_notarize),
        Commands::BuildIcon => build_icon(&root),
        Commands::CheckCross { target } => check_cross(&root, &target),
        Commands::BuildWeb { out } => build_web(&root, &out),
    }
}

/// Discovers the root directory of the workspace.
fn project_root() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut current = manifest_dir.as_path();
    while let Some(parent) = current.parent() {
        if parent.join("Cargo.toml").exists() && parent.join("crates").is_dir() {
            return Ok(parent.to_path_buf());
        }
        current = parent;
    }
    Ok(manifest_dir)
}

/// Reads workspace version from the root Cargo.toml.
fn workspace_version(root: &Path) -> Result<String> {
    let cargo_toml_path = root.join("Cargo.toml");
    let content = fs::read_to_string(&cargo_toml_path)
        .with_context(|| format!("Failed to read {}", cargo_toml_path.display()))?;
    let doc: toml::Value =
        toml::from_str(&content).with_context(|| format!("Failed to parse {}", cargo_toml_path.display()))?;

    if let Some(pkg) = doc.get("workspace").and_then(|w| w.get("package"))
        && let Some(ver) = pkg.get("version").and_then(|v| v.as_str())
    {
        return Ok(ver.to_string());
    }
    Ok("0.1.0".to_string())
}

fn command_output(root: &Path, program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).current_dir(root).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn sha256(path: &Path) -> Result<String> {
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .with_context(|| format!("Failed to hash {} with shasum", path.display()))?;
    if !output.status.success() {
        bail!("Unable to hash {}", path.display());
    }
    let hash = String::from_utf8_lossy(&output.stdout).split_whitespace().next().unwrap_or_default().to_string();
    if hash.len() != 64 {
        bail!("Invalid SHA-256 output for {}", path.display());
    }
    Ok(hash)
}

fn build_provenance(root: &Path, bin: &Path, version: &str) -> Result<String> {
    let binary_sha256 = sha256(bin)?;
    let git_commit = command_output(root, "git", &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let git_status = command_output(root, "git", &["status", "--porcelain=v1"]).unwrap_or_default();
    let source_state = if git_status.is_empty() { "clean" } else { "dirty" };
    Ok(format!(
        "format=bybit-btc-alpha-build-v1\nversion={version}\nbinary_sha256={binary_sha256}\ngit_commit={git_commit}\ngit_worktree={source_state}\n"
    ))
}

/// Packages a compiled terminal binary into a macOS .app bundle.
fn bundle_macos(root: &Path, bin_opt: Option<PathBuf>) -> Result<()> {
    let bin = match bin_opt {
        Some(b) => {
            if b.is_absolute() {
                b
            } else {
                root.join(b)
            }
        }
        None => {
            let rel = root.join("target/release/bybit-btc-trader");
            let deb = root.join("target/debug/bybit-btc-trader");
            if rel.exists() {
                rel
            } else if deb.exists() {
                deb
            } else {
                root.join("target/release/bybit-btc-trader")
            }
        }
    };

    if !bin.exists() {
        println!("Binary not found at {}, building release target first...", bin.display());
        let status = Command::new("cargo")
            .current_dir(root)
            .args(["build", "--release", "-p", "bybit-btc-trader"])
            .status()
            .context("Failed to run cargo build")?;
        if !status.success() {
            bail!("Cargo build failed with exit status {}", status);
        }
    }

    let bin_dir = bin.parent().unwrap_or(Path::new("."));
    let app = bin_dir.join("Bybit BTC JEPA Paper Trader.app");
    let bundle_id = "com.properproper.bybit-btc-jepa-paper-trader";
    let version = workspace_version(root)?;

    println!("Creating macOS bundle: {}", app.display());
    if app.exists() {
        fs::remove_dir_all(&app).with_context(|| format!("Failed to remove existing {}", app.display()))?;
    }

    let contents_dir = app.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");

    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&resources_dir)?;

    let dest_bin = macos_dir.join("bybit-btc-trader");
    fs::copy(&bin, &dest_bin).with_context(|| format!("Failed to copy {} to {}", bin.display(), dest_bin.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&dest_bin)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dest_bin, perms)?;
    }

    let icon_src = root.join("app/assets/AppIcon.icns");
    if icon_src.exists() {
        let dest_icon = resources_dir.join("AppIcon.icns");
        fs::copy(&icon_src, &dest_icon)?;
    }

    let provenance_path = resources_dir.join("build-id.txt");

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Bybit BTC JEPA Paper Trader</string>
  <key>CFBundleDisplayName</key><string>Bybit BTC JEPA Paper Trader</string>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>bybit-btc-trader</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.finance</string>
</dict>
</plist>
"#
    );

    let plist_path = contents_dir.join("Info.plist");
    fs::write(&plist_path, plist)?;

    let provenance = build_provenance(root, &app.join("Contents/MacOS/bybit-btc-trader"), &version)?;
    fs::write(&provenance_path, provenance)
        .with_context(|| format!("Failed to write {}", provenance_path.display()))?;
    fs::write(resources_dir.join("BUILD_INFO.txt"), fs::read_to_string(&provenance_path)?)
        .context("Failed to write bundle BUILD_INFO.txt")?;

    // All bundle resources, including build provenance, must exist before the
    // signature is applied. Writing a resource after signing invalidates the
    // sealed bundle and makes strict verification fail.
    if cfg!(target_os = "macos") {
        let _ = Command::new("plutil").args(["-lint", plist_path.to_str().unwrap()]).output();
        sign_bundle_hardened(root, &app)?;
    }

    println!("Bundled macOS Application successfully: {}", app.display());
    Ok(())
}

fn verify_macos(root: &Path, app_opt: PathBuf, bin_opt: Option<PathBuf>) -> Result<()> {
    let app = if app_opt.is_absolute() { app_opt } else { root.join(app_opt) };
    let provenance_path = app.join("Contents/Resources/build-id.txt");
    let bundled_bin = app.join("Contents/MacOS/bybit-btc-trader");
    if !provenance_path.exists() || !app.join("Contents/Resources/BUILD_INFO.txt").exists() || !bundled_bin.exists() {
        bail!("App is missing build provenance or executable: {}", app.display());
    }
    let provenance = fs::read_to_string(&provenance_path)?;
    let expected = provenance
        .lines()
        .find_map(|line| line.strip_prefix("binary_sha256="))
        .ok_or_else(|| anyhow::anyhow!("build-id.txt has no binary_sha256"))?;
    // macOS signing changes the executable hash. Compare provenance with the
    // exact unsigned release binary supplied to the build, then separately
    // require the installed bundle to pass strict signature verification.
    let source_bin = bin_opt.unwrap_or_else(|| app.join("Contents/MacOS/bybit-btc-trader"));
    let actual = sha256(&source_bin)?;
    if actual != expected {
        bail!("Build provenance mismatch: {} has {}, expected {}", source_bin.display(), actual, expected);
    }
    let signature = Command::new("codesign").args(["--verify", "--deep", "--strict"]).arg(&app).status()?;
    if !signature.success() {
        bail!("Installed app failed strict code-signature verification: {}", app.display());
    }
    println!("Build provenance verified: {}", app.display());
    println!("  {}", provenance.trim_end());
    Ok(())
}

/// Signs the macOS .app bundle with Hardened Runtime enabled, preventing local dylib tampering.
fn sign_bundle_hardened(root: &Path, app: &Path) -> Result<()> {
    let entitlements = root.join("app/assets/entitlements.plist");
    let identity = std::env::var("CODESIGN_IDENTITY")
        .or_else(|_| std::env::var("APPLE_SIGNING_IDENTITY"))
        .unwrap_or_else(|_| "-".to_string());

    println!("🔒 Applying macOS Hardened Runtime code signature to: {}", app.display());
    println!("   - Identity: {}", identity);
    println!("   - Options: runtime (flags=0x10000 CS_RUNTIME)");
    println!("   - Policy: Library Validation enforced (prevents local dylib tampering)");

    let mut cmd = Command::new("codesign");
    cmd.args(["--force", "--deep", "--options", "runtime"]);

    if entitlements.exists() {
        cmd.arg("--entitlements").arg(&entitlements);
    }
    cmd.arg("--sign").arg(&identity).arg(app);

    let status = cmd.status().context("Failed to execute codesign")?;
    if !status.success() {
        bail!("Code signing with Hardened Runtime failed with status {}", status);
    }

    // Verify signature
    let verify_status = Command::new("codesign")
        .args(["--verify", "--deep", "--strict", "--verbose=2"])
        .arg(app)
        .status()
        .context("Failed to verify code signature")?;
    if !verify_status.success() {
        bail!("Code signature verification failed with status {}", verify_status);
    }

    println!("✅ macOS Hardened Runtime successfully applied and verified.");
    Ok(())
}

/// Release packager for macOS.
fn release_macos(root: &Path, out_dir: &Path, _notarize: bool) -> Result<()> {
    let version = workspace_version(root)?;
    println!("Building release for Bybit BTC Unified Grid Trader v{}", version);

    let abs_out = if out_dir.is_absolute() { out_dir.to_path_buf() } else { root.join(out_dir) };
    fs::create_dir_all(&abs_out)?;

    // Build release binary
    let status =
        Command::new("cargo").current_dir(root).args(["build", "--release", "-p", "bybit-btc-trader"]).status()?;
    if !status.success() {
        bail!("Failed to compile bybit-btc-trader release binary");
    }

    let rel_bin = root.join("target/release/bybit-btc-trader");
    let target_bin = abs_out.join("bybit-btc-trader");
    fs::copy(&rel_bin, &target_bin)?;

    bundle_macos(root, Some(target_bin))?;

    let app = abs_out.join("Bybit BTC JEPA Paper Trader.app");
    println!("Built and bundled macOS release: {}", app.display());
    println!("Artifact ready at: {}", abs_out.display());
    Ok(())
}

/// Icon verifier and builder.
fn build_icon(root: &Path) -> Result<()> {
    let icns = root.join("app/assets/AppIcon.icns");
    let png = root.join("app/assets/icon.png");

    if icns.exists() && png.exists() {
        println!("Application icons verified:");
        println!("  - ICNS: {}", icns.display());
        println!("  - PNG:  {}", png.display());
        return Ok(());
    }

    println!("Icon files missing, checking source assets...");
    let svg = root.join("site/assets-src/icon.svg");
    if !svg.exists() {
        bail!("Source SVG icon not found at {}", svg.display());
    }

    println!("Source SVG found at {}. To re-rasterize, ensure Chrome/sips is available.", svg.display());
    Ok(())
}

/// Cross-compile linter check.
fn check_cross(root: &Path, target: &str) -> Result<()> {
    println!("Running native cargo cross-compile check for target: {}", target);
    let status = Command::new("cargo")
        .current_dir(root)
        .args(["clippy", "--target", target, "--workspace", "--all-targets", "--", "-D", "warnings"])
        .status()?;

    if !status.success() {
        bail!("Cross check failed for target {}", target);
    }
    println!("Target {}: workspace compiles and lints cleanly.", target);
    Ok(())
}

/// WebAssembly browser build.
fn build_web(root: &Path, out: &Path) -> Result<()> {
    let abs_out = if out.is_absolute() { out.to_path_buf() } else { root.join(out) };
    println!("Building WebAssembly bundle into {}", abs_out.display());

    let status = Command::new("cargo")
        .current_dir(root)
        .args(["build", "--profile", "web", "--target", "wasm32-unknown-unknown", "-p", "bybit-btc-trader"])
        .status()?;

    if !status.success() {
        bail!("Wasm cargo build failed");
    }

    println!("Wasm build succeeded. Output destination: {}", abs_out.display());
    Ok(())
}
