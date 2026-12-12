"""Translate Codex lifecycle events for the bundled Windows executable."""
import json
import os
from pathlib import Path
import subprocess
import sys


def changed_paths(patch):
    paths = {}
    for line in patch.splitlines():
        for prefix in ("*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "):
            if line.startswith(prefix):
                path = line[len(prefix):].strip()
                if path:
                    paths[path] = None
                break
    return paths


def main():
    event = json.load(sys.stdin)
    if not isinstance(event, dict):
        return {}
    executable = Path(__file__).resolve().parents[1] / "bin" / "agyrs.exe"
    env = os.environ.copy()
    data_root = Path(env["LOCALAPPDATA"]) / "agyrs-codex"
    env["AGYRS_IPC_DIR"] = str(data_root / "ipc")
    env["AGYRS_PLUGIN_DATA"] = str(data_root / "data")
    env["AGYRS_HOST_PROFILE"] = "codex"
    session = event.get("session_id")
    context = {"cwd": event.get("cwd")}
    if session:
        context["conversationId"] = session
        env["AGYRS_SESSION_ID"] = session

    def call(command, payload, timeout=45):
        return subprocess.run(
            [executable, command],
            input=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
            capture_output=True, timeout=timeout, env=env, check=True,
            creationflags=subprocess.CREATE_NO_WINDOW,
        ).stdout

    phase = event.get("hook_event_name")

    def additional_context(raw):
        payload = json.loads(raw)
        messages = []
        for step in payload.get("injectSteps", []):
            if isinstance(step, dict) and isinstance(step.get("systemMessage"), dict):
                message = step["systemMessage"].get("systemMessage")
                if isinstance(message, str) and message.strip():
                    messages.append(message)
        if not messages:
            return {}
        return {"hookSpecificOutput": {
            "hookEventName": phase,
            "additionalContext": "\n".join(messages),
        }}

    if phase == "SessionStart":
        return additional_context(call("session-start", {**event, **context}))
    if phase == "UserPromptSubmit" and session:
        return additional_context(call("hook-pre-invocation", {**context, "invocationNum": 0}, timeout=6))
    if (phase in ("PreToolUse", "PostToolUse") and event.get("tool_name") == "apply_patch"
            and not event.get("tool_target_is_remote") and not event.get("review_only")):
        tool_input = event.get("tool_input")
        command = tool_input.get("command") if isinstance(tool_input, dict) else None
        cwd = event.get("cwd")
        if isinstance(command, str) and isinstance(cwd, str) and Path(cwd).is_absolute():
            call_id = event.get("tool_use_id")
            for path in changed_paths(command):
                tool_call = {"name": "edit_file", "args": {"Path": path}}
                if call_id:
                    tool_call["id"] = json.dumps([call_id, path], ensure_ascii=False)
                payload = {**context, "toolCall": tool_call}
                if phase == "PostToolUse":
                    call("hook-post-tool", payload)
                    continue
                decision = json.loads(call("hook-pre-tool", payload))
                if decision.get("decision") == "deny":
                    return {"hookSpecificOutput": {
                        "hookEventName": phase,
                        "permissionDecision": "deny",
                        "permissionDecisionReason": decision["reason"],
                    }}
            if phase == "PostToolUse" and session:
                return additional_context(call("hook-pre-invocation", context, timeout=6))
    return {}


if __name__ == "__main__":
    try:
        result = main()
    except (OSError, ValueError, TypeError, KeyError, AttributeError, subprocess.SubprocessError) as exc:
        print(f"agyrs hook failed: {exc}", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(result))
