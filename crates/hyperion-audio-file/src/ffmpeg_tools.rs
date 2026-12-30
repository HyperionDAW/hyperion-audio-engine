//! Locating FFmpeg.
//!
//! FFmpeg is two separate programs (`ffmpeg` and `ffprobe`); this crate only starts them and never
//! links them. It does not come with this crate. The features that need them
//! look in this order:
//!
//! 1. the folder (or the `ffmpeg` executable) set in Settings (an expert option);
//! 2. the [`FFMPEG_ENV`] environment variable (a folder or the `ffmpeg` executable);
//! 3. next to the program's executable: its own folder, then `ffmpeg/`, then
//!    `runtime/ffmpeg/bin` and `runtime/ffmpeg/<os>-<arch>/bin` (the installed layout);
//! 4. `runtime/ffmpeg/<os>-<arch>/bin` in a folder above the executable (a development tree;
//!    debug builds only, so a release build never starts a program from a folder it was
//!    unpacked under);
//! 5. the folders on `PATH`.
//!
//! `ffprobe` must sit next to the `ffmpeg` that was found. A location from step 1 or 2 that no
//! longer holds both programs is skipped, with a line on standard error, when the program's own
//! copy (steps 3 and 4) is there. Without that copy it is reported and `PATH` is not used in
//! its place. When nothing is found the features that need FFmpeg stay off and show
//! [`MISSING_MESSAGE`].

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Once;

/// Environment variable naming an FFmpeg folder or the `ffmpeg` executable.
pub const FFMPEG_ENV: &str = "HYPERION_FFMPEG";

/// Shown when FFmpeg cannot be found.
pub const MISSING_MESSAGE: &str = "FFmpeg was not found. Install FFmpeg (ffmpeg and ffprobe), or name its folder in the environment variable HYPERION_FFMPEG.";

/// Shown when the folder set in Settings does not hold FFmpeg.
pub const SETTING_INVALID_MESSAGE: &str =
    "The FFmpeg folder chosen in Settings does not contain ffmpeg and ffprobe.";

/// Shown when [`FFMPEG_ENV`] does not point at FFmpeg.
pub const ENV_INVALID_MESSAGE: &str =
    "The HYPERION_FFMPEG environment variable does not point to a folder with ffmpeg and ffprobe.";

/// The development folder holding FFmpeg, below a source tree root.
pub const DEV_FOLDER: &str = "runtime/ffmpeg";

/// How many folders above the executable a development tree is searched.
const DEV_WALK_DEPTH: usize = 8;

/// The two programs the video features run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegTools {
    /// The `ffmpeg` executable.
    pub ffmpeg: PathBuf,
    /// The `ffprobe` executable next to it.
    pub ffprobe: PathBuf,
}

/// Why FFmpeg is not available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsError {
    /// Found nowhere in the search order.
    Missing,
    /// The Settings location does not hold both programs.
    SettingInvalid,
    /// [`FFMPEG_ENV`] is set but does not hold both programs.
    EnvInvalid,
}

impl ToolsError {
    /// The user-facing message.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Missing => MISSING_MESSAGE,
            Self::SettingInvalid => SETTING_INVALID_MESSAGE,
            Self::EnvInvalid => ENV_INVALID_MESSAGE,
        }
    }
}

/// Where to look, apart from the file system itself.
#[derive(Debug, Clone, Copy, Default)]
pub struct Search<'a> {
    /// The Settings location (a folder or the `ffmpeg` executable).
    pub setting: Option<&'a Path>,
    /// The [`FFMPEG_ENV`] value.
    pub env: Option<&'a Path>,
    /// The running program's executable.
    pub executable: Option<&'a Path>,
    /// The `PATH` value.
    pub path_var: Option<&'a OsStr>,
}

