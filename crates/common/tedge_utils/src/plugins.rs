//! Platform-specific rules to find the plugins in a plugin directory.
//!
//! On Unix, any file is a candidate plugin and its name is the file name.
//! Whether the file is executable is checked when the plugin is invoked.
//!
//! On Windows, there is no execute bit, so only files with an executable extension
//! (`.exe`, `.bat`, `.cmd`, `.ps1`, `.com`) are plugins.
//! The extension is stripped from the plugin name, so `my-plugin.bat` is named `my-plugin`,
//! keeping the software, log and config types published by a plugin platform-independent.

use std::path::Path;
use std::process::Command;

/// The file extensions of the Windows plugins, in lower case
pub const WINDOWS_PLUGIN_EXTENSIONS: [&str; 5] = ["exe", "bat", "cmd", "ps1", "com"];

/// Returns the name of the plugin implemented by the given file
pub fn plugin_name(path: &Path) -> Option<&str> {
    if cfg!(windows) {
        path.file_stem()?.to_str()
    } else {
        path.file_name()?.to_str()
    }
}

/// Returns true if the given file can be a plugin on this platform
pub fn is_plugin_candidate(path: &Path) -> bool {
    !cfg!(windows) || has_windows_plugin_extension(path)
}

/// Returns true if the file extension is one of [`WINDOWS_PLUGIN_EXTENSIONS`], ignoring case
pub fn has_windows_plugin_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            WINDOWS_PLUGIN_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// The interpreter and its leading arguments needed to run a script on Windows, if any.
///
/// `CreateProcessW` cannot start non-PE executables directly:
/// `.bat` and `.cmd` scripts run with `cmd.exe /c`,
/// `.ps1` scripts with `powershell.exe -NoProfile -ExecutionPolicy Bypass -File`.
/// Returns `None` for any other program, which is started directly.
pub fn windows_interpreter(program: &Path) -> Option<(&'static str, &'static [&'static str])> {
    let ext = program.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd") {
        Some(("cmd.exe", &["/c"]))
    } else if ext.eq_ignore_ascii_case("ps1") {
        Some((
            "powershell.exe",
            &["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"],
        ))
    } else {
        None
    }
}

/// The command running the given program, started by its interpreter if it is a Windows script
pub fn script_command(program: &str) -> Command {
    match windows_interpreter(Path::new(program)).filter(|_| cfg!(windows)) {
        Some((interpreter, interpreter_args)) => {
            let mut command = Command::new(interpreter);
            command.args(interpreter_args).arg(program);
            command
        }
        None => Command::new(program),
    }
}

/// Splits a command line into a program and its arguments, as a POSIX shell would.
///
/// On Windows, backslashes are kept as is, as they are path separators and not escape characters:
/// `C:\scripts\op.cmd "a b"` is split into `C:\scripts\op.cmd` and `a b`.
/// Use quotes to group words containing spaces.
pub fn split_command_line(command_line: &str) -> Result<Vec<String>, shell_words::ParseError> {
    if cfg!(windows) {
        split_windows_command_line(command_line)
    } else {
        shell_words::split(command_line)
    }
}

/// Joins a program and its arguments into a command line that [`split_command_line`] splits back into the same words
pub fn join_command_line(words: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    if cfg!(windows) {
        join_windows_command_line(words)
    } else {
        shell_words::join(words)
    }
}

fn split_windows_command_line(command_line: &str) -> Result<Vec<String>, shell_words::ParseError> {
    let mut escaped = String::with_capacity(command_line.len());
    let mut quote = None;
    for c in command_line.chars() {
        match (c, quote) {
            // `shell_words` already keeps the backslashes that are within single quotes
            ('\\', None | Some('"')) => escaped.push(c),
            ('"' | '\'', None) => quote = Some(c),
            (c, Some(q)) if c == q => quote = None,
            _ => {}
        }
        escaped.push(c);
    }
    shell_words::split(&escaped)
}

fn join_windows_command_line(words: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let words: Vec<String> = words
        .into_iter()
        .map(|word| quote_windows_word(word.as_ref()))
        .collect();
    words.join(" ")
}

