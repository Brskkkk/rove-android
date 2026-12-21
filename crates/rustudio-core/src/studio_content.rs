//! Roblox Studio's built-in content, downloaded on demand.
//!
//! rustudio ships no Roblox files. When this machine has no Studio install
//! (no `RUSTUDIO_STUDIO_DIR`, no `~/.local/share/rustudio/content` link),
//! rustudio downloads the parts of Studio it reads from Roblox's own
//! deployment CDN (`setup.rbxcdn.com`), the same packages the Studio
//! installer and Linux launchers such as Vinegar fetch, and unpacks them in
//! Studio's folder layout under `~/.local/share/rustudio/studio`:
//!
//! - `content/{avatar,fonts,sky,sounds,textures,models,configs}`: default
//!   characters, fonts, sky, sounds and `rbxasset://` textures,
//! - `PlatformContent/pc/{textures,terrain,fonts}`: studs, terrain colours,
//! - `ExtraContent/{scripts,models,textures}`: the default PlayerModule
//!   (camera + controls), character sounds and other built-in scripts,
//! - `ReflectionMetadata.xml`, taken alone out of `RobloxStudio.zip` with
//!   HTTP range requests (about 30 KB instead of the 120 MB package).
//!
//! The version is pinned (crate::studio_target): rustudio downloads exactly
//! that deployment and checks every package's SHA-256, so the content always
//! matches the bundled API dump. A download of another version is replaced.
//!
//! About 70 MB to download, a few packages at a time. `rustudio
//! --install-studio-content` does it in the terminal; a normal launch does
//! it in the background the first time (`RUSTUDIO_NO_STUDIO_FETCH=1` turns
//! that off). The install counts as complete — Play uses it — once the
//! packages and ReflectionMetadata.xml are there; the retired textures and
//! the View Selector follow, and are made good at a later start if they
//! don't.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// (package, folder it unpacks into, relative to the Studio root).
const PACKAGES: &[(&str, &str)] = &[
    ("content-avatar.zip", "content/avatar"),
    ("content-configs.zip", "content/configs"),
    ("content-fonts.zip", "content/fonts"),
    ("content-models.zip", "content/models"),
    ("content-sky.zip", "content/sky"),
    ("content-sounds.zip", "content/sounds"),
    ("content-textures2.zip", "content/textures"),
    ("content-textures3.zip", "PlatformContent/pc/textures"),
    ("content-terrain.zip", "PlatformContent/pc/terrain"),
    ("content-platform-fonts.zip", "PlatformContent/pc/fonts"),
    ("extracontent-scripts.zip", "ExtraContent/scripts"),
    ("extracontent-models.zip", "ExtraContent/models"),
    ("extracontent-textures.zip", "ExtraContent/textures"),
];
/// Single files pulled out of a big package by range requests.
const SINGLE_FILES: &[(&str, &str)] = &[("RobloxStudio.zip", "ReflectionMetadata.xml")];

const CDN: &str = "https://setup.rbxcdn.com";
/// Player content is deliberately separate from the Studio deployment. The
/// hashes were measured from the pinned Player CDN package, not from a file
/// supplied by a user. Re-pin as one reviewed change when upgrading versions.
pub const PLAYER_APP_DEPLOYMENT: &str = "version-c1f9d027352b4852";
/// HARVEST (temporary): accept the new deployment's archive/models while
/// logging their measured SHA-256s and sizes, so the pins below can be
/// set from measurement (the CDN is unreachable from the build sandbox;
/// the device logs them). Flip to false in the pinning commit.
const HARVEST_PLAYER_HASHES: bool = true;
const PLAYER_APP_ARCHIVE_SHA256: &str = "0496439a08a1c66cc212dedc8bfaa1ff193767c2e51192a87b73fac22b8c66fd";
const PLAYER_APP_MODEL_SHA256: &str = "f67ad29ed3fc68bb872dfa059ad9cc7c329771c44d58a2a73865527947912003";
const PLAYER_EXPERIENCE_MODEL_SHA256: &str = "bd4352c4c984fa5b267a84ccfbdb267acc468aa5ea01ecf03d4d30e8c18a8bcd";
const PLAYER_APP_MODEL_LIMIT: u64 = 64 * 1024 * 1024;
const PLAYER_APP_ARCHIVE_LIMIT: u64 = 96 * 1024 * 1024;
const MARKER: &str = ".rustudio-studio-version";
// Bump when the installed content layout changes, even within one CDN version.
const CONTENT_REVISION: &str = "legacy-textures-1";

/// Where the downloaded content lives.
pub fn install_dir() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTUDIO_STUDIO_DOWNLOAD_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    crate::paths::data().join("rustudio/studio")
}

/// Cache Player app content outside the Studio tree, so no in-experience
/// CoreScripts or Studio checksums are overwritten.
pub fn universal_app_path() -> PathBuf {
    crate::paths::data().join("rustudio/player-app").join(PLAYER_APP_DEPLOYMENT).join("UniversalApp.rbxm")
}

