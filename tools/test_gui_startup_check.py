"""Check tools/gui_startup_check.py against stand-in programs."""
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gui_startup_check  # noqa: E402  pylint: disable=wrong-import-position


def program(source):
    """A Python stand-in for the window program."""
    # Unbuffered, as Rust's stderr is and its stdout is at each newline.
    return [sys.executable, '-u', '-c', source]


STAYS_UP = 'import time; time.sleep(30)'


def always():
    return True


def never():
    return False


@unittest.skipIf(os.name == 'nt', 'Windows runs tools/gui-startup-check.ps1')
class GuiStartupCheckTest(unittest.TestCase):
    """The pass and fail sides of each rule the release check applies."""

    def test_a_window_still_up_at_the_deadline_passes(self):
        problems, output = gui_startup_check.check(program(STAYS_UP), 1.0,
                                                   window=always)
        self.assertEqual(problems, [])
        self.assertEqual(output, '')

    def test_exiting_just_before_the_deadline_fails_and_just_after_passes(self):
        before, _ = gui_startup_check.check(
            program('import time; time.sleep(0.6)'), 1.2, window=always)
        self.assertEqual(len(before), 1)
        self.assertIn('exited with status 0 before 1.2 s', before[0])
        after, _ = gui_startup_check.check(
            program('import time; time.sleep(2.4)'), 1.2, window=always)
        self.assertEqual(after, [])

    def test_an_early_error_exit_fails_with_its_status_and_output(self):
        problems, output = gui_startup_check.check(
            program('import sys; print("open the window: no adapter"); sys.exit(1)'),
            1.0, window=always)
        self.assertEqual(problems, ['it exited with status 1 before 1 s'])
        self.assertIn('open the window: no adapter', output)

    def test_a_panic_fails_whether_or_not_the_program_stays_up(self):
        panic = ("import sys, time; sys.stderr.write(\"thread 'main' panicked at "
                 "src/gui.rs:1:1:\\nNo wgpu backend feature\\n\"); sys.stderr.flush(); ")
        alive, _ = gui_startup_check.check(program(panic + 'time.sleep(30)'), 1.0,
                                           window=always)
        self.assertEqual(alive, ['its output has "panicked at"'])
        gone, output = gui_startup_check.check(program(panic + 'sys.exit(101)'), 1.0,
                                               window=always)
        self.assertEqual(gone, ['it exited with status 101 before 1 s',
                                'its output has "panicked at"'])
        self.assertIn('No wgpu backend feature', output)
        # Other text, even text close to it, passes.
        near, _ = gui_startup_check.check(
            program('print("panicked"); print("at"); import time; time.sleep(30)'),
            1.0, window=always)
        self.assertEqual(near, [])

    def test_no_window_fails_and_a_window_that_opens_late_passes(self):
        problems, _ = gui_startup_check.check(program(STAYS_UP), 1.0, window=never)
        self.assertEqual(problems, ['no window with its title was open'])
        calls = []

        def late():
            calls.append(None)
            return len(calls) >= 3
        problems, _ = gui_startup_check.check(program(STAYS_UP), 1.0, window=late)
        self.assertEqual(problems, [])

    def test_the_stop_reaches_the_programs_it_started_and_one_that_ignores_sigterm(self):
        with tempfile.TemporaryDirectory() as directory:
            child = Path(directory) / 'child'
            source = (
                'import signal, subprocess, sys, time; '
                'signal.signal(signal.SIGTERM, signal.SIG_IGN); '
                f'p = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"]); '
                f'open({str(child)!r}, "w").write(str(p.pid)); '
                'time.sleep(60)')
            started = time.monotonic()
            problems, _ = gui_startup_check.check(program(source), 1.0, window=always,
                                                  grace=0.5)
            self.assertEqual(problems, [])
            self.assertLess(time.monotonic() - started, 10)
            pid = int(child.read_text(encoding='utf-8'))
            for _ in range(40):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                self.fail(f'process {pid} the window started is still running')

    def test_the_run_has_its_own_settings_with_update_checks_off(self):
        with tempfile.TemporaryDirectory() as directory:
            config = gui_startup_check.settings_folder(directory)
            self.assertEqual(config, Path(directory) / 'pickaxe' / 'config.json')
            self.assertFalse(config.exists())
            # update::home(config_path) is config_path.with_file_name("updates").
            settings = config.with_name('updates') / 'settings.json'
            self.assertEqual(json.loads(settings.read_text(encoding='utf-8')),
                             {'check': False})
            env = dict(os.environ, PICKAXE_CONFIG=str(config))
            problems, output = gui_startup_check.check(
                program('import os; print(os.environ["PICKAXE_CONFIG"]); '
                        'import time; time.sleep(30)'), 1.0, env=env, window=always)
            self.assertEqual(problems, [])
            self.assertEqual(output.strip(), str(config))


if __name__ == '__main__':
    unittest.main()
