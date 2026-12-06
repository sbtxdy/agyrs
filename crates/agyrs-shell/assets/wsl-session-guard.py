import base64, os, select, shutil, subprocess, threading, time

uid = str(os.getuid())
watched = set()
pending_watches = 0
SYSTEMCTL_QUERY_TIMEOUT_SECS = 3.0
STOP_TOTAL_TIMEOUT_SECS = 4.0

emit_lock = threading.Lock()
watched_lock = threading.Lock()
poll_lock = threading.Lock()
rpc_slots = threading.BoundedSemaphore(16)


def emit(line):
    data = (line + "\n").encode("utf-8")
    with emit_lock:
        try:
            os.write(1, data)
        except OSError:
            pass


def scope_active(unit):
    try:
        r = subprocess.run(
            ["/usr/bin/systemctl", "--user", "--quiet", "is-active", unit + ".scope"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            cwd="/",
            timeout=SYSTEMCTL_QUERY_TIMEOUT_SECS,
        )
        return r.returncode == 0
    except (subprocess.TimeoutExpired, OSError):
        return None


def scope_state(unit, timeout=SYSTEMCTL_QUERY_TIMEOUT_SECS):
    try:
        r = subprocess.run(
            [
                "/usr/bin/systemctl",
                "--user",
                "show",
                "--property=ActiveState",
                "--value",
                unit + ".scope",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            cwd="/",
            timeout=timeout,
        )
        return r.returncode, r.stdout.decode("utf-8", "replace").strip()
    except (subprocess.TimeoutExpired, OSError):
        return 1, ""


def cleanup_runtime(unit):
    shutil.rmtree("/run/user/" + uid + "/" + unit, ignore_errors=True)


def handle_watch(u):
    global pending_watches
    try:
        active = scope_active(u)
        if active is True:
            with watched_lock:
                watched.add(u)
            emit("RETAINED " + u)
        elif active is False:
            with watched_lock:
                watched.discard(u)
            cleanup_runtime(u)
            emit("STOPPED " + u)
        else:
            with watched_lock:
                watched.add(u)
    finally:
        with watched_lock:
            pending_watches -= 1


def handle_cwd(seq, encoded):
    try:
        target = base64.b64decode(encoded).decode("utf-8", "surrogateescape")
        os.chdir(target)
        real = os.getcwd()
        emit(
            "REPLY "
            + seq
            + " 0 "
            + base64.b64encode(real.encode("utf-8", "surrogateescape")).decode("ascii")
        )
    except (OSError, ValueError):
        emit("REPLY " + seq + " 1")
    finally:
        try:
            os.chdir("/")
        except OSError:
            pass


def handle_state(seq, u):
    rc, st = scope_state(u)
    if rc == 0 and st in ("inactive", "failed"):
        with watched_lock:
            watched.discard(u)
        cleanup_runtime(u)
    emit(f"REPLY {seq} {rc} {st}")


def handle_grace(seq, u):
    try:
        os.makedirs("/run/user/" + uid + "/" + u + "/grace", mode=0o700, exist_ok=True)
        r = subprocess.run(
            [
                "/usr/bin/systemctl",
                "--user",
                "kill",
                "--kill-whom=all",
                "--signal=SIGTERM",
                u + ".scope",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            cwd="/",
            timeout=SYSTEMCTL_QUERY_TIMEOUT_SECS,
        )
        rc = r.returncode
    except (subprocess.TimeoutExpired, OSError):
        rc = 1
    emit(f"REPLY {seq} {rc}")


def handle_stop(seq, u):
    deadline = time.monotonic() + STOP_TOTAL_TIMEOUT_SECS
    stop_timeout = min(SYSTEMCTL_QUERY_TIMEOUT_SECS, max(0.5, deadline - time.monotonic()))
    try:
        subprocess.run(
            ["/usr/bin/systemctl", "--user", "stop", u + ".scope"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            cwd="/",
            timeout=stop_timeout,
        )
    except (subprocess.TimeoutExpired, OSError):
        emit(f"REPLY {seq} 1 ")
        return
    remaining = max(0.0, deadline - time.monotonic())
    if remaining <= 0.2:
        emit(f"REPLY {seq} 1 ")
        return
    rc, st = scope_state(u, timeout=remaining)
    if rc == 0 and st in ("inactive", "failed"):
        with watched_lock:
            watched.discard(u)
        cleanup_runtime(u)
    emit(f"REPLY {seq} {rc} {st}")


def poll_watched():
    with watched_lock:
        snapshot = list(watched)
    for u in snapshot:
        with watched_lock:
            if u not in watched:
                continue
        if scope_active(u) is False:
            removed = False
            with watched_lock:
                if u in watched:
                    watched.discard(u)
                    removed = True
            if removed:
                cleanup_runtime(u)
                emit("STOPPED " + u)


def dispatch_rpc(fn, *args):
    def runner():
        with rpc_slots:
            fn(*args)

    threading.Thread(target=runner, daemon=True).start()


emit("ready")
buf = b""
last_poll = time.monotonic()

while True:
    with watched_lock:
        timeout = 0.25 if (watched or pending_watches > 0) else 5.0
    rlist, _, _ = select.select([0], [], [], timeout)
    if rlist:
        chunk = os.read(0, 4096)
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            raw, buf = buf.split(b"\n", 1)
            line = raw.decode("utf-8", "replace").strip()
            if not line:
                continue
            parts = line.split(" ")
            cmd = parts[0]
            if cmd == "WATCH" and len(parts) == 2:
                with watched_lock:
                    pending_watches += 1
                try:
                    dispatch_rpc(handle_watch, parts[1])
                except Exception:
                    with watched_lock:
                        pending_watches -= 1
                    raise
            elif cmd == "CWD" and len(parts) == 3:
                handle_cwd(parts[1], parts[2])
            elif cmd == "STATE" and len(parts) == 3:
                dispatch_rpc(handle_state, parts[1], parts[2])
            elif cmd == "GRACE" and len(parts) == 3:
                dispatch_rpc(handle_grace, parts[1], parts[2])
            elif cmd == "STOP" and len(parts) == 3:
                dispatch_rpc(handle_stop, parts[1], parts[2])
    with watched_lock:
        has_watched = bool(watched)
    if has_watched and (time.monotonic() - last_poll) >= 0.25:
        last_poll = time.monotonic()
        if poll_lock.acquire(blocking=False):
            def run_poll():
                try:
                    poll_watched()
                finally:
                    poll_lock.release()

            try:
                threading.Thread(target=run_poll, daemon=True).start()
            except Exception:
                poll_lock.release()
                raise