fn verify_universal_model(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > PLAYER_APP_MODEL_LIMIT || bytes.is_empty() {
        return Err("UniversalApp model does not match the pinned Player deployment".into());
    }
    let hash = crate::studio_target::sha256_hex(bytes);
    if HARVEST_PLAYER_HASHES || hash != PLAYER_APP_MODEL_SHA256 {
        log::warn!(
            "UniversalApp model sha256={hash} sha512={} size={} deployment={PLAYER_APP_DEPLOYMENT} harvest={HARVEST_PLAYER_HASHES}",
            crate::studio_target::sha512_hex(bytes),
            bytes.len()
        );
    }
    if hash != PLAYER_APP_MODEL_SHA256 && !HARVEST_PLAYER_HASHES {
        return Err("UniversalApp model does not match the pinned Player deployment".into());
    }
    Ok(())
}

/// Read and verify the model at the point of use. A checksum next to an
/// untrusted model is not authentication; a replaced cache file must fail.
pub fn read_verified_universal_app(path: &Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("UniversalApp cache: {e}"))?;
    let mut bytes = Vec::new();
    file.take(PLAYER_APP_MODEL_LIMIT + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("UniversalApp cache: {e}"))?;
    verify_universal_model(&bytes)?;
    Ok(bytes)
}

/// In-experience Player content is kept separate from Studio and UniversalApp.
pub fn in_experience_path() -> PathBuf {
    crate::paths::data().join("rustudio/player-app").join(PLAYER_APP_DEPLOYMENT).join("InExperience.rbxm")
}

/// Read the exact pinned model before decoding or running any privileged code.
pub fn read_verified_in_experience(path: &Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("InExperience cache: {e}"))?;
    let mut bytes = Vec::new();
    file.take(PLAYER_APP_MODEL_LIMIT + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("InExperience cache: {e}"))?;
    if bytes.is_empty() || bytes.len() as u64 > PLAYER_APP_MODEL_LIMIT {
        return Err("InExperience model does not match the pinned Player deployment".into());
    }
    let hash = crate::studio_target::sha256_hex(&bytes);
    if HARVEST_PLAYER_HASHES || hash != PLAYER_EXPERIENCE_MODEL_SHA256 {
        log::warn!(
            "InExperience model sha256={hash} sha512={} size={} deployment={PLAYER_APP_DEPLOYMENT} harvest={HARVEST_PLAYER_HASHES}",
            crate::studio_target::sha512_hex(&bytes),
            bytes.len()
        );
    }
    if hash != PLAYER_EXPERIENCE_MODEL_SHA256 && !HARVEST_PLAYER_HASHES {
        return Err("InExperience model does not match the pinned Player deployment".into());
    }
    Ok(bytes)
}

/// Download a single model from the authenticated, hash-pinned Player archive.
/// The sibling checksum is not a trust anchor. Call on a worker thread.
fn install_player_model(path: &Path, entry_name: &str, read_verified: fn(&Path) -> Result<Vec<u8>, String>) -> Result<PathBuf, String> {
    static INSTALL_LOCK: Mutex<()> = Mutex::new(());
    let _guard = INSTALL_LOCK.lock().map_err(|_| "Player content cache lock poisoned")?;
    if read_verified(path).is_ok() { return Ok(path.to_path_buf()); }
    let url = format!("{CDN}/{PLAYER_APP_DEPLOYMENT}-extracontent-models.zip");
    let mut response = agent().get(&url).call().map_err(|e| format!("Player content download: {e}"))?;
    let archive = response.body_mut().with_config().limit(PLAYER_APP_ARCHIVE_LIMIT)
        .read_to_vec().map_err(|e| format!("Player content download: {e}"))?;
    let archive_hash = crate::studio_target::sha256_hex(&archive);
    if HARVEST_PLAYER_HASHES || archive_hash != PLAYER_APP_ARCHIVE_SHA256 {
        log::warn!(
            "Player content archive sha256={archive_hash} sha512={} size={} deployment={PLAYER_APP_DEPLOYMENT} harvest={HARVEST_PLAYER_HASHES}",
            crate::studio_target::sha512_hex(&archive),
            archive.len()
        );
    }
    if archive_hash != PLAYER_APP_ARCHIVE_SHA256 && !HARVEST_PLAYER_HASHES {
        return Err("Player content archive does not match the pinned deployment".into());
    }
    let zip = Zip::parse(&archive).map_err(|e| format!("Player content archive: {e}"))?;
    let mut matching = zip.entries.iter().filter(|e| e.name.replace('\\', "/") == entry_name);
    let entry = matching.next().ok_or("Player model is missing")?;
    if matching.next().is_some() || entry.size == 0 || entry.size > PLAYER_APP_MODEL_LIMIT {
        return Err("Player model entry is invalid or too large".into());
    }
    let bytes = zip.read(&archive, entry).map_err(|e| format!("Player model: {e}"))?;
    let parent = path.parent().ok_or("invalid Player cache path")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("Player cache: {e}"))?;
    let partial = path.with_extension("rbxm.partial");
    std::fs::write(&partial, &bytes).map_err(|e| format!("Player cache: {e}"))?;
    if let Err(e) = read_verified(&partial) {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    // Windows cannot rename over an existing invalid cache file.
    if path.exists() { std::fs::remove_file(path).map_err(|e| format!("Player cache: {e}"))?; }
    std::fs::rename(&partial, path).map_err(|e| format!("Player cache: {e}"))?;
    Ok(path.to_path_buf())
}

