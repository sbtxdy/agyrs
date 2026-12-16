//! Bounded Git Bash shortcuts for a literal producer or a single small file.
//! Keep the actual coreutils consumer, its process, and its exit status. On any
//! uncertainty the caller still has the complete command and original stdin.

use super::{
    DEFAULT_PATHEXT, DirectResolveMode, DirectTarget, MAX_DIRECT_COMMAND_BYTES, Runtime, SpawnSpec,
    env_value, has_drive_root_prefix, is_direct_spawn_enabled, is_symlink_or_reparse_point,
    is_windows_reserved_device_path, open_local_exe, parse_simple_command, requires_bash_startup,
    resolve_direct_target, strip_windows_verbatim,
};
use memchr::memmem;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MAX_INPUT: u64 = 64 * 1024;
const MAX_TOOL_IMAGE: u64 = 128 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Literal(Vec<u8>),
    Cat(String),
    NoPipe,
}

#[derive(Debug, PartialEq, Eq)]
struct MicroCommand {
    tool: String,
    args: Vec<String>,
    input: Input,
}

fn literal_printf(args: &[String]) -> Option<Vec<u8>> {
    let (format, values) = args.split_first()?;
    match format.as_str() {
        "%s" => Some(values.concat().into_bytes()),
        r"%s\n" => Some(format!("{}\n", values.join("\n")).into_bytes()),
        text if values.is_empty() && !text.starts_with('-') && !text.contains('%') => {
            let mut bytes = text.bytes();
            let mut output = Vec::with_capacity(text.len());
            while let Some(byte) = bytes.next() {
                output.push(match byte {
                    b'\\' => match bytes.next()? {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        _ => return None,
                    },
                    _ => byte,
                });
            }
            Some(output)
        }
        _ => None,
    }
}

fn producer(source: &str) -> Option<Input> {
    let (name, args, _) = parse_simple_command(source, Runtime::Bash)?;
    match name.as_str() {
        "cat" => match args.as_slice() {
            [name] if local_name(name) => Some(Input::Cat(name.clone())),
            [opt, name] if opt == "--" && local_name(name) => Some(Input::Cat(name.clone())),
            _ => None,
        },
        "echo"
            if !args.first().is_some_and(|arg| arg.starts_with('-'))
                && !args.iter().any(|arg| arg.contains('\\')) =>
        {
            Some(Input::Literal(format!("{}\n", args.join(" ")).into_bytes()))
        }
        "printf" => literal_printf(&args).map(Input::Literal),
        _ => None,
    }
}

fn local_name(name: &str) -> bool {
    let name = name.strip_prefix("./").unwrap_or(name);
    !name.starts_with('-')
        && !is_windows_reserved_device_path(name)
        && !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.contains(" .")
                && part
                    .chars()
                    .all(|c| c.is_alphabetic() || c.is_ascii_digit() || "._- ".contains(c))
        })
}

fn plain_count(options: &[String]) -> bool {
    let count = match options {
        [] => return true,
        [flag, n] if flag == "-n" => n.as_str(),
        [arg] => match arg.strip_prefix("-n").or_else(|| arg.strip_prefix('-')) {
            Some(n) => n,
            None => return false,
        },
        _ => return false,
    };
    !count.is_empty() && count.len() <= 6 && count.bytes().all(|b| b.is_ascii_digit())
}

fn known_guard(guard: &str, file: &str) -> bool {
    if matches!(guard, "true" | ":") {
        return true;
    }
    // open_source must confirm this exact operand is a readable regular file
    // before we take the success branch. A negative or uncertain test stays in Bash.
    let Some((name, args, _)) = parse_simple_command(guard, Runtime::Bash) else {
        return false;
    };
    name == "test" && matches!(args.as_slice(), [op, path] if op == "-f" && path == file)
}

fn parse(command: &str) -> Option<MicroCommand> {
    let command = command.trim_start_matches([' ', '\t']);
    // An operator inside quotes leaves an unclosed quote in one half. A second
    // unquoted operator is rejected by the ordinary literal-only parser.
    let (consumer, input, guard) = if let Some((left, right)) = command.split_once('|') {
        (right, producer(left)?, None)
    } else if let Some((guard, right)) = command.split_once("&&") {
        (
            right,
            Input::NoPipe,
            Some(guard.trim_end_matches([' ', '\t'])),
        )
    } else {
        let right = command.strip_prefix("command")?.strip_prefix([' ', '\t'])?;
        (right, Input::NoPipe, None)
    };
    let (tool, args, _) = parse_simple_command(consumer, Runtime::Bash)?;
    let options = if input == Input::NoPipe {
        let (file, options) = args.split_last()?;
        if !local_name(file) || guard.is_some_and(|guard| !known_guard(guard, file)) {
            return None;
        }
        options
    } else {
        args.as_slice()
    };
    match tool.as_str() {
        "cat" if options.is_empty() && input == Input::NoPipe => {}
        "head" | "tail" if plain_count(options) => {}
        _ => return None,
    }
    Some(MicroCommand { tool, args, input })
}

