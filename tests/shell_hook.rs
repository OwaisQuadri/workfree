use std::{os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::{Command, Output}};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MAIN_ZSH_HOOK: &str = r#"wf() {
  emulate -L zsh
  local is_changing_dir=0 arg out
  if [[ $1 == open || $1 == close ]]; then
    is_changing_dir=1
  elif [[ $1 == new ]]; then
    for arg in "${@:2}"; do
      [[ $arg == -o || $arg == --open ]] && is_changing_dir=1
    done
  fi
  if (( ! is_changing_dir )); then
    command wf "$@"
    return
  fi
  out=$(command wf "$@") || return
  if [[ -n $out && -d $out ]]; then
    builtin cd -- "$out"
  elif [[ -n $out ]]; then
    print -r -- "$out"
  fi
}
"#;

fn temp_root(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("wf-test-shell-hook-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    Ok(root.canonicalize()?)
}

fn wf(root: &Path, shell: &str, vars: &[(&str, &Path)], args: &[&str]) -> Result<Output, std::io::Error> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wf"));
    command.current_dir(root).env("HOME", root).env("SHELL", shell).env("WF_NO_AUTO_CLOSE", "1").env_remove("ZDOTDIR").env_remove("XDG_CONFIG_HOME");
    for (name, value) in vars {
        command.env(name, value);
    }
    command.args(args).output()
}

fn install(root: &Path, shell: &str, vars: &[(&str, &Path)]) -> Result<(Output, String), std::io::Error> {
    let out = wf(root, shell, vars, &["init", "--install"])?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((out, stderr))
}

#[test]
fn init_with_zsh_shell_prints_the_zsh_hook_from_main() -> TestResult {
    let root = temp_root("print-zsh")?;
    let out = wf(&root, "/bin/zsh", &[], &["init"]);
    std::fs::remove_dir_all(&root)?;
    let out = out?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout)?, MAIN_ZSH_HOOK);
    Ok(())
}

#[test]
fn install_adds_the_zsh_line_to_an_empty_zshrc_once() -> TestResult {
    let root = temp_root("zsh-empty")?;
    std::fs::write(root.join(".zshrc"), "")?;
    let first = install(&root, "/bin/zsh", &[]);
    let second = install(&root, "/bin/zsh", &[]);
    let rc = std::fs::read_to_string(root.join(".zshrc"));
    std::fs::remove_dir_all(&root)?;
    let (first, first_stderr) = first?;
    let (second, second_stderr) = second?;
    assert!(first.status.success() && second.status.success());
    assert_eq!(rc?, "eval \"$(wf init zsh)\"\n");
    assert_eq!(first_stderr, "wf: added the shell hook to ~/.zshrc. Open a new terminal to use it.\n");
    assert_eq!(second_stderr, "wf: the shell hook is already in ~/.zshrc\n");
    Ok(())
}

#[test]
fn install_starts_a_new_line_when_zshrc_lacks_a_final_newline() -> TestResult {
    let root = temp_root("zsh-no-newline")?;
    std::fs::write(root.join(".zshrc"), "alias g=git")?;
    let installed = install(&root, "/bin/zsh", &[]);
    let rc = std::fs::read_to_string(root.join(".zshrc"));
    std::fs::remove_dir_all(&root)?;
    assert!(installed?.0.status.success());
    assert_eq!(rc?, "alias g=git\neval \"$(wf init zsh)\"\n");
    Ok(())
}

#[test]
fn install_uses_zdotdir_for_zsh() -> TestResult {
    let root = temp_root("zsh-zdotdir")?;
    let zdotdir = root.join("zdot");
    let installed = install(&root, "/bin/zsh", &[("ZDOTDIR", &zdotdir)]);
    let rc = std::fs::read_to_string(zdotdir.join(".zshrc"));
    let is_home_rc_present = root.join(".zshrc").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(installed?.0.status.success());
    assert_eq!(rc?, "eval \"$(wf init zsh)\"\n");
    assert!(!is_home_rc_present);
    Ok(())
}

#[test]
fn install_leaves_a_zshrc_with_the_old_hook_line_unchanged() -> TestResult {
    let root = temp_root("zsh-old-line")?;
    let old = "export A=1\neval \"$(wf init)\"\n";
    std::fs::write(root.join(".zshrc"), old)?;
    let installed = install(&root, "/bin/zsh", &[]);
    let rc = std::fs::read_to_string(root.join(".zshrc"));
    std::fs::remove_dir_all(&root)?;
    let (out, stderr) = installed?;
    assert!(out.status.success());
    assert_eq!(rc?, old);
    assert_eq!(stderr, "wf: the shell hook is already in ~/.zshrc\n");
    Ok(())
}

