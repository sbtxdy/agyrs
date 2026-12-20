import fs from "node:fs";
import path from "node:path";
import { clearDirectIpc, withWindowsEnvOverrides } from "../scripts/child-env.mjs";

/**
 * Builds an isolated child environment rooted under `stateDir` and strips inherited
 * direct-IPC credentials (`AGYRS_IPC_ENDPOINT` / `AGYRS_IPC_TOKEN`) unless explicitly
 * overridden for a targeted IPC test.
 */
export function buildIsolatedEnv(stateDir, overrides = {}, baseEnv = process.env) {
  const ipcDir = path.join(stateDir, "ipc");
  const pluginDataDir = path.join(stateDir, "plugin-data");
  fs.mkdirSync(stateDir, { recursive: true });
  fs.mkdirSync(ipcDir, { recursive: true });
  fs.mkdirSync(pluginDataDir, { recursive: true });

  return withWindowsEnvOverrides(baseEnv, {
    LOCALAPPDATA: stateDir,
    AGYRS_IPC_DIR: ipcDir,
    AGYRS_PLUGIN_DATA: pluginDataDir,
    PLUGIN_DATA: pluginDataDir,
    AGYRS_HOST_PROFILE: null,
    AGYRS_OUTPUT_PROFILE: null,
    AGYRS_OUTPUT_DEDUP: null,
    AGYRS_READ_EXPAND: null,
    AGYRS_CODEX_PATCH_RECEIPT: null,
    AGYRS_MAX_INLINE_BYTES: null,
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: null,
    // Host sessions may inject these identifiers. Tests opt in explicitly when
    // they are exercising registration or inherited-session behavior.
    AGYRS_SESSION_ID: null,
    CODEX_THREAD_ID: null,
    ...clearDirectIpc,
  }, overrides);
}
