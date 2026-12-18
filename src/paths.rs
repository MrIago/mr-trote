// Where Mr. Trote keeps things: everything lives beside the program (on the pendrive), never in the computer.
// Layout: <base>/dados/{sessao,videos,gravacoes} · <base>/ferramentas/<os>/{ffmpeg,yt-dlp}
// Tools are taken from the pendrive first, then from the system PATH (handy while developing).

use std::path::{Path, PathBuf};

/// The folder the program runs from. MRTROTE_DIR overrides it (development: cargo puts the binary in target/).
pub fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MRTROTE_DIR") {
        return PathBuf::from(dir);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    let dir = exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    // Inside a macOS app bundle (Mr Trote.app/Contents/MacOS) the pendrive folder is three levels up
    if dir.ends_with("Contents/MacOS") {
        if let Some(outside) = dir.parent().and_then(Path::parent).and_then(Path::parent) {
            return outside.to_path_buf();
        }
    }
    dir
}

fn os_folder() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "mac"
    } else {
        "linux"
    }
}

/// A helper program (ffmpeg, yt-dlp): the copy on the pendrive, or the system's.
pub fn tool(base: &Path, name: &str) -> PathBuf {
    bundled(base, name).unwrap_or_else(|| PathBuf::from(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }))
}

/// The copy on the pendrive only (a full path), when there is one.
pub fn bundled(base: &Path, name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let path = base.join("ferramentas").join(os_folder()).join(file);
    path.exists().then_some(path)
}

/// A command that never opens a console window of its own on Windows.
pub fn command(program: &Path) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command.kill_on_drop(true);
    command
}

/// The same, blocking (used where the writer is a plain thread).
pub fn std_command(program: &Path) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}