/// Quotes a word unless `shell_words` gives no special meaning to any of its characters
fn quote_windows_word(word: &str) -> String {
    let is_plain = |c: char| c.is_alphanumeric() || r"\/:._-=+,@%".contains(c);
    if !word.is_empty() && word.chars().all(is_plain) {
        word.to_string()
    } else {
        // A single quote cannot be escaped with a backslash on Windows, so it is put in double quotes
        format!("'{}'", word.replace('\'', r#"'"'"'"#))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case("plugin.exe", true)]
    #[test_case("plugin.EXE", true)]
    #[test_case("plugin.bat", true)]
    #[test_case("plugin.cmd", true)]
    #[test_case("plugin.ps1", true)]
    #[test_case("plugin.com", true)]
    #[test_case("plugin", false)]
    #[test_case("plugin.sh", false)]
    #[test_case("plugin.toml", false)]
    fn windows_plugin_extensions(file: &str, expected: bool) {
        assert_eq!(has_windows_plugin_extension(Path::new(file)), expected);
    }

    #[test_case("plugin.bat", Some("cmd.exe"))]
    #[test_case("plugin.CMD", Some("cmd.exe"))]
    #[test_case("plugin.ps1", Some("powershell.exe"))]
    #[test_case("plugin.exe", None)]
    #[test_case("plugin", None)]
    fn windows_interpreters(file: &str, interpreter: Option<&str>) {
        assert_eq!(
            windows_interpreter(Path::new(file)).map(|(program, _)| program),
            interpreter
        );
    }

    #[test]
    #[cfg(windows)]
    fn windows_command_lines_keep_backslashes() {
        assert_eq!(
            split_command_line(r#"C:\scripts\op.cmd "a b" c:\tmp"#).unwrap(),
            vec![r"C:\scripts\op.cmd", "a b", r"c:\tmp"]
        );
    }

    #[test_case(r#"C:\scripts\op.cmd "a b""#, &[r"C:\scripts\op.cmd", "a b"])]
    #[test_case(r#""C:\Program Files\op.exe" -v"#, &[r"C:\Program Files\op.exe", "-v"])]
    #[test_case(r"'C:\Program Files\op.exe' -v", &[r"C:\Program Files\op.exe", "-v"])]
    #[test_case(r#""C:\it's here\op.exe""#, &[r"C:\it's here\op.exe"])]
    fn windows_paths_are_kept_when_splitting(command_line: &str, expected: &[&str]) {
        assert_eq!(split_windows_command_line(command_line).unwrap(), expected);
    }

    #[test_case(&[r"C:\flows\collect.ps1", "-n", "3"], r"C:\flows\collect.ps1 -n 3" ; "plain words")]
    #[test_case(&[r"C:\Program Files\op.exe"], r"'C:\Program Files\op.exe'" ; "word with a space")]
    #[test_case(&["it's", r#"say "hi""#, ""], r#"'it'"'"'s' 'say "hi"' ''"# ; "quotes and empty word")]
    fn windows_command_lines_are_split_back_after_a_join(words: &[&str], command_line: &str) {
        assert_eq!(join_windows_command_line(words), command_line);
        assert_eq!(split_windows_command_line(command_line).unwrap(), words);
    }

    #[test]
    #[cfg(unix)]
    fn unix_command_lines_are_split_as_by_a_shell() {
        assert_eq!(
            split_command_line(r#"/bin/op "a b" c\ d"#).unwrap(),
            vec!["/bin/op", "a b", "c d"]
        );
    }

    #[test]
    #[cfg(windows)]
    fn windows_plugin_names_have_no_extension() {
        assert_eq!(plugin_name(Path::new(r"C:\plugins\apt.bat")), Some("apt"));
        assert!(is_plugin_candidate(Path::new("apt.ps1")));
        assert!(!is_plugin_candidate(Path::new("apt")));
    }

    #[test]
    #[cfg(unix)]
    fn unix_plugin_names_are_file_names() {
        assert_eq!(plugin_name(Path::new("/plugins/apt.sh")), Some("apt.sh"));
        assert!(is_plugin_candidate(Path::new("apt")));
    }
}