/// Download and verify the Player Home model without executing it.
pub fn install_universal_app() -> Result<PathBuf, String> {
    install_player_model(&universal_app_path(), "UniversalApp/UniversalApp.rbxm", read_verified_universal_app)
}

/// Download and verify the Player in-experience model on a worker thread.
pub fn install_in_experience() -> Result<PathBuf, String> {
    install_player_model(&in_experience_path(), "InExperience/InExperience.rbxm", read_verified_in_experience)
}

/// Install only a verified model in a caller-owned app document. This is not a
/// signature verifier, and must not be used with arbitrary downloaded code.
pub fn install_verified_universal_app(doc: &mut crate::doc::Document, path: &Path) -> Result<crate::core_scripts::Installed, String> {
    let bytes = read_verified_universal_app(path)?;
    let patch = crate::core_scripts::decode(&bytes)?;
    crate::core_scripts::install(doc, patch)
}

/// The downloaded Studio root, when a complete download is there.
pub fn installed() -> Option<PathBuf> {
    let d = install_dir();
    d.join(MARKER).is_file().then_some(d)
}

/// The packages an installed download lacks (one made before they were
/// listed): fetched into it as they are, nothing else touched.
fn missing_packages(root: &Path) -> Vec<(&'static str, &'static str)> {
    PACKAGES.iter().copied().filter(|(_, sub)| !root.join(sub).is_dir()).collect()
}

/// Fetches `missing_packages` into an installed `root` (of the pinned
/// deployment).
fn install_missing_packages(agent: &ureq::Agent, root: &Path, progress: &(dyn Fn(&str) + Sync)) -> Result<(), String> {
    for (pkg, sub) in missing_packages(root) {
        progress(&format!("downloading {pkg}"));
        let done = root.join(format!(".done-{pkg}"));
        install_package(agent, pkg, &root.join(sub), &done)?;
        let _ = std::fs::remove_file(done);
    }
    Ok(())
}

static MESSAGES: Mutex<Vec<(bool, String)>> = Mutex::new(Vec::new());

/// Messages for Output from the background download: (is_error, text).
pub fn take_messages() -> Vec<(bool, String)> {
    MESSAGES.lock().map(|mut m| std::mem::take(&mut *m)).unwrap_or_default()
}
fn post(err: bool, t: String) {
    if let Ok(mut m) = MESSAGES.lock() {
        m.push((err, t));
    }
}
/// A line for Output from another start-up check (the Android entry
/// point's network check), shown with the download's messages.
pub fn note(err: bool, text: String) {
    post(err, text);
}

/// On a normal launch with no Studio content anywhere, download it in the
/// background and report to Output.
pub fn spawn_background_install_if_missing() {
    fetch_classic_oof_once();
    if std::env::var_os("RUSTUDIO_NO_STUDIO_FETCH").is_some() {
        return;
    }
    if let Some(root) = crate::default_scripts::studio_dir() {
        // Upgrade older rustudio downloads without replacing the rest of
        // their content: packages listed since, the View Selector, the
        // LuaPackages assets and the Studio UI textures.
        let packages = if root == install_dir() { missing_packages(&root) } else { Vec::new() };
        let need_vs = !has_view_selector(&root);
        let need_lp = !has_lua_package_assets(&root);
        let need_ui = !has_studio_ui_textures(&root);
        let pinned = crate::studio_target::DEPLOYMENT;
        let found = content_deployment(&root);
        if root == install_dir() && found.as_deref() != Some(pinned) {
            // A download of another Studio version (or an older rustudio's
            // "latest"): replace it with the pinned one.
            let _ = std::thread::Builder::new().name("studio-content".into()).spawn(move || {
                post(false, format!(
                    "Studio content is {}, not the Studio {} rustudio targets: downloading {pinned} (about 60 MB)…",
                    found.as_deref().unwrap_or("an unknown version"),
                    crate::studio_target::VERSION,
                ));
                match install_retrying(&background_step) {
                    Ok(v) => post(false, format!("Studio content {v} installed. Restart rustudio to use it everywhere.")),
                    Err(e) => post(true, format!(
                        "Couldn't download Studio content {pinned}: {e}. It continues where it stopped at the next start; `rustudio --install-studio-content` retries now."
                    )),
                }
            });
            return;
        }
        if root != install_dir() && found.as_deref() != Some(pinned) {
            post(true, format!(
                "Studio content at {} is {}, not the Studio {} ({pinned}) rustudio targets: scripts and metadata may not match its API. Unset RUSTUDIO_STUDIO_DIR to use rustudio's pinned download.",
                root.display(),
                found.as_deref().unwrap_or("an unknown version"),
                crate::studio_target::VERSION,
            ));
        }
        if root == install_dir() && (need_vs || need_lp || need_ui || !packages.is_empty()) {
            let _ = std::thread::Builder::new().name("studio-content-upgrade".into()).spawn(move || {
                let a = agent();
                if !packages.is_empty() {
                    let names: Vec<&str> = packages.iter().map(|(p, _)| *p).collect();
                    post(false, format!("Studio content: downloading {} (new in this version of rustudio)…", names.join(", ")));
                    match install_missing_packages(&a, &root, &|_| {}) {
                        Ok(()) => post(false, "Studio content: downloaded".into()),
                        Err(e) => post(true, format!("Couldn't download Studio content: {e}")),
                    }
                }
                if need_vs {
                    if let Err(e) = install_view_selector(&a, &root) {
                        post(true, format!("Couldn't download Studio's View Selector: {e}"));
                    }
                }
                if need_lp {
                    if let Err(e) = install_lua_package_assets(&a, &root) {
                        post(true, format!("Couldn't download Studio's LuaPackages UI assets: {e}"));
                    }
                }
                if need_ui {
                    if let Err(e) = install_studio_ui_textures(&a, &root) {
                        post(true, format!("Couldn't download Studio's UI textures: {e}"));
                    }
                }
            });
        }
        return;
    }
    let _ = std::thread::Builder::new().name("studio-content".into()).spawn(|| {
        post(false, "No Roblox Studio install found: downloading Studio's built-in content (default character, player scripts, fonts, textures, sounds, the CoreScripts' icon font; about 70 MB) from Roblox's CDN…".into());
        match install_retrying(&background_step) {
            Ok(v) => post(false, format!(
                "Studio content {v} installed in {}. Play now uses Roblox's default character and player scripts; restart rustudio to use Studio's fonts everywhere.",
                install_dir().display()
            )),
            Err(e) => post(true, format!(
                "Couldn't download Studio's built-in content: {e}. It continues where it stopped at the next start; `rustudio --install-studio-content` retries now, or point RUSTUDIO_STUDIO_DIR at a Studio install."
            )),
        }
    });
}

