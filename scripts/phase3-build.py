"""Windows x64, Python 3.12+, cached Rust dependencies and Git for Windows.

python scripts/phase3-build.py --jobs 6 --rounds 5 > scripts/phase3-build-local.json
Uses HEAD (not the working tree), prints progress to stderr and raw JSON to stdout.
Cold means first operation after initializing a new MCP process, with OS caches intact.
"""
import argparse
from collections import Counter
import ctypes as ct
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
DLL = Path(r'C:\Program Files\Git\ucrt64\bin\libzstd.dll')


def prepare(base, jobs):
    source = base / 'src'
    revision = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()
    archive = base / 'source.tar'
    subprocess.run(['git', 'archive', '-o', archive, revision], cwd=ROOT, check=True)
    with tarfile.open(archive) as files:
        files.extractall(source, filter='data')
    print(base, revision, file=sys.stderr, flush=True)
    return {'revision': revision, 'jobs': jobs, 'initial_build_s': build(base, jobs)}


def build(base, jobs, opt2=False):
    target = base / 'target'
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_BUILD_BUILD_DIR=str(target))
    command = ['cargo', 'build', '--offline', '--locked', '--profile', 'drill',
               '--bin', 'agyrs', '--target-dir', target, '-j', str(jobs)]
    if opt2:
        command.extend(['--config', 'profile.drill.opt-level=2'])
    start = time.perf_counter()
    subprocess.run(command, cwd=base / 'src', env=env, check=True)
    return time.perf_counter() - start


def instrument(base):
    # Both arms run the same instrumented executable. Only one switch is set at a time.
    crates = base / 'src/crates'

    def patch(path, before, after, count=1):
        data = path.read_bytes()
        if data.count(before.encode()) != count:
            raise RuntimeError(f'Unexpected source at {path}: {before}')
        path.write_bytes(data.replace(before.encode(), after.encode()))

    reactor = crates / 'agyrs-win32/src/win32/iocp_reactor.rs'
    patch(reactor, 'Ok(reactor) = get_reactor()', 'Ok(reactor) = get_reactor(self.key)', 3)
    for tag in ['TAG_PIPE', 'TAG_JOB']:
        alloc = f'let key = alloc_key({tag})?;'
        patch(reactor, 'let reactor = get_reactor()?;\n    ' + alloc,
              alloc + '\n    let reactor = get_reactor(key)?;')
    patch(reactor, 'fn get_reactor()', 'fn get_reactor(key: usize)')
    patch(reactor, 'match REACTOR.get_or_init', '''static SECOND: OnceLock<io::Result<IocpReactor>> = OnceLock::new();
    let port = if key & 4 != 0 && std::env::var_os("PHASE3_IOCP").is_some() {
        &SECOND
    } else { &REACTOR };
    match port.get_or_init''')
    edits = crates / 'agyrs-edits/src'
    patch(edits / 'commit/fs_ops.rs', 'attempt + 1 < WINDOWS_SHARING_RETRY_ATTEMPTS',
          'attempt + 1 < WINDOWS_SHARING_RETRY_ATTEMPTS && std::env::var_os("PHASE3_ONCE").is_none()')
    source = edits / 'lib.rs'
    reservation = 'acquire_commit(&active_plans, auto_mark)'
    if reservation.encode() in source.read_bytes():
        # Force the exclusive gate only in the control arm. The other arm uses
        # production slots, including any collisions between fixture names.
        patch(source, reservation,
              'acquire_commit(&active_plans, auto_mark || std::env::var_os("PHASE3_STRIPE").is_none())')
        return
    # Historical HEADs used a single mutex. Reproduce the original two-lock probe.
    patch(source, 'Arc::clone(commit_mutex())', 'Arc::clone(gate)', 2)
    patch(source, 'let commit_guard = if', '''static OTHER: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>> = std::sync::OnceLock::new();
        let gate = if std::env::var_os("PHASE3_STRIPE").is_some() && active_plans.len() == 1
            && active_plans[0].rel_path.starts_with("odd") {
            OTHER.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
        } else { commit_mutex() };
        let commit_guard = if''')


