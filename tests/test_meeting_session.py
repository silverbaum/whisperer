"""MeetingSession: runs the recorder as a child process and follows its events. The
children here are small scripts that speak the same protocol."""

import subprocess
import sys
import threading

import pytest

from whisperer.meeting.session import MeetingSession, command

RECORDER = """
import sys
print('{"event": "started", "id": "x", "microphone": "Mic"}', flush=True)
print('{"event": "level", "level": 0.2}', flush=True)
print('{"event": "status", "done": 1, "excerpt": "hello"}', flush=True)
line = sys.stdin.readline()
print('{"event": "finishing"}', flush=True)
open(sys.argv[1], "w").write("stopped" if line == "stop\\n" else "orphaned")
print('{"event": "finished", "id": "x", "name": "Sync", "you_open": false}', flush=True)
"""


class Log:
    def __init__(self):
        self.events, self.changed = [], threading.Condition()

    def __call__(self, event):
        with self.changed:
            self.events.append(event)
            self.changed.notify_all()

    def wait(self, kind):
        with self.changed:
            assert self.changed.wait_for(lambda: any(e["event"] == kind for e in self.events), 10), self.events
        return next(e for e in self.events if e["event"] == kind)


def _session(script, *args):
    log = Log()
    return MeetingSession(log, command=lambda device: [sys.executable, "-c", script, *map(str, args)]), log


def test_records_until_stopped(tmp_path):
    s, log = _session(RECORDER, tmp_path / "how")
    assert s.state == "idle" and s.start()
    log.wait("status")
    assert s.state == "recording" and s.level == 0.2 and s.excerpt == "hello"
    assert not s.start()  # one at a time
    s.stop()
    s.stop()
    assert log.wait("exited") == {"event": "exited", "code": 0, "finished": True, "detail": ""}
    assert (tmp_path / "how").read_text() == "stopped" and s.state == "idle" and s.level == 0.0
    assert log.wait("finished")["name"] == "Sync"


def test_closing_the_front_end_leaves_the_child_to_finish(tmp_path):
    s, log = _session(RECORDER, tmp_path / "how")
    s.start()
    log.wait("status")
    proc = s._proc
    s.close()
    proc.wait(10)
    assert (tmp_path / "how").read_text() == "orphaned"


def test_a_child_that_dies_says_why():
    s, log = _session("import sys; print('{\"event\": \"message\", \"text\": \"no API key\"}'); sys.exit(1)")
    s.start()
    assert log.wait("exited") == {"event": "exited", "code": 1, "finished": False, "detail": "no API key"}
    s, log = _session("raise SystemError('boom')")  # a traceback, not an event
    s.start()
    assert "boom" in log.wait("exited")["detail"]


def test_a_child_that_cannot_start():
    log = Log()
    s = MeetingSession(log, command=lambda device: ["/nonexistent/whisperer"])
    s.start()
    assert "nonexistent" in log.wait("exited")["detail"] and s.state == "idle"


def test_command_runs_this_whisperer():
    cmd = command("USB Mic")
    assert cmd[0] == sys.executable and cmd[-5:] == ["meetings", "start", "--events", "-d", "USB Mic"]
    assert "-d" not in command(None)
    r = subprocess.run([*cmd[: cmd.index("meetings")], "--version"], capture_output=True, text=True)
    assert r.returncode == 0 and "whisperer" in r.stdout


@pytest.mark.parametrize("module", ["whisperer.meeting.capture", "whisperer.meeting.cli", "ScreenCaptureKit", "textual"])
def test_session_stays_independent_of_engine_and_ui(module):
    code = f"import sys, whisperer.meeting.session; sys.exit({module!r} in sys.modules)"
    assert subprocess.run([sys.executable, "-c", code]).returncode == 0