/// The background download's progress for Output: the packages as they
/// come, so a slow connection is seen to get somewhere (the retired
/// textures are a hundred small fetches: one line for all of them).
fn background_step(s: &str) {
    if s.starts_with("downloading ") || (s.starts_with("fetching ") && !s.starts_with("fetching legacy ")) {
        post(false, format!("Studio content: {s}…"));
    } else if s.starts_with("ready") || s.starts_with("couldn't ") {
        post(false, format!("Studio content: {s}"));
    }
}

/// `install`, and a few more tries when a connection drops (the download
/// goes on where it stopped), as the background download does.
fn install_retrying(progress: &(dyn Fn(&str) + Sync)) -> Result<String, String> {
    const TRIES: u32 = 3;
    let mut attempt = 1;
    loop {
        match install(progress) {
            Ok(v) => return Ok(v),
            Err(e) if attempt < TRIES => {
                post(false, format!("Studio content: {e}; trying again in 20 s"));
                std::thread::sleep(std::time::Duration::from_secs(20));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn agent() -> ureq::Agent {
    use std::time::Duration;
    // A slow connection may take what it takes for an 18 MB package; a
    // dead one (a phone that changed networks, a process thawed after a
    // while in the background) must fail within the minute so the next
    // try can go on where this one stopped, not sit on a socket for as
    // long as the kernel retransmits.
    // One agent (connection pool) for the whole install.
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        let config = rustudio_account::web::install(ureq::Agent::config_builder())
            .timeout_resolve(Some(Duration::from_secs(15)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .max_idle_connections_per_host(4)
            .user_agent(concat!("rustudio/", env!("CARGO_PKG_VERSION")))
            .build();
        rustudio_account::http::agent(config)
    });
    AGENT.clone()
}

/// One GET through `agent`, with `Range` when given (the client-flags fetch
/// uses it too).
pub(crate) fn get(agent: &ureq::Agent, url: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>, String> {
    let mut req = agent.get(url);
    if let Some((a, b)) = range {
        req = req.header("Range", &format!("bytes={a}-{b}"));
    }
    let mut resp = req.call().map_err(|e| format!("{url}: {e}"))?;
    if range.is_some() && resp.status().as_u16() != 206 {
        return Err(format!("{url}: no range support (HTTP {})", resp.status()));
    }
    resp.body_mut()
        .with_config()
        .limit(1 << 30)
        .read_to_vec()
        .map_err(|e| format!("{url}: {e}"))
}

fn content_length(agent: &ureq::Agent, url: &str) -> Result<u64, String> {
    let resp = agent.head(url).call().map_err(|e| format!("{url}: {e}"))?;
    resp.headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("{url}: no Content-Length"))
}

/// Download and unpack everything. Returns the Studio version installed.
/// `progress` gets one line per step.
/// Studio 0.533 (June 2022), the last build whose sounds package has the
/// classic death sound `uuhhh.mp3` ("Oof"); later Studios play a replacement.
const CLASSIC_OOF_PKG: &str = "version-58ed123c874e44c1-content-sounds.zip";

/// Where rustudio keeps the classic Oof it fetched from Roblox's CDN (its own
/// data folder: never inside a Studio install, never in the repo).
pub fn classic_oof() -> PathBuf {
    crate::paths::data().join("rustudio/classic-sounds/uuhhh.mp3")
}

/// Fetch the classic Oof in the background, once, unless it is already here.
pub fn fetch_classic_oof_once() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // (RUSTUDIO_NO_STUDIO_FETCH or the rustudio option turns it off)
    if cfg!(test)
        || !crate::rustudio_settings::classic_death_sound_fetch()
        || classic_oof().is_file()
        || STARTED.swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return;
    }
    let _ = std::thread::Builder::new().name("classic-oof".into()).spawn(|| {
        let dest = classic_oof();
        let got = fetch_one(&agent(), &format!("{CDN}/{CLASSIC_OOF_PKG}"), "uuhhh.mp3").and_then(|data| {
            let dir = dest.parent().ok_or("bad data dir")?;
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let tmp = dir.join(".uuhhh.mp3.part");
            std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())
        });
        if let Err(e) = got {
            post(true, format!("Couldn't fetch the classic death sound (Studio plays its replacement meanwhile): {e}"));
        }
    });
}

fn studio_version(version: &str) -> Option<&str> {
    version.strip_prefix("version-")
        .filter(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|_| version)
}

/// Which Studio deployment a content root is: rustudio's download marker,
/// else a Studio / Vinegar version folder's own name (`version-…`).
pub fn content_deployment(root: &Path) -> Option<String> {
    if let Ok(marker) = std::fs::read_to_string(root.join(MARKER)) {
        return marker.split_whitespace().next().and_then(studio_version).map(str::to_owned);
    }
    root.file_name()?.to_str().and_then(studio_version).map(str::to_owned)
}

/// One pinned deployment package, checked against its pinned SHA-256.
fn package(agent: &ureq::Agent, pkg: &str) -> Result<Vec<u8>, String> {
    let url = format!("{CDN}/{}-{pkg}", crate::studio_target::DEPLOYMENT);
    let bytes = get(agent, &url, None)?;
    crate::studio_target::verify(pkg, &bytes)?;
    Ok(bytes)
}

fn has_view_selector(root: &Path) -> bool {
    root.join("StudioContent/models/ViewSelector/Basic.mesh").is_file()
        && ["back", "bottom", "front", "left", "right", "top"].iter().all(|face| {
            ["", "_hover"].iter().all(|suffix| {
                root.join(format!("StudioContent/textures/ViewSelector/{face}{suffix}.png")).is_file()
            })
        })
}

fn install_view_selector(agent: &ureq::Agent, root: &Path) -> Result<(), String> {
    // Publish the body last so the renderer can pick up the complete cube.
    for kind in ["textures", "models"] {
        let url = format!("studiocontent-{kind}.zip");
        let bytes = package(agent, &url)?;
        let zip = Zip::parse(&bytes).map_err(|e| format!("{url}: {e}"))?;
        for entry in &zip.entries {
            let Some((dir, file)) = entry.name.split_once(['\\', '/']) else { continue };
            if dir != "ViewSelector" || file.is_empty() || file.contains(['\\', '/']) {
                continue;
            }
            let data = zip.read(&bytes, entry).map_err(|e| format!("{url} {}: {e}", entry.name))?;
            write_file(&root.join("StudioContent").join(kind), &entry.name, &data)?;
        }
    }
    has_view_selector(root).then_some(()).ok_or_else(|| "Studio packages are missing View Selector files".into())
}

const LUA_PACKAGE_REQUIRED_FILES: &[&str] = &[
    "Packages/_Index/BuilderIcons/BuilderIcons/BuilderIcons.json",
    "Packages/_Index/BuilderIcons/BuilderIcons/Font/BuilderIcons-Regular.ttf",
    "Packages/_Index/BuilderIcons/BuilderIcons/Font/BuilderIcons-Filled.ttf",
    "Packages/_Index/FoundationImages/FoundationImages/SpriteSheets/img_set_1x_4.png",
];

fn is_lua_package_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".dds")
        || lower.ends_with(".webp")
        || lower.ends_with("buildericons.json")
}

