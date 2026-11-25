use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use linxiv_core::error::CoreError;
use linxiv_core::sources::http;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Resolve a bundled sidecar for installation — install-time only, since the
/// AppImage branch mutates the filesystem. Dev:
/// `<src-tauri>/binaries/<name>-<triple>`; release: next to the main
/// executable, triple stripped; AppImage: a durable copy under
/// `app_data_dir()/bin` (stale after an update until install is re-run).
fn resolve_install_sidecar(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    // `app` is only read on the release AppImage path; silence dev's warning.
    #[cfg(debug_assertions)]
    let _ = app;

    #[cfg(debug_assertions)]
    let path = {
        // Dev binaries keep the triple suffix (scripts/stage_rust_bins.sh).
        let triple = tauri::utils::platform::target_triple().map_err(|e| e.to_string())?;
        #[cfg(not(target_os = "windows"))]
        let filename = format!("{}-{}", name, triple);
        #[cfg(target_os = "windows")]
        let filename = format!("{}-{}.exe", name, triple);
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(filename)
    };

    #[cfg(not(debug_assertions))]
    let path = {
        // Release sidecars sit beside the main exe, triple stripped at bundle time.
        #[cfg(not(target_os = "windows"))]
        let filename = name.to_string();
        #[cfg(target_os = "windows")]
        let filename = format!("{}.exe", name);
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_dir = exe
            .parent()
            .ok_or("Could not determine executable directory")?;
        let in_mount = exe_dir.join(filename);

        // The in-mount path is ephemeral; hand back a durable per-user copy.
        if std::env::var("APPIMAGE").is_ok() {
            appimage_stable_copy(app, name, &in_mount)?
        } else {
            in_mount
        }
    };

    if !path.exists() {
        #[cfg(debug_assertions)]
        let msg = format!(
            "Sidecar binary '{}' not found at {}. The sidecar may not be \
             staged (run `npm run build:sidecar`).",
            name,
            path.display()
        );
        #[cfg(not(debug_assertions))]
        let msg = format!(
            "Sidecar binary '{}' was not found at {}. This looks like a \
             packaging problem — please reinstall the app or file a bug report.",
            name,
            path.display()
        );
        return Err(msg);
    }

    Ok(path)
}

/// Copy an ephemeral AppImage-mount sidecar to `app_data_dir()/bin/<name>`,
/// executable, overwriting any prior copy. Never executes off Linux.
#[cfg(not(debug_assertions))]
fn appimage_stable_copy(app: &AppHandle, name: &str, in_mount: &Path) -> Result<PathBuf, String> {
    if !in_mount.exists() {
        return Err(format!(
            "Sidecar binary '{}' was not found at {} inside the AppImage. \
             This looks like a packaging problem — please reinstall the app \
             or file a bug report.",
            name,
            in_mount.display()
        ));
    }

    let bin_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;

    // Copy to a temp file, chmod, then rename onto the destination — atomic
    // since both live in bin_dir, so a reinstall never leaves a partial dest.
    // Also sidesteps ETXTBSY: swapping the directory entry leaves a still-
    // running old binary on its original inode.
    let dest = bin_dir.join(name);
    let tmp = bin_dir.join(format!("{}.tmp", name));

    if let Err(e) = std::fs::copy(in_mount, &tmp).map_err(|e| e.to_string()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(unix)]
    {
        // OR of `0o111` in case the staged source lacks the exec bit.
        use std::os::unix::fs::PermissionsExt;
        let chmod = || -> Result<(), String> {
            let mut perms = std::fs::metadata(&tmp)
                .map_err(|e| e.to_string())?
                .permissions();
            perms.set_mode(perms.mode() | 0o111);
            std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())
        };
        if let Err(e) = chmod() {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }

    if let Err(e) = std::fs::rename(&tmp, &dest).map_err(|e| e.to_string()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    Ok(dest)
}

// ─────────────────────────────────────────────────────────────────────────────
// CLI commands
// ─────────────────────────────────────────────────────────────────────────────

/// CLI shim path for is/install/uninstall_cli: `~/.local/bin/linxiv`, or
/// `%LOCALAPPDATA%\Programs\linxiv\linxiv.bat` on Windows.
fn cli_shim_path() -> Result<PathBuf, String> {
    let shim = match Os::current() {
        Os::Windows => "%LOCALAPPDATA%/Programs/linxiv/linxiv.bat",
        _ => "~/.local/bin/linxiv",
    };
    let shim = Roots::current()?.path(shim);
    shim.ok_or("LOCALAPPDATA not set".to_string())
}

/// Check whether the shim from `install_cli` is present. Not a PATH lookup:
/// native packages ship `/usr/bin/linxiv`, which made PATH report "installed".
#[tauri::command]
pub fn is_cli_installed() -> bool {
    let shim = match cli_shim_path() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[linxiv] is_cli_installed: cannot resolve shim path: {e}");
            return false;
        }
    };

    // symlink_metadata also catches dangling symlinks on unix.
    if shim.symlink_metadata().is_err() {
        eprintln!("[linxiv] is_cli_installed: no shim at {}", shim.display());
        return false;
    }

    // A shim whose target is gone counts as not installed.
    if !shim.exists() {
        eprintln!(
            "[linxiv] is_cli_installed: shim at {} is dangling (target missing)",
            shim.display()
        );
        return false;
    }

    eprintln!(
        "[linxiv] is_cli_installed: shim present at {}",
        shim.display()
    );
    true
}

