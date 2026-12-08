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
  return withWindowsEnvOverrides(baseEnv, serverEnv, {
    AGYRS_SESSION_IPC: "0", AGYRS_HOT_RELOAD: "0", ...clearDirectIpc,
  });
}