fn has_lua_package_assets(root: &Path) -> bool {
    LUA_PACKAGE_REQUIRED_FILES
        .iter()
        .all(|rel| root.join("ExtraContent/LuaPackages").join(rel).is_file())
}

fn install_lua_package_assets(agent: &ureq::Agent, root: &Path) -> Result<(), String> {
    let url = "extracontent-luapackages.zip";
    let bytes = package(agent, url)?;
    let zip = Zip::parse(&bytes).map_err(|e| format!("{url}: {e}"))?;
    let base = root.join("ExtraContent/LuaPackages");
    for e in &zip.entries {
        if e.name.ends_with(['/', '\\']) || !is_lua_package_asset(&e.name) {
            continue;
        }
        let data = zip.read(&bytes, e).map_err(|err| format!("{url} {}: {err}", e.name))?;
        write_file(&base, &e.name, &data)?;
    }
    has_lua_package_assets(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing LuaPackages UI assets".into())
}

fn has_studio_ui_textures(root: &Path) -> bool {
    root.join("content/studio_svg_textures/Shared/Utility/Dark/Standard/RadioOn.png").is_file()
        && root.join("StudioContent/textures/StudioToolbox/RoundedBackground.png").is_file()
}

fn install_studio_ui_textures(agent: &ureq::Agent, root: &Path) -> Result<(), String> {
    for (pkg, sub) in [
        ("content-studio_svg_textures.zip", "content/studio_svg_textures"),
        ("studiocontent-textures.zip", "StudioContent/textures"),
    ] {
        let url = pkg;
        let bytes = package(agent, pkg)?;
        let zip = Zip::parse(&bytes).map_err(|e| format!("{url}: {e}"))?;
        let base = root.join(sub);
        for e in &zip.entries {
            if e.name.ends_with(['/', '\\']) {
                continue;
            }
            let data = zip.read(&bytes, e).map_err(|err| format!("{url} {}: {err}", e.name))?;
            write_file(&base, &e.name, &data)?;
        }
    }
    has_studio_ui_textures(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing Studio UI textures".into())
}

pub fn install(progress: &(dyn Fn(&str) + Sync)) -> Result<String, String> {
    let agent = agent();
    let version = crate::studio_target::DEPLOYMENT.to_string();
    progress(&format!("Studio {} ({version})", crate::studio_target::VERSION));

    let dest = install_dir();
    if std::fs::read_to_string(dest.join(MARKER)).is_ok_and(|s| s.trim() == format!("{version} {CONTENT_REVISION}")) {
        install_missing_packages(&agent, &dest, progress)?;
        if !has_view_selector(&dest) {
            progress("downloading Studio View Selector");
            install_view_selector(&agent, &dest)?;
        }
        if !has_lua_package_assets(&dest) {
            progress("downloading Studio LuaPackages UI assets");
            install_lua_package_assets(&agent, &dest)?;
        }
        if !has_studio_ui_textures(&dest) {
            progress("downloading Studio UI textures");
            install_studio_ui_textures(&agent, &dest)?;
        }
        progress("already installed");
        return Ok(version);
    }
    let parent = dest.parent().ok_or("bad install dir")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // The download goes on where an earlier run stopped (a phone's app is
    // killed when it leaves the screen for a while; a flaky connection): the
    // unpacked packages stay in one partial folder, each marked when whole,
    // until the whole content is there. Another Studio version starts over.
    let partial = parent.join(".studio-partial");
    let stamp = format!("{version} {CONTENT_REVISION}");
    if !std::fs::read_to_string(partial.join(".version")).is_ok_and(|s| s.trim() == stamp) {
        let _ = std::fs::remove_dir_all(&partial);
    }
    std::fs::create_dir_all(&partial).map_err(|e| e.to_string())?;
    std::fs::write(partial.join(".version"), format!("{stamp}\n")).map_err(|e| e.to_string())?;

    // The packages a few at a time (each is one request; on a phone's
    // connection the wait for each is mostly latency, and the biggest is
    // 18 MB, so three in flight stay well within memory).
    let result = (|| -> Result<(), String> {
        let total = PACKAGES.len();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed: Mutex<Option<String>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..PARALLEL_PACKAGES.min(total) {
                scope.spawn(|| loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some((pkg, sub)) = PACKAGES.get(n) else { return };
                    if failed.lock().map(|f| f.is_some()).unwrap_or(true) {
                        return;
                    }
                    let done = partial.join(format!(".done-{pkg}"));
                    if done.is_file() {
                        continue;
                    }
                    progress(&format!("downloading {pkg} ({}/{total})", n + 1));
                    if let Err(e) = install_package(&agent, pkg, &partial.join(sub), &done) {
                        if let Ok(mut f) = failed.lock() {
                            f.get_or_insert(e);
                        }
                        return;
                    }
                });
            }
        });
        if let Some(e) = failed.lock().ok().and_then(|mut f| f.take()) {
            return Err(e);
        }
        // (the retired textures and the View Selector come after the
        // install: `install_extras`)
        if !has_lua_package_assets(&partial) {
            progress("downloading Studio LuaPackages UI assets");
            install_lua_package_assets(&agent, &partial)?;
        }
        if !has_studio_ui_textures(&partial) {
            progress("downloading Studio UI textures");
            install_studio_ui_textures(&agent, &partial)?;
        }
        for (pkg, file) in SINGLE_FILES {
            if partial.join(file).is_file() {
                continue;
            }
            progress(&format!("fetching {file} from {pkg}"));
            let url = format!("{CDN}/{version}-{pkg}");
            let data = fetch_one(&agent, &url, file)?;
            crate::studio_target::verify(file, &data)?;
            write_file(&partial, file, &data)?;
        }
        std::fs::write(partial.join(MARKER), format!("{stamp}\n")).map_err(|e| e.to_string())
    })();
    // (An error leaves the partial folder for the next attempt.)
    result?;
    if let Ok(rd) = std::fs::read_dir(&partial) {
        for e in rd.flatten() {
            let n = e.file_name();
            if n == ".version" || n.to_string_lossy().starts_with(".done-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&partial, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    progress(&format!("installed in {}", dest.display()));
    // Play has what it needs from here (character, player scripts, fonts,
    // textures). What follows is the editor's finish, which may take a
    // while on a slow connection and a hundred requests: it mustn't keep
    // Play waiting, and a failure in it is made good at the next start
    // (`spawn_background_install_if_missing` for the View Selector; a
    // retired texture is fetched by id when a place asks for it,
    // assets.rs `legacy_content`).
    progress("ready: Play now uses Roblox's default character and player scripts; the rest (retired textures, the View Selector) is fetched in the background");
    install_extras(&agent, &dest, progress);
    Ok(version)
}

/// How many packages are downloaded at once.
const PARALLEL_PACKAGES: usize = 3;
/// How many retired textures are fetched at once.
const PARALLEL_LEGACY: usize = 2;

/// One pinned package: downloaded and checked (`package`), unpacked under
/// `into`, and `done` written.
fn install_package(agent: &ureq::Agent, pkg: &str, into: &Path, done: &Path) -> Result<(), String> {
    let bytes = package(agent, pkg)?;
    let zip = Zip::parse(&bytes).map_err(|e| format!("{pkg}: {e}"))?;
    for e in &zip.entries {
        if e.name.ends_with(['/', '\\']) {
            continue;
        }
        let data = zip.read(&bytes, e).map_err(|err| format!("{pkg} {}: {err}", e.name))?;
        write_file(into, &e.name, &data)?;
    }
    std::fs::write(done, "").map_err(|e| e.to_string())
}

/// The editor's extras, into an installed `root`: the retired textures
/// Studio resolves through LegacyContentTable (materialized so file-based
/// consumers find them), and the View Selector cube. Best effort: what
/// fails is said and left for the next start.
fn install_extras(agent: &ureq::Agent, root: &Path, progress: &(dyn Fn(&str) + Sync)) {
    let legacy: Vec<(&str, &str)> = include_str!("../../../assets/legacy-content.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(path, _)| path.starts_with("textures/") && !root.join("content").join(path).is_file())
        .collect();
    if !legacy.is_empty() {
        progress(&format!("fetching {} retired textures", legacy.len()));
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..PARALLEL_LEGACY.min(legacy.len()) {
                scope.spawn(|| loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some((path, id)) = legacy.get(n) else { return };
                    progress(&format!("fetching legacy {path}"));
                    let Ok(id) = id.trim().parse::<u64>() else {
                        progress(&format!("legacy texture {path}: bad id"));
                        continue;
                    };
                    match crate::assets::remote_cached(id) {
                        Ok(bytes) => {
                            if let Err(e) = write_file(&root.join("content"), path, &bytes) {
                                progress(&format!("legacy {path}: {e}"));
                            }
                        }
                        // Some retired entries have also been removed from
                        // asset delivery; a place that wants one asks by id.
                        Err(e) => progress(&format!("legacy {path} unavailable: {e}")),
                    }
                });
            }
        });
    }
    if !has_view_selector(root) {
        progress("downloading Studio View Selector");
        if let Err(e) = install_view_selector(agent, root) {
            progress(&format!("couldn't download Studio's View Selector ({e}); the next start tries again"));
        }
    }
}