/// Install the bundled `linxiv` CLI onto PATH: symlink on unix, `.bat` shim +
/// user PATH registry entry on Windows. Dev needs LINXIV_DEV_INSTALL=1.
#[tauri::command]
pub fn install_cli(app: AppHandle) -> Result<(), String> {
    dev_install_guard(std::env::var("LINXIV_DEV_INSTALL").ok().as_deref())?;
    eprintln!("[linxiv] install_cli: resolving bundled CLI binary…");
    let binary = resolve_install_sidecar(&app, "linxiv")?;
    let shim = cli_shim_path()?;
    eprintln!(
        "[linxiv] install_cli: linking {} -> {}",
        shim.display(),
        binary.display()
    );

    let shim_dir = shim.parent().ok_or("Shim path has no parent directory")?;
    std::fs::create_dir_all(shim_dir)
        .map_err(|e| format!("Failed to create {}: {e}", shim_dir.display()))?;

    // Remove stale shim/symlink first so we can re-link.
    if shim.symlink_metadata().is_ok() {
        eprintln!(
            "[linxiv] install_cli: removing stale shim at {}",
            shim.display()
        );
        std::fs::remove_file(&shim)
            .map_err(|e| format!("Failed to remove stale shim {}: {e}", shim.display()))?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        std::os::unix::fs::symlink(&binary, &shim)
            .map_err(|e| format!("Failed to create symlink {}: {e}", shim.display()))?;
        eprintln!(
            "[linxiv] install_cli: symlink created at {}",
            shim.display()
        );
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let binary_str = binary.to_string_lossy();
        let content = format!("@echo off\n\"{binary_str}\" %*\n");
        std::fs::write(&shim, content)
            .map_err(|e| format!("Failed to write shim {}: {e}", shim.display()))?;
        eprintln!("[linxiv] install_cli: shim written to {}", shim.display());

        let dir_str = shim_dir.to_string_lossy();
        windows_path_add(dir_str.as_ref())?;
        eprintln!("[linxiv] install_cli: ensured {} is on user PATH", dir_str);
        Ok(())
    }
}

/// Remove the `linxiv` CLI shim/symlink installed by `install_cli`.
#[tauri::command]
pub fn uninstall_cli() -> Result<(), String> {
    let shim = cli_shim_path()?;

    if shim.symlink_metadata().is_ok() {
        eprintln!(
            "[linxiv] uninstall_cli: removing shim at {}",
            shim.display()
        );
        std::fs::remove_file(&shim)
            .map_err(|e| format!("Failed to remove shim {}: {e}", shim.display()))?;
    } else {
        eprintln!(
            "[linxiv] uninstall_cli: no shim at {} — nothing to remove",
            shim.display()
        );
    }

    #[cfg(target_os = "windows")]
    {
        let dir = shim.parent().ok_or("Shim path has no parent directory")?;
        let dir_str = dir.to_string_lossy();
        windows_path_remove(dir_str.as_ref())?;
        eprintln!("[linxiv] uninstall_cli: removed {} from user PATH", dir_str);
    }

    eprintln!("[linxiv] uninstall_cli: done");
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// In-place update: deb/rpm/pacman
//
// The Tauri updater plugin (main.rs) can only deliver what
// `createUpdaterArtifacts` signs (AppImage/app.tar.gz/NSIS-MSI), never a
// deb/rpm/pacman, and standing up distro repositories is a separate hosting +
// signing project. So a native install downloads the matching asset off the
// GitHub release and installs it with `pkexec`, the one privilege prompt a
// user would see running `dpkg -i`/`rpm -U` by hand.
// ─────────────────────────────────────────────────────────────────────────────

/// A native package manager this app can be installed by and update itself through.
struct Packager {
    kind: &'static str,
    /// The query that succeeds for a file it owns.
    owns: [&'static str; 2],
    install: &'static [&'static str],
    /// A release asset's name starts and ends with these.
    asset: (&'static str, &'static str),
    /// Its names for Rust's arches, where they differ.
    arches: &'static [(&'static str, &'static str)],
}

static PACKAGERS: [Packager; 3] = [
    Packager {
        kind: "deb",
        owns: ["dpkg", "-S"],
        install: &["dpkg", "-i"],
        asset: ("", ".deb"),
        arches: &[("x86_64", "amd64"), ("aarch64", "arm64")],
    },
    Packager {
        kind: "rpm",
        owns: ["rpm", "-qf"],
        install: &["rpm", "-U"],
        asset: ("", ".rpm"),
        arches: &[],
    },
    Packager {
        kind: "pacman",
        owns: ["pacman", "-Qo"],
        install: &["pacman", "-U", "--noconfirm"],
        asset: ("linxiv-", ".pkg.tar.zst"),
        arches: &[],
    },
];

impl Packager {
    /// The one that owns this executable.
    fn current() -> Option<&'static Packager> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        PACKAGERS.iter().find(|p| {
            let [cmd, arg] = p.owns;
            let query = std::process::Command::new(cmd).arg(arg).arg(&exe).output();
            query.is_ok_and(|o| o.status.success())
        })
    }

    fn arch<'a>(&self, rust_arch: &'a str) -> &'a str {
        let own = self.arches.iter().find(|(rust, _)| *rust == rust_arch);
        own.map_or(rust_arch, |(_, own)| own)
    }

    fn is_asset(&self, name: &str, arch: &str) -> bool {
        let (start, end) = self.asset;
        name.starts_with(start) && name.ends_with(end) && name.contains(arch)
    }
}