#[test]
fn install_adds_the_bash_line_to_bash_profile() -> TestResult {
    let root = temp_root("bash")?;
    let installed = install(&root, "/bin/bash", &[]);
    let profile = std::fs::read_to_string(root.join(".bash_profile"));
    std::fs::remove_dir_all(&root)?;
    let (out, stderr) = installed?;
    assert!(out.status.success());
    assert_eq!(profile?, "eval \"$(wf init bash)\"\n");
    assert_eq!(stderr, "wf: added the shell hook to ~/.bash_profile. Open a new terminal to use it.\n");
    Ok(())
}

#[test]
fn install_creates_the_fish_config_folder() -> TestResult {
    let root = temp_root("fish")?;
    let config = root.join("xdg");
    let installed = install(&root, "/usr/local/bin/fish", &[("XDG_CONFIG_HOME", &config)]);
    let fish_config = std::fs::read_to_string(config.join("fish/config.fish"));
    std::fs::remove_dir_all(&root)?;
    assert!(installed?.0.status.success());
    assert_eq!(fish_config?, "wf init fish | source\n");
    Ok(())
}

#[test]
fn install_with_an_unknown_shell_names_the_supported_shells() -> TestResult {
    let root = temp_root("unknown")?;
    let installed = install(&root, "/bin/tcsh", &[]);
    let entries = std::fs::read_dir(&root)?.count();
    std::fs::remove_dir_all(&root)?;
    let (out, stderr) = installed?;
    assert!(!out.status.success());
    assert!(stderr.contains("/bin/tcsh") && stderr.contains("zsh") && stderr.contains("bash") && stderr.contains("fish"), "{stderr}");
    assert_eq!(entries, 0);
    Ok(())
}

#[test]
fn install_into_an_unwritable_zshrc_names_the_line_to_add() -> TestResult {
    let root = temp_root("zsh-unwritable")?;
    let rc = root.join(".zshrc");
    std::fs::write(&rc, "export A=1\n")?;
    std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o400))?;
    let installed = install(&root, "/bin/zsh", &[]);
    std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o600))?;
    let contents = std::fs::read_to_string(&rc);
    std::fs::remove_dir_all(&root)?;
    let (out, stderr) = installed?;
    assert!(!out.status.success());
    assert!(stderr.contains("eval \"$(wf init zsh)\""), "{stderr}");
    assert_eq!(contents?, "export A=1\n");
    Ok(())
}

fn hook_session(name: &str, shell: &Path, shell_args: &[&str], script: &str) -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root(name)?;
    let bin = root.join("bin");
    let start = root.join("start");
    let target = root.join("target");
    for folder in [&bin, &start, &target] {
        std::fs::create_dir_all(folder)?;
    }
    let stub = bin.join("wf");
    std::fs::write(&stub, format!("#!/bin/sh\ncase \"$1\" in\n    open) printf '%s\\n' '{}' ;;\n    list) printf 'listed\\n' ;;\nesac\n", target.display()))?;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))?;
    let shell_name = shell.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let hook = wf(&root, "/bin/zsh", &[], &["init", shell_name])?;
    let hook_file = root.join("hook");
    std::fs::write(&hook_file, &hook.stdout)?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(shell).current_dir(&start).env("PATH", path).env("WF_HOOK_FILE", &hook_file).args(shell_args).arg(script).output();
    std::fs::remove_dir_all(&root)?;
    let out = out?;
    assert!(hook.status.success());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout)?, format!("listed\n{}\n{}\n", start.display(), target.display()));
    Ok(())
}

#[test]
fn zsh_hook_changes_folder_on_open_and_prints_list() -> TestResult {
    hook_session("run-zsh", Path::new("/bin/zsh"), &["-f", "-c"], r#"source "$WF_HOOK_FILE"; wf list; print -r -- "$PWD"; wf open x; print -r -- "$PWD""#)
}

#[test]
fn bash_hook_changes_folder_on_open_and_prints_list() -> TestResult {
    hook_session("run-bash", Path::new("/bin/bash"), &["--noprofile", "--norc", "-c"], r#"source "$WF_HOOK_FILE"; wf list; printf '%s\n' "$PWD"; wf open x; printf '%s\n' "$PWD""#)
}

#[test]
fn fish_hook_changes_folder_on_open_and_prints_list() -> TestResult {
    let Some(fish) = std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|folder| folder.join("fish")).find(|candidate| candidate.is_file())) else { return Ok(()) };
    hook_session("run-fish", &fish, &["--no-config", "-c"], r#"source $WF_HOOK_FILE; wf list; printf '%s\n' $PWD; wf open x; printf '%s\n' $PWD"#)
}
