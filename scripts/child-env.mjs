// Windows looks up environment variables case-insensitively, even when Node
// receives a plain object containing several spellings of the same name.
export const clearDirectIpc = { AGYRS_IPC_ENDPOINT: null, AGYRS_IPC_TOKEN: null };

export function withWindowsEnvOverrides(baseEnv, ...layers) {
  const overrides = new Map();
  for (const layer of layers) {
    for (const [key, value] of Object.entries(layer)) {
      overrides.set(key.toUpperCase(), [key, value]);
    }
  }
  const env = { ...baseEnv };
  for (const key of Object.keys(env)) {
    if (overrides.has(key.toUpperCase())) delete env[key];
  }
  for (const [key, value] of overrides.values()) {
    if (value != null) env[key] = value;
  }
  return env;
}

export function buildRegistrationEnv(serverEnv = {}, baseEnv = process.env) {
  return withWindowsEnvOverrides(baseEnv, {
    AGYRS_IPC_DIR: null, AGYRS_PLUGIN_DATA: null, PLUGIN_DATA: null,
    AGYRS_HOST_PROFILE: null, AGYRS_OUTPUT_PROFILE: null,
    AGYRS_OUTPUT_DEDUP: null, AGYRS_READ_EXPAND: null, AGYRS_CODEX_PATCH_RECEIPT: null,
    AGYRS_SESSION_ID: null, CODEX_THREAD_ID: null,
  }, serverEnv, {
    AGYRS_SESSION_IPC: "0", AGYRS_HOT_RELOAD: "0", ...clearDirectIpc,
  });
}