/// How this Linux install was packaged (`deb`, `rpm`, `pacman`); null for anything else.
#[tauri::command]
pub async fn get_linux_package_kind() -> Option<&'static str> {
    let packager = tokio::task::spawn_blocking(Packager::current).await;
    packager.ok().flatten().map(|p| p.kind)
}

/// Asset download hosts trusted for `apply_linux_package_update` — defense in
/// depth on top of `resolve_release_asset`, which already sources the URL from
/// our own GET to the pinned `linxiv-dev/linXiv` release, not the webview.
/// `tauri.conf.json`'s CSP does not apply: it gates the webview's fetch/XHR,
/// not `reqwest`. Only the first hop is checked (reqwest follows redirects);
/// `verify_digest` is the control that decides what lands on disk.
const ALLOWED_ASSET_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

fn is_allowed_asset_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed
            .host_str()
            .is_some_and(|h| ALLOWED_ASSET_HOSTS.contains(&h))
}

/// Upper bound on a downloaded native package — refuses an absurd response.
const MAX_UPDATE_PACKAGE_BYTES: u64 = 300 * 1024 * 1024;

#[derive(Deserialize)]
struct GhReleaseAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    assets: Vec<GhReleaseAsset>,
}

/// Resolve the native-package asset from the pinned repo's latest release —
/// fetched here, never taken from the webview. `apply_linux_package_update`
/// installs as root, so a caller-supplied URL + digest would let webview JS
/// (in scope: the app renders untrusted LaTeX/abstracts) get an arbitrary
/// GitHub-hosted asset installed as root.
async fn resolve_release_asset(
    client: &reqwest::Client,
    packager: &Packager,
) -> Result<GhReleaseAsset, String> {
    let resp = client
        .get("https://api.github.com/repos/linxiv-dev/linXiv/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "linXiv-updater")
        .send()
        .await
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;
    let release: GhRelease = http::reply(resp, "GitHub release lookup")
        .await
        .map_err(|e| e.to_string())?;
    let arch = packager.arch(std::env::consts::ARCH);
    release
        .assets
        .into_iter()
        .find(|a| packager.is_asset(&a.name, arch))
        .ok_or_else(|| {
            format!(
                "No {arch} {} asset found on the latest release",
                packager.kind
            )
        })
}

/// `dpkg -i`/`rpm -U`/`pacman -U` verify no signature, and native packages sit
/// outside `createUpdaterArtifacts`'s minisign signing (AppImage/app.tar.gz/
/// NSIS-MSI only) — so this path has no code-signing. The sha256 comes from
/// the same GitHub API response as the URL, catching transit/CDN corruption
/// but not a forged response. TLS to GitHub is the actual trust boundary.
fn verify_digest(bytes: &[u8], expected: &str) -> Result<(), String> {
    let Some(hex) = expected.strip_prefix("sha256:") else {
        return Err(format!("Unrecognized digest format: {expected}"));
    };
    use sha2::{Digest, Sha256};
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(hex) {
        Ok(())
    } else {
        Err("Downloaded package does not match the release's checksum".to_string())
    }
}

/// Download the native-package release asset and install it over the running
/// app via `pkexec`. Caller relaunches on success (`api/updates.ts`).
#[tauri::command]
pub async fn apply_linux_package_update() -> Result<(), String> {
    let packager = tokio::task::spawn_blocking(Packager::current)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Not a supported native package install")?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let asset = resolve_release_asset(&client, packager).await?;
    if !is_allowed_asset_url(&asset.browser_download_url) {
        return Err("Refusing to download from an untrusted host".to_string());
    }

    eprintln!(
        "[linxiv] apply_linux_package_update: downloading {}",
        asset.browser_download_url
    );
    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .map_err(|e| format!("Download failed: {e}"))?;
    let text = |e: CoreError| e.to_string();
    let resp = http::ok(resp, |r| format!("Download failed: HTTP {}", r.status())).map_err(text)?;
    let over = "Release asset is larger than expected; refusing to install";
    let over = CoreError::Validation(over.into());
    let (mut bytes, max) = (Vec::new(), MAX_UPDATE_PACKAGE_BYTES);
    let copied = http::copy_body(resp, &mut bytes, max, over, "Download failed").await;
    copied.map_err(text)?;

    let expected_digest = asset
        .digest
        .as_deref()
        .ok_or("Release asset has no checksum on file; refusing to install")?;
    verify_digest(&bytes, expected_digest)?;

    // The temp-file write and the polkit prompt both block — off the runtime
    // so a slow password prompt can't stall other in-flight commands.
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        // O_EXCL unique temp path: a predictable shared-dir path could be
        // symlink-swapped by another local user between write and pkexec's
        // read; this one can't be pre-created or guessed.
        let mut tmp = tempfile::Builder::new()
            .prefix("linxiv-update-")
            .suffix(packager.asset.1)
            .tempfile()
            .map_err(|e| format!("Could not create temp file: {e}"))?;
        tmp.write_all(&bytes)
            .and_then(|_| tmp.flush())
            .map_err(|e| format!("Could not write update package: {e}"))?;

        let (installer, install_args) = packager.install.split_first().expect("a command");
        let path_str = tmp.path().to_string_lossy().to_string();
        eprintln!(
            "[linxiv] apply_linux_package_update: pkexec {installer} {} {path_str}",
            install_args.join(" ")
        );
        let status = std::process::Command::new("pkexec")
            .arg(installer)
            .args(install_args)
            .arg(&path_str)
            .status()
            .map_err(|e| format!("Could not launch pkexec: {e}"))?;
        // tmp stays in scope (not dropped/deleted) until here.
        if !status.success() {
            return Err(format!("{installer} exited with {status}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("Install task panicked: {e}"))??;

    eprintln!("[linxiv] apply_linux_package_update: installed, ready to relaunch");
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// MCP types & helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Status of a supported MCP client on this machine.
// `MpcClientStatus` (not `Mcp…`) is deliberate: it matches api/integrations.ts.
#[derive(serde::Serialize)]
pub struct MpcClientStatus {
    pub id: &'static str,
    pub name: &'static str,
    /// `true` when linxiv is registered in the client's current config file.
    pub installed: bool,
    /// `true` when the client application appears to be present on this machine.
    pub available: bool,
    /// `true` when the registered command is gone from disk; needs reinstall.
    pub stale: bool,
    /// `true` when the config file exists but is not parseable JSON, so
    /// `installed`/`stale` default to `false`. Needs manual repair.
    pub config_error: bool,
}

/// A list of paths per [`Os`], each read by [`Roots::path`].
type ByOs = [&'static [&'static str]; 3];

/// An MCP client `install_mcp` can register with.
struct McpClient {
    id: &'static str,
    name: &'static str,
    /// User-level config files, the preferred one first.
    configs: ByOs,
    /// Paths whose existence indicates the client *application* is installed.
    markers: ByOs,
    /// The config key it lists servers under.
    servers: &'static str,
    /// The `type` each of its entries carries.
    entry_type: Option<&'static str>,
}

const CLIENT: McpClient = McpClient {
    id: "",
    name: "",
    configs: [&[]; 3],
    markers: [&[]; 3],
    servers: "mcpServers",
    entry_type: None,
};

const MCP_CLIENTS: &[McpClient] = &[
    McpClient {
        id: "claude",
        name: "Claude Desktop",
        configs: [
            &["~/.config/Claude/claude_desktop_config.json"],
            &["~/Library/Application Support/Claude/claude_desktop_config.json"],
            &["%APPDATA%/Claude/claude_desktop_config.json"],
        ],
        markers: [
            &["~/.config/Claude"],
            &["/Applications/Claude.app", "~/Applications/Claude.app"],
            &["%LOCALAPPDATA%/AnthropicClaude"],
        ],
        ..CLIENT
    },
    McpClient {
        id: "claude-code",
        name: "Claude Code",
        configs: [&["~/.claude.json"]; 3],
        markers: [&["~/.claude.json", "~/.claude"]; 3],
        ..CLIENT
    },
    McpClient {
        id: "cursor",
        name: "Cursor",
        configs: [&["~/.cursor/mcp.json"]; 3],
        markers: [
            &[
                "/usr/bin/cursor",
                "/usr/local/bin/cursor",
                "/opt/Cursor",
                "/usr/share/cursor",
                "~/.local/bin/cursor",
                "~/.local/share/applications/cursor.desktop",
                "/usr/share/applications/cursor.desktop",
            ],
            &["/Applications/Cursor.app", "~/Applications/Cursor.app"],
            &["%LOCALAPPDATA%/Programs/cursor"],
        ],
        ..CLIENT
    },
    McpClient {
        id: "antigravity",
        name: "Antigravity",
        // 2.0 shares Gemini's config; the second is the legacy Codeium one.
        configs: [
            &[
                "~/.gemini/config/mcp_config.json",
                "~/.codeium/antigravity/mcp_config.json",
            ],
            &[
                "~/.gemini/config/mcp_config.json",
                "~/.codeium/antigravity/mcp_config.json",
            ],
            &[
                "~/.gemini/config/mcp_config.json",
                "%APPDATA%/Codeium/Antigravity/mcp_config.json",
            ],
        ],
        markers: [
            &[
                "/usr/bin/antigravity",
                "/usr/share/antigravity",
                "/opt/antigravity",
                "/usr/share/applications/antigravity.desktop",
                "~/.local/share/applications/antigravity.desktop",
            ],
            &[
                "/Applications/Antigravity.app",
                "~/Applications/Antigravity.app",
            ],
            &["%LOCALAPPDATA%/Programs/Antigravity"],
        ],
        ..CLIENT
    },
    McpClient {
        id: "windsurf",
        name: "Windsurf",
        configs: [&["~/.codeium/windsurf/mcp_config.json"]; 3],
        markers: [
            &[
                "/usr/bin/windsurf",
                "/usr/share/windsurf",
                "/opt/windsurf",
                "/usr/share/applications/windsurf.desktop",
                "~/.local/share/applications/windsurf.desktop",
            ],
            &["/Applications/Windsurf.app", "~/Applications/Windsurf.app"],
            &["%LOCALAPPDATA%/Programs/Windsurf"],
        ],
        ..CLIENT
    },
    McpClient {
        id: "vscode",
        name: "VS Code",
        configs: [
            &["~/.config/Code/User/mcp.json"],
            &["~/Library/Application Support/Code/User/mcp.json"],
            &["%APPDATA%/Code/User/mcp.json"],
        ],
        markers: [
            &[
                "/usr/share/code",
                "/usr/bin/code",
                "/opt/visual-studio-code",
                "/snap/code",
            ],
            &[
                "/Applications/Visual Studio Code.app",
                "~/Applications/Visual Studio Code.app",
            ],
            &[
                "C:\\Program Files\\Microsoft VS Code",
                "%LOCALAPPDATA%/Programs/Microsoft VS Code",
            ],
        ],
        servers: "servers",
        entry_type: Some("stdio"),
        ..CLIENT
    },
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Os {
    Linux,
    Mac,
    Windows,
}

impl Os {
    fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(target_os = "windows") {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

/// Filesystem roots client paths derive from; injected so tests can exercise
/// every OS's path table on any host.
struct Roots {
    os: Os,
    home: PathBuf,
    /// `%APPDATA%`, if set.
    appdata: Option<PathBuf>,
    /// `%LOCALAPPDATA%`, if set.
    local_appdata: Option<PathBuf>,
}

impl Roots {
    fn current() -> Result<Roots, String> {
        Ok(Roots {
            os: Os::current(),
            home: std::env::home_dir().ok_or("Could not determine home directory")?,
            appdata: std::env::var("APPDATA").ok().map(PathBuf::from),
            local_appdata: std::env::var("LOCALAPPDATA").ok().map(PathBuf::from),
        })
    }

    /// `~/..`, `%APPDATA%/..` or `%LOCALAPPDATA%/..` under that root, anything else as it
    /// is; None when the root is unset.
    fn path(&self, path: &str) -> Option<PathBuf> {
        let (root, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut full = match root {
            "~" => self.home.clone(),
            "%APPDATA%" => self.appdata.clone()?,
            "%LOCALAPPDATA%" => self.local_appdata.clone()?,
            _ => return Some(path.into()),
        };
        full.extend(rest.split('/'));
        Some(full)
    }

    /// This OS's paths that have a root.
    fn paths(&self, by_os: &ByOs) -> Vec<PathBuf> {
        let paths = by_os[self.os as usize].iter();
        paths.filter_map(|p| self.path(p)).collect()
    }
}

impl McpClient {
    fn find(id: &str) -> Result<&'static McpClient, String> {
        let found = MCP_CLIENTS.iter().find(|c| c.id == id);
        found.ok_or_else(|| format!("Unknown MCP client: {id}"))
    }

    /// Which config install/uninstall targets: whichever has linxiv registered, else
    /// whichever's dir exists, else the preferred one.
    // ponytail: the dir-exists fallback can't tell "Antigravity 2.0 created this"
    // from "the Gemini CLI created this" — no signal distinguishes them. Fine
    // until a bug report shows that combination in the wild.
    fn config(&self, roots: &Roots) -> Result<PathBuf, String> {
        let paths = roots.paths(&self.configs);
        let registered = |p: &&PathBuf| registration_state(p, self.servers).0;
        let placed = |p: &&PathBuf| p.parent().is_some_and(Path::exists);
        let found = paths.iter().find(registered);
        let found = found.or_else(|| paths.iter().find(placed));
        let found = found.or(paths.first()).cloned();
        found.ok_or("APPDATA not set".to_string())
    }

    /// [`registration_state`] of the config that has linxiv, else of all of them.
    fn registration(&self, roots: &Roots) -> (bool, bool, bool) {
        let paths = roots.paths(&self.configs);
        let states = paths.iter().map(|p| registration_state(p, self.servers));
        let states: Vec<_> = states.collect();
        let registered = states.iter().find(|s| s.0).copied();
        registered.unwrap_or((false, false, states.iter().any(|s| s.2)))
    }
}

/// The client and the config of it to change on this machine.
fn mcp_target(client_id: &str) -> Result<(&'static McpClient, PathBuf), String> {
    let client = McpClient::find(client_id)?;
    Ok((client, client.config(&Roots::current()?)?))
}

/// The key of linxiv's entry in a client's server map.
const MCP_SERVER: &str = "linxiv";

/// That entry; of one already there only the command is read.
#[derive(Serialize, Deserialize)]
struct McpEntry {
    command: String,
    #[serde(skip_deserializing)]
    args: [String; 0],
    #[serde(skip_deserializing)]
    env: BTreeMap<&'static str, String>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    r#type: Option<&'static str>,
}

/// Parse the MCP config file; an empty object when it doesn't exist.
fn read_mcp_config(path: &Path) -> Result<serde_json::Value, String> {
    if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    } else {
        Ok(serde_json::json!({}))
    }
}

/// Write a JSON value back to disk (pretty-printed).
fn write_mcp_config(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;

    // Temp file then atomic rename: this overwrites OTHER apps' config files,
    // and a crash mid-write would corrupt them (as in appimage_stable_copy).
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    if let Err(e) = std::fs::write(&tmp, &text).map_err(|e| e.to_string()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, path).map_err(|e| e.to_string()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    Ok(())
}

/// `(installed, stale, config_error)`: installed when the `linxiv` entry is in
/// the config (read live, never cached); stale when its command is an absolute
/// path missing on disk (deleted sidecar, dead AppImage mount, moved checkout)
/// — non-absolute commands are assumed live. `config_error` flags unparseable
/// JSON, kept distinct from "never installed" so a broken file gets repaired.
fn registration_state(path: &Path, key: &str) -> (bool, bool, bool) {
    if !path.exists() {
        return (false, false, false);
    }
    let config = match read_mcp_config(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[linxiv] registration_state: failed to read config at {}: {}",
                path.display(),
                e
            );
            return (false, false, true);
        }
    };
    let Some(entry) = config.get(key).and_then(|s| s.get(MCP_SERVER)) else {
        return (false, false, false);
    };
    // An entry without a runnable command cannot work.
    let stale = McpEntry::deserialize(entry).map_or(true, |McpEntry { command, .. }| {
        let path = Path::new(&command);
        command.trim().is_empty() || path.is_absolute() && !path.exists()
    });
    (true, stale, false)
}

// ─────────────────────────────────────────────────────────────────────────────
// MCP commands
// ─────────────────────────────────────────────────────────────────────────────

/// Return all supported MCP clients with their current install/available status.
#[tauri::command]
pub fn list_mcp_clients() -> Vec<MpcClientStatus> {
    let roots = Roots::current();
    let roots = roots
        .inspect_err(|e| {
            eprintln!("[linxiv] list_mcp_clients: {e}, marking all clients unavailable")
        })
        .ok();
    let clients = MCP_CLIENTS.iter().map(|c| {
        let state = roots.as_ref().map(|r| c.registration(r));
        let (installed, stale, config_error) = state.unwrap_or_default();
        let markers = roots.as_ref().map(|r| r.paths(&c.markers));
        MpcClientStatus {
            id: c.id,
            name: c.name,
            installed,
            available: markers.unwrap_or_default().iter().any(|p| p.exists()),
            stale,
            config_error,
        }
    });
    clients.collect()
}

/// Register linxiv's MCP server in a client's config; only the `"linxiv"` key
/// is added or overwritten. Dev builds refuse unless LINXIV_DEV_INSTALL=1.
#[tauri::command]
pub fn install_mcp(app: AppHandle, client_id: String) -> Result<(), String> {
    dev_install_guard(std::env::var("LINXIV_DEV_INSTALL").ok().as_deref())?;

    let binary = resolve_install_sidecar(&app, "linxiv-mcp")?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;

    let (client, config_path) = mcp_target(&client_id)?;
    let mut config = read_mcp_config(&config_path)?;

    let key = client.servers;
    let servers = config
        .as_object_mut()
        .ok_or("Config root is not a JSON object")?
        .entry(key)
        .or_insert_with(|| serde_json::json!({}));

    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| format!("{key} is not a JSON object"))?;

    let entry = McpEntry {
        command: binary.to_string_lossy().into(),
        args: [],
        env: [("LINXIV_DATA_DIR", data_dir.to_string_lossy().into())].into(),
        // VS Code's mcp.json requires an explicit transport type per entry.
        r#type: client.entry_type,
    };
    let entry = serde_json::to_value(entry).map_err(|e| e.to_string())?;
    servers_obj.insert(MCP_SERVER.to_string(), entry);

    write_mcp_config(&config_path, &config)
}

/// Dev builds would persist the repo-local staged sidecar path — dead once the
/// checkout moves — so refuse unless override is "1". Release passes through.
fn dev_install_guard(override_value: Option<&str>) -> Result<(), String> {
    #[cfg(debug_assertions)]
    if override_value != Some("1") {
        return Err(
            "This is a dev build: installing would register the repo-local dev \
             binary path. Set LINXIV_DEV_INSTALL=1 to override, or use an \
             installed release build."
                .to_string(),
        );
    }
    Ok(())
}

/// Remove the `"linxiv"` entry from a client's server map; silent no-op when
/// the file or key is missing.
#[tauri::command]
pub fn uninstall_mcp(client_id: String) -> Result<(), String> {
    let (client, config_path) = mcp_target(&client_id)?;

    if !config_path.exists() {
        return Ok(());
    }

    let mut config = read_mcp_config(&config_path)?;

    if let Some(servers) = config
        .as_object_mut()
        .and_then(|o| o.get_mut(client.servers))
        .and_then(|s| s.as_object_mut())
    {
        servers.remove(MCP_SERVER);
    }

    write_mcp_config(&config_path, &config)
}

/// Check whether the `"linxiv"` MCP entry exists in a client's config file.
#[tauri::command]
pub fn is_mcp_installed(client_id: String) -> bool {
    mcp_target(&client_id).is_ok_and(|(client, p)| registration_state(&p, client.servers).0)
}

// ─────────────────────────────────────────────────────────────────────────────
// Windows PATH registry helpers (compiled only on Windows)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
fn decode_utf16le(bytes: &[u8]) -> String {
    let utf16: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    String::from_utf16_lossy(&utf16)
        .trim_end_matches('\0')
        .to_string()
}

#[cfg(target_os = "windows")]
fn windows_path_add(dir: &str) -> Result<(), String> {
    use winreg::enums::{RegType, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::types::ToRegValue;
    use winreg::{RegKey, RegValue};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let env = hkcu
        .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
        .map_err(|e| e.to_string())?;

    // Preserve existing registry type, defaulting to REG_EXPAND_SZ for new keys.
    let (current_path, vtype) = match env.get_raw_value("Path") {
        Ok(raw) => (decode_utf16le(&raw.bytes), raw.vtype),
        Err(_) => (String::new(), RegType::REG_EXPAND_SZ),
    };

    // Only append if the directory is not already on PATH.
    let entries: Vec<&str> = current_path.split(';').collect();
    if entries.iter().any(|e| e.eq_ignore_ascii_case(dir)) {
        return Ok(());
    }

    let new_path = if current_path.is_empty() {
        dir.to_string()
    } else {
        format!("{};{}", current_path, dir)
    };

    // Running apps won't see this until restart; notifying them would need a
    // WM_SETTINGCHANGE broadcast via Win32.
    env.set_raw_value(
        "Path",
        &RegValue {
            vtype,
            bytes: new_path.to_reg_value().bytes,
        },
    )
    .map_err(|e| e.to_string())
}

#[cfg(target_os = "windows")]
fn windows_path_remove(dir: &str) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::types::ToRegValue;
    use winreg::{RegKey, RegValue};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let env = hkcu
        .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
        .map_err(|e| e.to_string())?;

    // Preserve existing registry type.
    let (current_path, vtype) = match env.get_raw_value("Path") {
        Ok(raw) => (decode_utf16le(&raw.bytes), raw.vtype),
        Err(_) => return Ok(()),
    };

    let new_path: Vec<&str> = current_path
        .split(';')
        .filter(|e| !e.eq_ignore_ascii_case(dir))
        .collect();

    env.set_raw_value(
        "Path",
        &RegValue {
            vtype,
            bytes: new_path.join(";").to_reg_value().bytes,
        },
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(os: Os) -> Roots {
        Roots {
            os,
            home: PathBuf::from("/home/u"),
            appdata: Some(PathBuf::from("/appdata")),
            local_appdata: Some(PathBuf::from("/localappdata")),
        }
    }

    #[test]
    fn config_paths_per_platform() {
        let cases: &[(&str, Os, &str)] = &[
            (
                "claude",
                Os::Linux,
                "/home/u/.config/Claude/claude_desktop_config.json",
            ),
            (
                "claude",
                Os::Mac,
                "/home/u/Library/Application Support/Claude/claude_desktop_config.json",
            ),
            (
                "claude",
                Os::Windows,
                "/appdata/Claude/claude_desktop_config.json",
            ),
            ("claude-code", Os::Linux, "/home/u/.claude.json"),
            ("claude-code", Os::Mac, "/home/u/.claude.json"),
            ("claude-code", Os::Windows, "/home/u/.claude.json"),
            ("cursor", Os::Linux, "/home/u/.cursor/mcp.json"),
            ("cursor", Os::Mac, "/home/u/.cursor/mcp.json"),
            ("cursor", Os::Windows, "/home/u/.cursor/mcp.json"),
            (
                "antigravity",
                Os::Linux,
                "/home/u/.gemini/config/mcp_config.json",
            ),
            (
                "antigravity",
                Os::Mac,
                "/home/u/.gemini/config/mcp_config.json",
            ),
            (
                "antigravity",
                Os::Windows,
                "/home/u/.gemini/config/mcp_config.json",
            ),
            (
                "windsurf",
                Os::Linux,
                "/home/u/.codeium/windsurf/mcp_config.json",
            ),
            (
                "windsurf",
                Os::Mac,
                "/home/u/.codeium/windsurf/mcp_config.json",
            ),
            (
                "windsurf",
                Os::Windows,
                "/home/u/.codeium/windsurf/mcp_config.json",
            ),
            ("vscode", Os::Linux, "/home/u/.config/Code/User/mcp.json"),
            (
                "vscode",
                Os::Mac,
                "/home/u/Library/Application Support/Code/User/mcp.json",
            ),
            ("vscode", Os::Windows, "/appdata/Code/User/mcp.json"),
        ];
        for (id, os, want) in cases {
            let got = McpClient::find(id).unwrap().config(&roots(*os)).unwrap();
            assert_eq!(got, PathBuf::from(want), "client={id} os={os:?}");
        }
    }

    #[test]
    fn windows_appdata_required_only_where_used() {
        let bare = Roots {
            os: Os::Windows,
            home: PathBuf::from("/home/u"),
            appdata: None,
            local_appdata: None,
        };
        assert!(McpClient::find("claude").unwrap().config(&bare).is_err());
        assert!(McpClient::find("vscode").unwrap().config(&bare).is_err());
        assert!(McpClient::find("cursor").unwrap().config(&bare).is_ok());
        // Missing LOCALAPPDATA yields no markers, not a panic.
        assert!(bare
            .paths(&McpClient::find("cursor").unwrap().markers)
            .is_empty());
    }

    #[test]
    fn unknown_client_rejected() {
        assert!(McpClient::find("nope").is_err());
    }

    #[test]
    fn vscode_uses_servers_key() {
        assert_eq!(McpClient::find("vscode").unwrap().servers, "servers");
        assert_eq!(McpClient::find("cursor").unwrap().servers, "mcpServers");
        assert_eq!(McpClient::find("claude").unwrap().servers, "mcpServers");
    }

    #[test]
    fn every_client_has_markers_on_every_os() {
        for c in MCP_CLIENTS {
            for os in [Os::Linux, Os::Mac, Os::Windows] {
                assert!(
                    !roots(os).paths(&c.markers).is_empty(),
                    "client={} os={os:?}",
                    c.id
                );
            }
        }
    }

    #[test]
    fn registration_state_detects_missing_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("mcp.json");

        // No config file at all.
        assert_eq!(
            registration_state(&cfg, "mcpServers"),
            (false, false, false)
        );

        // Registered against a live binary (this test executable).
        let me = std::env::current_exe().unwrap();
        let write = |v: serde_json::Value| std::fs::write(&cfg, v.to_string()).unwrap();
        write(serde_json::json!({
            "mcpServers": { "linxiv": { "command": me.to_string_lossy(), "args": [] } }
        }));
        assert_eq!(registration_state(&cfg, "mcpServers"), (true, false, false));

        // Registered against a since-deleted binary (old sidecar path shape).
        let gone = dir
            .path()
            .join("binaries")
            .join("linxiv-mcp-x86_64-unknown-linux-gnu");
        write(serde_json::json!({
            "mcpServers": { "linxiv": { "command": gone.to_string_lossy() } }
        }));
        assert_eq!(registration_state(&cfg, "mcpServers"), (true, true, false));

        // Bare command name resolves via PATH; not checkable, assumed live.
        write(serde_json::json!({
            "mcpServers": { "linxiv": { "command": "linxiv-mcp" } }
        }));
        assert_eq!(registration_state(&cfg, "mcpServers"), (true, false, false));

        // Entry with no command cannot run.
        write(serde_json::json!({ "mcpServers": { "linxiv": { "args": [] } } }));
        assert_eq!(registration_state(&cfg, "mcpServers"), (true, true, false));

        // VS Code shape lives under "servers", invisible under "mcpServers".
        write(serde_json::json!({
            "servers": { "linxiv": { "type": "stdio", "command": gone.to_string_lossy() } }
        }));
        assert_eq!(registration_state(&cfg, "servers"), (true, true, false));
        assert_eq!(
            registration_state(&cfg, "mcpServers"),
            (false, false, false)
        );
    }

    #[test]
    fn antigravity_target_path_prefers_existing_registration_then_existing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut roots = roots(Os::Linux);
        roots.home = dir.path().to_path_buf();
        let antigravity = McpClient::find("antigravity").unwrap();
        let paths = roots.paths(&antigravity.configs);
        let (new_path, legacy_path) = (&paths[0], &paths[1]);

        // Neither path's dir exists yet: default to the new canonical path.
        assert_eq!(antigravity.config(&roots).unwrap(), *new_path);

        // Only the legacy dir exists: install must target the path it reads.
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        assert_eq!(antigravity.config(&roots).unwrap(), *legacy_path);

        // Both dirs exist, only legacy registered: keep targeting the entry.
        std::fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        std::fs::write(
            legacy_path,
            serde_json::json!({ "mcpServers": { "linxiv": { "command": "linxiv-mcp" } } })
                .to_string(),
        )
        .unwrap();
        assert_eq!(antigravity.config(&roots).unwrap(), *legacy_path);

        // Both registered: new path wins (checked first, matches list_mcp_clients).
        std::fs::write(
            new_path,
            serde_json::json!({ "mcpServers": { "linxiv": { "command": "linxiv-mcp" } } })
                .to_string(),
        )
        .unwrap();
        assert_eq!(antigravity.config(&roots).unwrap(), *new_path);
    }

    #[test]
    fn registration_state_reports_config_error_not_plain_missing() {
        // A hand-edited-to-invalid config must not read identically to "never
        // installed" — that hides a problem the user needs to go fix.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("mcp.json");
        std::fs::write(&cfg, "{ not valid json").unwrap();
        assert_eq!(registration_state(&cfg, "mcpServers"), (false, false, true));
    }

    #[test]
    fn dev_install_guard_rejects_unset_override() {
        #[cfg(debug_assertions)]
        {
            assert!(dev_install_guard(None).is_err());
        }
        #[cfg(not(debug_assertions))]
        {
            // Release builds pass through.
            assert!(dev_install_guard(None).is_ok());
        }
    }

    #[test]
    fn dev_install_guard_rejects_falsy_value() {
        #[cfg(debug_assertions)]
        {
            assert!(dev_install_guard(Some("0")).is_err());
        }
    }

    #[test]
    fn asset_url_allowlist() {
        let cases: &[(&str, bool)] = &[
            (
                "https://github.com/linxiv-dev/linXiv/releases/download/v1/x.deb",
                true,
            ),
            ("https://objects.githubusercontent.com/abc", true),
            ("https://release-assets.githubusercontent.com/abc", true),
            ("http://github.com/x.deb", false), // not https
            ("https://evil.com/x.deb", false),  // not allowlisted
            ("https://github.com:x@evil.com/x.deb", false), // userinfo host-confusion
            ("https://github.com@evil.com/x.deb", false), // userinfo, no port
            ("not a url", false),
        ];
        for (url, expected) in cases {
            assert_eq!(is_allowed_asset_url(url), *expected, "url: {url}");
        }
    }

    #[test]
    fn digest_verification() {
        let bytes = b"hello world";
        // Round-trip our own hasher; a hand-typed hex could just be wrong.
        use sha2::{Digest, Sha256};
        let matching = format!("sha256:{:x}", Sha256::digest(bytes));
        assert!(verify_digest(bytes, &matching).is_ok());

        let wrong = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        assert!(verify_digest(bytes, wrong).is_err());
        assert!(verify_digest(bytes, "md5:abc").is_err());
    }

    fn packager(kind: &str) -> &'static Packager {
        PACKAGERS.iter().find(|p| p.kind == kind).unwrap()
    }

    #[test]
    fn arch_token_mapping() {
        let cases: &[(&str, &str, &str)] = &[
            ("x86_64", "deb", "amd64"),
            ("x86_64", "rpm", "x86_64"),
            ("aarch64", "deb", "arm64"),
            ("aarch64", "rpm", "aarch64"),
            ("x86_64", "pacman", "x86_64"),
        ];
        for (rust_arch, kind, expected) in cases {
            assert_eq!(packager(kind).arch(rust_arch), *expected);
        }
    }

    #[test]
    fn native_package_asset_matching() {
        assert!(packager("pacman").is_asset("linxiv-0.4.1-1-x86_64.pkg.tar.zst", "x86_64"));
        assert!(!packager("pacman").is_asset("linxiv-0.4.1-1-aarch64.pkg.tar.zst", "x86_64"));
        assert!(packager("deb").is_asset("linXiv_0.4.1_amd64.deb", "amd64"));
        assert!(packager("rpm").is_asset("linXiv-0.4.1-1.x86_64.rpm", "x86_64"));
    }
}