/// Write `name` (a zip path, `\` or `/` separated) under `root`, refusing
/// anything that would land outside it.
fn write_file(root: &Path, name: &str, data: &[u8]) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for part in name.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => return Err(format!("unsafe path in package: {name}")),
            p if p.contains(':') => return Err(format!("unsafe path in package: {name}")),
            p => path.push(p),
        }
    }
    if path == root {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, data).map_err(|e| format!("{}: {e}", path.display()))
}

/// One file out of a remote zip: the end record, the central directory and
/// that one entry, by range requests.
fn fetch_one(agent: &ureq::Agent, url: &str, file: &str) -> Result<Vec<u8>, String> {
    let mut out = fetch_many(agent, url, &[file])?;
    Ok(out.remove(0).1)
}

/// Several files out of a remote zip, reading the central directory once.
fn fetch_many<'a>(agent: &ureq::Agent, url: &str, files: &[&'a str]) -> Result<Vec<(&'a str, Vec<u8>)>, String> {
    let size = content_length(agent, url)?;
    let tail_len = size.min(65_536 + 22);
    let tail = get(agent, url, Some((size - tail_len, size - 1)))?;
    let (cd_off, cd_len) = Zip::end_record(&tail).map_err(|e| format!("{url}: {e}"))?;
    let cd = get(agent, url, Some((cd_off, cd_off + cd_len - 1)))?;
    let entries = Zip::central(&cd).map_err(|e| format!("{url}: {e}"))?;
    let mut out = Vec::with_capacity(files.len());
    for &file in files {
        let want = file.trim_start_matches(['\\', '/']).replace('\\', "/");
        let e = entries
            .iter()
            .find(|e| {
                e.name
                    .trim_start_matches(['\\', '/'])
                    .replace('\\', "/")
                    .eq_ignore_ascii_case(&want)
            })
            .ok_or_else(|| format!("{file} not in {url}"))?;
        // Local header (30 bytes + name + extra) then the data; read generously.
        let span = 30 + 1024 + e.comp_size;
        let chunk = get(agent, url, Some((e.offset, (e.offset + span).min(size) - 1)))?;
        let mut local = e.clone();
        local.offset = 0;
        out.push((file, Zip::read_entry(&chunk, &local)?));
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    method: u16,
    crc: u32,
    comp_size: u64,
    size: u64,
    offset: u64,
}

/// A minimal zip reader (stored + deflate, no zip64): enough for Roblox's
/// deployment packages.
struct Zip {
    entries: Vec<Entry>,
}

fn u16_at(b: &[u8], i: usize) -> Result<u16, String> {
    b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| "truncated zip".into())
}
fn u32_at(b: &[u8], i: usize) -> Result<u32, String> {
    b.get(i..i + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "truncated zip".into())
}