fn exe(name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// The `<os>-<arch>` folder name of this build (`win-x64`, `mac-arm64`, `linux-x64`, ...).
#[must_use]
pub fn platform_folder() -> String {
    let os = if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "macos") {
        "mac"
    } else {
        "linux"
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// Both programs in `dir`, if present.
fn in_folder(dir: &Path) -> Option<FfmpegTools> {
    let ffmpeg = dir.join(exe("ffmpeg"));
    let ffprobe = dir.join(exe("ffprobe"));
    (ffmpeg.is_file() && ffprobe.is_file()).then_some(FfmpegTools { ffmpeg, ffprobe })
}

/// A user-chosen location: a folder, or the `ffmpeg` executable inside one.
fn chosen(location: &Path) -> Option<FfmpegTools> {
    let dir = if location.is_file() {
        location.parent().unwrap_or(Path::new(""))
    } else {
        location
    };
    in_folder(dir)
}

/// FFmpeg shipped with HyperION: next to `executable`, else (debug builds only) in a development
/// tree above it.
#[must_use]
pub fn bundled(executable: &Path) -> Option<FfmpegTools> {
    bundled_in(executable, cfg!(debug_assertions))
}

/// [`bundled`]; the folders above the executable are searched only when `development`.
fn bundled_in(executable: &Path, development: bool) -> Option<FfmpegTools> {
    let dir = executable.parent()?;
    let plat = platform_folder();
    let beside = [
        dir.to_path_buf(),
        dir.join("ffmpeg"),
        dir.join(DEV_FOLDER).join("bin"),
        dir.join(DEV_FOLDER).join(&plat).join("bin"),
    ];
    let found = beside.iter().find_map(|d| in_folder(d));
    if found.is_some() || !development {
        return found;
    }
    dir.ancestors()
        .skip(1)
        .take(DEV_WALK_DEPTH)
        .find_map(|d| in_folder(&d.join(DEV_FOLDER).join(&plat).join("bin")))
}

/// Says once per process that a chosen location was skipped for the program's own copy.
#[allow(clippy::print_stderr, reason = "notes go to standard error")]
fn note_ignored(error: ToolsError, location: &Path) {
    static SETTING: Once = Once::new();
    static ENV: Once = Once::new();
    let once = match error {
        ToolsError::EnvInvalid => &ENV,
        _ => &SETTING,
    };
    once.call_once(|| {
        eprintln!(
            "[FFMPEG] {} Using the copy that comes with the program instead of {}",
            error.message(),
            location.display()
        );
    });
}

/// Finds FFmpeg in the documented order. Pure apart from file-existence checks; never starts
/// a process.
///
/// # Errors
/// [`ToolsError::SettingInvalid`] / [`ToolsError::EnvInvalid`] when a location the user chose
/// is unusable and the program's own copy is not there either (`PATH` does not silently replace
/// it), [`ToolsError::Missing`] when nothing is found.
pub fn locate_with(search: Search<'_>) -> Result<FfmpegTools, ToolsError> {
    let mut stale = None;
    let choices = [
        (search.setting, ToolsError::SettingInvalid),
        (search.env, ToolsError::EnvInvalid),
    ];
    for (location, error) in choices {
        let Some(location) = location.filter(|p| !p.as_os_str().is_empty()) else {
            continue;
        };
        if let Some(found) = chosen(location) {
            return Ok(found);
        }
        stale.get_or_insert((error, location));
    }
    if let Some(found) = search.executable.and_then(bundled) {
        if let Some((error, location)) = stale {
            note_ignored(error, location);
        }
        return Ok(found);
    }
    if let Some((error, _)) = stale {
        return Err(error);
    }
    search
        .path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|d| !d.as_os_str().is_empty())
        .find_map(|d| in_folder(&d))
        .ok_or(ToolsError::Missing)
}

/// [`locate_with`] from a Settings location and a `PATH` value only.
///
/// # Errors
/// See [`locate_with`].
pub fn locate(setting: Option<&Path>, path_var: Option<&OsStr>) -> Result<FfmpegTools, ToolsError> {
    locate_with(Search {
        setting,
        path_var,
        ..Search::default()
    })
}

/// [`locate_with`] for this process: its executable, [`FFMPEG_ENV`] and `PATH`.
///
/// # Errors
/// See [`locate_with`].
pub fn locate_installed(setting: Option<&Path>) -> Result<FfmpegTools, ToolsError> {
    let env = std::env::var_os(FFMPEG_ENV).map(PathBuf::from);
    let executable = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    locate_with(Search {
        setting,
        env: env.as_deref(),
        executable: executable.as_deref(),
        path_var: path_var.as_deref(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program planted in a folder above the installation is not started by a release build; a
    /// copy beside the executable, in each layout the packages use, is found by every build.
    #[test]
    fn only_a_development_build_looks_above_the_executable() {
        let root =
            std::env::temp_dir().join(format!("hyperion-ffmpeg-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let put = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(exe("ffmpeg")), b"").unwrap();
            std::fs::write(dir.join(exe("ffprobe")), b"").unwrap();
        };
        let above = root.join(DEV_FOLDER).join(platform_folder()).join("bin");
        put(&above);
        let app = root.join("target/release");
        let program = app.join(exe("hyperion"));
        assert_eq!(bundled_in(&program, false), None);
        assert_eq!(
            bundled_in(&program, true).unwrap().ffmpeg,
            above.join(exe("ffmpeg"))
        );
        assert_eq!(bundled(&program).is_some(), cfg!(debug_assertions));
        // From the last place searched to the first.
        for beside in [
            app.join(DEV_FOLDER).join(platform_folder()).join("bin"),
            app.join(DEV_FOLDER).join("bin"),
            app.join("ffmpeg"),
            app.clone(),
        ] {
            // Without the .exe suffix the program and the folder above it share one name.
            let _ = std::fs::remove_dir_all(beside.join(exe("ffmpeg")));
            put(&beside);
            for development in [false, true] {
                assert_eq!(
                    bundled_in(&program, development).unwrap().ffmpeg,
                    beside.join(exe("ffmpeg"))
                );
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
