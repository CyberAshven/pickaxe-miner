#!/usr/bin/env python3
"""Start the release desktop window and require that it stays up.

What: runs a built `pickaxe-gui` with no arguments (as a double-click opens
it) and passes when, after the given seconds, the program is still running,
nothing it printed contains `panicked at`, and, on Linux, an X11 window with
the window's title is open. On macOS the window itself is not looked up.
Why: a release build that cannot open its window (no wgpu backend compiled
in, no adapter, a surface or presenter that fails) still answers `--version`
and `--help`; issue #186. Windows runs tools/gui-startup-check.ps1.
Look here if: the release or portable workflow fails at "Start the desktop
GUI".

The run gets its own settings folder through PICKAXE_CONFIG with update
checks off, so it never asks GitHub for releases or installs one.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

PANIC = 'panicked at'


def settings_folder(root):
    """Return a config path under `root` whose updates/ turns checks off."""
    config = Path(root) / 'pickaxe' / 'config.json'
    updates = config.with_name('updates')
    updates.mkdir(parents=True)
    (updates / 'settings.json').write_text(json.dumps({'check': False}),
                                           encoding='utf-8')
    return config


def x11_window(title):
    """Return a function telling whether an X11 window named `title` is open."""
    xwininfo = shutil.which('xwininfo')
    if xwininfo is None:
        raise SystemExit('xwininfo is missing (Debian/Ubuntu: x11-utils)')
    if not os.environ.get('DISPLAY'):
        raise SystemExit('DISPLAY is unset; run under xvfb-run')
    needle = f'"{title}"'

    def seen():
        tree = subprocess.run([xwininfo, '-root', '-tree'], capture_output=True,
                              text=True, check=False).stdout
        return any(needle in line for line in tree.splitlines())
    return seen


def stop(process, sig):
    """Send `sig` to the process group `check` started."""
    try:
        os.killpg(process.pid, sig)
    except ProcessLookupError:
        pass


def check(argv, seconds, env=None, window=None, poll=0.25, grace=10):
    """Run `argv` for `seconds`; return (problems, output).

    `window`, when given, tells whether the window is open. A program still
    running at the end gets SIGTERM, then SIGKILL after `grace` seconds.
    """
    with tempfile.TemporaryFile() as log:
        # A new session keeps the terminal's signals away from the child,
        # and lets the stop below reach anything the window started.
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log,
                                   stderr=subprocess.STDOUT, env=env,
                                   start_new_session=True)
        deadline = time.monotonic() + seconds
        window_seen = window is None
        while time.monotonic() < deadline and process.poll() is None:
            if not window_seen and window():
                window_seen = True
            time.sleep(poll)
        code = process.poll()
        if code is None and not window_seen:
            window_seen = window()
        problems = []
        if code is not None:
            problems.append(f'it exited with status {code} before {seconds:g} s')
        else:
            if not window_seen:
                problems.append('no window with its title was open')
            stop(process, signal.SIGTERM)
            try:
                process.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                stop(process, signal.SIGKILL)
                process.wait()
        log.seek(0)
        output = log.read().decode('utf-8', 'replace')
    if PANIC in output:
        problems.append(f'its output has "{PANIC}"')
    return problems, output


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    parser.add_argument('binary', help='the built pickaxe-gui or pickaxe_gui')
    parser.add_argument('--seconds', type=float, default=15.0,
                        help='how long the window must stay up (default 15)')
    parser.add_argument('--title', default='Pickaxe',
                        help='the window title to look for on Linux')
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        raise SystemExit(f'{binary}: not found')
    window = x11_window(args.title) if sys.platform.startswith('linux') else None
    with tempfile.TemporaryDirectory(prefix='pickaxe-gui-check-') as root:
        env = dict(os.environ)
        env['PICKAXE_CONFIG'] = str(settings_folder(root))
        problems, output = check([str(binary)], args.seconds, env, window)
    print(f'--- {binary.name} output ---')
    print(output.rstrip() or '(nothing)')
    print('---')
    if problems:
        for problem in problems:
            print(f'{binary.name}: {problem}', file=sys.stderr)
        return 1
    where = 'its window open' if window else 'running'
    print(f'{binary.name}: {where} after {args.seconds:g} s, no panic')
    return 0


if __name__ == '__main__':
    sys.exit(main())