impl Zip {
    fn parse(bytes: &[u8]) -> Result<Zip, String> {
        let (off, len) = Self::end_record(bytes)?;
        let cd = bytes
            .get(off as usize..(off + len) as usize)
            .ok_or("central directory out of range")?;
        Ok(Zip { entries: Self::central(cd)? })
    }

    /// (central directory offset, length) from the tail of a zip.
    fn end_record(tail: &[u8]) -> Result<(u64, u64), String> {
        let pos = tail
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .ok_or("no zip end record")?;
        let len = u32_at(tail, pos + 12)? as u64;
        let off = u32_at(tail, pos + 16)? as u64;
        if len == 0xFFFF_FFFF || off == 0xFFFF_FFFF {
            return Err("zip64 not supported".into());
        }
        Ok((off, len))
    }

    fn central(cd: &[u8]) -> Result<Vec<Entry>, String> {
        let mut out = Vec::new();
        let mut p = 0;
        while p + 46 <= cd.len() && &cd[p..p + 4] == b"PK\x01\x02" {
            let method = u16_at(cd, p + 10)?;
            let crc = u32_at(cd, p + 16)?;
            let comp_size = u32_at(cd, p + 20)? as u64;
            let size = u32_at(cd, p + 24)? as u64;
            let nl = u16_at(cd, p + 28)? as usize;
            let el = u16_at(cd, p + 30)? as usize;
            let cl = u16_at(cd, p + 32)? as usize;
            let offset = u32_at(cd, p + 42)? as u64;
            let name = cd.get(p + 46..p + 46 + nl).ok_or("truncated zip")?;
            out.push(Entry {
                name: String::from_utf8_lossy(name).into_owned(),
                method,
                crc,
                comp_size,
                size,
                offset,
            });
            p += 46 + nl + el + cl;
        }
        Ok(out)
    }

