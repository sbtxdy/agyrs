import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { copyFileSync, cpSync, lstatSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

// Work only on copies. Fail on source drift instead of guessing new patch sites.
export function buildProbe(root, temp) {
  const stage = join(temp, 'source')
  mkdirSync(stage)
  for (const file of ['Cargo.toml', 'Cargo.lock']) copyFileSync(join(root, file), join(stage, file))
  cpSync(join(root, 'crates'), join(stage, 'crates'), {
    recursive: true,
    filter(path) {
      return !path.endsWith('/target') && !lstatSync(path).isSymbolicLink()
    },
  })
  function adapt(file, replacements) {
    const path = join(stage, 'crates', file)
    let source = readFileSync(path, 'utf8').replaceAll('\r\n', '\n')
    for (const [before, after, count = 1] of replacements) {
      assert.equal(source.split(before).length - 1, count, `unexpected ${file}: ${before}`)
      source = source.replaceAll(before, after)
    }
    writeFileSync(path, source)
  }

  // Native absolute paths must survive both CLI and MCP cwd validation.
  adapt('agyrs-core/src/paths.rs', [
    ["pub fn normalize_msys_path(p: &str) -> Cow<'_, str> {", `pub fn normalize_msys_path(p: &str) -> Cow<'_, str> {
    if cfg!(unix) { return Cow::Borrowed(p); }`],
    ['pub fn is_full_abs_path(p: &str) -> bool {', `pub fn is_full_abs_path(p: &str) -> bool {
    if cfg!(unix) { return Path::new(p).is_absolute(); }`],
  ])
  // Disable the copied Windows process setup and registry provider.
  adapt('agyrs-core/src/process.rs', [
    ['fn configure_command_platform(', 'fn configure_command_platform(_: &mut Command) {}\n#[cfg(windows)]\nfn configure_command_platform('],
  ])
  adapt('agyrs-core/src/process_win_env.rs', [
    ['fn run_windows_reg_query(', 'fn run_windows_reg_query(_: &str) -> Option<Vec<u8>> { None }\n#[cfg(windows)]\nfn run_windows_reg_query('],
  ])

  // agyrs-mcp links edits even in read-only mode. Never register edit tools.
  adapt('agyrs-edits/src/commit/formatter.rs', [
    ['use std::os::windows::process::CommandExt;', ''],
    ['\n        .creation_flags(CREATE_NO_WINDOW)', '', 2],
  ])
  adapt('agyrs-edits/src/commit/fs_ops.rs', [
    ['use std::os::windows::fs::MetadataExt;', ''],
    ['const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;', ''],
    [' || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0', ''],
    ['std::os::windows::fs::symlink_file(original, to_windows_io_path(link).as_ref())',
      'Err(io::ErrorKind::Unsupported.into())'],
  ])

  // No pipe listener or forwarding. The stdio server and CLI handlers stay intact.
  adapt('agyrs-mcp/src/ipc/mod.rs', [
    ['mod connection;\npub mod server;', '#[cfg(windows)]\nmod connection;\n#[cfg(windows)]\npub mod server;'],
  ])
  adapt('agyrs-mcp/src/ipc/client.rs', [
    ['pub async fn connect_named_pipe(', `pub async fn connect_named_pipe(_: &str, _: Instant) -> Result<tokio::io::DuplexStream, ErrorKind> {
    Err(ErrorKind::Unsupported)
}
#[cfg(windows)]
pub async fn connect_named_pipe(`],
  ])
  const bin = join(stage, 'crates/agyrs-mcp/src/bin')
  mkdirSync(bin, { recursive: true })
  copyFileSync(new URL('main.rs', import.meta.url), join(bin, 'phase3-linux.rs'))
  const target = join(temp, 'target')
  const build = spawnSync('cargo', ['build', '--locked', '--offline', '-p', 'agyrs-mcp',
    '--bin', 'phase3-linux', '--target-dir', target, '--message-format=short', '--quiet'], {
    cwd: stage, stdio: 'inherit',
    env: { CARGO_PROFILE_DEV_DEBUG: '0', CARGO_BUILD_JOBS: '4', ...process.env },
  })
  if (build.error) throw build.error
  assert.equal(build.status, 0, `isolated probe build failed (${build.status ?? build.signal})`)
  return join(target, 'debug/phase3-linux')
}
