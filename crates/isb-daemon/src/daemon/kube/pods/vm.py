"""Guest supervisor for one pod VM. Run by systemd in /etc/isb/vm."""
import concurrent.futures
import json
import os
from pathlib import Path
import subprocess
import threading
import time

ROOT = Path.cwd()
AUTH = Path('/run/isb-pull.json')
POD = json.loads(Path('spec').read_bytes())
STOP = threading.Event()


def publish(name, **fields):
    tmp = Path(name + '.new')
    tmp.write_text(json.dumps(fields))
    tmp.replace(name + '.json')


def podman(*args):
    # Neither a credential nor the registry's error response goes to the journal.
    result = subprocess.run(['podman', *args], stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE)
    if result.returncode:
        error = subprocess.CalledProcessError(result.returncode, args[0])
        # Emit only fixed diagnostic categories, never user data or stderr.
        categories = {
            1: ('too many requests', 'toomanyrequests', 'rate limit'),
            2: ('unauthorized', 'forbidden', 'denied'),
            3: ('timeout', 'no such host', 'connection refused', 'unreachable'),
            4: ('x509', 'certificate'),
            5: ('manifest unknown', 'invalid reference'),
        }
        error.category = next((code for code, phrases in categories.items()
                               if any(p.encode() in result.stderr.lower() for p in phrases)), 0)
        raise error
    return result.stdout.strip()


def setup():
    subprocess.run(['cloud-init', 'status', '--wait'], stdout=subprocess.DEVNULL)
    if not Path('/usr/bin/podman').exists():
        os.environ['DEBIAN_FRONTEND'] = 'noninteractive'
        subprocess.run(['apt-get', 'update', '-qq'], check=True)
        subprocess.run(['apt-get', 'install', '-y', '--no-install-recommends',
                        'podman', 'crun', 'ca-certificates'], check=True)
    # The VM itself holds the shared network namespace. No infra image,
    # extra address, user-mode network helper or published port is needed.
    podman('pod', 'create', '--infra=false', '--share=', '--name=isb-pod')
    resolver = Path('/etc/resolv.conf').read_text()
    if POD['search']:
        resolver += '\nsearch ' + ' '.join(POD['search']) + '\n'
    Path('resolv.conf').write_text(resolver)
    for item in POD['init'] + POD['apps']:
        spec = item['spec']
        args = ['create', '--pod=isb-pod', '--network=host', '--name', item['name'],
                '--hostname', POD['host'].split('.')[0], '--log-driver=k8s-file',
                '--log-opt', f"path={ROOT}/{item['name']}.log", '--log-opt=max-size=8mb',
                '--pull=never']
        args.extend(['-v', f'{ROOT}/resolv.conf:/etc/resolv.conf:ro'])
        for flag, key in [('user', 'user'), ('workdir', 'working_dir'),
                          ('cpus', 'cpus'), ('memory', 'mem_limit')]:
            if spec[key]:
                args.extend(['--' + flag, spec[key]])
        if spec['stdin']:
            args.append('-i')
        if spec['tty']:
            args.append('-t')
        for key, value in spec['env'].items():
            args.extend(['--env', key + '=' + value])
        for m in spec['empty_dirs']:
            source = ROOT / 'empty' / m['name']
            source.mkdir(parents=True, exist_ok=True)
            source.chmod(0o777)
            args.extend(['-v', bind(source, m)])
        for m in spec['volumes']:
            source = Path('/mnt/isb') / m['name']
            if not source.is_mount():
                raise RuntimeError('PVC not mounted')
            args.extend(['-v', bind(source, m)])
        for d in spec['dirs']:
            args.extend(['-v', f"{ROOT}/projected/{item['name']}{d['path']}:{d['path']}:ro"])
        if spec['entrypoint']:
            args.extend(['--entrypoint', json.dumps(spec['entrypoint'])])
        image = spec['image']
        if not spec['prefer_cached'] or subprocess.run(
                ['podman', 'image', 'exists', image], stderr=subprocess.DEVNULL).returncode:
            podman('pull', '--authfile', str(AUTH), image)
        podman(*args, image, *(spec['command'] or []))


def bind(source, mount):
    mode = 'ro' if mount['read_only'] else 'rw'
    return f"{source}:{mount['path']}:{mode}"


def supervise(name, policy, started=None):
    attempts = 0
    while not STOP.is_set() and not Path('/run/isb-stopping').exists():
        log = Path(name + '.log')
        if attempts and log.exists():
            log.replace(name + '.previous')
        podman('start', name)
        now = int(time.time())
        publish(name, state='Running', restarts=attempts, started_at=now)
        if started and not started.is_set():
            started.set()
        code = int(podman('wait', name))
        retry = policy == 'always' or (policy == 'on-failure' and code != 0)
        if not retry or STOP.is_set() or Path('/run/isb-stopping').exists():
            publish(name, state='Failed' if code else 'Succeeded', restarts=attempts,
                    started_at=now, exit_code=code)
            return code
        publish(name, state='Pending', restarts=attempts, started_at=now,
                exit_code=code, message='CrashLoopBackOff')
        STOP.wait(min(60, 2 ** min(attempts, 6)))
        attempts += 1


def run(pool):
    sides = []
    try:
        for item in POD['init']:
            name = item['name']
            if item['sidecar']:
                started = threading.Event()
                future = pool.submit(supervise, name, 'always', started)
                while not started.wait(0.2):
                    if future.done():
                        future.result()
                        return
                sides.append(name)
                if item['spec']['startup']:
                    gate = Path('/run/isb-started-' + name)
                    while True:
                        if future.done():
                            future.result()
                            return
                        row = json.loads(Path(name + '.json').read_bytes())
                        if (row['state'] == 'Running' and gate.exists()
                                and gate.read_text() == str(row['restarts'] + 1)):
                            break
                        time.sleep(0.2)
            elif supervise(name, 'no' if POD['restart'] == 'no' else 'on-failure'):
                return
        apps = [pool.submit(supervise, item['name'], POD['restart']) for item in POD['apps']]
        for future in concurrent.futures.as_completed(apps):
            future.result()
    except Exception:
        STOP.set()
        podman('pod', 'stop', '--time=1', 'isb-pod')
        raise
    finally:
        STOP.set()
        for name in reversed(sides):
            podman('stop', '--time=10', name)


try:
    setup()
    AUTH.unlink()
    with concurrent.futures.ThreadPoolExecutor(len(POD['init']) + len(POD['apps'])) as pool:
        run(pool)
except Exception as error:
    AUTH.unlink(missing_ok=True)
    # No exception text: command arguments may contain secret env values.
    trace = error.__traceback__
    while trace.tb_next and trace.tb_next.tb_frame.f_code.co_name != 'podman':
        trace = trace.tb_next
    publish('_failure', line=trace.tb_lineno, code=getattr(error, 'returncode', -1),
            category=getattr(error, 'category', 0))
    raise SystemExit(1) from None
