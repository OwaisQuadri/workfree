use std::{ffi::OsString, fs, io::{self, Write}, path::{Path, PathBuf}};

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Shell {
    Zsh,
    Bash,
    Fish,
}

#[derive(Debug, thiserror::Error)]
pub enum ShellHookErr {
    #[error("SHELL is not set. Name the shell: wf init zsh, wf init bash or wf init fish")]
    ShellUnset,
    #[error("unsupported shell {0}. Name the shell: wf init zsh, wf init bash or wf init fish")]
    UnsupportedShell(String),
    #[error("could not find your home folder")]
    NoHome,
    #[error("could not update {}: {source}. Add this to the end of it by hand:\n{lines}", file.display())]
    Update { file: PathBuf, lines: String, source: io::Error },
}

fn non_empty_var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn bash_login_fallback(bash_profile: &Path) -> &'static str {
    if bash_profile.with_file_name(".bash_login").exists() {
        "[ -f ~/.bash_login ] && . ~/.bash_login\n"
    } else if bash_profile.with_file_name(".profile").exists() {
        "[ -f ~/.profile ] && . ~/.profile\n"
    } else {
        ""
    }
}

impl Shell {
    pub fn from_env() -> Result<Shell, ShellHookErr> {
        let path = non_empty_var("SHELL").ok_or(ShellHookErr::ShellUnset)?;
        match Path::new(&path).file_name().and_then(|name| name.to_str()) {
            Some("zsh") => Ok(Shell::Zsh),
            Some("bash") => Ok(Shell::Bash),
            Some("fish") => Ok(Shell::Fish),
            _ => Err(ShellHookErr::UnsupportedShell(path.to_string_lossy().into_owned())),
        }
    }

    pub fn hook(self) -> &'static str {
        match self {
            Shell::Zsh => include_str!("init.zsh"),
            Shell::Bash => include_str!("init.bash"),
            Shell::Fish => include_str!("init.fish"),
        }
    }

    fn startup_line(self) -> &'static str {
        match self {
            Shell::Zsh => r#"eval "$(wf init zsh)""#,
            Shell::Bash => r#"eval "$(wf init bash)""#,
            Shell::Fish => "wf init fish | source",
        }
    }

    pub fn startup_file(self) -> Result<PathBuf, ShellHookErr> {
        let home = std::env::home_dir().ok_or(ShellHookErr::NoHome)?;
        Ok(match self {
            Shell::Zsh => non_empty_var("ZDOTDIR").map_or(home, PathBuf::from).join(".zshrc"),
            Shell::Bash => home.join(".bash_profile"),
            Shell::Fish => non_empty_var("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("fish/config.fish"),
        })
    }

    pub fn install(self, file: &Path) -> Result<bool, ShellHookErr> {
        let line = self.startup_line();
        let (contents, is_new_file) = match fs::read(file) {
            Ok(contents) => (contents, false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Vec::new(), true),
            Err(e) => return Err(ShellHookErr::Update { file: file.to_path_buf(), lines: line.to_string(), source: e }),
        };
        if String::from_utf8_lossy(&contents).lines().any(|existing| existing.contains("wf init")) {
            return Ok(false)
        }
        let separator = if contents.last().is_some_and(|&last| last != b'\n') { "\n" } else { "" };
        let login_fallback = match self {
            Shell::Bash if is_new_file => bash_login_fallback(file),
            _ => "",
        };
        let lines = format!("{login_fallback}{line}");
        let update_err = |source| ShellHookErr::Update { file: file.to_path_buf(), lines: lines.clone(), source };
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder).map_err(update_err)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut opened| opened.write_all(format!("{separator}{lines}\n").as_bytes()))
            .map_err(update_err)?;
        Ok(true)
    }
}