fn coreutils(bin: &Path, name: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let DirectTarget::NativeExe(path) = resolve_direct_target(
        name,
        env_value(env, "PATH")?,
        env_value(env, "PATHEXT").unwrap_or(DEFAULT_PATHEXT),
        DirectResolveMode::Bash,
    )?
    else {
        return None;
    };
    if !path
        .to_str()?
        .eq_ignore_ascii_case(bin.join(format!("{name}.exe")).to_str()?)
    {
        return None;
    }
    // A shadowing executable or an unfamiliar utility build must keep its own
    // behavior, even when its name happens to match a coreutils program.
    let (file, _) = open_local_exe(&path)?;
    let marker: &[u8] = match name {
        "cat" => b"Concatenate FILE(s) to standard output.",
        "head" => b"Print the first %d lines of each FILE",
        "tail" => b"Print the last %d lines of each FILE",
        _ => return None,
    };
    let mut image = Vec::new();
    file.take(MAX_TOOL_IMAGE + 1).read_to_end(&mut image).ok()?;
    (image.len() <= MAX_TOOL_IMAGE as usize
        && [marker, b"GNU coreutils", b"msys-2.0.dll"]
            .iter()
            .all(|needle| memmem::find(&image, needle).is_some()))
    .then_some(path)
}

fn ordinary_file(meta: &std::fs::Metadata) -> bool {
    // MSYS can interpret system files as emulated symlinks. Avoid fetching
    // offline data for an optimization, even when the path looks ordinary.
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0004;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    meta.is_file()
        && !is_symlink_or_reparse_point(meta)
        && meta.file_attributes() & (FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_OFFLINE) == 0
        && meta.len() <= MAX_INPUT
}

fn open_source(cwd: &Path, name: &str) -> Option<File> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let path = cwd.join(name.strip_prefix("./").unwrap_or(name));
    let raw = path.to_str()?;
    if !has_drive_root_prefix(raw)
        || raw.encode_utf16().count() >= 248
        || !ordinary_file(&std::fs::symlink_metadata(&path).ok()?)
    {
        return None;
    }
    let resolved = strip_windows_verbatim(std::fs::canonicalize(&path).ok()?);
    if !resolved
        .to_str()?
        .eq_ignore_ascii_case(&raw.replace('/', "\\"))
    {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .ok()?;
    ordinary_file(&file.metadata().ok()?).then_some(file)
}

fn cat_bytes(file: File) -> Option<Vec<u8>> {
    let before = file.metadata().ok()?;
    let mut bytes = Vec::with_capacity(before.len().min(MAX_INPUT) as usize);
    (&file).take(MAX_INPUT + 1).read_to_end(&mut bytes).ok()?;
    let after = file.metadata().ok()?;
    (bytes.len() <= MAX_INPUT as usize
        && bytes.len() as u64 == before.len()
        && after.len() == before.len()
        && after.modified().ok()? == before.modified().ok()?)
    .then_some(bytes)
}

fn changes_bash_semantics(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("BASH_FUNC_")
        || matches!(
            key.as_str(),
            "BASH_ENV" | "BASHOPTS" | "SHELLOPTS" | "ENV" | "MSYS" | "CYGWIN" | "POSIXLY_CORRECT"
        )
}

fn literal_encoding_matches(command: &str, env: &[(String, String)]) -> bool {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|key| env_value(env, key).filter(|value| !value.is_empty()));
    match locale {
        Some("C.UTF-8" | "C.UTF8") => true,
        Some("C" | "POSIX") | None => command.is_ascii(),
        _ => false,
    }
}

// Run image and file checks on the launcher's blocking worker, after admission.
pub(in crate::exec) fn prepare_bash_micro(
    bash: &Path,
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
    merge_stderr: bool,
) -> Option<(SpawnSpec, Option<Vec<u8>>)> {
    if !is_direct_spawn_enabled() || command.len() > MAX_DIRECT_COMMAND_BYTES {
        return None;
    }
    let plan = parse(command)?;
    if env_value(env, "MSYS_NO_PATHCONV") != Some("1")
        || requires_bash_startup(env)
        || env.iter().any(|(key, _)| changes_bash_semantics(key))
        || !literal_encoding_matches(command, env)
    {
        return None;
    }
    let bin = bash.parent()?;
    if !bash.file_name()?.eq_ignore_ascii_case("bash.exe")
        || !bin.file_name()?.eq_ignore_ascii_case("bin")
        || !bin.parent()?.file_name()?.eq_ignore_ascii_case("usr")
        || !bin.parent()?.parent()?.join("git-bash.exe").is_file()
    {
        return None;
    }
    // Reject alternate launchers, including a renamed Windows executable.
    let (mut shell, _) = open_local_exe(bash)?;
    const IMPORT_WINDOW: i64 = 64 * 1024;
    shell.seek(SeekFrom::End(-IMPORT_WINDOW)).ok()?;
    let mut imports = Vec::with_capacity(IMPORT_WINDOW as usize);
    shell
        .take(IMPORT_WINDOW as u64)
        .read_to_end(&mut imports)
        .ok()?;
    memmem::find(&imports, b"msys-2.0.dll")?;
    let executable = coreutils(bin, &plan.tool, env)?;
    let input = match plan.input {
        Input::Cat(file) => {
            coreutils(bin, "cat", env)?;
            Some(cat_bytes(open_source(cwd, &file)?)?)
        }
        Input::Literal(bytes) => Some(bytes),
        Input::NoPipe => {
            // A failed open changes argv[0] in the diagnostic. Let Bash report it.
            open_source(cwd, plan.args.last()?)?;
            None
        }
    };
    let spec = SpawnSpec {
        executable,
        args: plan.args,
        cwd: cwd.to_path_buf(),
        env: env.to_vec(),
        has_stdin: input.is_some(),
        merge_stderr,
        use_job: true,
    };
    Some((spec, input))
}

#[cfg(test)]
#[path = "direct_micro_tests.rs"]
mod tests;