def variants(base, info):
    exe = base / 'target/drill/agyrs.exe'
    shutil.copyfile(exe, base / 'baseline.exe')
    instrument(base)
    info['probe_build_s'] = build(base, info['jobs'])
    shutil.copyfile(exe, base / 'probe.exe')
    with tarfile.open(base / 'source.tar') as files:
        for path in ['crates/agyrs-win32/src/win32/iocp_reactor.rs',
                     'crates/agyrs-edits/src/commit/fs_ops.rs', 'crates/agyrs-edits/src/lib.rs']:
            (base / 'src' / path).write_bytes(files.extractfile(path).read())
    info['opt2_build_s'] = build(base, info['jobs'], True)
    shutil.copyfile(exe, base / 'opt2.exe')
    (base / 'build.json').write_text(json.dumps(info))


def elapsed(start):
    return round((time.perf_counter() - start) * 1000, 3)


class Session:
    def __init__(self, exe, root, switch):
        self.root = root
        self.seq = 0
        isolated = {'PLUGIN_DATA', 'LOCALAPPDATA', 'XDG_STATE_HOME'}
        env = {k: v for k, v in os.environ.items()
               if not k.upper().startswith(('AGYRS_', 'PHASE3_')) and k.upper() not in isolated}
        env.update(LOCALAPPDATA=str(root.parent), XDG_STATE_HOME=str(root.parent),
                   PLUGIN_DATA=str(root.parent / 'data'), AGYRS_PLUGIN_DATA=str(root.parent / 'data'),
                   AGYRS_IPC_DIR=str(root.parent / 'ipc'))
        if switch:
            env[switch] = '1'
        self.process = subprocess.Popen([exe, 'mcp'], cwd=root, env=env,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def send(self, method, params, notify=False):
        request = dict(jsonrpc='2.0', method=method, params=params)
        if not notify:
            self.seq += 1
            request['id'] = self.seq
        self.process.stdin.write(json.dumps(request).encode() + b'\n')

    def receive(self, count):
        self.process.stdin.flush()
        replies = {}
        timer = threading.Timer(30, self.process.kill)
        timer.start()
        try:
            while len(replies) < count:
                msg = json.loads(self.process.stdout.readline())
                if 'error' in msg:
                    raise RuntimeError(msg['error'])
                if 'result' in msg:
                    replies[msg['id']] = msg['result']
            return [replies[i] for i in range(self.seq - count + 1, self.seq + 1)]
        finally:
            timer.cancel()

    def initialize(self):
        self.send('initialize', dict(protocolVersion='2025-06-18', capabilities={},
                                    clientInfo=dict(name='phase3', version='1')))
        self.receive(1)
        self.send('notifications/initialized', {}, True)

    def batch(self, name, inputs):
        for args in inputs:
            self.send('tools/call', dict(name=name, arguments=dict(cwd=str(self.root), **args)))
        return self.receive(len(inputs))

    def peak(self):
        # PROCESS_MEMORY_COUNTERS, PeakWorkingSetSize is the first SIZE_T.
        counters = (ct.c_size_t * 9)()
        if not ct.windll.psapi.GetProcessMemoryInfo(ct.c_void_p(int(self.process._handle)),
                                                    ct.byref(counters), ct.sizeof(counters)):
            raise ct.WinError()
        return counters[1]

    def close(self):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise
        finally:
            self.process.stdout.close()


def logs(session):
    script = session.root / 'emit.py'
    script.write_text('import sys\nfor name in ("stdout", "stderr"):\n'
                      '    stream = getattr(sys, name)\n'
                      '    stream.buffer.write(b"x" * 131072 + (name + sys.argv[1]).encode())\n')
    markers = [f'TAIL{i}' for i in range(4)]
    args = [dict(program=sys.executable, args=[str(script), mark],
                 options=dict(tail_bytes=256)) for mark in markers]
    start = time.perf_counter()
    replies = session.batch('exec', args)
    duration = elapsed(start)
    complete = 0
    for mark, reply in zip(markers, replies):
        result = reply.get('structuredContent', {})
        if result.get('exit_code') != 0:
            raise RuntimeError(str(reply)[:500])
        for stream in ('stdout', 'stderr'):
            complete += result.get(stream, '') == (stream + mark).rjust(256, 'x')
    return dict(ms=duration, tails=complete, total=2 * len(markers))


def writes(session, mode, index):
    names = [f'{prefix}{index}.txt' for prefix in ['evenA', 'oddA', 'evenB', 'oddB']]
    if mode == 'same':
        names = [names[0]] * 4
    if mode == 'sharing':
        names = names[:1]
    for name in set(names):
        (session.root / name).write_bytes(b'seed\n')
    args = [dict(edits=[dict(path=name, target='seed', replacement=f'item{i}')])
            for i, name in enumerate(names)]
    if mode == 'sharing':
        # Windows CRT permits reads and writes but denies delete sharing until close.
        handle = (session.root / names[0]).open('rb')
        release = threading.Timer(0.025, handle.close)
        release.start()
    start = time.perf_counter()
    replies = session.batch('apply_edits', args)
    duration = elapsed(start)
    if mode == 'sharing':
        release.join()
    counts = Counter()
    for i, (name, reply) in enumerate(zip(names, replies)):
        text = reply['content'][0]['text'].lower()
        if reply.get('structuredContent', {}).get('write') == 'applied':
            if (session.root / name).read_text() != f'item{i}\n':
                raise RuntimeError('Receipt disagrees with disk')
            counts['applied'] += 1
        elif mode == 'same' and any(word in text for word in
                                    ['changed on disk', 'not found', 'no match', 'conflict']):
            counts['conflict'] += 1
        elif mode == 'sharing' and ('os error 32' in text or 'sharing violation' in text):
            if (session.root / name).read_bytes() != b'seed\n':
                raise RuntimeError('Shared target changed after failed write')
            counts['sharing_failure'] += 1
        else:
            raise RuntimeError(text[:500])
    if mode == 'same' and counts['applied'] != 1:
        raise RuntimeError(f'Expected one successful write: {counts}')
    return dict(ms=duration, total=len(names), **counts)


def sample(exe, switch, mode, rounds):
    with tempfile.TemporaryDirectory(dir=exe.parent) as folder:
        root = Path(folder) / 'fixture'
        root.mkdir()
        (root / 'sample.rs').write_text('fn sample() {}\n' * 4096)
        start = time.perf_counter()
        session = Session(exe, root, switch)
        try:
            session.initialize()
            init = elapsed(start)
            samples = []
            for i in range(rounds + 1):
                if mode == 'logs':
                    item = logs(session)
                elif mode == 'read':
                    tick = time.perf_counter()
                    reply, = session.batch('read_slices', [dict(slices=[dict(
                        path='sample.rs', start_line=3000, end_line=3010)])])
                    item = dict(ms=elapsed(tick))
                    if 'fn sample()' not in reply['content'][0]['text']:
                        raise RuntimeError(reply)
                else:
                    item = writes(session, mode, i)
                samples.append(item)
            return dict(init_ms=init, peak_ws_bytes=session.peak(), cold=samples[0], warm=samples[1:])
        finally:
            session.close()


def compression(exe, dll, rounds):
    codec = ct.CDLL(str(dll.resolve(strict=True)))
    size = ct.c_size_t
    buffers = [ct.c_void_p, size, ct.c_void_p, size]
    for name, args in [('compressBound', [size]), ('compress', buffers + [ct.c_int]),
                       ('decompress', buffers), ('isError', [size])]:
        function = getattr(codec, 'ZSTD_' + name)
        function.argtypes = args
        function.restype = ct.c_uint if name == 'isError' else size
    raw = exe.read_bytes()
    packed = ct.create_string_buffer(codec.ZSTD_compressBound(len(raw)))
    restored = ct.create_string_buffer(len(raw))
    rows = []
    for i in range(rounds + 1):
        for level in ([0, 3] if i % 2 == 0 else [3, 0]):
            start = time.perf_counter()
            if level:
                length = codec.ZSTD_compress(packed, len(packed), raw, len(raw), level)
                if codec.ZSTD_isError(length):
                    raise RuntimeError('zstd compression failed')
            else:
                length = len(raw)
                ct.memmove(packed, raw, length)
            pack = elapsed(start)
            start = time.perf_counter()
            if level:
                decoded = codec.ZSTD_decompress(restored, len(raw), packed, length)
                if decoded != len(raw):
                    raise RuntimeError('zstd decompression failed')
            else:
                ct.memmove(restored, packed, length)
            unpack = elapsed(start)
            if restored.raw != raw:
                raise RuntimeError('round trip mismatch')
            rows.append(dict(level=level, iteration=i, bytes=length, pack_ms=pack, unpack_ms=unpack))
    return dict(version=codec.ZSTD_versionNumber(), samples=rows)


def measure(base, rounds, dll):
    result = json.loads((base / 'build.json').read_text())
    result['python'] = sys.version
    result['windows_build'] = sys.getwindowsversion().build
    result['profile'] = 'drill'
    result['rounds'] = rounds
    result['order'] = 'ABBA'
    result['rustc'] = subprocess.check_output(['rustc', '-V'], cwd=base / 'src', text=True).strip()
    result['artifacts'] = {p.name: dict(bytes=p.stat().st_size, sha256=hashlib.sha256(p.read_bytes()).hexdigest())
                           for p in base.glob('*.exe')}
    result['zstd'] = compression(base / 'baseline.exe', dll, rounds)
    result['cases'] = {}
    for mode, switch in [('read', None), ('logs', 'PHASE3_IOCP'), ('sharing', 'PHASE3_ONCE'),
                         ('distinct', 'PHASE3_STRIPE'), ('same', 'PHASE3_STRIPE')]:
        if mode == 'read':
            arms = [('baseline', None), ('opt2', None)]
        else:
            arms = [('probe', None), ('probe', switch)]
        results = result['cases'][mode] = {}
        for index in [0, 1, 1, 0]:
            exe, flag = arms[index]
            row = sample(base / (exe + '.exe'), flag, mode, rounds)
            results.setdefault(flag or exe, []).append(row)
        for arm, runs in results.items():
            warm = [item['ms'] for run in runs for item in run['warm']]
            counts = Counter()
            for run in runs:
                for item in [run['cold'], *run['warm']]:
                    counts.update({k: v for k, v in item.items() if k != 'ms'})
            print(mode, arm, 'cold', [r['cold']['ms'] for r in runs], 'warm median',
                  statistics.median(warm), 'peak', max(r['peak_ws_bytes'] for r in runs),
                  dict(counts), file=sys.stderr, flush=True)
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jobs', type=int, default=6)
    parser.add_argument('--rounds', type=int, default=5)
    parser.add_argument('--dll', type=Path, default=DLL, help='Trusted local libzstd.dll')
    args = parser.parse_args()
    if (sys.platform != 'win32' or ct.sizeof(ct.c_void_p) != 8
            or args.jobs < 1 or args.rounds < 1 or not args.dll.is_file()):
        parser.error('Requires 64-bit Windows, positive jobs and rounds, and a local zstd DLL')
    with tempfile.TemporaryDirectory(prefix='phase3-build-') as folder:
        base = Path(folder)
        variants(base, prepare(base, args.jobs))
        data = measure(base, args.rounds, args.dll)
        print(json.dumps(data, indent=2))