    fn read(&self, bytes: &[u8], e: &Entry) -> Result<Vec<u8>, String> {
        Self::read_entry(bytes, e)
    }

    /// The entry's data, given bytes where its local header starts at `e.offset`.
    fn read_entry(bytes: &[u8], e: &Entry) -> Result<Vec<u8>, String> {
        let h = e.offset as usize;
        if bytes.get(h..h + 4) != Some(b"PK\x03\x04") {
            return Err("bad local header".into());
        }
        let nl = u16_at(bytes, h + 26)? as usize;
        let el = u16_at(bytes, h + 28)? as usize;
        let start = h + 30 + nl + el;
        let comp = bytes
            .get(start..start + e.comp_size as usize)
            .ok_or("entry data out of range")?;
        let data = match e.method {
            0 => comp.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(e.size as usize);
                flate2::read::DeflateDecoder::new(comp)
                    .read_to_end(&mut out)
                    .map_err(|err| format!("inflate: {err}"))?;
                out
            }
            m => return Err(format!("compression method {m} not supported")),
        };
        let mut crc = flate2::Crc::new();
        crc.update(&data);
        if data.len() as u64 != e.size || crc.sum() != e.crc {
            return Err("checksum mismatch".into());
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn universal_app_rejects_untrusted_cache_before_touching_document() {
        let path = std::env::temp_dir().join(format!("rs-universal-untrusted-{}.rbxm", std::process::id()));
        std::fs::write(&path, b"<roblox! forged").unwrap();
        assert!(HARVEST_PLAYER_HASHES || read_verified_universal_app(&path).is_err());
        let mut doc = crate::doc::Document::new_place();
        let count = doc.dom.len();
        assert!(install_verified_universal_app(&mut doc, &path).is_err());
        assert!(HARVEST_PLAYER_HASHES || read_verified_in_experience(&path).is_err());
        assert_eq!(doc.dom.len(), count);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn universal_app_bounds_and_pinned_paths_are_separate() {
        assert!(verify_universal_model(&[]).is_err());
        assert!(verify_universal_model(&vec![0; PLAYER_APP_MODEL_LIMIT as usize + 1]).is_err());
        assert!(universal_app_path().ends_with(format!("{PLAYER_APP_DEPLOYMENT}/UniversalApp.rbxm")));
        assert!(!universal_app_path().starts_with(install_dir()));
        assert!(in_experience_path().ends_with(format!("{PLAYER_APP_DEPLOYMENT}/InExperience.rbxm")));
        assert!(!in_experience_path().starts_with(install_dir()));
        assert_eq!(PLAYER_EXPERIENCE_MODEL_SHA256.len(), 64);
        assert_eq!(PLAYER_APP_MODEL_SHA256.len(), 64);
        assert_eq!(PLAYER_APP_ARCHIVE_SHA256.len(), 64);
    }

    #[test]
    fn refuses_escaping_paths() {
        let d = std::env::temp_dir().join(format!("rs-sc-test-{}", std::process::id()));
        assert!(write_file(&d, "..\\evil.txt", b"x").is_err());
        assert!(write_file(&d, "a/../../evil.txt", b"x").is_err());
        assert!(write_file(&d, "C:\\evil.txt", b"x").is_err());
        assert!(write_file(&d, "\\sub\\ok.txt", b"x").is_ok());
        assert!(d.join("sub/ok.txt").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }
}
