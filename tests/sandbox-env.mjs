import fs from "node:fs";
import path from "node:path";

/**
 * Builds an isolated child environment rooted under `stateDir` and strips inherited
 * direct-IPC credentials (`AGYRS_IPC_ENDPOINT` / `AGYRS_IPC_TOKEN`) unless explicitly
 * overridden for a targeted IPC test.
 */
export function buildIsolatedEnv(stateDir, overrides = {}, baseEnv = process.env) {
  const ipcDir = path.join(stateDir, "ipc");
  fs.mkdirSync(stateDir, { recursive: true });
  fs.mkdirSync(ipcDir, { recursive: true });

  const env = {
    ...baseEnv,
    LOCALAPPDATA: stateDir,
    XDG_STATE_HOME: stateDir,
    AGYRS_IPC_DIR: ipcDir,
  };
  delete env.AGYRS_IPC_ENDPOINT;
  delete env.AGYRS_IPC_TOKEN;

  for (const [key, val] of Object.entries(overrides)) {
    if (val === undefined || val === null) {
      delete env[key];
    } else {
      env[key] = val;
    }
  }
  return env;
}
