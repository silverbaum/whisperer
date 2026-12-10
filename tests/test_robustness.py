"""Small fixes: recorder start, status thread, single-instance lock, device numbers."""

import argparse
import io
import threading

import pytest

from whisperer import cli, config, devices, recorder
from whisperer.indicator import StatusLine


def test_failed_stream_start_does_not_leave_recorder_recording(monkeypatch):
    class BrokenStream:
        def __init__(self, **kw):
            self.closed = False

        def start(self):
            raise RuntimeError("device busy")

        def close(self):
            self.closed = True

    monkeypatch.setattr(recorder.sd, "InputStream", BrokenStream)
    r = recorder.Recorder()
    with pytest.raises(RuntimeError):
        r.start()
    assert r.recording is False


def test_status_thread_stops_when_cleared():
    s = StatusLine(stream=io.StringIO())
    s.enabled = True
    s.spinner("transcribing")
    t = s._thread
    assert t is not None and t.is_alive()
    s.clear()
    t.join(1)
    assert not t.is_alive() and s._thread is None


def test_second_instance_is_refused():
    first = cli.single_instance_lock()
    assert first is not None
    try:
        assert cli.single_instance_lock() is None
    finally:
        first.close()
    again = cli.single_instance_lock()
    assert again is not None
    again.close()


def test_devices_set_uses_the_listed_number(monkeypatch):
    listed = [devices.InputDevice(3, "MacBook Air Microphone", 1, True),
              devices.InputDevice(7, "USB Mic", 1, False)]
    monkeypatch.setattr(devices, "list_inputs", lambda refresh=False: listed)
    cli.cmd_devices(argparse.Namespace(action="set", name="2"))
    assert config.resolve("device")[0] == "USB Mic"


def test_stop_that_raises_does_not_leave_recorder_recording(monkeypatch):
    class Stream:
        closed = False

        def stop(self):
            raise recorder.sd.PortAudioError("device gone")

        def close(self):
            Stream.closed = True

    r = recorder.Recorder()
    r._stream = Stream()
    with pytest.raises(recorder.sd.PortAudioError):
        r.stop()
    assert not r.recording and Stream.closed


def test_device_refresh_is_skipped_once_audio_is_stuck(monkeypatch):
    called = []
    monkeypatch.setattr(devices.sd, "_terminate", lambda: called.append("terminate"))
    monkeypatch.setattr(devices.sd, "_initialize", lambda: called.append("init"))
    monkeypatch.setattr(devices, "_stuck", False)
    unregistered = []
    monkeypatch.setattr("atexit.unregister", unregistered.append)
    devices.mark_stuck()
    devices._refresh()
    assert called == [] and unregistered == [devices.sd._exit_handler]
